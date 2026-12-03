//! Per-line data plane: byte accounting, shared rate budgets and local quota enforcement.
//! No host firewall or qdisc is changed. All listeners/tasks belong to this Agent.
use crate::model::*;
use anyhow::{Context, Result, ensure};
use chrono::{FixedOffset, TimeZone, Utc};
use rusqlite::Connection as Database;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    net::IpAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
        mpsc as std_mpsc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;
use tokio_util::io::{InspectReader, InspectWriter};

pub mod capacity;
use capacity::ProxyCapacity;

const TCP_IDLE: Duration = Duration::from_secs(300);
const CLIENT_IP_TTL: Duration = Duration::from_secs(60);
const HANDSHAKE_WINDOW: Duration = Duration::from_secs(5);
const PROBE_QUIET_WINDOW: Duration = Duration::from_millis(50);
const FLUSH_INTERVAL: Duration = Duration::from_secs(5);
const PACE_COALESCE: Duration = Duration::from_millis(2);
const PACE_IDLE_RESET: Duration = Duration::from_millis(20);
const INITIAL_TCP_BUF: usize = 8192;
const MAX_TCP_BUF: usize = 65536;
const GATEWAY_COPY_BUF: usize = 32768;

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct Spec {
    #[serde(default = "one")]
    pub multiplier: u32,
    #[serde(default)]
    pub access_policy: crate::rules::CompiledPolicy,
    #[serde(default)]
    pub resource_ids: Vec<String>,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub lease: Option<LeasePolicy>,
    #[serde(default)]
    pub meter: Option<crate::meter::Spec>,
    #[serde(default)]
    pub proxy_protocol: bool,
    #[serde(default = "all_interfaces")]
    pub listen: String,
    #[serde(default)]
    pub fallback_port: Option<u16>,
    #[serde(default)]
    pub fallback_target: String,
    pub id: String,
    pub port: u16,
    pub backend: u16,
    #[serde(default)]
    pub probe_backend: Option<u16>,
    #[serde(default)]
    pub chained_egress: bool,
    #[serde(default)]
    pub xhttp: bool,
    pub kind: Kind,
    pub protocol: Protocol,
    pub network: String,
    pub limits: Limits,
    pub tls: Tls,
}
fn one() -> u32 {
    1
}
fn enabled() -> bool {
    true
}
fn all_interfaces() -> String {
    "0.0.0.0".into()
}
async fn proxy_peer(stream: &mut TcpStream) -> Result<std::net::IpAddr> {
    let mut header = Vec::new();
    while header.len() < 108 && !header.ends_with(b"\r\n") {
        header.push(stream.read_u8().await?);
    }
    ensure!(header.ends_with(b"\r\n"), "PROXY 头过长");
    let text = std::str::from_utf8(&header)?;
    let fields: Vec<_> = text.split_whitespace().collect();
    ensure!(
        fields.len() == 6 && fields[0] == "PROXY" && matches!(fields[1], "TCP4" | "TCP6"),
        "PROXY 头无效"
    );
    let source = fields[2].parse::<std::net::IpAddr>()?;
    fields[3].parse::<std::net::IpAddr>()?;
    fields[4].parse::<u16>()?;
    fields[5].parse::<u16>()?;
    Ok(source)
}

pub struct Book {
    pub(crate) core_cert_updated: Arc<AtomicBool>,
    pub resources: RwLock<Option<Arc<crate::resources::Client>>>,
    pub listener_errors: Mutex<BTreeMap<String, String>>,
    pub proxy_capacity: ProxyCapacity,
    quota: Arc<crate::quota::Journal>,
    ledger: Arc<Mutex<Ledger>>,
    clients: Mutex<BTreeMap<String, Arc<Mutex<ClientState>>>>,
    sample: Mutex<(Instant, BTreeMap<String, [u64; 2]>)>,
    flusher: Option<std_mpsc::Sender<FlushRequest>>,
    writer: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct Ledger {
    items: BTreeMap<String, Traffic>,
    dirty: BTreeMap<String, u64>,
    seq: u64,
    day_cache: Option<(i64, String, String)>,
    error: Option<String>,
}

impl Ledger {
    fn billing_row(&mut self, id: &str, policy: &Policy, at: u64, month: &str,
        quota: &crate::quota::Journal) -> (&mut Traffic, bool) {
        let row = self.items.get_mut(id).unwrap();
        let resolved = policy.lease.as_ref().map(|l| l.resolved(row.activated_nonce, row.activated_at));
        let rolled = rollover(row, resolved.as_ref(), &policy.limits, at, month);
        let floor = if rolled { quota.ceiling(id, row.cycle_start) } else { quota.recovered(id, row.cycle_start) };
        let recovered = floor > row.used();
        if recovered {
            row.charged = Some(floor);
        }
        (row, rolled || recovered)
    }

    fn day_labels(&mut self, at: u64) -> (String, String) {
        let utc8_secs = (at as i64).saturating_add(8 * 3600);
        let bucket = utc8_secs.div_euclid(86400);
        if let Some((cached, day, month)) = &self.day_cache {
            if *cached == bucket {
                return (day.clone(), month.clone());
            }
        }
        let local = Utc
            .timestamp_opt(at as i64, 0)
            .single()
            .unwrap()
            .with_timezone(&FixedOffset::east_opt(8 * 3600).unwrap());
        let day = local.format("%Y-%m-%d").to_string();
        let month = local.format("%Y-%m").to_string();
        self.day_cache = Some((bucket, day.clone(), month.clone()));
        (day, month)
    }

    fn mark_dirty(&mut self, id: &str) {
        self.seq = self.seq.wrapping_add(1);
        self.dirty.insert(id.to_owned(), self.seq);
    }

    fn confirmed(&self) -> BTreeMap<String, Traffic> {
        self.items.clone()
    }
}

enum FlushRequest {
    Notify,
    Sync(std_mpsc::SyncSender<io::Result<()>>),
}

const WRITE_USAGE: &str = "INSERT INTO traffic(line_id,body) VALUES(?1,?2) ON CONFLICT(line_id) DO UPDATE SET body=excluded.body";

fn flush_ledger_rows(
    database: &mut Database,
    ledger: &Mutex<Ledger>,
    truncate: bool,
) -> io::Result<()> {
    let pending: Vec<(String, u64, Traffic)> = {
        let state = ledger.lock().unwrap();
        state
            .dirty
            .iter()
            .filter_map(|(id, seq)| state.items.get(id).map(|row| (id.clone(), *seq, row.clone())))
            .collect()
    };
    if pending.is_empty() && ledger.lock().unwrap().error.is_none() {
        if truncate {
            let _ = database.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        return Ok(());
    }
    let outcome = (|| -> Result<()> {
        let tx = database.transaction()?;
        {
            let mut write = tx.prepare_cached(WRITE_USAGE)?;
            for (id, _, row) in &pending {
                write.execute((id, serde_json::to_string(row)?))?;
            }
        }
        tx.commit()?;
        let mode = if truncate { "TRUNCATE" } else { "PASSIVE" };
        let _ = database.execute_batch(&format!("PRAGMA wal_checkpoint({mode});"));
        Ok(())
    })();
    let mut state = ledger.lock().unwrap();
    match outcome {
        Ok(()) => {
            state.error = None;
            for (id, seq, _) in pending {
                if state.dirty.get(&id).copied() == Some(seq) {
                    state.dirty.remove(&id);
                }
            }
            Ok(())
        }
        Err(e) => {
            let msg = format!("流量账本刷盘失败: {e:#}");
            state.error = Some(msg.clone());
            Err(io::Error::other(msg))
        }
    }
}

fn flush_loop(
    mut database: Database,
    requests: std_mpsc::Receiver<FlushRequest>,
    ledger: Arc<Mutex<Ledger>>,
) {
    loop {
        match requests.recv_timeout(FLUSH_INTERVAL) {
            Ok(FlushRequest::Notify) => {
                while let Ok(msg) = requests.try_recv() {
                    if let FlushRequest::Sync(done) = msg {
                        let _ = done.send(flush_ledger_rows(&mut database, &ledger, false));
                    }
                }
                let _ = flush_ledger_rows(&mut database, &ledger, false);
            }
            Ok(FlushRequest::Sync(done)) => {
                let _ = done.send(flush_ledger_rows(&mut database, &ledger, false));
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                let _ = flush_ledger_rows(&mut database, &ledger, false);
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                let _ = flush_ledger_rows(&mut database, &ledger, true);
                break;
            }
        }
    }
}

impl Book {
    pub fn open(dir: &std::path::Path) -> Result<Arc<Self>> {
        let path = dir.join("traffic.json");
        let mut database = Database::open(dir.join("traffic.db"))?;
        database.busy_timeout(Duration::from_secs(5))?;
        database.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA wal_autocheckpoint=0; \
             CREATE TABLE IF NOT EXISTS traffic(line_id TEXT PRIMARY KEY,body TEXT NOT NULL); \
             CREATE TABLE IF NOT EXISTS meta(name TEXT PRIMARY KEY,value INTEGER NOT NULL);",
        )?;
        let initialized: bool = database.query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE name='initialized' AND value=1)",
            [],
            |row| row.get(0),
        )?;
        if !initialized {
            let old: BTreeMap<String, Traffic> = if path.exists() {
                serde_json::from_slice(&std::fs::read(&path)?)?
            } else {
                BTreeMap::new()
            };
            // Import and the completion marker commit together. A crash during
            // initialization cannot turn an old JSON ledger into a fresh quota.
            let transaction = database.transaction()?;
            for (id, mut traffic) in old {
                traffic.client_ips.clear();
                traffic.client_ip_count = 0;
                traffic.exempt_client_ip_count = 0;
                transaction.execute(
                    "INSERT INTO traffic(line_id,body) VALUES(?1,?2)",
                    (id, serde_json::to_string(&traffic)?),
                )?;
            }
            transaction.execute("INSERT INTO meta(name,value) VALUES('initialized',1)", [])?;
            transaction.commit()?;
        }
        let mut items = BTreeMap::new();
        {
            let mut statement = database.prepare("SELECT line_id,body FROM traffic")?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, body) = row?;
                items.insert(id, serde_json::from_str::<Traffic>(&body)?);
            }
        }
        for v in items.values_mut() {
            v.connections = 0;
            v.upload_bps = 0.0;
            v.download_bps = 0.0;
            v.client_ips.clear();
            v.client_ip_count = 0;
            v.exempt_client_ip_count = 0;
        }
        let quota = crate::quota::Journal::open(&dir.join("line-quota.db"));
        let ledger = Arc::new(Mutex::new(Ledger { items, ..Default::default() }));
        let (flusher, receiver) = std_mpsc::channel();
        let writer_ledger = ledger.clone();
        let writer = std::thread::Builder::new()
            .name("chain-traffic".into())
            .spawn(move || flush_loop(database, receiver, writer_ledger))?;
        Ok(Arc::new(Self {
            core_cert_updated: Arc::new(AtomicBool::new(false)),
            resources: RwLock::new(None),
            listener_errors: Mutex::default(),
            proxy_capacity: ProxyCapacity::for_node(),
            quota,
            ledger,
            clients: Mutex::default(),
            sample: Mutex::new((Instant::now(), BTreeMap::new())),
            flusher: Some(flusher),
            writer: Some(writer),
        }))
    }
    pub(crate) fn notify_flush(&self) {
        if let Some(flusher) = &self.flusher {
            let _ = flusher.send(FlushRequest::Notify);
        }
    }
    pub fn flush(&self) -> Result<()> {
        if let Some(resources) = self.resources.read().unwrap().clone() {
            resources.flush()?;
        }
        if let Some(flusher) = &self.flusher {
            let (tx, rx) = std_mpsc::sync_channel(1);
            flusher
                .send(FlushRequest::Sync(tx))
                .map_err(|_| anyhow::anyhow!("流量账本写入器已停止"))?;
            rx.recv()
                .map_err(|_| anyhow::anyhow!("流量账本写入器未确认刷盘"))??;
        }
        Ok(())
    }
    pub fn check_ledger(&self) -> Result<()> {
        let error = self.ledger.lock().unwrap().error.clone();
        if let Some(error) = error {
            self.notify_flush();
            anyhow::bail!("{error}");
        }
        Ok(())
    }
    pub fn reset_client_ips(&self, id: &str) -> Result<()> {
        let clients = self.clients.lock().unwrap();
        let mut state = clients.get(id).context("线路没有活动网关")?.lock().unwrap();
        for session in state.ingress.values() {
            session.revoke();
        }
        state.verified.clear();
        state.exempt.clear();
        state.observed.clear();
        state.probe_turn = None;
        Ok(())
    }
    fn settle_quota(&self) -> Result<()> {
        let rows = self.ledger.lock().unwrap().items.iter()
            .map(|(id, row)| (id.clone(), row.cycle_start, row.used())).collect();
        self.quota.settle(rows)
    }
    pub(crate) fn finish(&self) -> Result<()> {
        self.flush()?;
        self.settle_quota()?;
        if let Some(client) = self.resources.read().unwrap().clone() {
            client.settle_quota()?;
        }
        Ok(())
    }
    pub fn snapshot(&self) -> BTreeMap<String, Traffic> {
        let mut sample = self.sample.lock().unwrap();
        let elapsed = sample.0.elapsed().as_secs_f64();
        let mut ledger = self.ledger.lock().unwrap();
        let mut items = ledger.confirmed();
        for (id, t) in items.iter_mut() {
            let old = sample
                .1
                .get(id)
                .copied()
                .unwrap_or([t.total_upload, t.total_download]);
            if elapsed >= 0.5 {
                t.upload_bps = t.total_upload.saturating_sub(old[0]) as f64 / elapsed;
                t.download_bps = t.total_download.saturating_sub(old[1]) as f64 / elapsed;
                let live = ledger.items.get_mut(id).unwrap();
                live.upload_bps = t.upload_bps;
                live.download_bps = t.download_bps;
                sample
                    .1
                    .insert(id.clone(), [t.total_upload, t.total_download]);
            }
            t.sampled_at = now();
        }
        if elapsed >= 0.5 {
            sample.0 = Instant::now();
        }
        drop(ledger);
        drop(sample);
        let clients = self.clients.lock().unwrap();
        for (id, row) in &mut items {
            if let Some(state) = clients.get(id) {
                state.lock().unwrap().snapshot(row);
            }
        }
        items
    }
}
impl Drop for Book {
    fn drop(&mut self) {
        if let Err(e) = self.flush().and_then(|()| self.settle_quota()) {
            eprintln!("流量账本退出结算失败，保留已预留额度: {e:#}");
        }
        self.flusher.take();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}
fn rollover(t: &mut Traffic, lease: Option<&LeasePolicy>, limits: &Limits, at: u64, month: &str) -> bool {
    let (start, end) = crate::rental::effective_cycle(lease, limits, at);
    let mut rolled = false;
    if t.cycle_start != start {
        t.cycle_start = start;
        t.upload = 0;
        t.download = 0;
        t.charged = Some(0);
        t.blocked = false;
        rolled = true;
    }
    t.cycle_end = end;
    if t.month != month {
        t.month.clear();
        t.month.push_str(month);
    }
    while t.days.len() > 35 {
        let key = t.days.keys().next().unwrap().clone();
        t.days.remove(&key);
    }
    rolled
}

#[derive(Clone)]
struct Policy {
    multiplier: u32,
    access_policy: Arc<crate::rules::CompiledPolicy>,
    resource_ids: Vec<String>,
    enabled: bool,
    lease: Option<LeasePolicy>,
    limits: Limits,
}
impl Policy {
    fn open_for(&self, row: Option<&Traffic>, at: u64) -> bool {
        self.enabled
            && self.lease.as_ref().is_none_or(|p| {
                let r = row.map_or_else(|| p.clone(), |t| p.resolved(t.activated_nonce, t.activated_at));
                r.awaiting_first_use()
                    || (r.cycle_anchor > 0 && (r.expires_at == 0 || at < r.expires_at))
            })
    }
}
#[derive(Default)]
struct VerifiedClient {
    last_seen_mono: AtomicU64,
    last_uplink: AtomicU64,
    observed: AtomicBool,
}

impl VerifiedClient {
    fn fresh(&self, at: u64) -> bool {
        let seen = self.last_seen_mono.load(Ordering::Acquire);
        seen != 0 && at.saturating_sub(seen) < CLIENT_IP_TTL.as_nanos() as u64
    }

    fn refresh(&self, at: u64) -> bool {
        let mut last = self.last_seen_mono.load(Ordering::Acquire);
        while last != 0 && at.saturating_sub(last) < CLIENT_IP_TTL.as_nanos() as u64 {
            match self.last_seen_mono.compare_exchange_weak(last, at.max(last), Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(current) => last = current,
            }
        }
        false
    }
}

const UNVERIFIED: u8 = 0;
const VERIFIED: u8 = 1;
const REVOKED: u8 = 2;
const EXEMPT: u8 = 3;

struct IngressSession {
    ip: IpAddr,
    peer: IpAddr,
    activity: Arc<VerifiedClient>,
    last_probe_uplink: Arc<AtomicU64>,
    probe: bool,
    probe_deadline: Option<tokio::time::Instant>,
    admission: Arc<AtomicU8>,
    cancel: CancellationToken,
}

impl IngressSession {
    fn revoke(&self) {
        self.admission.store(REVOKED, Ordering::Release);
        self.cancel.cancel();
    }
}

struct ClientState {
    epoch: tokio::time::Instant,
    verified: BTreeMap<IpAddr, Arc<VerifiedClient>>,
    observed: BTreeMap<IpAddr, Arc<VerifiedClient>>,
    exempt: BTreeMap<IpAddr, Arc<VerifiedClient>>,
    exempt_nets: Vec<ipnet::IpNet>,
    observations: (mpsc::UnboundedSender<(u64, u64)>, mpsc::UnboundedReceiver<(u64, u64)>),
    ingress: BTreeMap<u64, IngressSession>,
    probe_turn: Option<(IpAddr, tokio::time::Instant, tokio::time::Instant)>,
    next_id: u64,
}

impl Default for ClientState {
    fn default() -> Self {
        Self {
            epoch: tokio::time::Instant::now(),
            verified: BTreeMap::new(),
            observed: BTreeMap::new(),
            exempt: BTreeMap::new(),
            exempt_nets: Vec::new(),
            observations: mpsc::unbounded_channel(),
            ingress: BTreeMap::new(),
            probe_turn: None,
            next_id: 1,
        }
    }
}

fn client_time(epoch: tokio::time::Instant) -> u64 {
    epoch.elapsed().as_nanos() as u64 + 1
}

impl ClientState {
    fn collect_observations(&mut self) {
        while let Ok((id, at)) = self.observations.1.try_recv() {
            let live = |s: &IngressSession| !s.probe && !s.cancel.is_cancelled();
            let recent = self.ingress.get(&id).filter(|s| live(s)).filter(|s| {
                let last = s.activity.last_uplink.load(Ordering::Acquire);
                last != 0 && at.saturating_sub(last) < HANDSHAKE_WINDOW.as_nanos() as u64
            });
            let session = if let Some(recent) = recent { recent } else {
                if id != 0 && !self.ingress.contains_key(&id) { continue; }
                let mut sessions = self.ingress.values().filter(|s| live(s));
                let Some(first) = sessions.next() else { continue };
                if sessions.any(|s| s.ip != first.ip || s.admission.load(Ordering::Acquire) == EXEMPT) { continue; }
                first
            };
            if session.admission.load(Ordering::Acquire) != EXEMPT && !self.verified.contains_key(&session.ip) {
                session.activity.last_seen_mono.fetch_max(at, Ordering::Release);
                session.activity.observed.store(true, Ordering::Release);
                self.observed.entry(session.ip).or_insert_with(|| session.activity.clone());
            }
        }
    }

    fn prune(&mut self, at: u64) {
        self.collect_observations();
        // Keep the shared clock of a still-open transport so an idle IP can resume.
        self.verified.retain(|_, v| {
            let seen = v.last_seen_mono.load(Ordering::Acquire);
            if seen != 0 && at.saturating_sub(seen) >= CLIENT_IP_TTL.as_nanos() as u64 {
                // An in-flight packet can refresh the clock while admission is pruning it.
                if v.last_seen_mono.compare_exchange(seen, 0, Ordering::AcqRel, Ordering::Acquire).is_err() {
                    return true;
                }
            }
            v.fresh(at) || Arc::strong_count(v) > 1
        });
        self.observed.retain(|_, v| v.fresh(at) || Arc::strong_count(v) > 1);
        self.exempt.retain(|_, v| v.fresh(at) || Arc::strong_count(v) > 1);
    }

    fn full(&self, limit: Option<usize>, at: u64) -> bool {
        limit.is_some_and(|n| self.verified.values().filter(|v| v.fresh(at)).count() >= n)
    }

    fn cancel_unverified(&self, at: u64) {
        for session in self.ingress.values() {
            if session.admission.load(Ordering::Acquire) != EXEMPT && !self.verified.get(&session.ip).is_some_and(|v| v.fresh(at)) {
                session.revoke();
            }
        }
    }

    fn close_probe(&self, ip: IpAddr, deadline: tokio::time::Instant) {
        for session in self.ingress.values().filter(|s| s.ip == ip && s.probe_deadline == Some(deadline)) {
            session.revoke();
        }
    }

    fn verify(&mut self, ip: IpAddr, limit: Option<usize>, at: u64) -> io::Result<()> {
        self.prune(at);
        let ordinary = |s: &&IngressSession| s.ip == ip && !s.cancel.is_cancelled() && s.admission.load(Ordering::Acquire) != EXEMPT;
        let session = self.ingress.values().find(ordinary)
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "客户端入口连接已关闭"))?;
        if !self.verified.get(&ip).is_some_and(|v| v.fresh(at)) && self.full(limit, at) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "同时在线 IP 数量已达上限"));
        }
        let client = session.activity.clone();
        client.observed.store(false, Ordering::Release);
        client.last_seen_mono.fetch_max(at, Ordering::Release);
        for session in self.ingress.values().filter(ordinary) {
            session.admission.store(VERIFIED, Ordering::Release);
        }
        self.observed.remove(&ip);
        self.verified.insert(ip, client);
        if self.full(limit, at) {
            self.cancel_unverified(at);
        }
        Ok(())
    }

    fn apply_limit(&mut self, policy: &crate::rules::CompiledPolicy) {
        let at = client_time(self.epoch);
        self.prune(at);
        if self.exempt_nets != policy.exempt_nets {
            let trusted = |peer: IpAddr| policy.exempt_nets.iter().any(|net| net.contains(&peer));
            let mut reclassified = std::collections::BTreeSet::new();
            for session in self.ingress.values().filter(|s| !s.cancel.is_cancelled()) {
                let was_exempt = session.admission.load(Ordering::Acquire) == EXEMPT;
                let now_exempt = trusted(session.peer);
                if was_exempt != now_exempt {
                    if now_exempt {
                        // Promote existing session to exempt in-place without dropping active transfers.
                        session.admission.store(EXEMPT, Ordering::Release);
                        self.exempt.entry(session.peer).or_insert_with(|| session.activity.clone());
                        reclassified.insert(session.ip);
                    } else {
                        session.revoke();
                    }
                }
            }
            for session in self.ingress.values().filter(|s| !s.cancel.is_cancelled() && s.admission.load(Ordering::Acquire) != EXEMPT) {
                reclassified.remove(&session.ip);
            }
            // Disconnected sources also retain slots until expiry. A narrower exemption
            // cannot release an entire IPv6 /64 that may still represent ordinary peers.
            let ordinary = |ip: &IpAddr, _: &mut Arc<VerifiedClient>| {
                let group = crate::rules::client_ip_network(*ip);
                !reclassified.contains(ip) && !policy.exempt_nets.iter().any(|net| net.contains(&group))
            };
            self.verified.retain(ordinary);
            self.observed.retain(ordinary);
            self.exempt.retain(|peer, _| trusted(*peer));
            self.exempt_nets.clone_from(&policy.exempt_nets);
        }
        if let Some(limit) = policy.policy.max_client_ips {
            self.observed.clear();
            let mut recent: Vec<_> = self.verified.iter().filter(|(_, v)| v.fresh(at))
                .map(|(ip, v)| (*ip, v.last_seen_mono.load(Ordering::Acquire))).collect();
            if recent.len() >= limit {
                recent.sort_by_key(|(_, seen)| std::cmp::Reverse(*seen));
                for (ip, _) in &recent[limit..] {
                    self.verified.remove(ip);
                }
                self.cancel_unverified(at);
            }
            // Existing unverified main-channel transports must reconnect through admission.
            for session in self.ingress.values().filter(|s| !s.probe && s.admission.load(Ordering::Acquire) == UNVERIFIED) {
                session.revoke();
            }
        }
    }

    fn snapshot(&mut self, row: &mut Traffic) {
        let at = client_time(self.epoch);
        self.prune(at);
        let mut connections = BTreeMap::new();
        for session in self.ingress.values().filter(|s| !s.cancel.is_cancelled()) {
            *connections.entry((session.ip, session.admission.load(Ordering::Acquire) == EXEMPT)).or_default() += 1;
        }
        let unix = now();
        row.client_ips = self.verified.iter().chain(&self.observed).map(|(ip, v)| (ip, v, false))
            .chain(self.exempt.iter().map(|(ip, v)| (ip, v, true))).filter(|(_, v, _)| v.fresh(at))
            .map(|(ip, v, exempt)| ClientIp {
                ip: ip.to_string(),
                exempt,
                last_seen: unix.saturating_sub(Duration::from_nanos(at.saturating_sub(v.last_seen_mono.load(Ordering::Acquire))).as_secs()),
                connections: connections.get(&(*ip, exempt)).copied().unwrap_or(0),
            }).collect();
        row.client_ip_count = row.client_ips.len();
        row.exempt_client_ip_count = row.client_ips.iter().filter(|v| v.exempt).count();
        row.client_ips.sort_by(|a, b| b.last_seen.cmp(&a.last_seen).then_with(|| a.ip.cmp(&b.ip)));
        row.client_ips.truncate(64);
    }
}

struct IngressGuard {
    lane: Arc<Lane>,
    id: u64,
    ip: IpAddr,
    peer: IpAddr,
    backend: u16,
    probe: bool,
    activity: Arc<VerifiedClient>,
    last_probe_uplink: Arc<AtomicU64>,
    admission: Arc<AtomicU8>,
    cancel: CancellationToken,
}

impl Drop for IngressGuard {
    fn drop(&mut self) {
        let mut state = self.lane.clients.lock().unwrap();
        state.collect_observations();
        state.ingress.remove(&self.id);
        if self.probe && let Some((ip, _, deadline)) = state.probe_turn && ip == self.ip
            && !state.ingress.values().any(|s| s.ip == ip && s.probe_deadline == Some(deadline))
        {
            state.probe_turn = None;
            self.lane.probe_settled.notify_waiters();
        }
    }
}

impl IngressGuard {
    fn verify_client_ip(&self) -> io::Result<()> {
        let mut state = self.lane.clients.lock().unwrap();
        if self.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "客户端准入已取消"));
        }
        if self.admission.load(Ordering::Acquire) == EXEMPT { return Ok(()); }
        let at = client_time(state.epoch);
        state.verify(self.ip, self.lane.ip_limit(), at)?;
        if state.probe_turn.is_some_and(|(ip, _, _)| ip == self.ip) {
            state.probe_turn = None;
            self.lane.probe_settled.notify_waiters();
        }
        Ok(())
    }

    fn note_activity(&self, uplink: bool) -> io::Result<()> {
        let at = client_time(self.lane.client_epoch);
        if uplink {
            if self.probe || self.lane.probe_backend.is_none() {
                self.last_probe_uplink.fetch_max(at, Ordering::Release);
            }
            if self.lane.ip_limit().is_none() {
                self.activity.last_uplink.fetch_max(at, Ordering::Relaxed);
                self.lane.recent_ingress.store(self.id, Ordering::Release);
            }
        }
        match self.admission.load(Ordering::Acquire) {
            REVOKED => return Err(io::Error::new(io::ErrorKind::PermissionDenied, "客户端准入已取消")),
            VERIFIED if self.lane.ip_limit().is_some() => {
                if self.activity.refresh(at) { return Ok(()); }
                if let Err(error) = self.verify_client_ip() {
                    self.cancel.cancel();
                    return Err(error);
                }
            }
            VERIFIED | EXEMPT => { self.activity.last_seen_mono.fetch_max(at, Ordering::Release); }
            UNVERIFIED if self.lane.ip_limit().is_none() && self.activity.observed.load(Ordering::Acquire) => {
                self.activity.last_seen_mono.fetch_max(at, Ordering::Release);
            }
            _ => {}
        }
        Ok(())
    }

    async fn wait_probe_turn(&self) -> io::Result<()> {
        loop {
            let settled = self.lane.probe_settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            let wake_at = {
                let mut state = self.lane.clients.lock().unwrap();
                if self.cancel.is_cancelled() {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "客户端探测已取消"));
                }
                let Some(limit) = self.lane.ip_limit() else { return Ok(()) };
                let now = tokio::time::Instant::now();
                let (ip, ready_at, deadline) = if let Some(turn) = state.probe_turn { turn } else {
                    let at = client_time(state.epoch);
                    if state.verified.get(&self.ip).is_some_and(|v| v.fresh(at)) {
                        return Ok(());
                    }
                    if state.full(Some(limit), at) {
                        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "同时在线 IP 数量已达上限"));
                    }
                    let other_uplink = state.ingress.values()
                        .filter(|s| (s.ip != self.ip || s.admission.load(Ordering::Acquire) == EXEMPT)
                            && !s.cancel.is_cancelled() && (s.probe || self.lane.probe_backend.is_none()))
                        .map(|s| s.last_probe_uplink.load(Ordering::Acquire))
                        .max()
                        .unwrap_or(0);
                    let quiet_nanos = if other_uplink == 0 {
                        0
                    } else {
                        (PROBE_QUIET_WINDOW.as_nanos() as u64).saturating_sub(at.saturating_sub(other_uplink))
                    };
                    let ready_at = now + Duration::from_nanos(quiet_nanos);
                    let turn = (self.ip, ready_at, ready_at + HANDSHAKE_WINDOW);
                    state.probe_turn = Some(turn);
                    turn
                };
                if now >= deadline {
                    state.close_probe(ip, deadline);
                    // Drop releases the lease after all participants' backend sockets close.
                    if ip == self.ip || now >= deadline + HANDSHAKE_WINDOW {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "探测租约已过期，原入口连接尚未关闭"));
                    }
                    deadline + HANDSHAKE_WINDOW
                } else if ip == self.ip {
                    let session = state.ingress.get_mut(&self.id)
                        .ok_or_else(|| io::Error::other("持有探测租约的入口连接未登记"))?;
                    session.probe_deadline = Some(deadline);
                    if now >= ready_at {
                        return Ok(());
                    }
                    ready_at
                } else {
                    deadline
                }
            };
            tokio::select! {
                _ = settled => {},
                _ = tokio::time::sleep_until(wake_at) => {},
                _ = self.cancel.cancelled() => return Err(io::Error::new(io::ErrorKind::PermissionDenied, "客户端探测已取消")),
            }
        }
    }

    async fn send_uplink<F, Fut>(&self, send: F) -> io::Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = io::Result<()>>,
    {
        if self.probe && self.lane.ip_limit().is_some() {
            self.wait_probe_turn().await?;
        }
        self.note_activity(true)?;
        send().await
    }
}

pub struct Lane {
    pub id: String,
    pub book: Arc<Book>,
    policy: RwLock<Policy>,
    clients: Arc<Mutex<ClientState>>,
    metered: bool,
    client_epoch: tokio::time::Instant,
    recent_ingress: AtomicU64,
    observations: mpsc::UnboundedSender<(u64, u64)>,
    max_client_ips: AtomicUsize,
    backend: u16,
    pub(crate) probe_backend: Option<u16>,
    pub(crate) chained_egress: bool,
    xhttp: bool,
    probe_settled: tokio::sync::Notify,
    directions: [tokio::sync::Mutex<Option<tokio::time::Instant>>; 2],
    customer_charge: tokio::sync::Mutex<()>,
    rates: tokio::sync::watch::Sender<[Option<f64>; 2]>,
    stopped: Mutex<CancellationToken>,
    changed: tokio::sync::Notify,
    admissions: AtomicUsize,
    transferring: AtomicUsize,
    drained: tokio::sync::Notify,
    quota_deadline: Mutex<Option<Instant>>,
}
impl Lane {
    pub fn new(spec: &Spec, book: Arc<Book>) -> Arc<Self> {
        book.ledger
            .lock()
            .unwrap()
            .items
            .entry(spec.id.clone())
            .or_insert_with(|| Traffic {
                epoch: id(),
                ..Default::default()
            });
        let clients = book.clients.lock().unwrap().entry(spec.id.clone()).or_default().clone();
        let (client_epoch, observations) = {
            let mut state = clients.lock().unwrap();
            state.apply_limit(&spec.access_policy);
            (state.epoch, state.observations.0.clone())
        };
        Arc::new(Self {
            id: spec.id.clone(),
            book,
            clients,
            metered: spec.meter.is_some(),
            client_epoch,
            recent_ingress: AtomicU64::new(0),
            observations,
            max_client_ips: AtomicUsize::new(spec.access_policy.policy.max_client_ips.unwrap_or(0)),
            backend: spec.backend,
            probe_backend: spec.probe_backend.filter(|_| spec.meter.as_ref().is_some_and(|m| m.probe_port.is_some())),
            chained_egress: spec.chained_egress,
            xhttp: spec.xhttp,
            probe_settled: tokio::sync::Notify::new(),
            policy: RwLock::new(Policy {
                multiplier: spec.multiplier.max(1),
                access_policy: Arc::new(spec.access_policy.clone()),
                resource_ids: spec.resource_ids.clone(),
                enabled: spec.enabled,
                lease: spec.lease.clone(),
                limits: spec.limits.clone(),
            }),
            directions: [tokio::sync::Mutex::new(None), tokio::sync::Mutex::new(None)],
            customer_charge: tokio::sync::Mutex::new(()),
            rates: tokio::sync::watch::channel([
                spec.limits.upload_mbps,
                spec.limits.download_mbps,
            ])
            .0,
            stopped: Mutex::new(CancellationToken::new()),
            changed: tokio::sync::Notify::new(),
            admissions: AtomicUsize::new(0),
            transferring: AtomicUsize::new(0),
            drained: tokio::sync::Notify::new(),
            quota_deadline: Mutex::new(None),
        })
    }
    pub fn update(&self, spec: &Spec) {
        let mut policy = self.policy.write().unwrap();
        *policy = Policy {
            multiplier: spec.multiplier.max(1),
            access_policy: Arc::new(spec.access_policy.clone()),
            resource_ids: spec.resource_ids.clone(),
            enabled: spec.enabled,
            lease: spec.lease.clone(),
            limits: spec.limits.clone(),
        };
        {
            let mut state = self.clients.lock().unwrap();
            let limit = spec.access_policy.policy.max_client_ips;
            self.max_client_ips.store(limit.unwrap_or(0), Ordering::Release);
            state.apply_limit(&spec.access_policy);
            if limit.is_none() {
                state.probe_turn = None;
            }
        }
        self.probe_settled.notify_waiters();
        drop(policy);
        let rates = [spec.limits.upload_mbps, spec.limits.download_mbps];
        self.rates.send_if_modified(|current| {
            if *current == rates {
                return false;
            }
            *current = rates;
            true
        });
        self.available();
        self.changed.notify_one();
    }
    pub(crate) fn ip_limit(&self) -> Option<usize> {
        std::num::NonZeroUsize::new(self.max_client_ips.load(Ordering::Acquire)).map(Into::into)
    }

    fn begin_ingress(self: &Arc<Self>, peer: IpAddr) -> Option<IngressGuard> {
        let peer = peer.to_canonical();
        let mut state = self.clients.lock().unwrap();
        let at = client_time(state.epoch);
        state.prune(at);
        let exempt = state.exempt_nets.iter().any(|net| net.contains(&peer));
        let ip = if exempt { peer } else { crate::rules::normalize_client_ip(peer) };
        let limit = self.ip_limit();
        let verified = if exempt { state.exempt.get(&ip) } else { state.verified.get(&ip) };
        let known = exempt || verified.is_some_and(|v| v.fresh(at));
        if !known && state.full(limit, at) {
            return None;
        }
        if !exempt && let Some((owner, _, deadline)) = state.probe_turn && owner == ip && tokio::time::Instant::now() >= deadline {
            state.close_probe(ip, deadline);
            return None;
        }
        let activity = if exempt {
            let activity = state.exempt.entry(ip).or_default().clone();
            activity.last_seen_mono.fetch_max(at, Ordering::Release);
            activity
        } else {
            verified.or_else(|| state.observed.get(&ip)).cloned()
                .or_else(|| state.ingress.values().find(|s| s.ip == ip && !s.cancel.is_cancelled() && s.admission.load(Ordering::Acquire) != EXEMPT).map(|s| s.activity.clone()))
                .unwrap_or_default()
        };
        let sticky_probe = self.xhttp && state.ingress.values().any(|s| s.ip == ip && s.probe && !s.cancel.is_cancelled());
        let probe = !exempt && self.metered && limit.is_some() && (!known || sticky_probe);
        let backend = if probe { self.probe_backend.unwrap_or(self.backend) } else { self.backend };
        let id = state.next_id;
        state.next_id += 1;
        let cancel = CancellationToken::new();
        let last_probe_uplink = Arc::new(AtomicU64::new(0));
        let admission = Arc::new(AtomicU8::new(if exempt { EXEMPT } else if known { VERIFIED } else { UNVERIFIED }));
        state.ingress.insert(id, IngressSession { ip, peer, activity: activity.clone(), last_probe_uplink: last_probe_uplink.clone(),
            probe, probe_deadline: None, admission: admission.clone(), cancel: cancel.clone() });
        Some(IngressGuard { lane: self.clone(), id, ip, peer, backend, probe, activity, last_probe_uplink, admission, cancel })
    }

    pub(crate) fn probe_lease(&self) -> Option<(IpAddr, tokio::time::Instant)> {
        self.clients.lock().unwrap().probe_turn.and_then(|(ip, ready_at, deadline)| {
            (tokio::time::Instant::now() >= ready_at).then_some((ip, deadline))
        })
    }

    pub(crate) fn admit_verified_meter(&self) -> io::Result<()> {
        if !self.available() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "计量线路已停用或额度已尽"));
        }
        let at = client_time(self.client_epoch);
        if self.ip_limit().is_none() {
            // The SOCKS callback has no source IP. Only publish a statistical observation.
            let id = self.recent_ingress.load(Ordering::Acquire);
            return self.observations.send((id, at))
                .map_err(|_| io::Error::other("客户端观测接收器已关闭"));
        }
        let state = self.clients.lock().unwrap();
        let mut verified = state.ingress.values().filter(|s| !s.probe
            && matches!(s.admission.load(Ordering::Acquire), VERIFIED | EXEMPT) && s.activity.fresh(at));
        let first = verified.next().ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied,
            "已验证计量入口缺少有效客户端"))?;
        if verified.all(|s| s.ip == first.ip) {
            first.activity.last_seen_mono.fetch_max(at, Ordering::Release);
        }
        Ok(())
    }

    pub(crate) fn admit_probe_meter(&self, lease: Option<(IpAddr, tokio::time::Instant)>) -> io::Result<()> {
        if !self.available() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "探测线路已停用或额度已尽"));
        }
        let mut state = self.clients.lock().unwrap();
        let Some(limit) = self.ip_limit() else { return Ok(()) };
        let at = client_time(state.epoch);
        let now = tokio::time::Instant::now();
        if let Some((ip, deadline)) = lease
            && state.probe_turn.is_some_and(|(owner, ready_at, turn_end)| owner == ip && turn_end == deadline && now >= ready_at && now < deadline)
        {
            let quiet = PROBE_QUIET_WINDOW.as_nanos() as u64;
            if state.ingress.values().any(|s| (s.ip != ip || s.admission.load(Ordering::Acquire) == EXEMPT) && !s.cancel.is_cancelled()
                && (s.probe || self.probe_backend.is_none())
                && {
                    let last = s.last_probe_uplink.load(Ordering::Acquire);
                    last != 0 && at.saturating_sub(last) < quiet
                }) {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "探测计量来源有歧义，无法确认新客户端"));
            }
            state.verify(ip, Some(limit), at)?;
            state.probe_turn = None;
            self.probe_settled.notify_waiters();
            return Ok(());
        }
        if state.ingress.values().any(|s| !s.cancel.is_cancelled()
            && (s.probe || self.probe_backend.is_none()) && matches!(s.admission.load(Ordering::Acquire), VERIFIED | EXEMPT) && s.activity.fresh(at))
            && (lease.is_none() || lease.is_some_and(|(ip, _)| state.verified.get(&ip).is_some_and(|v| v.fresh(at)))) {
            return Ok(());
        }
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "探测计量入口缺少对应的有效准入租约"))
    }

    pub fn available(&self) -> bool {
        self.available_at(now())
    }
    pub(crate) fn has_headroom(&self, min_bytes: usize) -> bool {
        let policy = self.policy.read().unwrap();
        let Some(limit_gib) = policy.limits.monthly_gib else {
            return policy.resource_ids.is_empty();
        };
        if !policy.resource_ids.is_empty() {
            return false;
        }
        let state = self.book.ledger.lock().unwrap();
        let Some(t) = state.items.get(&self.id) else {
            return false;
        };
        let left = ((limit_gib * 1073741824.0) as u64).saturating_sub(t.used())
            / policy.multiplier.max(1) as u64;
        left >= min_bytes as u64
    }
    fn should_stop(&self, forced: bool, exhausted: bool) -> bool {
        let mut deadline = self.quota_deadline.lock().unwrap();
        if forced || !exhausted || self.transferring.load(Ordering::Acquire) == 0 {
            *deadline = None;
            return forced || exhausted;
        }
        if deadline.is_none() {
            *deadline = Some(Instant::now() + Duration::from_secs(5));
            self.changed.notify_one();
        }
        if Instant::now() >= deadline.unwrap() {
            *deadline = None;
            return true;
        }
        false
    }
    fn refresh_state(&self, at: u64) -> (bool, CancellationToken) {
        let policy = self.policy.read().unwrap();
        let mut flush_now = false;
        let (forced, exhausted, blocked) = {
            let mut state = self.book.ledger.lock().unwrap();
            let forced = !policy.open_for(state.items.get(&self.id), at);
            let (_, month) = state.day_labels(at);
            let (t, rolled) =
                state.billing_row(&self.id, &policy, at, &month, &self.book.quota);
            let exhausted = policy.limits.monthly_gib.is_some_and(|q| {
                t.used() >= (q * 1073741824.0) as u64
                    || ((q * 1073741824.0) as u64).saturating_sub(t.used())
                        < policy.multiplier as u64
            });
            let blocked = forced || exhausted;
            let newly_blocked = !t.blocked && blocked;
            t.blocked = blocked;
            if rolled || newly_blocked {
                state.mark_dirty(&self.id);
                flush_now = true;
            }
            (forced, exhausted, blocked)
        };
        if flush_now {
            self.book.notify_flush();
        }
        let mut stopped = self.stopped.lock().unwrap();
        if self.should_stop(forced, exhausted) {
            stopped.cancel();
        } else if !blocked && stopped.is_cancelled() {
            *stopped = CancellationToken::new();
        }
        (!blocked, stopped.clone())
    }
    fn available_at(&self, at: u64) -> bool {
        self.refresh_state(at).0
    }
    pub fn cancellation(&self) -> CancellationToken {
        self.refresh_state(now()).1
    }
    async fn supervise(self: Arc<Self>, cancel: CancellationToken) {
        loop {
            let at = now();
            self.available_at(at);
            let next = {
                let policy = self.policy.read().unwrap();
                let end = self.book.ledger.lock().unwrap().items[&self.id].cycle_end;
                [
                    Some(end),
                    policy.lease.as_ref().map(|p| p.expires_at),
                    policy.lease.as_ref().map(|p| p.cycle_anchor),
                ]
                .into_iter()
                .flatten()
                .filter(|t| *t > at && *t != u64::MAX)
                .min()
                .unwrap_or(at + 86400)
            };
            let mut wait = Duration::from_secs(next).saturating_sub(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default(),
            );
            if let Some(deadline) = *self.quota_deadline.lock().unwrap() {
                wait = wait.min(deadline.saturating_duration_since(Instant::now()));
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = self.changed.notified() => {},
                _ = tokio::time::sleep(wait) => {},
            }
        }
    }
    async fn drain_transfers(&self) {
        loop {
            let drained = self.drained.notified();
            tokio::pin!(drained);
            drained.as_mut().enable();
            let stopped = self.cancellation();
            if self.transferring.load(Ordering::Acquire) == 0 {
                return;
            }
            tokio::select! {
                _ = stopped.cancelled() => return,
                _ = drained => {},
            }
        }
    }
    pub async fn charge(
        self: &Arc<Self>,
        amount: usize,
        upload: bool,
        datagram: bool,
    ) -> io::Result<usize> {
        Ok(self.transfer(amount, upload, datagram).await?.amount)
    }
    pub async fn transfer(
        self: &Arc<Self>,
        amount: usize,
        upload: bool,
        datagram: bool,
    ) -> io::Result<Transfer> {
        self.transfer_active(amount, upload, datagram, None).await
    }

    pub(crate) async fn transfer_active(
        self: &Arc<Self>,
        amount: usize,
        upload: bool,
        datagram: bool,
        activity: Option<&TcpActivity>,
    ) -> io::Result<Transfer> {
        let mut transfer = Transfer {
            amount: 0,
            lane: self.clone(),
            counted: false,
        };
        if amount == 0 {
            return Ok(transfer);
        }
        if self.policy.read().unwrap().limits.monthly_gib.is_some() {
            self.book.quota.ready().await.map_err(io::Error::other)?;
        }
        let (open, stopped) = self.refresh_state(now());
        if !open {
            self.drain_transfers().await;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "当期线路额度已用尽",
            ));
        }
        let index = if upload { 0 } else { 1 };
        let pacing = activity.map(TcpActivity::waiting);
        // Fast-skip the per-direction async Mutex completely when no rate limit is configured.
        let _direction = if self.rates.borrow()[index].is_some() {
            let mut next_ready = tokio::select! {
                _ = stopped.cancelled() => return Err(io::ErrorKind::PermissionDenied.into()),
                permit = self.directions[index].lock() => permit,
            };
            let mut rates = self.rates.subscribe();
            let mut unpaced = amount as f64;
            while unpaced > 0.0 {
                let Some(rate) = rates.borrow_and_update()[index] else {
                    *next_ready = None;
                    break;
                };
                let bps = rate * 125000.0;
                let now = tokio::time::Instant::now();
                let base = next_ready
                    .filter(|prev| *prev >= now || now.duration_since(*prev) <= PACE_IDLE_RESET)
                    .unwrap_or(now);
                let target = base + Duration::from_secs_f64(unpaced / bps);
                if target.saturating_duration_since(now) < PACE_COALESCE {
                    *next_ready = Some(target);
                    break;
                }
                tokio::select! {
                    _ = stopped.cancelled() => {
                        // Leave no future reservations behind on cancellation.
                        *next_ready = None;
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                    _ = rates.changed() => {
                        let elapsed = tokio::time::Instant::now()
                            .saturating_duration_since(base)
                            .as_secs_f64();
                        unpaced = (unpaced - elapsed * bps).max(0.0);
                        *next_ready = None;
                        continue;
                    }
                    _ = tokio::time::sleep_until(target) => {
                        *next_ready = Some(target);
                        break;
                    }
                }
            }
            Some(next_ready)
        } else {
            None
        };
        let (has_resources, customer_budget, local_limit) = {
            let p = self.policy.read().unwrap();
            (!p.resource_ids.is_empty(), p.resource_ids.iter().any(|id| crate::plans::is_budget(id)),
                p.limits.monthly_gib.is_some())
        };
        let (customer_permit, mut effective_amount, cached_multiplier) = if has_resources || local_limit {
            // Both directions must agree on the local remainder before charging the shared customer ledger.
            let customer_permit = if customer_budget || local_limit {
                Some(tokio::select! {
                    _ = stopped.cancelled() => return Err(io::ErrorKind::PermissionDenied.into()),
                    permit = self.customer_charge.lock() => permit,
                })
            } else {
                None
            };
            let (resource_ids, multiplier, used, cycle, limit, flush_rollover) = {
                let mut p = self.policy.read().unwrap().clone();
                let mut state = self.book.ledger.lock().unwrap();
                let at = now();
                if amount > 0 && p.lease.as_ref().is_some_and(|l| l.awaiting_first_use()) {
                    let row = state.items.entry(self.id.clone()).or_default();
                    if row.activated_nonce != p.lease.as_ref().unwrap().activation_nonce || row.activated_at == 0 {
                        // Preview resolved cycle for quota reservation without committing activation before admission.
                        p.lease = p.lease.map(|l| l.resolved(l.activation_nonce, at.max(1)));
                    }
                }
                let _ = state.items.entry(self.id.clone()).or_default();
                let (_, month) = state.day_labels(at);
                let (row, rolled) = state.billing_row(&self.id, &p, at, &month, &self.book.quota);
                let (used, cycle) = (row.used(), row.cycle_start);
                if rolled {
                    state.mark_dirty(&self.id);
                }
                (
                    p.resource_ids.clone(),
                    p.multiplier,
                    used, cycle, p.limits.monthly_gib.map(|q| (q * 1073741824.0) as u64),
                    rolled,
                )
            };
            if flush_rollover {
                self.book.notify_flush();
            }
            let quota_left = limit.map(|cap| cap.saturating_sub(used) / multiplier as u64)
                .unwrap_or(u64::MAX);
            if datagram && amount as u64 > quota_left {
                drop(customer_permit);
                drop(_direction);
                self.drain_transfers().await;
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let capped = amount.min(quota_left.min(usize::MAX as u64) as usize);
            if capped == 0 {
                drop(customer_permit);
                drop(_direction);
                self.drain_transfers().await;
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if let Some(cap) = limit {
                let end = used + capped as u64 * multiplier as u64;
                self.book.quota.cover(&[(&self.id, cycle, end, cap)]).await.map_err(io::Error::other)?;
            }
            if !resource_ids.is_empty() {
                let client = self
                    .book
                    .resources
                    .read()
                    .unwrap()
                    .clone()
                    .ok_or_else(|| io::Error::other("Agent 尚未连接资源额度服务"))?;
                tokio::select! {
                    _ = stopped.cancelled() => return Err(io::ErrorKind::PermissionDenied.into()),
                    result = client.charge_weighted(&resource_ids, capped, multiplier) => result.map_err(io::Error::other)?,
                }
            }
            (customer_permit, capped, customer_budget.then_some(multiplier))
        } else {
            (None, amount, None)
        };
        drop(pacing);
        let mut flush_now = false;
        let mut flush_sync = false;
        let reserved: io::Result<()> = (|| {
            let mut policy = self.policy.read().unwrap().clone();
            let billing_multiplier = cached_multiplier.unwrap_or(policy.multiplier);
            let at = now();
            let mut state = self.book.ledger.lock().unwrap();
            let pending_first_use = amount > 0
                && policy.lease.as_ref().is_some_and(|l| {
                    l.awaiting_first_use()
                        && state
                            .items
                            .get(&self.id)
                            .is_none_or(|r| r.activated_nonce != l.activation_nonce || r.activated_at == 0)
                });
            let orig_lease = policy.lease.clone();
            if pending_first_use {
                policy.lease = policy.lease.map(|l| l.resolved(l.activation_nonce, at.max(1)));
            }
            if stopped.is_cancelled() || !policy.open_for(state.items.get(&self.id), at) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let _ = state.items.entry(self.id.clone()).or_default();
            let (day_key, month_key) = state.day_labels(at);
            let (t, rolled) = state.billing_row(&self.id, &policy, at, &month_key, &self.book.quota);
            let limits = &policy.limits;
            let left = limits
                .monthly_gib
                .map(|q| ((q * 1073741824.0) as u64).saturating_sub(t.used()))
                .unwrap_or(u64::MAX);
            effective_amount = effective_amount
                .min((left / billing_multiplier as u64).min(usize::MAX as u64) as usize);
            if effective_amount == 0 || datagram && effective_amount < amount {
                let was_blocked = t.blocked;
                t.blocked = left < policy.multiplier as u64;
                if t.blocked {
                    self.changed.notify_one();
                }
                if rolled || (!was_blocked && t.blocked) {
                    state.mark_dirty(&self.id);
                    flush_now = true;
                }
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "当期线路额度不足",
                ));
            }
            let debit_end = t.used().saturating_add((effective_amount as u64).saturating_mul(billing_multiplier as u64));
            if limits.monthly_gib.is_some() && self.book.quota.ceiling(&self.id, t.cycle_start) < debit_end {
                return Err(io::Error::other("线路额度或账期已切换，需重新预留"));
            }
            if pending_first_use && let Some(lease) = &orig_lease {
                t.activated_nonce = lease.activation_nonce;
                t.activated_at = at.max(1);
                flush_sync = true;
            }
            t.charged = Some(debit_end);
            t.last_active_at = at;
            let day = t.days.entry(day_key).or_default();
            if upload {
                t.upload = t.upload.saturating_add(effective_amount as u64);
                t.total_upload = t.total_upload.saturating_add(effective_amount as u64);
                day[0] = day[0].saturating_add(effective_amount as u64);
            } else {
                t.download = t.download.saturating_add(effective_amount as u64);
                t.total_download = t.total_download.saturating_add(effective_amount as u64);
                day[1] = day[1].saturating_add(effective_amount as u64);
            }
            let was_blocked = t.blocked;
            t.blocked = limits.monthly_gib.is_some_and(|q| {
                t.used() >= (q * 1073741824.0) as u64
                    || ((q * 1073741824.0) as u64).saturating_sub(t.used())
                        < policy.multiplier as u64
            });
            if t.blocked {
                self.changed.notify_one();
            }
            let now_blocked = t.blocked;
            state.mark_dirty(&self.id);
            if rolled || (!was_blocked && now_blocked) {
                flush_now = true;
            }
            self.transferring.fetch_add(1, Ordering::AcqRel);
            transfer.counted = true;
            transfer.amount = effective_amount;
            Ok(())
        })();
        drop(customer_permit);
        drop(_direction);
        if flush_sync {
            let book = self.book.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || book.flush()).await.map_err(io::Error::other).and_then(|r| r.map_err(io::Error::other)) {
                drop(transfer);
                self.drain_transfers().await;
                return Err(err);
            }
        } else if flush_now {
            self.book.notify_flush();
        }
        if let Err(error) = reserved {
            drop(transfer);
            self.drain_transfers().await;
            return Err(error);
        }
        Ok(transfer)
    }
    fn connection_limit(&self) -> usize {
        self.policy
            .read()
            .unwrap()
            .access_policy
            .policy
            .max_connections
            .unwrap_or(crate::rules::DEFAULT_PROXY_CONNECTIONS)
            .min(crate::rules::MAX_PROXY_CONNECTIONS)
    }
    pub(crate) fn transport_limit(&self) -> usize {
        // An explicit business limit applies at the meter, after core authentication.
        self.connection_limit().max(crate::rules::DEFAULT_PROXY_CONNECTIONS)
    }
    pub fn admit(self: &Arc<Self>) -> io::Result<Admission> {
        let limit = self.connection_limit();
        let mut current = self.admissions.load(Ordering::Acquire);
        loop {
            if current >= limit {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "代理并发连接达到上限",
                ));
            }
            match self.admissions.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(Admission(self.clone())),
                Err(actual) => current = actual,
            }
        }
    }
    pub fn access_policy(&self) -> Arc<crate::rules::CompiledPolicy> { self.policy.read().unwrap().access_policy.clone() }
    pub fn connection(self: &Arc<Self>) -> Connection {
        self.book
            .ledger
            .lock()
            .unwrap().items
            .get_mut(&self.id)
            .unwrap()
            .connections += 1;
        Connection(self.clone())
    }
}
pub struct Admission(Arc<Lane>);
impl Drop for Admission { fn drop(&mut self) { self.0.admissions.fetch_sub(1,Ordering::AcqRel); } }
pub struct Transfer {
    pub amount: usize,
    lane: Arc<Lane>,
    counted: bool,
}
impl Drop for Transfer {
    fn drop(&mut self) {
        if self.counted && self.lane.transferring.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.lane.available();
            self.lane.drained.notify_waiters();
        }
    }
}
pub struct Connection(Arc<Lane>);
impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(t) = self.0.book.ledger.lock().unwrap().items.get_mut(&self.0.id) {
            t.connections = t.connections.saturating_sub(1);
        }
    }
}

pub(crate) struct TcpActivity {
    epoch: tokio::time::Instant,
    last_ms: AtomicU64,
    waiting: AtomicUsize,
}
pub(crate) struct Pacing<'a>(&'a TcpActivity);

impl TcpActivity {
    pub(crate) fn new() -> Self {
        Self {
            epoch: tokio::time::Instant::now(),
            last_ms: AtomicU64::new(0),
            waiting: AtomicUsize::new(0),
        }
    }
    pub(crate) fn mark_progress(&self) {
        let ms = tokio::time::Instant::now()
            .saturating_duration_since(self.epoch)
            .as_millis()
            .min(u64::MAX as u128) as u64;
        self.last_ms.store(ms, Ordering::Release);
    }
    fn progress(&self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.mark_progress();
        }
    }
    pub(crate) fn waiting(&self) -> Pacing<'_> {
        self.waiting.fetch_add(1, Ordering::AcqRel);
        Pacing(self)
    }
    pub(crate) async fn idle(&self) -> io::Result<()> {
        loop {
            let waiting = self.waiting.load(Ordering::Acquire);
            let last = self.epoch + Duration::from_millis(self.last_ms.load(Ordering::Acquire));
            let deadline = if waiting > 0 {
                tokio::time::Instant::now() + TCP_IDLE
            } else {
                last + TCP_IDLE
            };
            tokio::time::sleep_until(deadline).await;
            let waiting = self.waiting.load(Ordering::Acquire);
            let last = self.epoch + Duration::from_millis(self.last_ms.load(Ordering::Acquire));
            if waiting == 0 && tokio::time::Instant::now().saturating_duration_since(last) >= TCP_IDLE {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
    }
}
impl Drop for Pacing<'_> {
    fn drop(&mut self) {
        self.0.mark_progress();
        self.0.waiting.fetch_sub(1, Ordering::AcqRel);
    }
}

fn configure_tcp_keepalive(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let enable: libc::c_int = 1;
    let idle: libc::c_int = 60;
    let interval: libc::c_int = 15;
    let count: libc::c_int = 4;
    let size = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    unsafe {
        let _ = libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE, (&enable as *const libc::c_int).cast(), size);
        #[cfg(target_os = "linux")]
        {
            let _ = libc::setsockopt(fd, libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, (&idle as *const libc::c_int).cast(), size);
            let _ = libc::setsockopt(fd, libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, (&interval as *const libc::c_int).cast(), size);
            let _ = libc::setsockopt(fd, libc::IPPROTO_TCP, libc::TCP_KEEPCNT, (&count as *const libc::c_int).cast(), size);
        }
        #[cfg(target_os = "macos")]
        {
            let _ = libc::setsockopt(fd, libc::IPPROTO_TCP, libc::TCP_KEEPALIVE, (&idle as *const libc::c_int).cast(), size);
            let _ = libc::setsockopt(fd, libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, (&interval as *const libc::c_int).cast(), size);
            let _ = libc::setsockopt(fd, libc::IPPROTO_TCP, libc::TCP_KEEPCNT, (&count as *const libc::c_int).cast(), size);
        }
    }
}

async fn pump_tcp<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    mut r: R,
    mut w: W,
    lane: Arc<Lane>,
    upload: bool,
    activity: Option<&TcpActivity>,
) -> io::Result<()> {
    // Start with a compact 8 KiB buffer for idle/interactive connections and expand to 64 KiB
    // as soon as a bulk stream fills the initial read buffer.
    let mut buf = vec![0u8; INITIAL_TCP_BUF];
    loop {
        let n = r.read(&mut buf).await?;
        if n == 0 {
            return w.shutdown().await;
        }
        let filled = n == buf.len() && buf.len() < MAX_TCP_BUF;
        let index = usize::from(!upload);
        let rate = lane.rates.borrow()[index];
        let shared_rate = {
            let policy = lane.policy.read().unwrap();
            if policy.resource_ids.is_empty() {
                None
            } else {
                lane.book
                    .resources
                    .read()
                    .unwrap()
                    .as_ref()
                    .and_then(|client| client.cached_rate(&policy.resource_ids))
            }
        };
        let combined_rate = rate.into_iter().chain(shared_rate).reduce(f64::min);
        let mut offset = 0;
        while offset < n {
            let mut quantum = n - offset;
            if let Some(rate) = combined_rate {
                // At low rates share roughly one second of budget across the active streams.
                let streams = lane.book.ledger.lock().unwrap().items[&lane.id]
                    .connections
                    .max(1);
                quantum = quantum
                    .min((rate * 125000.0 / streams as f64) as usize)
                    .max(1);
            }
            let transfer = lane
                .transfer_active(quantum, upload, false, activity)
                .await?;
            w.write_all(&buf[offset..offset + transfer.amount]).await?;
            offset += transfer.amount;
            let truncated = transfer.amount < quantum;
            drop(transfer);
            if truncated {
                lane.drain_transfers().await;
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "本月线路额度已用尽",
                ));
            }
        }
        if filled {
            buf.resize(MAX_TCP_BUF, 0);
        }
    }
}

pub async fn relay_tcp<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    (ar, aw): (R, W), (br, bw): (R, W), lane: Arc<Lane>,
) -> io::Result<()> {
    let stopped = lane.cancellation();
    let _connection = lane.connection();
    let activity = TcpActivity::new();
    let progress = |bytes: &[u8]| activity.progress(bytes);
    let ar = InspectReader::new(ar, progress);
    let aw = InspectWriter::new(aw, progress);
    let br = InspectReader::new(br, progress);
    let bw = InspectWriter::new(bw, progress);
    let copying = async {
        tokio::try_join!(
            pump_tcp(ar, bw, lane.clone(), true, Some(&activity)),
            pump_tcp(br, aw, lane, false, Some(&activity))
        )?;
        Ok(())
    };
    tokio::select! {
        _ = stopped.cancelled() => Err(io::ErrorKind::PermissionDenied.into()),
        result = async {
            tokio::select! {
                biased;
                res = copying => res,
                res = activity.idle() => res,
            }
        } => result,
    }
}

pub(crate) async fn copy_tcp<A: AsyncRead + AsyncWrite + Unpin, B: AsyncRead + AsyncWrite + Unpin>(
    a: A,
    b: B,
) -> io::Result<()> {
    let activity = TcpActivity::new();
    let progress = |bytes: &[u8]| activity.progress(bytes);
    let mut a = InspectWriter::new(InspectReader::new(a, progress), progress);
    let mut b = InspectWriter::new(InspectReader::new(b, progress), progress);
    tokio::select! {
        biased;
        result = tokio::io::copy_bidirectional_with_sizes(&mut a, &mut b, GATEWAY_COPY_BUF, GATEWAY_COPY_BUF) => result.map(|_| ()),
        result = activity.idle() => result,
    }
}

// Each authenticated SOCKS5 association owns a public UDP relay. Sharing the
// fixed listener would let an unauthenticated client behind the same NAT use it.
struct SocksUdp {
    public: UdpSocket,
    backend: UdpSocket,
    client_port: u16,
}
async fn socks_handshake<A: AsyncRead + AsyncWrite + Unpin>(
    client: &mut A,
    backend: &mut TcpStream,
    local: std::net::SocketAddr,
    ingress: &IngressGuard,
) -> io::Result<Option<SocksUdp>> {
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await?;
    if head[0] != 5 || head[1] == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut methods = vec![0u8; head[1] as usize];
    client.read_exact(&mut methods).await?;
    if ingress.probe { ingress.wait_probe_turn().await?; }
    backend.write_all(&head).await?;
    backend.write_all(&methods).await?;
    backend.read_exact(&mut head).await?;
    client.write_all(&head).await?;
    if head[1] == 2 {
        client.read_exact(&mut head).await?;
        backend.write_all(&head).await?;
        let mut name = vec![0u8; head[1] as usize];
        client.read_exact(&mut name).await?;
        backend.write_all(&name).await?;
        let count = client.read_u8().await?;
        backend.write_u8(count).await?;
        let mut password = vec![0u8; count as usize];
        client.read_exact(&mut password).await?;
        backend.write_all(&password).await?;
        backend.read_exact(&mut head).await?;
        if head == [1, 0] && let Err(e) = ingress.verify_client_ip() {
            client.write_all(&[1, 1]).await?;
            return Err(e);
        }
        client.write_all(&head).await?;
        if head[1] != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    } else if head[1] != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut req = [0u8; 4];
    client.read_exact(&mut req).await?;
    let address = read_socks_address(client, req[3]).await?;
    // Xray acknowledges CONNECT before dialing the meter. Keep its atomic admission at the meter.
    let lane = &ingress.lane;
    if req[..3] == [5, 1, 0] && lane.metered && (lane.admissions.load(Ordering::Acquire) >= lane.connection_limit()
        || lane.book.proxy_capacity.meter.available_permits() == 0) {
        client.write_all(&[5, 1, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        client.flush().await?;
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let udp_backend = if req[..3] == [5, 3, 0] {
        // Xray validates the source port of the loopback socket that sends the datagrams.
        let socket = UdpSocket::bind(("127.0.0.1", 0)).await?;
        backend.write_all(&[5, 3, 0, 1, 127, 0, 0, 1]).await?;
        backend.write_all(&socket.local_addr()?.port().to_be_bytes()).await?;
        Some(socket)
    } else {
        backend.write_all(&req).await?;
        backend.write_all(&address).await?;
        None
    };
    let mut reply = [0u8; 4];
    backend.read_exact(&mut reply).await?;
    let addr = read_socks_address(backend, reply[3]).await?;
    if let Some(udp_backend) = udp_backend.filter(|_| reply[1] == 0) {
        let port = u16::from_be_bytes(addr[addr.len() - 2..].try_into().unwrap());
        if port == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bind = local;
        bind.set_port(0);
        if local.ip().to_canonical().is_ipv4() {
            // Retain the IPv4 wildcard reply for clients reaching the server through NAT.
            bind = ([0, 0, 0, 0], 0).into();
        }
        let public = UdpSocket::bind(bind).await?;
        udp_backend.connect(("127.0.0.1", port)).await?;
        match bind.ip() {
            std::net::IpAddr::V4(ip) => {
                client.write_all(&[5, 0, 0, 1]).await?;
                client.write_all(&ip.octets()).await?;
            }
            std::net::IpAddr::V6(ip) => {
                client.write_all(&[5, 0, 0, 4]).await?;
                client.write_all(&ip.octets()).await?;
            }
        }
        client
            .write_all(&public.local_addr()?.port().to_be_bytes())
            .await?;
        Ok(Some(SocksUdp {
            public,
            backend: udp_backend,
            client_port: u16::from_be_bytes(address[address.len() - 2..].try_into().unwrap()),
        }))
    } else {
        client.write_all(&reply).await?;
        client.write_all(&addr).await?;
        Ok(None)
    }
}
pub(crate) async fn read_socks_address<R: AsyncRead + Unpin>(r: &mut R, kind: u8) -> io::Result<Vec<u8>> {
    let mut out = vec![];
    let count = match kind {
        1 => 4,
        4 => 16,
        3 => {
            let n = r.read_u8().await?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "SOCKS 域名为空"));
            }
            out.push(n);
            n as usize
        }
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    let mut rest = vec![0u8; count + 2];
    r.read_exact(&mut rest).await?;
    out.extend(rest);
    Ok(out)
}
async fn socks_udp<A: AsyncRead + Unpin>(
    client: &mut A,
    backend: &mut TcpStream,
    relay: SocksUdp,
    ingress: &IngressGuard,
) -> io::Result<()> {
    let activity = TcpActivity::new();
    let mut source = None;
    let mut input = vec![0; 65536];
    let mut output = vec![0; 65536];
    let mut client_control = [0];
    let mut backend_control = [0];
    let pumping = async {
        loop {
            tokio::select! {
                _ = client.read(&mut client_control) => return Ok(()),
                _ = backend.read(&mut backend_control) => return Ok(()),
                received = relay.public.recv_from(&mut input) => {
                    let (n, address) = received?;
                    if address.ip().to_canonical() != ingress.peer
                        || (relay.client_port != 0 && address.port() != relay.client_port)
                        || source.is_some_and(|p| p != address)
                        || crate::meter::payload_size(&input[..n]).is_err() { continue }
                    source = Some(address);
                    activity.mark_progress();
                    ingress.send_uplink(|| async { relay.backend.send(&input[..n]).await.map(|_| ()) }).await?;
                },
                received = relay.backend.recv(&mut output) => {
                    let n = received?;
                    if let Some(address) = source {
                        activity.mark_progress();
                        if n > 0 { ingress.note_activity(false)?; }
                        relay.public.send_to(&output[..n], address).await?;
                    }
                },
            }
        }
    };
    tokio::select! {
        biased;
        res = pumping => res,
        res = activity.idle() => res,
    }
}
async fn copy_ingress_tcp<A: AsyncRead + AsyncWrite + Unpin, R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    client: A,
    (mut br, mut bw): (R, W),
    ingress: &IngressGuard,
) -> io::Result<()> {
    let activity = TcpActivity::new();
    let (mut cr, mut cw) = tokio::io::split(client);
    let copying = async {
        let up = async {
            let mut buf = vec![0u8; GATEWAY_COPY_BUF];
            loop {
                let n = cr.read(&mut buf).await?;
                if n == 0 {
                    bw.shutdown().await?;
                    return Ok::<(), io::Error>(());
                }
                activity.mark_progress();
                ingress
                    .send_uplink(|| async {
                        bw.write_all(&buf[..n]).await?;
                        bw.flush().await
                    })
                    .await?;
            }
        };
        let down = async {
            let mut buf = vec![0u8; GATEWAY_COPY_BUF];
            loop {
                let n = br.read(&mut buf).await?;
                if n == 0 {
                    cw.shutdown().await?;
                    return Ok::<(), io::Error>(());
                }
                activity.mark_progress();
                ingress.note_activity(false)?;
                cw.write_all(&buf[..n]).await?;
                cw.flush().await?;
            }
        };
        tokio::try_join!(up, down)?;
        Ok(())
    };
    tokio::select! {
        biased;
        result = copying => result,
        result = activity.idle() => result,
    }
}

async fn connection<A: AsyncRead + AsyncWrite + Unpin>(
    mut stream: A,
    spec: Spec,
    ingress: &IngressGuard,
    local: std::net::SocketAddr,
) -> Result<()> {
    if !ingress.lane.available() {
        return Ok(());
    }
    let mut backend = tokio::time::timeout(
        Duration::from_secs(10),
        TcpStream::connect(("127.0.0.1", ingress.backend)),
    )
    .await??;
    backend.set_nodelay(true)?;
    if spec.protocol == Protocol::Socks {
        if let Some(relay) = tokio::time::timeout(
            Duration::from_secs(15),
            socks_handshake(
                &mut stream,
                &mut backend,
                local,
                ingress,
            ),
        )
        .await??
        {
            return Ok(socks_udp(&mut stream, &mut backend, relay, ingress).await?);
        }
    }
    if let Err(error) = copy_ingress_tcp(stream, backend.split(), ingress).await {
        if error.kind() == io::ErrorKind::ConnectionReset {
            // A reset client cannot consume a delayed reply. Pass the abort to the local core.
            let _ = backend.set_zero_linger();
        }
        return Err(error.into());
    }
    Ok(())
}

pub(crate) struct Listener<S> {
    socket: Option<S>,
    address: std::net::SocketAddr,
    book: Arc<Book>,
    label: String,
    retry_at: Option<tokio::time::Instant>,
    delay: Duration,
}
impl<S> Listener<S> {
    pub(crate) fn new(
        socket: S,
        address: std::net::SocketAddr,
        book: Arc<Book>,
        label: String,
    ) -> Self {
        Self {
            socket: Some(socket),
            address,
            book,
            label,
            retry_at: None,
            delay: Duration::from_millis(20),
        }
    }
    async fn ready(&self) {
        if let Some(at) = self.retry_at {
            tokio::time::sleep_until(at).await;
        }
    }
    fn failure(&mut self, error: io::Error) {
        if matches!(
            error.raw_os_error(),
            Some(libc::EBADF | libc::ENOTSOCK | libc::EINVAL)
        ) {
            self.socket.take();
        }
        let detail = error.to_string();
        if self
            .book
            .listener_errors
            .lock()
            .unwrap()
            .insert(self.label.clone(), detail.clone())
            .as_ref()
            != Some(&detail)
        {
            eprintln!("监听 {} 出错，正在重试: {detail}", self.label);
        }
        self.retry_at = Some(tokio::time::Instant::now() + self.delay);
        self.delay = (self.delay * 2).min(Duration::from_secs(2));
    }
    fn recovered(&mut self) {
        if self.retry_at.take().is_some() {
            self.book
                .listener_errors
                .lock()
                .unwrap()
                .remove(&self.label);
            self.delay = Duration::from_millis(20);
        }
    }
}
impl<S> Drop for Listener<S> {
    fn drop(&mut self) {
        self.book
            .listener_errors
            .lock()
            .unwrap()
            .remove(&self.label);
    }
}
fn wildcard_socket(port: u16, kind: socket2::Type) -> io::Result<socket2::Socket> {
    use socket2::{Domain, Socket, Type};
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    let bind = |domain, address: SocketAddr| -> io::Result<Socket> {
        let socket = Socket::new(domain, kind, None)?;
        if domain == Domain::IPV6 {
            socket.set_only_v6(false)?;
        }
        if kind == Type::STREAM {
            socket.set_reuse_address(true)?;
        }
        socket.set_nonblocking(true)?;
        socket.bind(&address.into())?;
        if kind == Type::STREAM {
            socket.listen(1024)?;
        }
        Ok(socket)
    };
    match bind(Domain::IPV6, (Ipv6Addr::UNSPECIFIED, port).into()) {
        Err(e) if matches!(e.raw_os_error(), Some(libc::EAFNOSUPPORT | libc::EPROTONOSUPPORT | libc::EADDRNOTAVAIL | libc::ENOPROTOOPT)) =>
            bind(Domain::IPV4, (Ipv4Addr::UNSPECIFIED, port).into()),
        result => result,
    }
}
async fn bind_tcp(host: &str, port: u16) -> io::Result<TcpListener> {
    if matches!(host, "::" | "0.0.0.0") {
        TcpListener::from_std(wildcard_socket(port, socket2::Type::STREAM)?.into())
    } else {
        TcpListener::bind((host, port)).await
    }
}
async fn bind_udp(host: &str, port: u16) -> io::Result<UdpSocket> {
    if matches!(host, "::" | "0.0.0.0") {
        UdpSocket::from_std(wildcard_socket(port, socket2::Type::DGRAM)?.into())
    } else {
        UdpSocket::bind((host, port)).await
    }
}
impl Listener<TcpListener> {
    pub(crate) async fn accept(&mut self) -> (TcpStream, std::net::SocketAddr) {
        loop {
            self.ready().await;
            if let Some(socket) = &self.socket {
                match socket.accept().await {
                    Ok(connection) => {
                        self.recovered();
                        return connection;
                    }
                    Err(e) => self.failure(e),
                }
            } else {
                match bind_tcp(&self.address.ip().to_string(), self.address.port()).await {
                    Ok(socket) => {
                        self.socket = Some(socket);
                        self.recovered();
                    }
                    Err(e) => self.failure(e),
                }
            }
        }
    }
}
impl Listener<Arc<UdpSocket>> {
    async fn receive(&mut self, buf: &mut [u8]) -> (usize, std::net::SocketAddr, Arc<UdpSocket>) {
        loop {
            self.ready().await;
            if let Some(socket) = self.socket.clone() {
                match socket.recv_from(buf).await {
                    Ok((n, peer)) => {
                        self.recovered();
                        return (n, peer, socket);
                    }
                    Err(e) => self.failure(e),
                }
            } else {
                match bind_udp(&self.address.ip().to_string(), self.address.port()).await {
                    Ok(socket) => {
                        self.socket = Some(Arc::new(socket));
                        self.recovered();
                    }
                    Err(e) => self.failure(e),
                }
            }
        }
    }
}

fn tls_mtime(dir: &std::path::Path, tls: &Tls) -> Result<(std::time::SystemTime, std::time::SystemTime)> {
    let live = crate::acme::paths(&dir.join("acme/config"), &tls.domain);
    let modified = |file: &str| live.join(file).metadata().and_then(|m| m.modified())
        .with_context(|| format!("无法读取 {} 的 {file} 修改时间", tls.domain));
    Ok((modified("fullchain.pem")?, modified("privkey.pem")?))
}

pub struct Gateway {
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
    pub lanes: BTreeMap<String, Arc<Lane>>,
    specs: Vec<Spec>,
}
impl Gateway {
    pub async fn start(specs: Vec<Spec>, book: Arc<Book>, dir: PathBuf) -> Result<Self> {
        let mut gateway = Self {
            cancel: CancellationToken::new(),
            tasks: vec![],
            lanes: BTreeMap::new(),
            specs: specs.clone(),
        };
        let result = gateway.bind(specs, book, dir).await;
        if let Err(e) = result {
            gateway.close().await;
            return Err(e);
        }
        Ok(gateway)
    }
    async fn bind(&mut self, specs: Vec<Spec>, book: Arc<Book>, dir: PathBuf) -> Result<()> {
        for spec in &specs {
            let lane = Lane::new(spec, book.clone());
            self.tasks
                .push(tokio::spawn(lane.clone().supervise(self.cancel.clone())));
            if let Some(meter) = &spec.meter {
                for (port, probe) in std::iter::once((meter.port, false))
                    .chain(meter.probe_port.filter(|_| lane.probe_backend.is_some()).map(|p| (p, true)))
                {
                    self.tasks.push(crate::meter::serve(meter.clone(), port, probe, spec.id.clone(),
                        lane.clone(), self.cancel.clone()).await?);
                }
            }
            self.lanes.insert(spec.id.clone(), lane);
        }
        for spec in &specs {
            let lane = self.lanes[&spec.id].clone();
            if spec.network.contains("tcp") {
                let listener = bind_tcp(&spec.listen, spec.port)
                    .await
                    .with_context(|| format!("入口 TCP {} 已占用", spec.port))?;
                let address = listener.local_addr()?;
                let tls_cache = if matches!(spec.tls.mode.as_str(), "manual" | "auto")
                    && spec.protocol != Protocol::Vless
                {
                    let mtime = (spec.tls.mode == "auto").then(|| tls_mtime(&dir, &spec.tls)).transpose()?;
                    let initial = crate::website::load_tls(&spec.tls, &dir)
                        .with_context(|| format!("入口 {} TLS 证书加载失败", spec.id))?;
                    let cache = Arc::new(RwLock::new(initial));
                    if let Some(mut mtime) = mtime {
                        let label = format!("{} TLS {address}", spec.id);
                        let (tls, dir, cache, book, stop) = (spec.tls.clone(), dir.clone(), cache.clone(), book.clone(), self.cancel.clone());
                        self.tasks.push(tokio::spawn(async move {
                            loop {
                                tokio::select! {
                                    _ = stop.cancelled() => break,
                                    _ = tokio::time::sleep(Duration::from_secs(60)) => {},
                                }
                                let (dir, tls) = (dir.clone(), tls.clone());
                                let checked = tokio::task::spawn_blocking(move || -> Result<_> {
                                    let current = tls_mtime(&dir, &tls)?;
                                    let fresh = (current != mtime).then(|| crate::website::load_tls(&tls, &dir)).transpose()?;
                                    Ok((current, fresh))
                                }).await.map_err(anyhow::Error::from).and_then(|r| r);
                                match checked {
                                    Ok((current, fresh)) => {
                                        if let Some(config) = fresh { *cache.write().unwrap() = config; }
                                        mtime = current;
                                        book.listener_errors.lock().unwrap().remove(&label);
                                    }
                                    Err(e) => {
                                        let detail = format!("TLS 证书热重载失败，继续使用上一份有效证书: {e:#}");
                                        let mut errors = book.listener_errors.lock().unwrap();
                                        if errors.get(&label) != Some(&detail) {
                                            eprintln!("{label}: {detail}");
                                            errors.insert(label.clone(), detail);
                                        }
                                    }
                                }
                            }
                            book.listener_errors.lock().unwrap().remove(&label);
                        }));
                    }
                    Some(cache)
                } else { None };
                let mut listener = Listener::new(listener, address, book.clone(), format!("{} TCP {address}", spec.id));
                let spec = spec.clone();
                let cancel = self.cancel.clone();
                let lane = lane.clone();
                self.tasks.push(tokio::spawn(async move {
                    let mut children=JoinSet::new();
                    loop {tokio::select!{
                        biased;
                        _=cancel.cancelled()=>break,
                        Some(_)=children.join_next(),if !children.is_empty()=>{},
                        (stream,peer)=listener.accept()=>{
                            if children.len() >= lane.transport_limit() { continue; }
                            let Some(slot) = lane.book.proxy_capacity.acquire_ingress(&spec.id) else { continue };
                            let spec=spec.clone();let lane=lane.clone();
                            let tls_cache=tls_cache.clone();
                            children.spawn(async move {
                                let _slot = slot;
                                let stopped = lane.cancellation();
                                let transfer = async {
                                let mut stream=stream;
                                let Ok(local) = stream.local_addr() else { return; };
                                let _=stream.set_nodelay(true);
                                configure_tcp_keepalive(&stream);
                                let peer = if spec.proxy_protocol {
                                    let Ok(Ok(peer)) = tokio::time::timeout(Duration::from_secs(3),proxy_peer(&mut stream)).await else { return; };
                                    peer
                                } else { peer.ip() };
                                let Some(ingress) = lane.begin_ingress(peer) else { return };
                                let forward = async {
                                if let Some(cache) = tls_cache {
                                    let config = cache.read().unwrap().clone();
                                    if let Ok(Ok(tls))=tokio::time::timeout(Duration::from_secs(15),tokio_rustls::TlsAcceptor::from(config).accept(stream)).await {let _=connection(tls,spec,&ingress,local).await;}
                                } else {let _=connection(stream,spec,&ingress,local).await;}
                                };
                                tokio::select! {biased; _=ingress.cancel.cancelled()=>{},_=forward=>{}}
                                };
                                tokio::select! {_=stopped.cancelled()=>{},_=transfer=>{}}
                            });
                        }
                    }}
                    children.abort_all();while children.join_next().await.is_some() {}
                }));
            }
            if spec.network.contains("udp") && spec.protocol != Protocol::Socks {
                let socket = Arc::new(
                    bind_udp(&spec.listen, spec.port)
                        .await
                        .with_context(|| format!("入口 UDP {} 已占用", spec.port))?,
                );
                let address = socket.local_addr()?;
                let mut listener = Listener::new(socket, address, book.clone(), format!("{} UDP {address}", spec.id));
                let spec = spec.clone();
                let cancel = self.cancel.clone();
                self.tasks.push(tokio::spawn(async move {
                    let mut sessions:BTreeMap<std::net::SocketAddr,mpsc::Sender<bytes::Bytes>>=BTreeMap::new();
                    let mut children=JoinSet::new();let mut buf=vec![0u8;65536];
                    loop {tokio::select!{
                        _=cancel.cancelled()=>break,
                        Some(_)=children.join_next(),if !children.is_empty()=>{sessions.retain(|_,tx|!tx.is_closed());},
                        (n,peer,socket)=listener.receive(&mut buf)=>{
                            if !lane.available() {continue;}
                            if sessions.get(&peer).is_some_and(|tx|tx.is_closed()) {sessions.remove(&peer);}
                            if !sessions.contains_key(&peer) {
                                if sessions.len() >= lane.transport_limit() { continue; }
                                let Some(ingress) = lane.begin_ingress(peer.ip()) else { continue };
                                let Some(slot) = lane.book.proxy_capacity.acquire_ingress(&spec.id) else { continue };
                                let (tx,mut rx)=mpsc::channel::<bytes::Bytes>(512);sessions.insert(peer,tx);
                                let socket=socket.clone();let lane=lane.clone();let backend_port=ingress.backend;
                                children.spawn(async move {
                                    let _slot = slot;
                                    let stopped = lane.cancellation();
                                    let result=async {
                                        let backend=UdpSocket::bind("127.0.0.1:0").await?;backend.connect(("127.0.0.1",backend_port)).await?;
                                        let mut out=vec![0u8;65536];
                                        loop {tokio::select!{
                                            packet=tokio::time::timeout(Duration::from_secs(60),rx.recv())=>{
                                                let Ok(Some(packet))=packet else {break};
                                                if packet.is_empty() {
                                                    if ingress.probe { ingress.wait_probe_turn().await?; }
                                                    backend.send(&packet).await?;
                                                } else {
                                                    ingress.send_uplink(|| async {
                                                        backend.send(&packet).await.map(|_| ())
                                                    }).await?;
                                                }
                                            }
                                            response=backend.recv(&mut out)=>{
                                                let n=response?;
                                                if n > 0 { ingress.note_activity(false)?; }
                                                socket.send_to(&out[..n],peer).await?;
                                            }
                                        }}Ok::<(),io::Error>(())
                                    };tokio::select! {biased; _=ingress.cancel.cancelled()=>{},_=stopped.cancelled()=>{},_=result=>{}}
                                });
                            }
                            let _=sessions[&peer].try_send(bytes::Bytes::copy_from_slice(&buf[..n]));
                        }
                    }}
                    children.abort_all();while children.join_next().await.is_some() {}
                }));
            }
        }
        self.tasks
            .extend(crate::website::serve(&specs, &self.lanes, &dir, self.cancel.clone(), book.core_cert_updated.clone()).await?);
        book.clients.lock().unwrap().retain(|id, _| self.lanes.contains_key(id));
        Ok(())
    }
    pub fn limits_only(&self, specs: &[Spec]) -> bool {
        same_listeners(specs, &self.specs)
    }
    pub fn update_limits(&mut self, specs: &[Spec]) {
        for spec in specs {
            if let Some(lane) = self.lanes.get(&spec.id) {
                lane.update(spec);
            }
        }
        self.specs = specs.to_vec();
    }
    pub fn running(&self) -> bool {
        self.tasks.iter().all(|t| !t.is_finished())
    }
    pub async fn close(&mut self) {
        self.cancel.cancel();
        for mut task in self.tasks.drain(..) {
            if tokio::time::timeout(Duration::from_secs(3), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
    }
}
impl Drop for Gateway {
    fn drop(&mut self) {
        self.cancel.cancel();
        for task in &self.tasks {
            task.abort();
        }
    }
}

pub fn same_listeners(a: &[Spec], b: &[Spec]) -> bool {
    let normalize = |s: &[Spec]| {
        let mut s = s.to_vec();
        for item in &mut s {
            item.limits = Limits::default();
            item.enabled = true;
            item.lease = None;
            item.multiplier = 1;
            item.resource_ids.clear();
            item.access_policy = crate::rules::CompiledPolicy::default();
        }
        s
    };
    normalize(a) == normalize(b)
}
pub fn specs(config: &serde_json::Value) -> Result<Vec<Spec>> {
    let items: Vec<serde_json::Value> = serde_json::from_value(
        config
            .get("_chain")
            .cloned()
            .unwrap_or(serde_json::json!([])),
    )?;
    let specs: Vec<Spec> = items
        .into_iter()
        .filter(|v| {
            v.get("kind")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|k| k == "vless")
        })
        .map(serde_json::from_value)
        .collect::<std::result::Result<_, _>>()?;
    for s in &specs {
        ensure!(s.port > 0 && s.backend > 0, "接入端口无效");
        ensure!(
            s.meter.is_some(),
            "代理缺少鉴权后计量桥，请更新控制台并重新应用"
        );
        if let Some(meter) = &s.meter {
            ensure!(
                meter.port > 0 && meter.backend > 0 && meter.port != meter.backend,
                "计量桥端口无效"
            );
            ensure!(
                !s.id.is_empty()
                    && s.id.len() <= 255
                    && !meter.password.is_empty()
                    && meter.password.len() <= 255,
                "计量桥身份无效"
            );
        }
    }
    Ok(specs)
}
pub fn same_core_config(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    xray_config(a) == xray_config(b) && ["_mihomo", "_legacy", "_ingress"].iter().all(|&key| a.get(key) == b.get(key))
}

pub fn xray_config(config: &serde_json::Value) -> serde_json::Value {
    let mut v = config.clone();
    if let Some(m) = v.as_object_mut() {
        m.remove("_chain");
        m.remove("_ingress");
        m.remove("_mihomo");
        m.remove("_legacy");
    }
    v
}

struct SystemSample {
    at: Instant,
    cpu: Option<(u64, u64)>,
    rx: u64,
    tx: u64,
}
fn metric_rates(
    old: Option<&SystemSample>,
    current: &SystemSample,
) -> (Option<f64>, Option<f64>, Option<f64>) {
    let Some(old) = old else {
        return (None, None, None);
    };
    let seconds = current.at.duration_since(old.at).as_secs_f64();
    if seconds <= 0.0 {
        return (None, None, None);
    }
    let cpu = old
        .cpu
        .zip(current.cpu)
        .and_then(|((total, idle), (new_total, new_idle))| {
            let total = new_total.checked_sub(total)?;
            let idle = new_idle.checked_sub(idle)?;
            (total > 0).then(|| 100.0 * total.saturating_sub(idle) as f64 / total as f64)
        });
    (
        cpu,
        current.rx.checked_sub(old.rx).map(|n| n as f64 / seconds),
        current.tx.checked_sub(old.tx).map(|n| n as f64 / seconds),
    )
}
fn assemble_system_metrics(
    cpu: Option<(u64, u64)>,
    rx: u64,
    tx: u64,
    memory_total: Option<u64>,
    memory_used: Option<u64>,
    load: Option<f64>,
    listening_ports: std::collections::BTreeSet<u16>,
    ephemeral_port_range: serde_json::Value,
) -> serde_json::Value {
    let current = SystemSample {
        at: Instant::now(),
        cpu,
        rx,
        tx,
    };
    static PREVIOUS: std::sync::OnceLock<Mutex<Option<SystemSample>>> = std::sync::OnceLock::new();
    let mut previous = PREVIOUS.get_or_init(|| Mutex::new(None)).lock().unwrap();
    let (cpu_percent, network_rx_bps, network_tx_bps) = metric_rates(previous.as_ref(), &current);
    *previous = Some(current);
    drop(previous);
    let disk = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(c"/".as_ptr(), &mut stat) == 0).then(|| {
            (
                u64::from(stat.f_blocks).saturating_mul(stat.f_frsize as u64),
                u64::from(stat.f_blocks.saturating_sub(stat.f_bfree))
                    .saturating_mul(stat.f_frsize as u64),
            )
        })
    };
    serde_json::json!({
        "agent_version": env!("CARGO_PKG_VERSION"),
        "gateway_version": 2,
        "client_ip_limit_version": 2,
        "ws_inbound_version": 1,
        "quota_cycle_version": 1,
        "first_use_rental_version": 1,
        "dns_cloudflare_version": 1,
        "customer_plan_version": 1,
        "sharing_version": 1,
        "legacy_config_version": 1,
        "cpu_percent": cpu_percent,
        "disk_total": disk.map(|d| d.0),
        "disk_used": disk.map(|d| d.1),
        "memory_total": memory_total,
        "memory_used": memory_used,
        "load_1m": load,
        "network_rx": rx,
        "network_tx": tx,
        "network_rx_bps": network_rx_bps,
        "network_tx_bps": network_tx_bps,
        "listening_ports": listening_ports,
        "ephemeral_port_range": ephemeral_port_range,
        "sampled_at": now(),
    })
}

#[cfg(target_os = "linux")]
pub fn system_metrics() -> serde_json::Value {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let value = |key: &str| {
        text.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    let total = value("MemTotal:");
    let available = value("MemAvailable:");
    let load = std::fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .split_whitespace()
        .next()
        .and_then(|v| v.parse::<f64>().ok());
    let net = std::fs::read_to_string("/proc/net/dev").unwrap_or_default();
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in net.lines().skip(2) {
        if let Some((name, values)) = line.split_once(':') {
            if name.trim() == "lo" {
                continue;
            }
            let v: Vec<_> = values.split_whitespace().collect();
            rx = rx.saturating_add(v.first().and_then(|v| v.parse().ok()).unwrap_or(0));
            tx = tx.saturating_add(v.get(8).and_then(|v| v.parse().ok()).unwrap_or(0));
        }
    }
    let cpu = std::fs::read_to_string("/proc/stat").ok().and_then(|text| {
        let counters: Vec<u64> = text
            .lines()
            .next()?
            .split_whitespace()
            .skip(1)
            .take(8)
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        (counters.len() >= 4).then(|| {
            (
                counters.iter().sum(),
                counters[3] + counters.get(4).copied().unwrap_or(0),
            )
        })
    });
    let mut listening_ports = std::collections::BTreeSet::new();
    for table in ["tcp", "tcp6", "udp", "udp6"] {
        let text = std::fs::read_to_string(format!("/proc/net/{table}")).unwrap_or_default();
        for line in text.lines().skip(1) {
            let columns: Vec<_> = line.split_whitespace().collect();
            if table.starts_with("tcp") && columns.get(3) != Some(&"0A") {
                continue;
            }
            if let Some(port) = columns
                .get(1)
                .and_then(|s| s.rsplit(':').next())
                .and_then(|s| u16::from_str_radix(s, 16).ok())
            {
                if port > 0 {
                    listening_ports.insert(port);
                }
            }
        }
    }
    let ephemeral: Vec<u16> = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|s| s.parse().ok())
        .collect();
    assemble_system_metrics(
        cpu,
        rx,
        tx,
        Some(total),
        Some(total.saturating_sub(available)),
        load,
        listening_ports,
        serde_json::json!(ephemeral),
    )
}

#[cfg(target_os = "macos")]
pub fn system_metrics() -> serde_json::Value {
    unsafe extern "C" {
        fn mach_host_self() -> libc::mach_port_t;
        static mach_task_self_: libc::mach_port_t;
        fn mach_port_deallocate(task: libc::mach_port_t, name: libc::mach_port_t) -> libc::kern_return_t;
    }
    fn sysctl<T: Default>(name: &std::ffi::CStr) -> Option<T> {
        let mut value = T::default();
        let mut size = std::mem::size_of::<T>();
        (unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&mut value as *mut T).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } == 0
            && size == std::mem::size_of::<T>())
        .then_some(value)
    }
    let total = sysctl::<u64>(c"hw.memsize");
    let (cpu, available) = unsafe {
        let host = mach_host_self();
        let mut cpu: libc::host_cpu_load_info = std::mem::zeroed();
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        let cpu = (libc::host_statistics(
            host,
            libc::HOST_CPU_LOAD_INFO,
            (&mut cpu as *mut libc::host_cpu_load_info).cast(),
            &mut count,
        ) == 0)
            .then(|| {
                (
                    cpu.cpu_ticks.iter().map(|n| u64::from(*n)).sum(),
                    u64::from(cpu.cpu_ticks[libc::CPU_STATE_IDLE as usize]),
                )
            });
        let mut vm: libc::vm_statistics64 = std::mem::zeroed();
        let mut count =
            (std::mem::size_of_val(&vm) / std::mem::size_of::<libc::integer_t>()) as u32;
        let available = (libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&mut vm as *mut libc::vm_statistics64).cast(),
            &mut count,
        ) == 0)
            .then(|| {
                (u64::from(vm.free_count) + u64::from(vm.inactive_count))
                    * libc::sysconf(libc::_SC_PAGESIZE) as u64
            });
        mach_port_deallocate(mach_task_self_, host);
        (cpu, available)
    };
    let (mut rx, mut tx) = (0u64, 0u64);
    unsafe {
        let mut interfaces = std::ptr::null_mut();
        if libc::getifaddrs(&mut interfaces) == 0 {
            let mut current = interfaces;
            while !current.is_null() {
                let interface = &*current;
                if !interface.ifa_addr.is_null()
                    && (*interface.ifa_addr).sa_family as i32 == libc::AF_LINK
                    && interface.ifa_flags & libc::IFF_LOOPBACK as u32 == 0
                    && !interface.ifa_data.is_null()
                {
                    let mut mib = [
                        libc::CTL_NET,
                        libc::PF_LINK,
                        libc::NETLINK_GENERIC,
                        libc::IFMIB_IFDATA,
                        libc::if_nametoindex(interface.ifa_name) as i32,
                        libc::IFDATA_GENERAL,
                    ];
                    let mut data: libc::ifmibdata = std::mem::zeroed();
                    let mut size = std::mem::size_of_val(&data);
                    if libc::sysctl(
                        mib.as_mut_ptr(),
                        mib.len() as u32,
                        (&mut data as *mut libc::ifmibdata).cast(),
                        &mut size,
                        std::ptr::null_mut(),
                        0,
                    ) == 0
                    {
                        rx = rx.saturating_add(data.ifmd_data.ifi_ibytes);
                        tx = tx.saturating_add(data.ifmd_data.ifi_obytes);
                    }
                }
                current = interface.ifa_next;
            }
            libc::freeifaddrs(interfaces);
        }
    }
    let load = unsafe {
        let mut load = 0.0;
        (libc::getloadavg(&mut load, 1) == 1).then_some(load)
    };
    let mut listening_ports = std::collections::BTreeSet::new();
    for protocol in ["tcp", "udp"] {
        if let Ok(result) = std::process::Command::new("/usr/sbin/netstat")
            .args(["-an", "-p", protocol])
            .output()
        {
            for line in String::from_utf8_lossy(&result.stdout).lines() {
                let fields: Vec<_> = line.split_whitespace().collect();
                if fields
                    .first()
                    .is_some_and(|name| name.starts_with(protocol))
                    && (protocol == "udp" || fields.contains(&"LISTEN"))
                {
                    if let Some(port) = fields
                        .get(3)
                        .and_then(|s| s.rsplit('.').next())
                        .and_then(|s| s.parse::<u16>().ok())
                    {
                        if port > 0 {
                            listening_ports.insert(port);
                        }
                    }
                }
            }
        }
    }
    let ephemeral = sysctl::<u32>(c"net.inet.ip.portrange.first")
        .zip(sysctl::<u32>(c"net.inet.ip.portrange.last"))
        .map(|(first, last)| [first, last]);
    assemble_system_metrics(
        cpu,
        rx,
        tx,
        total,
        total.zip(available).map(|(t, a)| t.saturating_sub(a)),
        load,
        listening_ports,
        serde_json::json!(ephemeral),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn concurrent_customer_directions_do_not_charge_past_local_quota() {
        use axum::{Json, Router, routing::post};
        let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address=listener.local_addr().unwrap();
        eprintln!("owned customer direction listener={address}");
        let router=Router::new().route("/grant",post(|| async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Json(crate::resources::Grant {cycle:1,end:now()+100,cap:1000,rate:None,valid_for:10})
        }));
        let stop=CancellationToken::new(); let stopped=stop.clone();
        let server=tokio::spawn(async move { axum::serve(listener,router).with_graceful_shutdown(stopped.cancelled_owned()).await.unwrap(); });
        let dir=tempfile::tempdir().unwrap();
        let book=Book::open(dir.path()).unwrap();
        *book.resources.write().unwrap()=Some(crate::resources::Client::open(dir.path(),format!("http://{address}/grant"),"test".into()).unwrap());
        let mut spec=spec(Limits {monthly_gib:Some(20.0/1073741824.0),..Default::default()});
        spec.multiplier=2; spec.resource_ids=vec!["plan:customer".into()];
        let lane=Lane::new(&spec,book.clone());
        let (a,b)=tokio::join!(lane.charge(10,true,false),lane.charge(10,false,false));
        assert_eq!(a.unwrap_or(0)+b.unwrap_or(0),10);
        assert_eq!(book.snapshot()[&spec.id].used(),20);
        book.flush().unwrap();
        let db=Database::open_with_flags(dir.path().join("resources.db"),rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(db.query_row("SELECT used FROM consumption WHERE resource='plan:customer'",[],|row| row.get::<_,u64>(0)).unwrap(),20);
        drop(db); drop(lane); drop(book);
        stop.cancel(); server.await.unwrap();
        let _released=std::net::TcpListener::bind(address).unwrap();
    }
    #[tokio::test]
    async fn multiplier_is_charged_at_transfer_time_and_persisted() {
        let dir=tempfile::tempdir().unwrap();
        let book=Book::open(dir.path()).unwrap();
        let mut s=spec(Limits {monthly_gib:Some(10.0/1073741824.0),..Default::default()});
        s.multiplier=2;
        let lane=Lane::new(&s,book.clone());
        assert_eq!(lane.charge(2,true,false).await.unwrap(),2);
        assert_eq!(book.snapshot()[&s.id].used(),4);
        s.multiplier=3;lane.update(&s);
        assert!(lane.charge(3,false,true).await.is_err());
        assert_eq!(lane.charge(8,false,false).await.unwrap(),2);
        let t=book.snapshot()[&s.id].clone();
        assert_eq!((t.upload,t.download,t.used()),(2,2,10));
        assert!(!lane.available());drop(lane);drop(book);
        let reopened=Book::open(dir.path()).unwrap();assert_eq!(reopened.snapshot()[&s.id].used(),10);
    }
    #[test]
    fn connection_admission_is_atomic_and_released() {
        let dir=tempfile::tempdir().unwrap();let mut s=spec(Limits::default());
        s.access_policy.policy.max_connections=Some(1);
        let lane=Lane::new(&s,Book::open(dir.path()).unwrap());
        let first=lane.admit().unwrap();assert!(lane.admit().is_err());drop(first);assert!(lane.admit().is_ok());
    }

    async fn advance_tcp_clock(seconds: u64) {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
    }

    #[tokio::test]
    async fn socks_addresses_include_port_and_require_nonempty_domains() {
        for (kind, bytes) in [(1, vec![127,0,0,1,0,80]), (4, vec![0; 18]), (3, vec![1,b'x',0,80])] {
            assert_eq!(read_socks_address(&mut bytes.as_slice(), kind).await.unwrap(), bytes);
        }
        assert_eq!(read_socks_address(&mut &[0,0,80][..], 3).await.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(read_socks_address(&mut &[4,b'x'][..], 3).await.is_err());
    }

    #[tokio::test]
    async fn metered_one_way_upload_and_download_remain_active_past_300_seconds() {
        for upload in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let lane = Lane::new(&spec(Limits::default()), Book::open(dir.path()).unwrap());
            let (mut client, inbound) = tokio::io::duplex(32);
            let (outbound, mut server) = tokio::io::duplex(32);
            let job = tokio::spawn(relay_tcp(tokio::io::split(inbound), tokio::io::split(outbound), lane.clone()));
            let (sender, receiver) = if upload { (&mut client, &mut server) } else { (&mut server, &mut client) };
            for byte in 1..=4 {
                sender.write_u8(byte).await.unwrap();
                assert_eq!(tokio::time::timeout(Duration::from_secs(2), receiver.read_u8()).await.unwrap().unwrap(), byte);
                advance_tcp_clock(150).await;
            }
            assert!(!job.is_finished());
            let usage = &lane.book.snapshot()[&lane.id];
            assert_eq!((usage.upload, usage.download), if upload { (4, 0) } else { (0, 4) });
            advance_tcp_clock(151).await;
            let result = tokio::time::timeout(Duration::from_secs(2), job).await.unwrap().unwrap();
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert_eq!(lane.book.snapshot()[&lane.id].connections, 0);
        }
    }

    #[tokio::test]
    async fn slow_shared_uploads_each_get_progress_and_release_their_connection() {
        let dir = tempfile::tempdir().unwrap();
        let lane = Lane::new(
            &spec(Limits {
                upload_mbps: Some(0.001),
                ..Default::default()
            }),
            Book::open(dir.path()).unwrap(),
        );
        let mut peers = Vec::new();
        let mut jobs = Vec::new();
        for value in 1..=3 {
            let (mut client, inbound) = tokio::io::duplex(32768);
            let (outbound, mut target) = tokio::io::duplex(32768);
            jobs.push(tokio::spawn(relay_tcp(tokio::io::split(inbound), tokio::io::split(outbound), lane.clone())));
            target.shutdown().await.unwrap();
            client.write_all(&[value; 16384]).await.unwrap();
            client.shutdown().await.unwrap();
            peers.push((client, target, value));
        }
        for tick in 1..=1800 {
            advance_tcp_clock(1).await;
            tokio::time::sleep(Duration::from_millis(1)).await; // Let the real SQLite writer acknowledge.
            if tick == 12 {
                for (_, target, value) in &mut peers {
                    assert_eq!(
                        tokio::time::timeout(Duration::from_millis(100), target.read_u8())
                            .await
                            .unwrap()
                            .unwrap(),
                        *value
                    );
                }
            }
            if jobs.iter().all(|j| j.is_finished()) {
                assert!(tick >= 390, "the shared 125 byte/s budget was exceeded");
                break;
            }
        }
        for job in jobs {
            tokio::time::timeout(Duration::from_secs(1), job)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
        for (_, mut target, value) in peers {
            let mut bytes = vec![];
            target.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, vec![value; 16383]);
        }
        let row = &lane.book.snapshot()[&lane.id];
        assert_eq!((row.total_upload, row.connections), (3 * 16384, 0));
    }

    #[tokio::test]
    async fn listener_retry_keeps_existing_flow_and_rebinds_only_its_port() {
        let dir = tempfile::tempdir().unwrap();
        let book = Book::open(dir.path()).unwrap();
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let mut listener = Listener::new(socket, address, book.clone(), "test".into());
        let mut client = TcpStream::connect(address).await.unwrap();
        let (mut established, _) = listener.accept().await;
        listener.failure(io::Error::from_raw_os_error(libc::EMFILE));
        let next = TcpStream::connect(address).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(5), listener.accept())
                .await
                .is_err()
        );
        client.write_all(b"a").await.unwrap();
        assert_eq!(established.read_u8().await.unwrap(), b'a');
        let _ = listener.accept().await;
        drop(next);
        assert!(book.listener_errors.lock().unwrap().is_empty());
        listener.failure(io::Error::from_raw_os_error(libc::EINVAL));
        let occupied = TcpListener::bind(address).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(80), listener.accept())
                .await
                .is_err()
        );
        assert!(book.listener_errors.lock().unwrap().contains_key("test"));
        client.write_all(b"b").await.unwrap();
        assert_eq!(established.read_u8().await.unwrap(), b'b');
        drop(occupied);
        let ((), _) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                async {
                    loop {
                        if TcpStream::connect(address).await.is_ok() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                },
                listener.accept()
            )
        })
        .await
        .unwrap();
        assert!(book.listener_errors.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn public_gateway_drains_half_close_then_reuses_the_node_slot() {
        let dir = tempfile::tempdir().unwrap();
        let mut book = Book::open(dir.path()).unwrap();
        Arc::get_mut(&mut book).unwrap().proxy_capacity = ProxyCapacity::new(1);
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut s = spec(Limits::default());
        s.kind = Kind::Vless;
        s.network = "tcp".into();
        s.listen = "127.0.0.1".into();
        s.backend = backend.local_addr().unwrap().port();
        let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let second = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addresses = [first.local_addr().unwrap(), second.local_addr().unwrap()];
        drop((first, second));
        let mut other = s.clone();
        s.port = addresses[0].port();
        other.id = id();
        other.port = addresses[1].port();
        let mut gateway = Gateway::start(vec![s, other], book.clone(), dir.path().into()).await.unwrap();
        for (address, client_fin) in addresses.into_iter().zip([true, false]) {
            let mut client = TcpStream::connect(address).await.unwrap();
            let (mut server, _) = tokio::time::timeout(Duration::from_secs(2), backend.accept()).await.unwrap().unwrap();
            assert_eq!(book.proxy_capacity.ingress.available_permits(), 0);
            assert_eq!(book.proxy_capacity.meter.available_permits(), 1);
            if client_fin {
                let mut at_capacity = TcpStream::connect(addresses[1]).await.unwrap();
                assert_eq!(tokio::time::timeout(Duration::from_secs(2), at_capacity.read(&mut [0])).await.unwrap().unwrap(), 0);
            }
            let (closed, open) = if client_fin { (&mut client, &mut server) } else { (&mut server, &mut client) };
            closed.write_all(b"request").await.unwrap();
            closed.shutdown().await.unwrap();
            let mut request = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), open.read_to_end(&mut request)).await.unwrap().unwrap();
            assert_eq!(request, b"request");
            for byte in 1..=3 {
                advance_tcp_clock(200).await;
                open.write_u8(byte).await.unwrap();
                assert_eq!(tokio::time::timeout(Duration::from_secs(2), closed.read_u8()).await.unwrap().unwrap(), byte);
            }
            advance_tcp_clock(299).await;
            assert_eq!(book.proxy_capacity.ingress.available_permits(), 0);
            advance_tcp_clock(2).await;
            assert_eq!(tokio::time::timeout(Duration::from_secs(2), closed.read(&mut [0])).await.unwrap().unwrap(), 0);
            assert_eq!(book.proxy_capacity.ingress.available_permits(), 1);
        }
        let mut aborted = TcpStream::connect(addresses[0]).await.unwrap();
        let (mut server, _) = backend.accept().await.unwrap();
        aborted.write_u8(42).await.unwrap();
        assert_eq!(server.read_u8().await.unwrap(), 42);
        aborted.set_zero_linger().unwrap();
        drop(aborted);
        let end = tokio::time::timeout(Duration::from_secs(2), server.read(&mut [0])).await.unwrap();
        assert_eq!(end.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
        gateway.close().await;
    }

    #[tokio::test]
    async fn socks_connect_reports_full_meter_after_authentication_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let mut book = Book::open(dir.path()).unwrap();
        Arc::get_mut(&mut book).unwrap().proxy_capacity = ProxyCapacity::new(1);
        let mut s = spec(Limits::default());
        s.meter = Some(crate::meter::Spec { port: 1, probe_port: None, backend: 2, password: "test".into() });
        s.access_policy.policy.max_connections = Some(1);
        let lane = Lane::new(&s, book.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = listener.local_addr().unwrap();
        let scanner = lane.begin_ingress("203.0.113.90".parse().unwrap()).unwrap();
        scanner.note_activity(true).unwrap();
        let request = [5, 1, 0, 1, 127, 0, 0, 1, 0, 80];
        for (line_full, node_full, valid_auth) in [
            (true, false, false), (true, false, true), (false, true, true), (false, false, true),
        ] {
            let _admission = line_full.then(|| lane.admit().unwrap());
            let _slot = node_full.then(|| book.proxy_capacity.acquire_meter(&s.id).unwrap());
            let (mut client, mut gateway) = tokio::io::duplex(64);
            let mut backend = TcpStream::connect(local).await.unwrap();
            let (mut core, _) = listener.accept().await.unwrap();
            let full = line_full || node_full;
            let proxy = async {
                let ingress = lane.begin_ingress("::ffff:192.0.2.1".parse().unwrap()).unwrap();
                let result = socks_handshake(&mut gateway, &mut backend, local, &ingress).await;
                let traffic = book.snapshot();
                let row = &traffic[&s.id];
                if valid_auth {
                    assert_eq!(row.client_ip_count, 1);
                    assert_eq!((&*row.client_ips[0].ip, row.client_ips[0].connections), ("192.0.2.1", 1));
                } else {
                    assert_eq!(row.client_ip_count, 0);
                    assert!(row.client_ips.is_empty());
                }
                drop(backend);
                match (valid_auth, full) {
                    (false, _) => assert_eq!(result.err().unwrap().kind(), io::ErrorKind::PermissionDenied),
                    (true, true) => assert_eq!(result.err().unwrap().kind(), io::ErrorKind::WouldBlock),
                    (true, false) => assert!(result.unwrap().is_none()),
                }
            };
            let server = async {
                let mut method = [0; 3];
                core.read_exact(&mut method).await.unwrap();
                assert_eq!(method, [5, 1, 2]);
                core.write_all(&[5, 2]).await.unwrap();
                let mut auth = [0; 5];
                core.read_exact(&mut auth).await.unwrap();
                assert_eq!(auth, [1, 1, b'u', 1, b'p']);
                core.write_all(&[1, u8::from(!valid_auth)]).await.unwrap();
                if valid_auth && !full {
                    let mut received = [0; 10];
                    core.read_exact(&mut received).await.unwrap();
                    assert_eq!(received, request);
                    core.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
                } else {
                    assert_eq!(core.read(&mut [0]).await.unwrap(), 0);
                }
            };
            let user = async {
                client.write_all(&[5, 1, 2, 1, 1, b'u', 1, b'p']).await.unwrap();
                let mut auth = [0; 4];
                client.read_exact(&mut auth).await.unwrap();
                assert_eq!(auth, [5, 2, 1, u8::from(!valid_auth)]);
                if valid_auth {
                    client.write_all(&request).await.unwrap();
                    let mut reply = [0; 10];
                    client.read_exact(&mut reply).await.unwrap();
                    assert_eq!(reply, [5, u8::from(full), 0, 1, 0, 0, 0, 0, 0, 0]);
                }
            };
            tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(proxy, server, user); }).await.unwrap();
        }
    }

    #[test]
    fn exempt_ipv6_peer_bypasses_full_slots_without_authorizing_its_prefix() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = spec(Limits::default());
        s.probe_backend = Some(50001);
        s.meter = Some(crate::meter::Spec {port:50002, probe_port:Some(50003), backend:50004, password:"test".into()});
        s.access_policy.policy.max_client_ips = Some(2);
        let peer: IpAddr = "2606:4700:1234::1".parse()?;
        let sibling = "2606:4700:1234::2".parse()?;
        assert_eq!(crate::rules::normalize_client_ip(peer), crate::rules::normalize_client_ip(sibling));
        s.access_policy.exempt_nets = vec![peer.into()];
        let book = Book::open(dir.path())?;
        let lane = Lane::new(&s, book.clone());
        let a = lane.begin_ingress("192.0.2.1".parse()?).unwrap();
        a.verify_client_ip()?;
        let b = lane.begin_ingress("192.0.2.2".parse()?).unwrap();
        b.verify_client_ip()?;
        let trusted = lane.begin_ingress(peer).unwrap();
        trusted.note_activity(true)?;
        assert_eq!(trusted.backend, s.backend);
        lane.admit_verified_meter()?;
        assert!(lane.begin_ingress(sibling).is_none());
        s.access_policy.policy.max_client_ips = Some(1);
        lane.update(&s);
        let row = &book.snapshot()[&s.id];
        assert_eq!((row.client_ip_count, row.exempt_client_ip_count), (2, 1));
        assert_eq!(row.client_ips.iter().find(|c| c.exempt).unwrap().ip, peer.to_string());
        assert!(!trusted.cancel.is_cancelled());
        assert!(a.cancel.is_cancelled() != b.cancel.is_cancelled());
        s.access_policy.exempt_nets.clear();
        lane.update(&s);
        assert!(trusted.cancel.is_cancelled());
        assert!(lane.begin_ingress(peer).is_none());
        assert_eq!(book.snapshot()[&s.id].exempt_client_ip_count, 0);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn exempt_peer_on_a_combined_meter_cannot_authorize_a_sibling() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = spec(Limits::default());
        s.meter = Some(crate::meter::Spec {port:1, probe_port:None, backend:2, password:"unit".into()});
        s.access_policy.policy.max_client_ips = Some(1);
        let trusted_ip: IpAddr = "2606:4700:1234::".parse()?;
        s.access_policy.exempt_nets = vec![trusted_ip.into()];
        let book = Book::open(dir.path())?;
        let lane = Lane::new(&s, book.clone());
        let trusted = lane.begin_ingress(trusted_ip).unwrap();
        trusted.note_activity(true)?;
        lane.admit_probe_meter(None)?;
        let sibling = lane.begin_ingress("2606:4700:1234::1".parse()?).unwrap();
        assert_eq!(sibling.ip, trusted.ip);
        sibling.send_uplink(|| async { Ok(()) }).await?;
        trusted.note_activity(true)?;
        let lease = lane.probe_lease().unwrap();
        assert_eq!(lane.admit_probe_meter(Some(lease)).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(book.snapshot()[&s.id].client_ip_count, 1);
        drop(trusted);
        assert_eq!(lane.probe_lease(), Some(lease));
        lane.admit_probe_meter(Some(lease))?;
        let row = &book.snapshot()[&s.id];
        assert_eq!((row.client_ip_count, row.exempt_client_ip_count), (2, 1));
        assert_eq!(row.client_ips.iter().find(|entry| !entry.exempt).unwrap().connections, 1);
        Ok(())
    }

    #[test]
    fn exempt_network_releases_the_previous_slot_only_if_it_covers_the_whole_group() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = spec(Limits::default());
        s.access_policy.policy.max_client_ips = Some(1);
        let book = Book::open(dir.path())?;
        let lane = Lane::new(&s, book.clone());
        let peer = lane.begin_ingress("2606:4700:1234::42".parse()?).unwrap();
        peer.verify_client_ip()?;
        drop(peer);
        let other = "192.0.2.1".parse()?;
        s.access_policy.exempt_nets = vec!["2606:4700:1234::/128".parse()?];
        lane.update(&s);
        assert!(lane.begin_ingress(other).is_none());
        s.access_policy.exempt_nets = vec!["2606:4700:1234::/64".parse()?];
        lane.update(&s);
        lane.begin_ingress(other).unwrap().verify_client_ip()?;
        assert_eq!(book.snapshot()[&s.id].client_ip_count, 1);
        Ok(())
    }

    #[test]
    fn client_ip_admission_evicts_by_recency_and_expires_without_new_connections() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = spec(Limits::default());
        s.access_policy.policy.max_client_ips = Some(2);
        let book = Book::open(dir.path()).unwrap();
        let lane = Lane::new(&s, book.clone());
        let first = lane.begin_ingress("::ffff:192.0.2.1".parse().unwrap()).unwrap();
        let second = lane.begin_ingress("2001:db8::2".parse().unwrap()).unwrap();
        let slow = lane.begin_ingress("192.0.2.99".parse().unwrap()).unwrap();
        slow.note_activity(true).unwrap();
        slow.note_activity(false).unwrap();
        assert_eq!(book.snapshot()[&s.id].client_ip_count, 0);

        first.verify_client_ip().unwrap();
        second.verify_client_ip().unwrap();
        assert!(slow.cancel.is_cancelled());
        assert!(lane.begin_ingress(slow.ip).is_none());
        assert_eq!(slow.verify_client_ip().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let same = lane.begin_ingress(first.ip).unwrap();
        let traffic = book.snapshot();
        let row = &traffic[&s.id];
        assert_eq!(row.client_ip_count, 2);
        assert_eq!(row.client_ips.iter().find(|c| c.ip == "192.0.2.1").unwrap().connections, 2);

        let old = s.clone();
        s.access_policy.policy.max_client_ips = Some(1);
        assert!(same_listeners(&[old], &[s.clone()]));
        first.activity.last_seen_mono.store(1, Ordering::Release);
        lane.update(&s);
        assert!(first.cancel.is_cancelled() && same.cancel.is_cancelled());
        assert!(!second.cancel.is_cancelled());
        assert_eq!(book.snapshot()[&s.id].client_ips[0].ip, "2001:db8::2");
        drop(second);
        assert_eq!(book.snapshot()[&s.id].client_ips[0].connections, 0);
        for v in lane.clients.lock().unwrap().verified.values_mut() {
            v.last_seen_mono.store(0, Ordering::Release);
        }
        let traffic = book.snapshot();
        assert!(traffic[&s.id].client_ips.is_empty());
        assert_eq!(traffic[&s.id].client_ip_count, 0);
        assert!(lane.begin_ingress(slow.ip).is_some());
    }

    #[tokio::test]
    async fn public_socks_keeps_authenticated_traffic_and_closes_evicted_transports() {
        async fn open(addr: std::net::SocketAddr, ip: &str) -> TcpStream {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(format!("PROXY TCP6 {ip} ::1 12345 443\r\n").as_bytes()).await.unwrap();
            client
        }
        async fn login(addr: std::net::SocketAddr, ip: &str, backend: &TcpListener) -> (TcpStream, TcpStream) {
            let mut client = open(addr, ip).await;
            client.write_all(b"\x05\x01\x02\x01\x01u\x01p").await.unwrap();
            let (mut core, _) = backend.accept().await.unwrap();
            let mut method = [0; 3];
            core.read_exact(&mut method).await.unwrap();
            assert_eq!(method, [5, 1, 2]);
            core.write_all(&[5, 2]).await.unwrap();
            let mut credentials = [0; 5];
            core.read_exact(&mut credentials).await.unwrap();
            assert_eq!(&credentials, b"\x01\x01u\x01p");
            core.write_all(&[1, 0]).await.unwrap();
            let mut ack = [0; 4];
            client.read_exact(&mut ack).await.unwrap();
            assert_eq!(ack, [5, 2, 1, 0]);
            let cmd = [5, 1, 0, 1, 127, 0, 0, 1, 0, 80];
            client.write_all(&cmd).await.unwrap();
            let mut request = [0; 10];
            core.read_exact(&mut request).await.unwrap();
            assert_eq!(request, cmd);
            core.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            client.read_exact(&mut request).await.unwrap();
            assert_eq!(request[1], 0);
            (client, core)
        }

        let dir = tempfile::tempdir().unwrap();
        let book = Book::open(dir.path()).unwrap();
        let core = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let mut s = spec(Limits::default());
        s.listen = "127.0.0.1".into();
        s.port = addr.port();
        s.backend = core.local_addr().unwrap().port();
        s.network = "tcp".into();
        s.protocol = Protocol::Socks;
        s.proxy_protocol = true;
        s.access_policy.policy.max_client_ips = Some(2);
        let mut gw = Gateway::start(vec![s.clone()], book.clone(), dir.path().into()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut slow = open(addr, "2001:db8::99").await;
            slow.write_all(&[5]).await.unwrap();
            let (_slow_core, _) = core.accept().await.unwrap();
            assert_eq!(book.snapshot()[&s.id].client_ip_count, 0);
            let (mut first, mut first_core) = login(addr, "::ffff:192.0.2.1", &core).await;
            let (mut second, _second_core) = login(addr, "2001:db8::2", &core).await;
            assert_eq!(slow.read(&mut [0]).await.unwrap(), 0);
            let mut refused = open(addr, "2001:db8::3").await;
            assert_eq!(refused.read(&mut [0]).await.unwrap(), 0);
            assert!(tokio::time::timeout(Duration::from_millis(40), core.accept()).await.is_err());

            first.write_all(b"a").await.unwrap();
            assert_eq!(first_core.read_u8().await.unwrap(), b'a');
            s.access_policy.policy.max_client_ips = Some(1);
            gw.update_limits(std::slice::from_ref(&s));
            assert_eq!(second.read(&mut [0]).await.unwrap(), 0);
            first_core.write_all(b"b").await.unwrap();
            assert_eq!(first.read_u8().await.unwrap(), b'b');
            let row = &book.snapshot()[&s.id];
            assert_eq!((row.client_ip_count, &*row.client_ips[0].ip), (1, "192.0.2.1"));
        }).await.unwrap();
        gw.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn verified_downloads_renew_an_ip_and_idle_sessions_can_resume() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = spec(Limits::default());
        s.meter = Some(crate::meter::Spec { port: 1, probe_port: Some(3), backend: 2, password: "unit".into() });
        s.probe_backend = Some(4);
        s.access_policy.policy.max_client_ips = Some(1);
        let lane = Lane::new(&s, Book::open(dir.path()).unwrap());
        let peer = "192.0.2.9".parse().unwrap();
        let session = lane.begin_ingress(peer).unwrap();
        session.verify_client_ip().unwrap();
        let other = lane.begin_ingress(peer).unwrap();
        assert_eq!(other.backend, s.backend);
        assert_eq!(session.backend, s.probe_backend.unwrap());
        let (mut browser, client) = tokio::io::duplex(32);
        let (backend, mut core) = tokio::io::duplex(32);
        let download = copy_ingress_tcp(client, tokio::io::split(backend), &other);
        let received = async {
            browser.shutdown().await.unwrap();
            for value in [1, 2, 3] {
                tokio::time::advance(Duration::from_secs(58)).await;
                core.write_u8(value).await.unwrap();
                assert_eq!(browser.read_u8().await.unwrap(), value);
                assert_eq!(lane.book.snapshot()[&s.id].client_ip_count, 1);
                assert!(lane.begin_ingress("1.1.1.1".parse().unwrap()).is_none());
            }
            core.shutdown().await.unwrap();
        };
        tokio::join!(download, received).0.unwrap();
        tokio::time::advance(CLIENT_IP_TTL).await;
        assert_eq!(lane.book.snapshot()[&s.id].client_ip_count, 0);
        session.note_activity(true).unwrap();
        assert_eq!(lane.book.snapshot()[&s.id].client_ip_count, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn dual_meter_keeps_observations_out_of_slots_and_main_traffic_out_of_probe_turns() {
        use futures_util::FutureExt;
        let dir = tempfile::tempdir().unwrap();
        let mut s = spec(Limits::default());
        s.meter = Some(crate::meter::Spec { port: 1, probe_port: Some(2), backend: 3, password: "unit".into() });
        s.probe_backend = Some(4);
        let book = Book::open(dir.path()).unwrap();
        let lane = Lane::new(&s, book.clone());
        let user = "1.1.1.1".parse().unwrap();
        let noise = "8.8.8.8".parse().unwrap();
        let scanner = lane.begin_ingress(noise).unwrap();
        let client = lane.begin_ingress(user).unwrap();
        for session in [&scanner, &client] {
            assert_eq!(session.backend, s.backend);
            assert!(session.send_uplink(|| async { Ok(()) }).now_or_never().unwrap().is_ok());
        }
        let clients = lane.clients.lock().unwrap();
        std::thread::scope(|scope| {
            let (sent, received) = std::sync::mpsc::channel();
            let lane = &lane;
            scope.spawn(move || sent.send(lane.admit_verified_meter()).unwrap());
            let admission = received.recv_timeout(Duration::from_secs(2));
            drop(clients);
            admission.expect("未限 IP 的计量认证等待了客户端表锁").unwrap();
        });
        assert_eq!(book.snapshot()[&s.id].client_ip_count, 1);
        assert!(lane.clients.lock().unwrap().verified.is_empty());
        s.access_policy.policy.max_client_ips = Some(1);
        lane.update(&s);
        assert!(scanner.cancel.is_cancelled() && client.cancel.is_cancelled());
        assert_eq!(book.snapshot()[&s.id].client_ip_count, 0);

        let get = lane.begin_ingress(user).unwrap();
        let post = lane.begin_ingress(user).unwrap();
        let scanner = lane.begin_ingress(noise).unwrap();
        for session in [&get, &post] {
            assert_eq!(session.backend, 4);
            session.send_uplink(|| async { Ok(()) }).now_or_never().unwrap().unwrap();
        }
        let mut waiting = Box::pin(scanner.send_uplink(|| async { panic!("扫描数据进入了其他 IP 的握手") }));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        let lease = lane.probe_lease();
        let settled_at = tokio::time::Instant::now();
        lane.admit_probe_meter(lease).unwrap();
        assert_eq!(waiting.now_or_never().unwrap().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(tokio::time::Instant::now(), settled_at);
        assert!(lane.probe_lease().is_none());
        assert!(lane.begin_ingress(noise).is_none());

        let main = lane.begin_ingress(user).unwrap();
        assert_eq!(main.backend, s.backend);
        s.access_policy.policy.max_client_ips = Some(2);
        lane.update(&s);
        let scanner = lane.begin_ingress(noise).unwrap();
        let mut scanner_uplink = Box::pin(scanner.send_uplink(|| async { Ok(()) }));
        assert!(futures_util::poll!(&mut scanner_uplink).is_pending());
        // While draining the quiet window after `get`'s uplink, late callbacks stay on `user` and never verify `noise`.
        assert!(lane.probe_lease().is_none());
        lane.admit_probe_meter(lane.probe_lease()).unwrap();
        assert_eq!(book.snapshot()[&s.id].client_ip_count, 1);
        tokio::time::advance(PROBE_QUIET_WINDOW).await;
        scanner_uplink.now_or_never().unwrap().unwrap();
        assert!(get.send_uplink(|| async { Ok(()) }).now_or_never().is_none());
        main.send_uplink(|| async { Ok(()) }).now_or_never().unwrap().unwrap();
        lane.admit_verified_meter().unwrap();
        assert_eq!(book.snapshot()[&s.id].client_ip_count, 1);
        drop(scanner);
        get.send_uplink(|| async { Ok(()) }).now_or_never().unwrap().unwrap();

        // A legitimate second device (`max_client_ips = 2`) can authenticate even while `get` stays open.
        let second_ip: IpAddr = "2.2.2.2".parse().unwrap();
        let second = lane.begin_ingress(second_ip).unwrap();
        second.send_uplink(|| async { Ok(()) }).await.unwrap();
        lane.admit_probe_meter(lane.probe_lease()).unwrap();
        assert_eq!(book.snapshot()[&s.id].client_ip_count, 2);

        // XHTTP split-connection sessions stay on `probe_backend` until their initial probe stream closes.
        let mut xhttp_spec = s.clone();
        xhttp_spec.id = id();
        xhttp_spec.xhttp = true;
        xhttp_spec.access_policy.policy.max_client_ips = Some(1);
        let xhttp_lane = Lane::new(&xhttp_spec, book.clone());
        let xhttp_get = xhttp_lane.begin_ingress(user).unwrap();
        assert_eq!(xhttp_get.backend, 4);
        xhttp_get.send_uplink(|| async { Ok(()) }).await.unwrap();
        xhttp_lane.admit_probe_meter(xhttp_lane.probe_lease()).unwrap();
        let xhttp_post = xhttp_lane.begin_ingress(user).unwrap();
        assert_eq!(xhttp_post.backend, 4);
        drop(xhttp_get);
        drop(xhttp_post);
        let xhttp_next = xhttp_lane.begin_ingress(user).unwrap();
        assert_eq!(xhttp_next.backend, s.backend);

        book.reset_client_ips(&s.id).unwrap();
        assert_eq!(book.snapshot()[&s.id].client_ip_count, 0);
        assert!(main.cancel.is_cancelled() && get.cancel.is_cancelled() && second.cancel.is_cancelled());
        assert!(book.snapshot().contains_key(&s.id));
    }

    #[tokio::test(start_paused = true)]
    async fn expired_probe_drains_all_old_transports_before_a_new_ip_can_send() {
        use futures_util::FutureExt;
        let dir = tempfile::tempdir().unwrap();
        let mut s = spec(Limits::default());
        s.meter = Some(crate::meter::Spec { port: 1, probe_port: Some(2), backend: 3, password: "unit".into() });
        s.probe_backend = Some(4);
        s.access_policy.policy.max_client_ips = Some(1);
        let lane = Lane::new(&s, Book::open(dir.path()).unwrap());
        let first = "1.1.1.1".parse().unwrap();
        let other = "8.8.8.8".parse().unwrap();
        let get = lane.begin_ingress(first).unwrap();
        let post = lane.begin_ingress(first).unwrap();
        get.send_uplink(|| async { Ok(()) }).await.unwrap();
        post.send_uplink(|| async { Ok(()) }).await.unwrap();
        let expired = lane.probe_lease();
        let next = lane.begin_ingress(other).unwrap();
        let mut sending = Box::pin(next.send_uplink(|| async { Ok(()) }));
        assert!(futures_util::poll!(&mut sending).is_pending());
        tokio::time::advance(HANDSHAKE_WINDOW).await;
        assert!(futures_util::poll!(&mut sending).is_pending());
        assert!(get.cancel.is_cancelled() && post.cancel.is_cancelled());
        assert!(lane.begin_ingress(first).is_none());
        drop(get);
        assert!(futures_util::poll!(&mut sending).is_pending());
        drop(post);
        sending.now_or_never().unwrap().unwrap();
        assert!(lane.admit_probe_meter(expired).is_err());
        assert!(lane.clients.lock().unwrap().verified.is_empty());
        lane.admit_probe_meter(lane.probe_lease()).unwrap();
        assert_eq!(lane.book.snapshot()[&s.id].client_ips[0].ip, other.to_string());
    }

    #[test]
    fn same_listeners_hot_updates_the_full_policy_resources_and_multiplier() {
        let before = spec(Limits::default());
        let mut after = before.clone();
        after.access_policy.policy.restricted = true;
        after.access_policy.policy.max_connections = Some(7);
        after.access_policy.suffix.insert("example.test".into());
        after.resource_ids.push("pool".into());
        after.multiplier = 3;
        assert!(same_listeners(std::slice::from_ref(&before), std::slice::from_ref(&after)));
        after.probe_backend = Some(5555);
        assert!(!same_listeners(&[before], &[after]));
    }

    #[tokio::test]
    async fn legacy_meter_pairs_and_removed_line_state() {
        let dir = tempfile::tempdir().unwrap();
        let book = Book::open(dir.path()).unwrap();
        let mut s = spec(Limits::default());
        s.access_policy.policy.max_client_ips = Some(1);
        s.meter = Some(crate::meter::Spec { port: 1, probe_port: None, backend: 2, password: "unit".into() });
        for (backend, probe_port) in [(None, None), (Some(3), None), (None, Some(4))] {
            let mut old = serde_json::to_value(&s).unwrap();
            old.as_object_mut().unwrap().remove("chained_egress");
            old.as_object_mut().unwrap().remove("probe_backend");
            old["meter"].as_object_mut().unwrap().remove("probe_port");
            if let Some(port) = backend { old["probe_backend"] = serde_json::json!(port); }
            if let Some(port) = probe_port { old["meter"]["probe_port"] = serde_json::json!(port); }
            let restored = specs(&serde_json::json!({"_chain":[old]})).unwrap().remove(0);
            let lane = Lane::new(&restored, book.clone());
            let ingress = lane.begin_ingress("1.1.1.1".parse().unwrap()).unwrap();
            assert_eq!(ingress.backend, s.backend);
            ingress.send_uplink(|| async { Ok(()) }).await.unwrap();
            lane.admit_probe_meter(lane.probe_lease()).unwrap();
            book.reset_client_ips(&s.id).unwrap();
        }
        let mut empty = Gateway::start(vec![], book.clone(), dir.path().into()).await.unwrap();
        assert!(book.clients.lock().unwrap().is_empty());
        assert!(book.snapshot().contains_key(&s.id));
        empty.close().await;
    }
    #[tokio::test(start_paused = true)]
    async fn client_ip_snapshot_caps_details_and_keeps_addresses_out_of_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let s = spec(Limits::default());
        let book = Book::open(dir.path()).unwrap();
        let lane = Lane::new(&s, book.clone());
        for n in 1..=70 {
            if n == 70 { tokio::time::advance(Duration::from_secs(2)).await; }
            let ip = IpAddr::from([192, 0, 2, n]);
            lane.begin_ingress(ip).unwrap().verify_client_ip().unwrap();
        }
        let traffic = book.snapshot();
        let row = &traffic[&s.id];
        assert_eq!((row.client_ip_count, row.client_ips.len()), (70, 64));
        assert_eq!(row.client_ips[0].ip, "192.0.2.70");
        assert!(row.client_ips[1..].windows(2).all(|p| p[0].ip < p[1].ip));
        book.ledger.lock().unwrap().mark_dirty(&s.id);
        book.flush().unwrap();
        let db = Database::open(dir.path().join("traffic.db")).unwrap();
        let body: String = db.query_row("SELECT body FROM traffic WHERE line_id=?1", [&s.id], |r| r.get(0)).unwrap();
        assert!(!body.contains("192.0.2.") && !body.contains("client_ips"));
        drop(lane);
        drop(book);
        db.execute("UPDATE traffic SET body=?1 WHERE line_id=?2", (serde_json::to_string(row).unwrap(), &s.id)).unwrap();
        drop(db);
        let reopened = Book::open(dir.path()).unwrap().snapshot();
        assert_eq!(reopened[&s.id].client_ip_count, 0);
        assert!(reopened[&s.id].client_ips.is_empty());
    }

    #[test]
    fn default_and_configured_business_limits_release_admissions() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = spec(Limits::default());
        let lane = Lane::new(&s, Book::open(dir.path()).unwrap());
        for (setting, expected) in [(None, 4096), (Some(20_480), 20_480), (Some(1024), 1024)] {
            s.access_policy.policy.max_connections = setting;
            lane.update(&s);
            let admissions: Vec<_> = (0..expected).map(|_| lane.admit().unwrap()).collect();
            assert!(lane.admit().is_err());
            drop(admissions);
            assert!(lane.admit().is_ok());
        }
    }

    fn spec(limits: Limits) -> Spec {
        Spec {
            multiplier: 1,
            access_policy: Default::default(),
            resource_ids: vec![],
            enabled: true,
            lease: None,
            meter: None,
            proxy_protocol: false,
            listen: all_interfaces(),
            fallback_port: None,
            fallback_target: String::new(),
            id: id(),
            port: 20000,
            backend: 50000,
            probe_backend: None,
            chained_egress: false,
            xhttp: false,
            kind: Kind::Vless,
            protocol: Protocol::Vless,
            network: "tcp,udp".into(),
            limits,
            tls: Tls::default(),
        }
    }
    #[test]
    fn json_roundtrips_preserve_one_byte_quota_and_decimal_rates() {
        let mut encoded = String::from(
            r#"{"monthly_gib":9.313225746154785e-10,"upload_mbps":0.3,"download_mbps":1.7}"#,
        );
        for _ in 0..8 {
            let limits: Limits = serde_json::from_str(&encoded).unwrap();
            assert_eq!((limits.monthly_gib.unwrap() * 1073741824.0) as u64, 1);
            assert_eq!(limits.upload_mbps.unwrap().to_bits(), 0.3_f64.to_bits());
            assert_eq!(limits.download_mbps.unwrap().to_bits(), 1.7_f64.to_bits());
            encoded = serde_json::to_string(&limits).unwrap();
        }
    }

    #[tokio::test]
    async fn concurrent_connections_share_rate_and_other_lines_are_independent() {
        let temp = tempfile::tempdir().unwrap();
        let book = Book::open(temp.path()).unwrap();
        let lane = Lane::new(
            &spec(Limits {
                upload_mbps: Some(0.4),
                ..Default::default()
            }),
            book.clone(),
        );
        let independent = Lane::new(&spec(Limits::default()), book);
        let started = Instant::now();
        let (a, b, c) = tokio::join!(
            lane.charge(25000, true, false),
            lane.charge(25000, true, false),
            async {
                let t = Instant::now();
                independent.charge(25000, true, false).await.unwrap();
                t.elapsed()
            }
        );
        assert_eq!(a.unwrap() + b.unwrap(), 50000);
        assert!(started.elapsed() >= Duration::from_millis(950));
        assert!(c < Duration::from_millis(200));
    }
    #[tokio::test]
    async fn canceled_rate_wait_does_not_delay_reopening_and_rate_updates_wake_waiters() {
        let temp = tempfile::tempdir().unwrap();
        let mut s = spec(Limits {
            upload_mbps: Some(0.001),
            ..Default::default()
        });
        let lane = Lane::new(&s, Book::open(temp.path()).unwrap());
        let pending =
            |lane: Arc<Lane>| tokio::spawn(async move { lane.charge(1000, true, false).await });
        let waiting = async |lane: &Lane| {
            tokio::time::timeout(Duration::from_secs(1), async {
                while lane.directions[0].try_lock().is_ok() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        };
        let job = pending(lane.clone());
        waiting(&lane).await;
        s.enabled = false;
        lane.update(&s);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), job)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        s.enabled = true;
        lane.update(&s);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), lane.charge(1, true, false))
                .await
                .unwrap()
                .unwrap(),
            1
        );

        let job = pending(lane.clone());
        waiting(&lane).await;
        s.limits.upload_mbps = Some(1.0);
        lane.update(&s);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), job)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            1000
        );
        assert_eq!(lane.book.snapshot()[&s.id].total_upload, 1001);
    }

    #[tokio::test]
    async fn legacy_and_current_public_wildcards_accept_both_families() {
        // IPv4-only kernels still exercise the fallback and IPv4 exchange.
        let ipv6 = TcpListener::bind("[::1]:0").await.is_ok();
        for host in ["0.0.0.0", "::"] {
            let tcp = bind_tcp(host, 0).await.unwrap();
            let udp = bind_udp(host, 0).await.unwrap();
            for ip in ["127.0.0.1", "::1"].into_iter().filter(|ip| *ip != "::1" || ipv6) {
                let stream = TcpStream::connect((ip, tcp.local_addr().unwrap().port())).await.unwrap();
                let (_, peer) = tcp.accept().await.unwrap();
                assert_eq!(peer.ip().to_canonical(), stream.local_addr().unwrap().ip());
                let client = UdpSocket::bind((ip, 0)).await.unwrap();
                client.send_to(b"dual", (ip, udp.local_addr().unwrap().port())).await.unwrap();
                let mut buf = [0;4];
                let (n, peer) = udp.recv_from(&mut buf).await.unwrap();
                udp.send_to(&buf[..n], peer).await.unwrap();
                assert_eq!(client.recv(&mut buf).await.unwrap(), 4);
                assert_eq!(&buf,b"dual");
            }
        }
    }
    #[tokio::test]
    async fn unavailable_quota_storage_only_stops_debits_needing_a_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("line-quota.db");
        std::fs::create_dir(&journal).unwrap();
        let book = Book::open(dir.path()).unwrap();
        let paid = Lane::new(&spec(Limits {monthly_gib:Some(1.0), ..Default::default()}),book.clone());
        let free = Lane::new(&spec(Limits::default()),book);
        assert!(paid.charge(32,true,false).await.is_err());
        assert_eq!(free.charge(32,true,false).await.unwrap(),32);
        std::fs::remove_dir(journal).unwrap();
        assert_eq!(paid.charge(32,true,false).await.unwrap(),32);
    }
    #[tokio::test]
    async fn abrupt_restart_enforces_monthly_quota_before_statistics_flush() {
        const CASE: &str = "CHAIN_TEST_LINE_CRASH_DIR";
        let mut s = spec(Limits { monthly_gib: Some(128.0 / 1073741824.0), ..Default::default() });
        s.id = "restart-line".into();
        if let Some(dir) = std::env::var_os(CASE) {
            let dir = std::path::Path::new(&dir);
            let book = Book::open(dir).unwrap();
            let lane = Lane::new(&s, book);
            let locked = Database::open(dir.join("traffic.db")).unwrap();
            locked.execute_batch("BEGIN IMMEDIATE").unwrap();
            assert_eq!(lane.charge(80, true, false).await.unwrap(), 80);
            unsafe { libc::_exit(73) }
        }
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact","gateway::tests::abrupt_restart_enforces_monthly_quota_before_statistics_flush"])
            .env(CASE, dir.path()).status().unwrap();
        assert_eq!(status.code(), Some(73));
        let book = Book::open(dir.path()).unwrap();
        let lane = Lane::new(&s, book.clone());
        assert!(lane.available());
        assert_eq!(book.snapshot()[&s.id].used(), 82);
        assert_eq!(book.snapshot()[&s.id].total_upload, 0);
        assert_eq!(lane.charge(80, false, false).await.unwrap(), 46);
        assert!(!lane.available());
    }
    #[tokio::test]
    async fn reset_quota_uses_a_fresh_durable_key_and_preserves_last_activity() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = spec(Limits { monthly_gib: Some(128.0 / 1073741824.0), quota_cycle: QuotaCycle::OneTime, ..Default::default() });
        let book = Book::open(dir.path())?;
        let lane = Lane::new(&s, book.clone());
        assert_eq!(book.snapshot()[&s.id].last_active_at, 0);
        assert_eq!(lane.charge(128, true, false).await?, 128);
        let active = book.snapshot()[&s.id].last_active_at;
        assert!(active > 0 && !lane.available());
        s.limits.quota_reset_at = now();
        lane.update(&s);
        let cleared = &book.snapshot()[&s.id];
        assert_eq!((cleared.cycle_start, cleared.used(), cleared.upload, cleared.download, cleared.blocked),
            (s.limits.quota_reset_at, 0, 0, 0, false));
        assert_eq!((cleared.total_upload, cleared.last_active_at), (128, active));
        assert_eq!(lane.charge(0, true, false).await?, 0);
        book.flush()?;
        drop(lane);
        drop(book);
        let book = Book::open(dir.path())?;
        let lane = Lane::new(&s, book.clone());
        assert!(lane.available());
        let row = &book.snapshot()[&s.id];
        assert_eq!((row.used(), row.last_active_at), (0, active));
        assert_eq!(book.quota.recovered(&s.id, 1), 128);
        assert_eq!(book.quota.ceiling(&s.id, s.limits.quota_reset_at), 0);
        assert_eq!(lane.charge(32, false, false).await?, 32);
        book.finish()?;
        drop(lane);
        drop(book);
        let book = Book::open(dir.path())?;
        let lane = Lane::new(&s, book.clone());
        assert!(lane.available());
        let row = &book.snapshot()[&s.id];
        assert_eq!((row.used(), row.total_upload, row.total_download, row.download), (32, 128, 32, 32));
        assert!(row.last_active_at >= active);
        Ok(())
    }

    #[tokio::test]
    async fn quota_is_shared_between_directions_and_survives_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let book = Book::open(temp.path()).unwrap();
        let s = spec(Limits {
            monthly_gib: Some(100.0 / 1073741824.0),
            ..Default::default()
        });
        let lane = Lane::new(&s, book.clone());
        assert_eq!(lane.charge(70, true, false).await.unwrap(), 70);
        assert_eq!(lane.charge(70, false, false).await.unwrap(), 30);
        assert!(!lane.available());
        book.flush().unwrap();
        let reopened = Book::open(temp.path()).unwrap();
        let lane = Lane::new(&s, reopened.clone());
        assert!(!lane.available());
        assert!(lane.charge(1, true, false).await.is_err());
        assert_eq!(reopened.snapshot()[&s.id].total_download, 30);
    }
    #[tokio::test]
    async fn quota_drains_final_payload_before_closing_both_directions() {
        let temp = tempfile::tempdir().unwrap();
        let s = spec(Limits {
            monthly_gib: Some(10.0 / 1073741824.0),
            ..Default::default()
        });
        let lane = Lane::new(&s, Book::open(temp.path()).unwrap());
        let stop = CancellationToken::new();
        let monitor = tokio::spawn(lane.clone().supervise(stop.clone()));
        let token = lane.cancellation();
        let (mut client, inbound) = tokio::io::duplex(64);
        // A 1-byte outbound buffer holds the admitted 10-byte write in `transferring == 1`
        // until the target reads, verifying reverse traffic is denied before closing.
        let (outbound, mut target) = tokio::io::duplex(1);
        let job = tokio::spawn(relay_tcp(tokio::io::split(inbound), tokio::io::split(outbound), lane.clone()));
        client.write_all(b"0123456789").await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while lane.transferring.load(Ordering::Acquire) != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!lane.available());
        assert!(!token.is_cancelled());
        // One byte fits the duplex buffer even while the denied reverse pump is draining.
        target.write_all(b"x").await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let mut received = [0; 10];
        tokio::time::timeout(Duration::from_secs(1), target.read_exact(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&received, b"0123456789");
        assert!(
            tokio::time::timeout(Duration::from_secs(1), job)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(token.is_cancelled());
        assert_eq!(client.read(&mut [0; 64]).await.unwrap(), 0);
        let traffic = &lane.book.snapshot()[&s.id];
        assert_eq!((traffic.upload, traffic.download), (10, 0));
        stop.cancel();
        monitor.await.unwrap();
    }

    #[tokio::test]
    async fn locked_sqlite_never_stalls_forwarding_and_flushes_exact_quota_once_unlocked() {
        let temp = tempfile::tempdir().unwrap();
        let s = spec(Limits {
            monthly_gib: Some(100.0 / 1073741824.0),
            ..Default::default()
        });
        let book = Book::open(temp.path()).unwrap();
        let lane = Lane::new(&s, book.clone());
        let database = Database::open(temp.path().join("traffic.db")).unwrap();
        database.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let stop = CancellationToken::new();
        let monitor = tokio::spawn(lane.clone().supervise(stop.clone()));
        let mut clients = Vec::new();
        let mut targets = Vec::new();
        let mut jobs = JoinSet::new();
        for _ in 0..5 {
            let (mut client, inbound) = tokio::io::duplex(64);
            let (outbound, target) = tokio::io::duplex(64);
            jobs.spawn(relay_tcp(tokio::io::split(inbound), tokio::io::split(outbound), lane.clone()));
            client.write_all(&[1; 23]).await.unwrap();
            client.shutdown().await.unwrap();
            clients.push(client);
            targets.push(target);
        }
        // Payloads forward immediately at memory speed even while SQLite holds a write lock.
        let mut received = 0;
        for target in &mut targets {
            let mut bytes = Vec::new();
            received +=
                tokio::time::timeout(Duration::from_millis(500), target.read_to_end(&mut bytes))
                    .await
                    .expect("forwarding must not block on SQLite lock")
                    .unwrap();
            drop(target.shutdown().await);
        }
        assert_eq!(received, 100);
        assert_eq!(book.snapshot()[&s.id].upload, 100);
        assert!(!lane.available());
        database.execute_batch("COMMIT;").unwrap();
        drop(database);
        while jobs.join_next().await.is_some() {}
        drop(clients);
        drop(targets);
        stop.cancel();
        monitor.await.unwrap();
        drop(lane);
        drop(book);
        let reopened = Book::open(temp.path()).unwrap();
        assert_eq!(reopened.snapshot()[&s.id].total_upload, 100);
        assert_eq!(reopened.snapshot()[&s.id].total_download, 0);
    }

    #[tokio::test]
    async fn quota_drain_is_bounded_when_destination_does_not_read() {
        let temp = tempfile::tempdir().unwrap();
        let s = spec(Limits {
            monthly_gib: Some(10.0 / 1073741824.0),
            ..Default::default()
        });
        let lane = Lane::new(&s, Book::open(temp.path()).unwrap());
        let stop = CancellationToken::new();
        let monitor = tokio::spawn(lane.clone().supervise(stop.clone()));
        let (mut client, inbound) = tokio::io::duplex(64);
        let (outbound, _unread_target) = tokio::io::duplex(1);
        let job = tokio::spawn(relay_tcp(tokio::io::split(inbound), tokio::io::split(outbound), lane.clone()));
        client.write_all(b"0123456789").await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while lane.transferring.load(Ordering::Acquire) != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!lane.cancellation().is_cancelled());
        assert!(
            tokio::time::timeout(Duration::from_secs(6), job)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(lane.cancellation().is_cancelled());
        assert_eq!(lane.transferring.load(Ordering::Acquire), 0);
        stop.cancel();
        monitor.await.unwrap();
    }

    #[tokio::test]
    async fn acknowledged_bytes_survive_reopen_without_a_json_save() {
        let temp = tempfile::tempdir().unwrap();
        let s = spec(Limits::default());
        let book = Book::open(temp.path()).unwrap();
        let lane = Lane::new(&s, book.clone());
        lane.charge(13, true, false).await.unwrap();
        lane.charge(17, false, true).await.unwrap();
        assert!(!temp.path().join("traffic.json").exists());
        drop(lane);
        drop(book);
        // A stale compatibility snapshot must never replace the committed rows.
        std::fs::write(temp.path().join("traffic.json"), b"{}").unwrap();
        let book = Book::open(temp.path()).unwrap();
        let traffic = &book.snapshot()[&s.id];
        assert_eq!((traffic.upload, traffic.download), (13, 17));
        assert_eq!((traffic.total_upload, traffic.total_download), (13, 17));
    }

    #[test]
    fn legacy_import_and_marker_are_atomic() {
        let temp = tempfile::tempdir().unwrap();
        let old = BTreeMap::from([
            (
                "a",
                Traffic {
                    total_upload: 13,
                    ..Default::default()
                },
            ),
            (
                "z",
                Traffic {
                    total_download: 17,
                    ..Default::default()
                },
            ),
        ]);
        std::fs::write(
            temp.path().join("traffic.json"),
            serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();
        let database = Database::open(temp.path().join("traffic.db")).unwrap();
        database.execute_batch("CREATE TABLE traffic(line_id TEXT PRIMARY KEY,body TEXT NOT NULL); CREATE TRIGGER fail_import BEFORE INSERT ON traffic WHEN NEW.line_id='z' BEGIN SELECT RAISE(FAIL,'injected import failure'); END;").unwrap();
        assert!(Book::open(temp.path()).is_err());
        assert_eq!(
            database
                .query_row("SELECT count(*) FROM traffic", [], |row| row
                    .get::<_, u64>(0))
                .unwrap(),
            0
        );
        database.execute_batch("DROP TRIGGER fail_import;").unwrap();
        let book = Book::open(temp.path()).unwrap();
        assert_eq!(book.snapshot()["a"].total_upload, 13);
        assert_eq!(book.snapshot()["z"].total_download, 17);
        drop(book);
        std::fs::write(temp.path().join("traffic.json"), b"{}").unwrap();
        let book = Book::open(temp.path()).unwrap();
        assert_eq!(book.snapshot()["a"].total_upload, 13);
    }

    #[tokio::test]
    async fn failed_ledger_flush_keeps_live_forwarding_reports_error_and_recovers_all_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let s = spec(Limits::default());
        let book = Book::open(temp.path()).unwrap();
        let lane = Lane::new(&s, book.clone());
        lane.charge(7, true, false).await.unwrap();
        book.flush().unwrap();
        let database = Database::open(temp.path().join("traffic.db")).unwrap();
        database.execute_batch("CREATE TRIGGER fail_write BEFORE UPDATE ON traffic BEGIN SELECT RAISE(FAIL,'injected storage failure'); END;").unwrap();
        let (mut client, inbound) = tokio::io::duplex(64);
        let (outbound, mut target) = tokio::io::duplex(64);
        let job = tokio::spawn(relay_tcp(tokio::io::split(inbound), tokio::io::split(outbound), lane.clone()));
        client.write_all(b"still-forwarding").await.unwrap();
        client.shutdown().await.unwrap();
        let mut received = [0; 16];
        tokio::time::timeout(Duration::from_secs(1), target.read_exact(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&received, b"still-forwarding");
        target.shutdown().await.unwrap();
        job.await.unwrap().unwrap();
        // Flush fails and surfaces through check_ledger/flush, while live traffic stays online.
        assert!(book.flush().is_err());
        assert!(book.check_ledger().is_err());
        assert!(lane.available());
        assert_eq!(book.snapshot()[&s.id].total_upload, 23);
        database.execute_batch("DROP TRIGGER fail_write;").unwrap();
        drop(database);
        book.flush().unwrap();
        assert!(book.check_ledger().is_ok());
        assert_eq!(lane.charge(3, false, true).await.unwrap(), 3);
        drop(lane);
        drop(book);
        let book = Book::open(temp.path()).unwrap();
        assert_eq!(book.snapshot()[&s.id].total_upload, 23);
        assert_eq!(book.snapshot()[&s.id].total_download, 3);
    }

    #[tokio::test]
    async fn high_bandwidth_rate_limit_exceeds_old_131mbps_timer_ceiling_accurately() {
        let temp = tempfile::tempdir().unwrap();
        let book = Book::open(temp.path()).unwrap();
        let lane = Lane::new(
            &spec(Limits {
                download_mbps: Some(500.0), // 500 Mbps = 62.5 MB/s
                ..Default::default()
            }),
            book,
        );
        let started = Instant::now();
        for _ in 0..400 {
            lane.charge(65_536, false, false).await.unwrap();
        }
        let elapsed = started.elapsed().as_secs_f64();
        let mbps = (400.0 * 65_536.0 * 8.0) / elapsed / 1e6;
        assert!(
            (380.0..=560.0).contains(&mbps),
            "500 Mbps 本地限速不准确: {mbps:.1} Mbps ({elapsed:.3}s)"
        );
    }
    #[tokio::test]
    async fn udp_is_never_partially_forwarded_and_new_month_resets_only_period_usage() {
        let temp = tempfile::tempdir().unwrap();
        let book = Book::open(temp.path()).unwrap();
        let s = spec(Limits {
            monthly_gib: Some(10.0 / 1073741824.0),
            ..Default::default()
        });
        let lane = Lane::new(&s, book.clone());
        assert!(lane.charge(11, true, true).await.is_err());
        assert_eq!(book.snapshot()[&s.id].total_upload, 0);
        lane.charge(10, true, true).await.unwrap();
        assert!(lane.available_at(now() + 32 * 86400));
        assert_eq!(book.snapshot()[&s.id].upload, 0);
        assert_eq!(book.snapshot()[&s.id].total_upload, 10);
        assert!(!lane.available(), "revisiting the spent period must not reopen the quota");
    }

    #[tokio::test]
    async fn concurrent_directions_cannot_overspend_one_quota() {
        let temp = tempfile::tempdir().unwrap();
        let book = Book::open(temp.path()).unwrap();
        let s = spec(Limits {
            monthly_gib: Some(100.0 / 1073741824.0),
            ..Default::default()
        });
        let lane = Lane::new(&s, book.clone());
        let mut jobs = JoinSet::new();
        for i in 0..20 {
            let lane = lane.clone();
            jobs.spawn(async move { lane.charge(23, i % 2 == 0, false).await.unwrap_or(0) });
        }
        let mut charged = 0;
        while let Some(n) = jobs.join_next().await {
            charged += n.unwrap();
        }
        assert_eq!(charged, 100);
        let t = &book.snapshot()[&s.id];
        assert_eq!(t.upload + t.download, 100);
        // This assertion compares exact directional statistics at a confirmed checkpoint.
        // The abrupt-restart test above checks the separate hard bound before that checkpoint.
        book.flush().unwrap();
        let reopened = Book::open(temp.path()).unwrap();
        let durable = &reopened.snapshot()[&s.id];
        assert_eq!(durable.upload + durable.download, 100);
        assert_eq!(durable.total_upload + durable.total_download, 100);
    }

    #[tokio::test]
    async fn disabling_closes_idle_connections_and_reopening_uses_new_token() {
        let temp = tempfile::tempdir().unwrap();
        let mut s = spec(Limits::default());
        let lane = Lane::new(&s, Book::open(temp.path()).unwrap());
        let old = lane.cancellation();
        let (mut client, inbound) = tokio::io::duplex(64);
        let (outbound, mut server) = tokio::io::duplex(64);
        let job = tokio::spawn(relay_tcp(tokio::io::split(inbound), tokio::io::split(outbound), lane.clone()));
        tokio::task::yield_now().await;
        s.enabled = false;
        lane.update(&s);
        assert!(old.is_cancelled());
        assert!(
            tokio::time::timeout(Duration::from_secs(1), job)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
        s.enabled = true;
        lane.update(&s);
        assert!(!lane.cancellation().is_cancelled());
        assert!(old.is_cancelled());
    }

    #[tokio::test]
    async fn expiry_is_enforced_without_client_traffic_or_panel_heartbeat() {
        let temp = tempfile::tempdir().unwrap();
        let mut s = spec(Limits::default());
        s.lease = Some(LeasePolicy {
            cycle_anchor: now() - 1,
            expires_at: now() + 1,
            ..Default::default()
        });
        let lane = Lane::new(&s, Book::open(temp.path()).unwrap());
        let token = lane.cancellation();
        let stop = CancellationToken::new();
        let monitor = tokio::spawn(lane.clone().supervise(stop.clone()));
        tokio::time::timeout(Duration::from_secs(3), token.cancelled())
            .await
            .unwrap();
        assert!(!lane.available());
        stop.cancel();
        monitor.await.unwrap();
    }

    #[tokio::test]
    async fn permanent_lease_keeps_quota_and_manual_disable() {
        let temp = tempfile::tempdir().unwrap();
        let mut s = spec(Limits {
            monthly_gib: Some(10.0 / 1073741824.0),
            ..Default::default()
        });
        s.lease = Some(LeasePolicy {
            cycle_anchor: now() - 1,
            expires_at: 0,
            ..Default::default()
        });
        let lane = Lane::new(&s, Book::open(temp.path()).unwrap());
        assert!(lane.available_at(now() + 400 * 86400));
        assert_eq!(lane.charge(10, true, false).await.unwrap(), 10);
        assert!(!lane.available());
        s.enabled = false;
        s.limits.monthly_gib = Some(20.0 / 1073741824.0);
        lane.update(&s);
        assert!(!lane.available());
        s.enabled = true;
        lane.update(&s);
        assert!(lane.available());
    }

    #[test]
    fn rental_cycle_resets_period_usage_and_keeps_lifetime_bytes() {
        let date = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp() as u64;
        let temp = tempfile::tempdir().unwrap();
        let mut s = spec(Limits::default());
        s.lease = Some(LeasePolicy {
            cycle_anchor: date("2028-01-31T23:30:00+08:00"),
            expires_at: date("2028-04-30T23:30:00+08:00"),
            ..Default::default()
        });
        let book = Book::open(temp.path()).unwrap();
        let lane = Lane::new(&s, book.clone());
        assert!(lane.available_at(date("2028-02-29T23:29:59+08:00")));
        {
            let mut state = book.ledger.lock().unwrap();
            let t = state.items.get_mut(&s.id).unwrap();
            t.upload = 20;
            t.total_upload = 20;
        }
        assert!(lane.available_at(date("2028-02-29T23:30:00+08:00")));
        let t = &book.snapshot()[&s.id];
        assert_eq!((t.upload, t.total_upload), (0, 20));
        assert_eq!(t.cycle_end, date("2028-03-31T23:30:00+08:00"));
        assert!(!lane.available_at(date("2028-04-30T23:30:00+08:00")));
        s.lease = Some(LeasePolicy::default());
        lane.update(&s);
        assert!(!lane.available());
    }

    #[tokio::test]
    async fn first_use_lease_activates_on_first_payload_persists_offline_and_enforces_expiry() {
        let temp = tempfile::tempdir().unwrap();
        let mut s = spec(Limits {
            monthly_gib: Some(100.0 / 1073741824.0),
            ..Default::default()
        });
        s.lease = Some(LeasePolicy {
            cycle_anchor: 0,
            expires_at: 0,
            pending_days: 7,
            pending_months: 0,
            activation_nonce: 42,
        });
        let book = Book::open(temp.path()).unwrap();
        let lane = Lane::new(&s, book.clone());
        assert!(lane.available());
        assert_eq!(book.snapshot()[&s.id].activated_at, 0);

        assert_eq!(lane.charge(16, true, false).await.unwrap(), 16);
        let snap = book.snapshot()[&s.id].clone();
        assert_eq!(snap.activated_nonce, 42);
        assert!(snap.activated_at > 0);
        assert_eq!(snap.cycle_start, snap.activated_at);
        assert_eq!(snap.cycle_end, crate::rental::add_months(snap.activated_at, 1).unwrap());
        assert!(lane.available_at(snap.activated_at + 7 * 86400 - 1));
        assert!(!lane.available_at(snap.activated_at + 7 * 86400));

        book.finish().unwrap();
        let reopened = Book::open(temp.path()).unwrap();
        let lane2 = Lane::new(&s, reopened.clone());
        let snap2 = reopened.snapshot()[&s.id].clone();
        assert_eq!(snap2.activated_nonce, 42);
        assert_eq!(snap2.activated_at, snap.activated_at);
        assert!(!lane2.available_at(snap.activated_at + 7 * 86400));
    }

    #[test]
    fn heartbeat_advertises_supported_entry_features() {
        let system = assemble_system_metrics(None, 0, 0, None, None, None, Default::default(), serde_json::Value::Null);
        assert_eq!(system["ws_inbound_version"], 1);
        assert_eq!(system["client_ip_limit_version"], 2);
        assert_eq!(system["quota_cycle_version"], 1);
    }

    #[test]
    fn metric_rates_are_unknown_initially_and_after_counter_reset() {
        let old = SystemSample {
            at: Instant::now(),
            cpu: Some((100, 20)),
            rx: 100,
            tx: 200,
        };
        let next = SystemSample {
            at: old.at + Duration::from_secs(2),
            cpu: Some((200, 60)),
            rx: 300,
            tx: 600,
        };
        assert_eq!(metric_rates(None, &old), (None, None, None));
        assert_eq!(
            metric_rates(Some(&old), &next),
            (Some(60.0), Some(100.0), Some(200.0))
        );
        let reset = SystemSample {
            at: next.at + Duration::from_secs(1),
            cpu: Some((10, 2)),
            rx: 1,
            tx: 1,
        };
        assert_eq!(metric_rates(Some(&next), &reset), (None, None, None));
    }

    #[tokio::test]
    async fn metered_tcp_routes_authenticated_reconnects_to_the_main_backend() {
        async fn dial_meter(meter_port: u16, line_id: &str, pass: &str) -> io::Result<TcpStream> {
            let mut m = TcpStream::connect(("127.0.0.1", meter_port)).await?;
            m.write_all(&[5, 1, 2]).await?;
            let mut reply = [0u8; 2];
            m.read_exact(&mut reply).await?;
            let mut auth = vec![1, line_id.len() as u8];
            auth.extend_from_slice(line_id.as_bytes());
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass.as_bytes());
            m.write_all(&auth).await?;
            m.read_exact(&mut reply).await?;
            m.write_all(&[5, 1, 0, 1, 1, 1, 1, 1, 0, 80]).await?;
            let mut bound = [0u8; 10];
            m.read_exact(&mut bound).await?;
            if bound[1] != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(m)
        }

        async fn spawn_egress(line_id: String, pass: String) -> (u16, JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let task = tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    let (line_id, pass) = (line_id.clone(), pass.clone());
                    tokio::spawn(async move {
                        let mut g = [0u8; 3];
                        if s.read_exact(&mut g).await.is_err() { return; }
                        let _ = s.write_all(&[5, 2]).await;
                        let mut head = [0u8; 2];
                        if s.read_exact(&mut head).await.is_err() { return; }
                        let mut u = vec![0u8; head[1] as usize];
                        if s.read_exact(&mut u).await.is_err() { return; }
                        let Ok(plen) = s.read_u8().await else { return };
                        let mut p = vec![0u8; plen as usize];
                        if s.read_exact(&mut p).await.is_err() { return; }
                        if u != line_id.as_bytes() || p != pass.as_bytes() {
                            let _ = s.write_all(&[1, 1]).await;
                            return;
                        }
                        let _ = s.write_all(&[1, 0]).await;
                        let mut req = [0u8; 10];
                        if s.read_exact(&mut req).await.is_err() { return; }
                        let _ = s.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 1]).await;
                        let mut buf = [0u8; 64];
                        while let Ok(n) = s.read(&mut buf).await {
                            if n == 0 || s.write_all(&buf[..n]).await.is_err() { break; }
                        }
                    });
                }
            });
            (port, task)
        }

        let dir = tempfile::tempdir().unwrap();
        let book = Book::open(dir.path()).unwrap();
        let mut s = spec(Limits::default());
        s.listen = "127.0.0.1".into();
        s.proxy_protocol = true;
        s.access_policy.policy.max_client_ips = Some(1);
        let pub_probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        s.port = pub_probe.local_addr().unwrap().port();
        drop(pub_probe);
        let meter_probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let meter_port = meter_probe.local_addr().unwrap().port();
        let probe_meter = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let probe_port = probe_meter.local_addr().unwrap().port();
        let core_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let probe_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        s.backend = core_listener.local_addr().unwrap().port();
        s.probe_backend = Some(probe_listener.local_addr().unwrap().port());
        let (egress_port, egress_task) = spawn_egress(s.id.clone(), "msecret".into()).await;
        s.meter = Some(crate::meter::Spec { port: meter_port, probe_port: Some(probe_port), backend: egress_port, password: "msecret".into() });
        drop((meter_probe, probe_meter));
        let line_id = s.id.clone();
        let main_accepts = Arc::new(AtomicUsize::new(0));
        let accepted = main_accepts.clone();
        let core_task = tokio::spawn(async move {
            loop {
                let (mut c, meter_port) = tokio::select! {
                    result = core_listener.accept() => {
                        accepted.fetch_add(1, Ordering::Relaxed);
                        (result.unwrap().0, meter_port)
                    }
                    result = probe_listener.accept() => (result.unwrap().0, probe_port),
                };
                let line_id = line_id.clone();
                tokio::spawn(async move {
                    let mut tag = [0u8; 5];
                    if c.read_exact(&mut tag).await.is_err() { return; }
                    if &tag != b"VALID" {
                        // Simulate REALITY cover-site fallback without touching the meter.
                        let _ = c.write_all(b"COVER").await;
                        let mut sink = [0u8; 32];
                        while c.read(&mut sink).await.is_ok_and(|n| n > 0) {}
                        return;
                    }
                    let Ok(mut m) = dial_meter(meter_port, &line_id, "msecret").await else { return };
                    let _ = tokio::io::copy_bidirectional(&mut c, &mut m).await;
                });
            }
        });

        let mut gw = Gateway::start(vec![s.clone()], book.clone(), dir.path().into()).await.unwrap();
        let open_pp = |ip: &str| {
            let port = s.port;
            let ip = ip.to_owned();
            async move {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                let fam = if ip.contains(':') && !ip.starts_with("::ffff:") { "TCP6" } else { "TCP4" };
                let clean = ip.strip_prefix("::ffff:").unwrap_or(&ip);
                stream.write_all(format!("PROXY {fam} {clean} {clean} 40000 {port}\r\n").as_bytes()).await.unwrap();
                stream
            }
        };

        tokio::time::timeout(HANDSHAKE_WINDOW + Duration::from_secs(4), async {
            let mut scanner = open_pp("198.51.100.99").await;
            scanner.write_all(b"PROBE").await.unwrap();
            let mut cover = [0u8; 5];
            scanner.read_exact(&mut cover).await.unwrap();
            assert_eq!(&cover, b"COVER");
            assert_eq!(book.snapshot()[&s.id].client_ip_count, 0);

            // Interleave scanner traffic and valid VLESS client handshake concurrently.
            let mut friend = open_pp("203.0.113.10").await;
            let (_, _) = tokio::join!(
                scanner.write_all(b"NOISE"),
                friend.write_all(b"VALIDping"),
            );
            let mut pong = [0u8; 4];
            friend.read_exact(&mut pong).await.unwrap();
            assert_eq!(&pong, b"ping");
            let row = &book.snapshot()[&s.id];
            assert_eq!(row.client_ip_count, 1);
            assert_eq!(row.client_ips[0].ip, "203.0.113.10");
            assert_eq!(main_accepts.load(Ordering::Relaxed), 0);
            let mut main = open_pp("203.0.113.10").await;
            main.write_all(b"VALIDmain").await.unwrap();
            main.read_exact(&mut pong).await.unwrap();
            assert_eq!(&pong, b"main");
            assert_eq!(main_accepts.load(Ordering::Relaxed), 1);

            // Unverified scanner session was evicted once the slot filled; extra IP is rejected.
            assert_eq!(scanner.read(&mut [0u8; 1]).await.unwrap_or(0), 0);
            let mut extra = open_pp("203.0.113.20").await;
            let _ = extra.write_all(b"VALIDtest").await;
            assert_eq!(extra.read(&mut [0u8; 1]).await.unwrap_or(0), 0);

            // Original authenticated friend keeps working smoothly.
            friend.write_all(b"keep").await.unwrap();
            friend.read_exact(&mut pong).await.unwrap();
            assert_eq!(&pong, b"keep");
        }).await.unwrap();
        gw.close().await;
        core_task.abort();
        egress_task.abort();
    }
}
