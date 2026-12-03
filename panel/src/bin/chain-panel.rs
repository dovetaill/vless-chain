use anyhow::{Context, Result};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use chain_panel::{compiler::*, model::*, runtime::*};
use chain_panel::client_routing::country::{self, CountriesConfig, CountriesStore};
use chain_panel::client_routing::{modules::{self, RoutingModule}, sync as routing_sync};
use routing_sync::{Settings as RoutingSettings, SyncPlan, SyncReport, SyncStatus};
use chain_panel::security::{Actor, Role, Session, digest, equal};
use chain_panel::traffic_sync::{self, Heartbeat, Incoming, Page};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

macro_rules! ensure {
    ($condition:expr $(,)?) => {
        if !($condition) {
            return Err(anyhow::anyhow!(concat!("Condition failed: `", stringify!($condition), "`")).into());
        }
    };
    ($condition:expr, $($message:tt)+) => {
        if !($condition) {
            return Err(anyhow::anyhow!($($message)+).into());
        }
    };
}

#[path = "../delivery_api.rs"]
mod delivery_api;
#[path = "../routing_api.rs"]
mod routing_api;
#[path = "../rental_api.rs"]
mod rental_api;
#[path = "../plans_api.rs"]
mod plans_api;
#[path = "../rental_public.rs"]
mod rental_public;
#[path = "../security_api.rs"]
mod security_api;
#[path = "../fleet_api.rs"]
mod fleet_api;
#[path = "../monitor_api.rs"]
mod monitor_api;
#[path = "../diagnostics_api.rs"]
mod diagnostics_api;
#[path = "../sharing_api.rs"]
mod sharing_api;

struct Store {
    conn: Connection,
    doc: Document,
    compiled: SnapshotCache,
}
#[derive(Default)]
struct SnapshotCache {
    configs: std::cell::OnceCell<Result<BTreeMap<String, Value>, String>>,
    // A document edit invalidates compiled node configs independently of the last valid YAML.
    countries: CountriesStore,
}
fn open_panel_database(path: &std::path::Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA busy_timeout=5000;
         CREATE TABLE IF NOT EXISTS state(id INTEGER PRIMARY KEY,body TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS client_routing_state(key TEXT PRIMARY KEY, body TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS subscription_runtime(id TEXT PRIMARY KEY,body TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS resource_ledgers(customer INTEGER NOT NULL,pool_id TEXT NOT NULL,body TEXT NOT NULL,PRIMARY KEY(customer,pool_id));
         CREATE TABLE IF NOT EXISTS operator_audit_log(seq INTEGER PRIMARY KEY AUTOINCREMENT,body TEXT NOT NULL);
         DROP TRIGGER IF EXISTS state_preserve_operations_insert;
         DROP TRIGGER IF EXISTS state_preserve_operations_update;",
    )?;
    let tx = conn.unchecked_transaction()?;
    for (key, body) in [
        ("settings", serde_json::to_string(&RoutingSettings::default())?),
        ("sync_status", serde_json::to_string(&SyncStatus::default())?),
        ("modules", serde_json::to_string(&modules::presets())?),
        ("profiles", serde_json::to_string(&chain_panel::client_routing::compiler::preset_profiles())?),
    ] {
        tx.execute("INSERT INTO client_routing_state(key,body) VALUES(?1,?2) ON CONFLICT(key) DO NOTHING", (key, body))?;
    }
    tx.commit()?;
    Ok(conn)
}
fn write_subscription_runtime(conn: &Connection, sub: &Subscription) -> Result<()> {
    conn.execute("INSERT INTO subscription_runtime(id,body) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET body=excluded.body WHERE body<>excluded.body",
        (&sub.id, json!({"clients":sub.clients,"rejected":sub.rejected}).to_string()))?;
    Ok(())
}
fn write_ledger(conn: &Connection, customer: bool, id: &str, ledger: &chain_panel::resources::Ledger) -> Result<()> {
    conn.execute("INSERT INTO resource_ledgers(customer,pool_id,body) VALUES(?1,?2,?3) ON CONFLICT(customer,pool_id) DO UPDATE SET body=excluded.body WHERE body<>excluded.body",
        (customer, id, serde_json::to_string(ledger)?))?;
    Ok(())
}
fn write_state(conn: &Connection, doc: &mut Document) -> Result<()> {
    let runtime: Vec<_> = doc.subscriptions.iter_mut().map(|s| (std::mem::take(&mut s.clients), std::mem::take(&mut s.rejected))).collect();
    let ledgers = std::mem::take(&mut doc.resources.ledgers);
    let customer_ledgers = std::mem::take(&mut doc.customer_ledgers);
    let audit = std::mem::take(&mut doc.operator_audit);
    let body = serde_json::to_string(doc);
    for (sub, (clients, rejected)) in doc.subscriptions.iter_mut().zip(runtime) {
        (sub.clients, sub.rejected) = (clients, rejected);
    }
    (doc.resources.ledgers, doc.customer_ledgers, doc.operator_audit) = (ledgers, customer_ledgers, audit);
    conn.execute("INSERT INTO state(id,body) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET body=excluded.body", [body?])?;
    Ok(())
}
fn insert_operator_audit(conn: &Connection, audit: &OperatorAudit) -> Result<()> {
    conn.execute("INSERT INTO operator_audit_log(body) VALUES(?1)", [serde_json::to_string(audit)?])?;
    Ok(())
}
fn load_document(conn: &Connection) -> Result<Document> {
    let tx = conn.unchecked_transaction()?;
    let body: Option<String> = tx.query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0)).optional()?;
    let mut doc: Document = body.map(|body| serde_json::from_str(&body)).transpose()?.unwrap_or_default();
    let subscriptions = doc.subscriptions.iter().any(|s| !s.clients.is_empty() || !s.rejected.is_empty());
    let ledgers = !doc.resources.ledgers.is_empty() || !doc.customer_ledgers.is_empty();
    if subscriptions && !tx.query_row("SELECT EXISTS(SELECT 1 FROM subscription_runtime)", [], |r| r.get::<_, bool>(0))? {
        for sub in &doc.subscriptions { write_subscription_runtime(&tx, sub)?; }
    }
    if ledgers && !tx.query_row("SELECT EXISTS(SELECT 1 FROM resource_ledgers)", [], |r| r.get::<_, bool>(0))? {
        for (customer, entries) in [(false, &doc.resources.ledgers), (true, &doc.customer_ledgers)] {
            for (key, ledger) in entries { write_ledger(&tx, customer, key, ledger)?; }
        }
    }
    if !doc.operator_audit.is_empty() && !tx.query_row("SELECT EXISTS(SELECT 1 FROM operator_audit_log)", [], |r| r.get::<_, bool>(0))? {
        for audit in &doc.operator_audit[doc.operator_audit.len().saturating_sub(MAX_OPERATOR_AUDIT)..] {
            insert_operator_audit(&tx, audit)?;
        }
    }
    if subscriptions || ledgers || !doc.operator_audit.is_empty() { write_state(&tx, &mut doc)?; }
    {
        #[derive(Deserialize)]
        struct SubscriptionRuntime { clients: Vec<SubscriptionClient>, rejected: Vec<SubscriptionRejection> }
        let mut stmt = tx.prepare("SELECT body FROM subscription_runtime WHERE id=?1")?;
        for sub in &mut doc.subscriptions {
            sub.clients.clear();
            sub.rejected.clear();
            if let Some(body) = stmt.query_row([&sub.id], |r| r.get::<_, String>(0)).optional()? {
                let runtime: SubscriptionRuntime = serde_json::from_str(&body)?;
                sub.clients = runtime.clients;
                sub.rejected = runtime.rejected;
                let old_clients = sub.clients.clone();
                delivery_api::normalize_bindings(sub);
                if sub.clients != old_clients { write_subscription_runtime(&tx, sub)?; }
            }
        }
        doc.resources.ledgers.clear();
        doc.customer_ledgers.clear();
        let mut stmt = tx.prepare("SELECT customer,pool_id,body FROM resource_ledgers")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let entries = if row.get::<_, bool>(0)? { &mut doc.customer_ledgers } else { &mut doc.resources.ledgers };
            entries.insert(row.get(1)?, serde_json::from_str(&row.get::<_, String>(2)?)?);
        }
        doc.operator_audit.clear();
        let mut stmt = tx.prepare("SELECT body FROM operator_audit_log ORDER BY seq")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            doc.operator_audit.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
        }
    }
    tx.commit()?;
    Ok(doc)
}
impl Store {
    fn save(&mut self) -> Result<()> {
        Self::save_document(&self.conn, &mut self.doc)?;
        self.compiled.configs.take();
        Ok(())
    }
    fn save_document(conn: &Connection, doc: &mut Document) -> Result<()> {
        let tx = conn.unchecked_transaction()?;
        write_state(&tx, doc)?;
        let ids: Vec<_> = doc.subscriptions.iter().map(|s| &s.id).collect();
        tx.execute("DELETE FROM subscription_runtime WHERE id NOT IN (SELECT value FROM json_each(?1))", [serde_json::to_string(&ids)?])?;
        for sub in &doc.subscriptions { write_subscription_runtime(&tx, sub)?; }
        for (customer, entries) in [(false, &doc.resources.ledgers), (true, &doc.customer_ledgers)] {
            let keys: Vec<_> = entries.keys().collect();
            tx.execute("DELETE FROM resource_ledgers WHERE customer=?1 AND pool_id NOT IN (SELECT value FROM json_each(?2))",
                (customer, serde_json::to_string(&keys)?))?;
            for (key, ledger) in entries { write_ledger(&tx, customer, key, ledger)?; }
        }
        tx.commit()?;
        Ok(())
    }
    fn commit(&mut self, mut doc: Document) -> Result<()> {
        Self::save_document(&self.conn, &mut doc).context(StatusCode::INTERNAL_SERVER_ERROR)?;
        self.doc = doc;
        self.compiled.configs.take();
        Ok(())
    }
}
#[derive(Clone)]
struct App {
    traffic_uploads: Arc<Mutex<BTreeMap<String, Incoming>>>,
    diagnostics: Arc<diagnostics_api::Broker>,
    store: Arc<Mutex<Store>>,
    sessions: Arc<Mutex<HashMap<String, Session>>>,
    tickets: Arc<Mutex<HashMap<String, (u64, String)>>>,
    admin_hash: Arc<Mutex<String>>,
    token_file: PathBuf,
    auth: Arc<chain_panel::security::AuthState>,
    secure_cookie: bool,
    xray: PathBuf,
    probe_lock: Arc<tokio::sync::Mutex<()>>,
    apply_timeout: u64,
    local_agent: Arc<tokio::sync::Mutex<chain_panel::local_agent::LocalAgent>>,
    local_url: String,
}
impl App {
    fn countries_path(&self) -> PathBuf {
        self.token_file.parent().unwrap().join("client-routing/countries.yaml")
    }
}
#[derive(Debug)]
struct ApiError(StatusCode, String);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}
impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self::from_error(e, StatusCode::BAD_REQUEST)
    }
}
impl ApiError {
    fn from_error(e: anyhow::Error, default: StatusCode) -> Self {
        Self(e.downcast_ref::<StatusCode>().copied().unwrap_or(default), format!("{e:#}"))
    }
}
macro_rules! api_from {($($t:ty),* $(,)?)=>{$(impl From<$t> for ApiError {fn from(e:$t)->Self {anyhow::Error::from(e).into()}})*};}
api_from!(
    serde_json::Error,
    serde_yaml_ng::Error,
    url::ParseError,
    std::io::Error
);
type ApiResult<T> = std::result::Result<T, ApiError>;
fn error(status: StatusCode, s: &str) -> ApiError {
    ApiError(status, s.into())
}

fn client_ip(headers: &HeaderMap, peer: Option<std::net::IpAddr>) -> std::net::IpAddr {
    let peer = peer.unwrap_or(std::net::Ipv4Addr::UNSPECIFIED.into()).to_canonical();
    let source = if peer.is_loopback() {
        let forwarded = match headers.get("x-real-ip") {
            Some(value) => value.to_str().ok(),
            None => headers.get_all("x-forwarded-for").iter().last()
                .and_then(|v| v.to_str().ok()).and_then(|v| v.rsplit(',').next()),
        };
        forwarded.and_then(|v| v.trim().parse().ok()).unwrap_or(peer)
    } else {
        peer
    };
    chain_panel::rules::normalize_client_ip(source)
}

fn client_ip_from_request(request: &Request) -> std::net::IpAddr {
    let peer = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip());
    client_ip(request.headers(), peer)
}

fn origin_matches(origin: &str, headers: &HeaderMap, loopback_proxy: bool) -> bool {
    let Ok(origin_url) = url::Url::parse(origin) else {
        return false;
    };
    if !matches!(origin_url.scheme(), "http" | "https") {
        return false;
    }
    let Some(origin_host) = origin_url.host_str() else {
        return false;
    };
    let origin_port = origin_url.port_or_known_default();
    let matches_header = |raw: &str| -> bool {
        let candidate = raw.split(',').next().unwrap_or("").trim();
        if candidate.is_empty() {
            return false;
        }
        url::Url::parse(&format!("{}://{candidate}", origin_url.scheme()))
            .ok()
            .is_some_and(|u| {
                u.host_str() == Some(origin_host) && u.port_or_known_default() == origin_port
            })
    };
    let host = headers.get("host").and_then(|v| v.to_str().ok()).unwrap_or("");
    if matches_header(host) {
        return true;
    }
    if loopback_proxy
        && let Some(forwarded) = headers.get("x-forwarded-host").and_then(|v| v.to_str().ok())
    {
        return matches_header(forwarded);
    }
    false
}

async fn guard(State(app): State<App>, mut request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    let mut audit = None;
    let agent = path.starts_with("/api/agent/");
    if path.starts_with("/api/") && !agent {
        let non_get = request.method() != axum::http::Method::GET;
        if non_get {
            if request
                .headers()
                .get("x-chain-request")
                .and_then(|v| v.to_str().ok())
                != Some("1")
            {
                return error(StatusCode::FORBIDDEN, "请求缺少来源标识").into_response();
            }
            if let Some(origin) = request
                .headers()
                .get("origin")
                .and_then(|v| v.to_str().ok())
            {
                let loopback = request
                    .extensions()
                    .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                    .is_some_and(|c| c.0.ip().to_canonical().is_loopback());
                if !origin_matches(origin, request.headers(), loopback) {
                    return error(StatusCode::FORBIDDEN, "请求来源与控制台不匹配").into_response();
                }
            }
        }
        if !matches!(
            path.as_str(),
            "/api/login"
                | "/api/auth/options"
                | "/api/auth/passkey/start"
                | "/api/auth/passkey/finish"
                | "/api/public/lookup"
                | "/api/federation/pair"
                | "/api/federation/login"
        ) {
            let bearer = request
                .headers()
                .get("authorization")
                .and_then(|h| h.to_str().ok())
                .and_then(|h| h.strip_prefix("Bearer "));
            let at = now();
            let mut automation_actor = None;
            let mut machine_ok = false;
            if let Some(raw_token) = bearer {
                let token_hash = digest(raw_token);
                let mut s = app.store.lock().unwrap();
                if !s.doc.fleet.controller_hash.is_empty()
                    && equal(&token_hash, &s.doc.fleet.controller_hash)
                    && chain_panel::management::machine_route(request.method().as_str(), &path)
                {
                    machine_ok = true;
                } else if let Some(idx) = s
                    .doc
                    .automation_tokens
                    .iter()
                    .position(|t| !t.token_hash.is_empty() && equal(&token_hash, &t.token_hash))
                {
                    let tok = &s.doc.automation_tokens[idx];
                    if !tok.active(at) {
                        return error(StatusCode::UNAUTHORIZED, "API 令牌已过期或已吊销").into_response();
                    }
                    if !tok.allows(request.method().as_str(), &path, at) {
                        return error(StatusCode::FORBIDDEN, "当前 API 令牌作用域无权访问此接口").into_response();
                    }
                    let actor = tok.actor();
                    let scopes = tok.scopes.clone();
                    if at.saturating_sub(tok.last_used_at) >= 300 && !s.doc.busy() {
                        s.doc.automation_tokens[idx].last_used_at = at;
                        let _ = s.save();
                    }
                    automation_actor = Some((actor, scopes));
                }
            }
            let (actor, record_audit) = if let Some((actor, scopes)) = automation_actor {
                request.extensions_mut().insert(chain_panel::security::AutomationScopes(scopes));
                (actor, non_get)
            } else if machine_ok {
                (
                    Actor {
                        id: "controller".into(),
                        name: "已授权总控".into(),
                        role: Role::Admin,
                    },
                    false,
                )
            } else {
                let token = cookie(request.headers());
                let hash = digest(&token);
                let session = app.sessions.lock().unwrap().get(&hash).cloned();
                let session_actor = session.and_then(|session| {
                    let store = app.store.lock().unwrap();
                    session.actor(
                        &store.doc.operator_members,
                        &store.doc.fleet.controller_hash,
                        at,
                    )
                });
                let Some(actor) = session_actor else {
                    return error(StatusCode::UNAUTHORIZED, "请先登录").into_response();
                };
                if !actor.role.allows(request.method().as_str(), &path) {
                    return error(StatusCode::FORBIDDEN, "当前成员无权执行此操作").into_response();
                }
                (actor, non_get)
            };
            if record_audit {
                let slot = AuditContext::default();
                request.extensions_mut().insert(slot.clone());
                audit = Some((actor.clone(), request.method().as_str().to_string(), path.clone(), slot));
            }
            request.extensions_mut().insert(actor);
        }
    }
    let mut response = next.run(request).await;
    if let Some((actor, method, path, slot)) = audit {
        if let Err(e) = record_operator_audit(
            &app,
            actor,
            method,
            path,
            slot.0.lock().unwrap().clone(),
            response.status().as_u16(),
        ) {
            let message = format!("请求已处理（HTTP {}），保存操作审计失败: {e:#}", response.status().as_u16());
            eprintln!("{message}");
            if let Err(log_error) = chain_panel::diagnostics::append(&app.token_file.parent().unwrap().join("diagnostics.log"), &message) {
                eprintln!("写入审计诊断日志失败: {log_error:#}");
            }
            // The action has already run and its response may contain a one-time credential.
            response.headers_mut().insert("x-chain-audit-error", HeaderValue::from_static("Failed to persist operator audit"));
        }
    }
    response.headers_mut().insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    response
        .headers_mut()
        .insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    response.headers_mut().insert("content-security-policy",HeaderValue::from_static("default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"));
    if !(path.starts_with("/ruleset/") && matches!(response.status(), StatusCode::OK | StatusCode::NOT_MODIFIED)) {
        response.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    }
    response
}

#[derive(Clone, Default)]
struct AuditContext(Arc<Mutex<Option<String>>>);

const MAX_OPERATOR_AUDIT: usize = 500;

fn record_operator_audit(
    app: &App,
    actor: Actor,
    method: String,
    path: String,
    target: Option<String>,
    status: u16,
) -> Result<()> {
    let mut store = app.store.lock().unwrap();
    let audit = OperatorAudit {
        id: id(),
        at: now(),
        actor,
        method,
        path,
        target,
        response_status: Some(status),
    };
    let tx = store.conn.transaction()?;
    insert_operator_audit(&tx, &audit)?;
    tx.execute("DELETE FROM operator_audit_log WHERE seq <= (SELECT seq FROM operator_audit_log ORDER BY seq DESC LIMIT 1 OFFSET ?1)", [MAX_OPERATOR_AUDIT])?;
    tx.commit()?;
    store.doc.operator_audit.push(audit);
    let excess = store.doc.operator_audit.len().saturating_sub(MAX_OPERATOR_AUDIT);
    if excess > 0 {
        store.doc.operator_audit.drain(..excess);
    }
    Ok(())
}
fn cookie(headers: &HeaderMap) -> String {
    headers
        .get("cookie")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .split(';')
        .find_map(|p| p.trim().strip_prefix("chain_session="))
        .unwrap_or("")
        .into()
}
#[derive(Deserialize)]
struct Login {
    token: String,
    #[serde(default)]
    code: String,
}
pub(crate) fn queue_login_notice(app: &App, milestone: Option<String>, message: String) {
    let mut queue = app.auth.login_notices.lock().unwrap();
    if queue.len() < 128 {
        queue.push((milestone, message, now()));
    }
}

pub(crate) fn flush_login_notices(app: &App) -> Result<()> {
    let batch: Vec<_> = std::mem::take(&mut *app.auth.login_notices.lock().unwrap());
    if batch.is_empty() {
        return Ok(());
    }
    let mut store = app.store.lock().unwrap();
    if !store.doc.monitoring.channels.login_alert {
        return Ok(());
    }
    let before = store.doc.monitoring.notices.len();
    for (milestone, message, at) in &batch {
        if let Some(key) = milestone {
            store.doc.monitoring.milestone(key.clone(), message.clone(), *at);
        } else {
            store.doc.monitoring.notice(message.clone(), *at);
        }
    }
    if store.doc.monitoring.notices.len() != before {
        if let Err(err) = store.save() {
            app.auth.login_notices.lock().unwrap().splice(0..0, batch);
            return Err(err);
        }
    }
    Ok(())
}

async fn login(
    State(app): State<App>,
    headers: HeaderMap,
    connect: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Json(input): Json<Login>,
) -> ApiResult<Response> {
    let peer_ip = client_ip(&headers, connect.map(|Extension(c)| c.0.ip()));
    let bucket = format!("login:{peer_ip}");
    app.auth.check_rate_limit(&bucket)?;
    let hash = digest(&input.token);
    if !equal(&hash, &app.admin_hash.lock().unwrap()) {
        let member = app.store.lock().unwrap().doc.operator_members.iter()
            .find(|m| m.revoked_at == 0 && m.role != Role::Admin && equal(&hash, &m.token_hash))
            .map(|m| Actor { id: m.id.clone(), name: m.name.clone(), role: m.role });
        if let Some(actor) = member {
            queue_login_notice(
                &app,
                None,
                format!("安全通知：成员「{}」登录后台（来源 IP：{peer_ip}）", actor.name),
            );
            return member_session_response(&app, actor, None);
        }
        let at = now();
        queue_login_notice(
            &app,
            Some(format!("login-fail:{peer_ip}:{}", at / 900)),
            format!("安全提醒：检测到后台登录密钥验证失败（来源 IP：{peer_ip}）"),
        );
        app.auth.record_failure(&bucket);
        tokio::time::sleep(Duration::from_millis(400)).await;
        return Err(error(StatusCode::UNAUTHORIZED, "管理令牌不正确"));
    }
    {
        let mut store = app.store.lock().unwrap();
        let mut next = store.doc.clone();
        if chain_panel::security::second_factor(&mut next.security, &input.code).is_err() {
            drop(store);
            let at = now();
            queue_login_notice(
                &app,
                Some(format!("login-totp-fail:{peer_ip}:{}", at / 900)),
                format!("安全提醒：后台登录二步验证失败（来源 IP：{peer_ip}）"),
            );
            app.auth.record_failure(&bucket);
            return Err(error(StatusCode::UNAUTHORIZED, "动态验证码或恢复码不正确"));
        }
        if next.monitoring.channels.login_alert {
            next.monitoring.notice(
                format!("安全通知：管理员登录后台（来源 IP：{peer_ip}）"),
                now(),
            );
        }
        store.commit(next)?;
    }
    member_session_response(&app, Actor::admin(), None)
}
fn member_session_response(app: &App, actor: Actor, delegated_by: Option<String>) -> ApiResult<Response> {
    let token = secret();
    let secure = app.secure_cookie || delegated_by.is_some();
    {
        let mut sessions = app.sessions.lock().unwrap();
        sessions.retain(|_, session| session.expires > now());
        if sessions.len() >= 100 {
            let oldest = sessions.iter()
                .filter(|(_, s)| actor.role == Role::Admin || s.actor.role != Role::Admin)
                .min_by_key(|(_, s)| s.expires)
                .map(|(k, _)| k.clone())
                .context("成员会话已满，请稍后重试").context(StatusCode::TOO_MANY_REQUESTS)?;
            sessions.remove(&oldest);
        }
        sessions.insert(digest(&token), Session { expires: now() + 28800, actor, delegated_by });
    }
    let mut response = Json(json!({"ok":true})).into_response();
    response.headers_mut().insert(
        "set-cookie",
        HeaderValue::from_str(&format!(
            "chain_session={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age=28800{}",
            if secure { "; Secure" } else { "" }
        ))
        .unwrap(),
    );
    Ok(response)
}
async fn logout(State(app): State<App>, headers: HeaderMap) -> Response {
    app.sessions
        .lock()
        .unwrap()
        .remove(&digest(&cookie(&headers)));
    let mut r = Json(json!({"ok":true})).into_response();
    r.headers_mut().insert(
        "set-cookie",
        HeaderValue::from_static("chain_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"),
    );
    r
}
fn edit<T>(app: &App, f: impl FnOnce(&mut Document) -> Result<T>) -> ApiResult<T> {
    edit_with_connection(app, |doc, _| f(doc))
}
fn edit_with_connection<T>(app: &App, f: impl FnOnce(&mut Document, &Connection) -> Result<T>) -> ApiResult<T> {
    let mut store = app.store.lock().unwrap();
    if store.doc.busy() {
        return Err(error(
            StatusCode::CONFLICT,
            "正在发布或恢复配置，请等待完成",
        ));
    }
    let mut next = store.doc.clone();
    let result = f(&mut next, &store.conn)?;
    store.commit(next)?;
    Ok(result)
}
fn snapshot(store: &Store) -> Value {
    let doc = &store.doc;
    let countries = &store.compiled.countries;
    let cfg = countries.config();
    let compiled = store.compiled.configs.get_or_init(|| compile(doc).map_err(|e| format!("{e:#}")));
    let configs = compiled.as_ref().ok();
    let at = now();
    let nodes:Vec<Value>=doc.nodes.iter().map(|n|json!({"id":n.id,"name":n.name,"host":n.host,"target":n.reality.target,"server_name":n.reality.server_name,
        "seen":n.seen,"online":now().saturating_sub(n.seen)<15,"report":n.report,"desired_revision":n.desired.as_ref().map(|d|&d.revision),
        "country":country::resolve_node(n, cfg)})).collect();
    let externals: Vec<_> = doc.externals.iter().map(|e| {
        let mut view = json!(e);
        view["country"] = json!(country::resolve_external(e, cfg));
        view
    }).collect();
    let exit_groups: Vec<_> = doc.exit_groups.iter().map(|g| {
        let mut view = json!(g);
        view["published"] = json!(doc.applied_exit_groups.contains(g));
        view
    }).collect();
    let lines: Vec<Value> = doc
        .lines
        .iter()
        .map(|l| {
            let mut v = serde_json::to_value(l).unwrap();
            v["country"] = json!(country::resolve_line(l, doc, cfg));
            v["share"] = json!(share(l, doc).ok());
            v["plan_eligible"] = json!(chain_panel::plans::lease(doc, &l.id).is_none());
            let rental = chain_panel::rental::view(doc, l, now());
            for (key, value) in rental.as_object().unwrap() {
                v[key] = value.clone();
            }
            let resources_match = configs
                .as_ref()
                .map(|configs| {
                    l.hops.iter().all(|h| {
                        let node = doc.nodes.iter().find(|n| n.id == h.node_id).unwrap();
                        node.desired.as_ref().map(|d| &d.config) == configs.get(&h.node_id)
                    })
                })
                .unwrap_or(false);
            v["published"] = json!(
                resources_match && doc.applied_lines.iter().any(|old| old == l)
            );
            v
        })
        .collect();
    let jobs: Vec<Value> = doc
        .jobs
        .iter()
        .rev()
        .take(20)
        .map(|j| json!({"id":j.id,"state":j.state,"started":j.started,"events":j.events,"actor":j.actor}))
        .collect();
    let subscriptions: Vec<_> = doc
        .subscriptions
        .iter()
        .map(|s| json!({"id":s.id,"name":s.name,"line_ids":s.line_ids,"created":s.created,
            "external_ids":s.external_ids,"routing_profile_id":s.routing_profile_id,
            "policy":s.policy,"clients":s.clients,"rejected":s.rejected,
            "active_client_count":s.clients.iter().filter(|c| delivery_api::active_client(c, at)).count(),"total_client_count":s.clients.len()}))
        .collect();
    let legacy: Vec<_> = doc.legacy_configs.iter().chain(doc.applied_legacy_configs.iter().filter(|p| !doc.legacy_configs.iter().any(|draft| draft.id == p.id))).map(|p| json!({"id":p.id,"node_id":p.node_id,"name":p.name,"enabled":p.enabled,
        "pending_delete":!doc.legacy_configs.iter().any(|draft| draft.id == p.id),
        "ports":chain_panel::legacy_config::ports(&p.config).unwrap_or_default(),
        "published":doc.applied_legacy_configs.contains(p) && doc.nodes.iter().find(|n| n.id == p.node_id).is_some_and(|n|
            n.report.applied && n.desired.as_ref().is_some_and(|d| d.revision == n.report.revision
                && configs.as_ref().and_then(|c| c.get(&p.node_id)) == Some(&d.config)))})).collect();
    let mut value = json!({"nodes":nodes,"externals":externals,"exit_groups":exit_groups,"lines":lines,"legacy_configs":legacy,"pending_imports":doc.pending_imports,"jobs":jobs,"checks":doc.checks,"busy":doc.busy(),"time":at,"subscriptions":subscriptions,"security":security_api::summary(&doc.security),"alerts":delivery_api::alerts(doc),"customers":doc.customers,"customer_plans":chain_panel::plans::view(doc,at),"payments":doc.payments,"rental_orders":doc.rental_orders,"payment_adjustments":doc.payment_adjustments,"renewal_contact":doc.renewal_contact,"resources":doc.resources.resources});
    if let Err(error) = compiled { value["compile_error"] = json!(error); }
    if let Some(error) = countries.error() { value["countries_error"] = json!(error); }
    value
}
async fn state(State(app): State<App>) -> Json<Value> {
    let mut value = {
        let mut store = app.store.lock().unwrap();
        let read = store.compiled.countries.refresh(&app.countries_path());
        let mut view = snapshot(&store);
        if let Err(error) = read { view["countries_error"] = json!(format!("{error:#}")); }
        view
    };
    let id = chain_panel::local_agent::node_id(app.token_file.parent().unwrap());
    value["local_node_id"] = json!(id.filter(|id| {
        value["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["id"] == *id)
    }));
    let agent = value["nodes"].as_array().unwrap().iter()
        .find(|n| n["id"] == value["local_node_id"]);
    let agent_version = agent.map(|n| n["report"]["system"]["agent_version"].clone()).unwrap_or(Value::Null);
    let agent_seen = agent.map(|n| n["seen"].clone()).unwrap_or(Value::Null);
    value["version"] = json!(env!("CARGO_PKG_VERSION"));
    value["agent_version"] = agent_version;
    value["agent_seen"] = agent_seen;
    value["cores"] = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent()?.parent().map(|p| p.join("release.json")))
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .map(|manifest| json!({"xray":manifest["xray"],"mihomo":manifest["mihomo"],
            "xray_channel":manifest["xray_channel"],"xray_prerelease":manifest["xray_prerelease"]}))
        .unwrap_or(Value::Null);
    value["maintenance"] = json!(cfg!(target_os = "linux") && fleet_api::maintenance_installed());
    value["maintenance_actions"] = if value["maintenance"] == true {
        json!(["upgrade", "upgrade-xray-latest", "restart-all", "restart-panel", "restart-agent", "network-tune"])
    } else { json!([]) };
    if !cfg!(test) && value["maintenance"] == true {
        if let Ok(cores) = fleet_api::maintenance(json!({"id":crate::id(),"action":"core-status"})).await {
            if cores["supported"] == true {
                value["core_maintenance"] = cores;
                value["maintenance_actions"].as_array_mut().unwrap().push(json!("core-upgrade"));
            }
        }
    }
    Json(value)
}
async fn state_view(
    State(app): State<App>,
    Extension(actor): Extension<Actor>,
    scopes: Option<Extension<chain_panel::security::AutomationScopes>>,
) -> Json<Value> {
    let Json(value) = state(State(app)).await;
    if let Some(Extension(scopes)) = scopes {
        Json(chain_panel::security::state_for_automation(value, &actor, &scopes.0))
    } else {
        Json(chain_panel::security::state_for(value, &actor))
    }
}

#[derive(Deserialize)]
struct CountriesUpdate {
    targets: Vec<String>,
    country: Option<String>,
}

fn routing_json_error(err: JsonRejection) -> ApiError {
    error(StatusCode::BAD_REQUEST, &err.body_text())
}

async fn update_countries(
    State(app): State<App>,
    input: Result<Json<CountriesUpdate>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(input) = input.map_err(routing_json_error)?;
    let path = app.countries_path();
    let mut store = app.store.lock().unwrap();
    let countries = &mut store.compiled.countries;
    countries.refresh(&path).context(StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut cfg = countries.config().clone();
    cfg.set_overrides(&input.targets, input.country.as_deref())?;
    if let Some(err) = countries.error() {
        return Err(error(StatusCode::CONFLICT, &format!("请先在源码模式修复 YAML 错误：{err}")));
    }
    if cfg != *countries.config() {
        countries.save(&path, cfg.to_yaml()?, cfg).context(StatusCode::INTERNAL_SERVER_ERROR)?;
    }
    Ok(Json(json!({"etag":countries.etag()})))
}

async fn countries_raw(State(app): State<App>) -> ApiResult<Json<Value>> {
    let path = std::path::absolute(app.countries_path()).context(StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut store = app.store.lock().unwrap();
    let countries = &mut store.compiled.countries;
    countries.refresh(&path).context(StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({"path":path, "content":countries.content(), "etag":countries.etag(), "error":countries.error()})))
}

#[derive(Deserialize)]
struct CountriesRawUpdate {
    content: String,
    expected_etag: Option<String>,
}

async fn save_countries_raw(
    State(app): State<App>,
    input: Result<Json<CountriesRawUpdate>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(input) = input.map_err(routing_json_error)?;
    ensure!(input.content.len() <= 256 * 1024, "YAML 内容不能超过 256 KiB");
    let cfg: CountriesConfig = serde_yaml_ng::from_str(&input.content)?;
    let path = app.countries_path();
    let mut store = app.store.lock().unwrap();
    let countries = &mut store.compiled.countries;
    countries.refresh(&path).context(StatusCode::INTERNAL_SERVER_ERROR)?;
    if input.expected_etag.as_deref().is_some_and(|tag| tag != countries.etag()) {
        return Err(error(StatusCode::CONFLICT, "配置文件已在外部修改，请刷新后重试"));
    }
    countries.save(&path, input.content, cfg).context(StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({"etag":countries.etag()})))
}

fn countries_routes() -> Router<App> {
    Router::new()
        .route("/api/routing/countries", post(update_countries))
        .route("/api/routing/countries/raw", get(countries_raw).put(save_countries_raw))
}

type RoutingSyncLock = Arc<tokio::sync::Mutex<()>>;

fn routing_read<T: serde::de::DeserializeOwned>(conn: &Connection, key: &str) -> Result<T> {
    let body: String = conn
        .query_row(
            "SELECT body FROM client_routing_state WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .with_context(|| format!("读取客户端分流 {key}"))
        .context(StatusCode::INTERNAL_SERVER_ERROR)?;
    serde_json::from_str(&body)
        .with_context(|| format!("解析客户端分流 {key}"))
        .context(StatusCode::INTERNAL_SERVER_ERROR)
}

fn routing_write(conn: &Connection, key: &str, value: &impl serde::Serialize) -> Result<()> {
    conn.execute(
        "UPDATE client_routing_state SET body=?2 WHERE key=?1",
        (key, serde_json::to_string(value)?),
    )
    .with_context(|| format!("保存客户端分流 {key}"))
    .context(StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(())
}

fn routing_sync_state(app: &App) -> Result<(RoutingSettings, SyncStatus)> {
    let store = app.store.lock().unwrap();
    Ok((
        routing_read(&store.conn, "settings")?,
        routing_read(&store.conn, "sync_status")?,
    ))
}

async fn routing_sources(
    State(app): State<App>,
    Extension(lock): Extension<RoutingSyncLock>,
) -> ApiResult<Json<Value>> {
    let (settings, status) = routing_sync_state(&app)?;
    let sources: Vec<_> = routing_sync::catalog(&settings).into_iter().map(|entry| {
        let source = entry.source;
        let state = status.sources.get(&source.set_id).cloned()
            .unwrap_or_else(|| routing_sync::SourceStatus::unchecked(source.behavior));
        json!({"set_id":source.set_id, "name":source.name, "category":entry.category, "url":source.url,
            "behavior":state.behavior, "configured_behavior":source.behavior, "checked_at":state.checked_at,
            "updated_at":state.updated_at, "sha256":state.sha256, "count":state.count, "last_error":state.last_error})
    }).collect();
    Ok(Json(
        json!({"settings":settings, "active_snapshot_id":status.active_snapshot_id,
        "last_sync_at":status.last_sync_at, "syncing":lock.try_lock().is_err(), "sources":sources}),
    ))
}

async fn save_routing_settings(
    State(app): State<App>,
    input: Result<Json<RoutingSettings>, JsonRejection>,
) -> ApiResult<Json<RoutingSettings>> {
    let Json(settings) = input.map_err(routing_json_error)?;
    routing_sync::validate_settings(&settings)?;
    routing_write(&app.store.lock().unwrap().conn, "settings", &settings)?;
    Ok(Json(settings))
}

async fn sync_routing_sources(
    app: &App,
    settings: RoutingSettings,
    previous: SyncStatus,
    plan: SyncPlan,
) -> Result<SyncReport> {
    let data_dir = app.token_file.parent().unwrap();
    let candidate = plan.prepare(data_dir, previous).await?;
    candidate.publish(|status| {
        let mut store = app.store.lock().unwrap();
        let tx = store.conn.transaction()?;
        let current: RoutingSettings = routing_read(&tx, "settings")?;
        if current.mirror != settings.mirror || current.custom_sources != settings.custom_sources {
            return Err(anyhow::anyhow!("同步期间规则源设置已更改，请按新设置重试")
                .context(StatusCode::CONFLICT));
        }
        routing_write(&tx, "sync_status", status)?;
        tx.commit()?;
        Ok(())
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoutingSyncRequest {
    source_ids: Option<Vec<String>>,
}

async fn start_routing_sync(
    State(app): State<App>,
    Extension(lock): Extension<RoutingSyncLock>,
    input: Result<Json<RoutingSyncRequest>, JsonRejection>,
) -> ApiResult<(StatusCode, Json<SyncReport>)> {
    let Json(input) = input.map_err(routing_json_error)?;
    let guard = lock
        .try_lock_owned()
        .map_err(|_| error(StatusCode::CONFLICT, "客户端规则正在同步"))?;
    let (settings, previous) = routing_sync_state(&app)?;
    let plan = SyncPlan::new(&settings, &input.source_ids.unwrap_or_default())?;
    // Once accepted, finish publishing even if the admin's HTTP connection closes.
    let report = tokio::spawn(async move {
        let _guard = guard;
        sync_routing_sources(&app, settings, previous, plan).await
    })
    .await
    .context(StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|e| ApiError::from_error(e, StatusCode::INTERNAL_SERVER_ERROR))?;
    let status = if report.cleanup_error.is_some() {
        StatusCode::INTERNAL_SERVER_ERROR
    } else if report.success {
        StatusCode::OK
    } else if report.results.iter().any(|r| r.success) {
        StatusCode::MULTI_STATUS
    } else {
        StatusCode::BAD_GATEWAY
    };
    Ok((status, Json(report)))
}

async fn routing_schedule(
    app: App,
    lock: RoutingSyncLock,
    stop: tokio_util::sync::CancellationToken,
) {
    if cfg!(test) {
        return;
    }
    let mut timer = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(5),
        Duration::from_secs(60),
    );
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut recover = true;
    loop {
        tokio::select! { biased; _ = stop.cancelled() => return, _ = timer.tick() => {} }
        let Ok(_guard) = lock.try_lock() else {
            continue;
        };
        let work = async {
            let (settings, status) = routing_sync_state(&app)?;
            if recover {
                if let Err(e) = routing_sync::recover_snapshots(
                    app.token_file.parent().unwrap(),
                    status.active_snapshot_id.as_deref(),
                ) {
                    eprintln!("客户端分流快照清理失败：{e:#}");
                }
                recover = false;
            }
            if settings.auto_sync
                && now().saturating_sub(status.last_sync_at)
                    >= u64::from(settings.interval_hours) * 3600
            {
                let plan = SyncPlan::new(&settings, &[])?;
                let report = sync_routing_sources(&app, settings, status, plan).await?;
                for source in report.results {
                    if let Some(e) = source.status.last_error {
                        eprintln!("客户端规则源 {} 同步失败：{e}", source.set_id);
                    }
                }
                if let Some(e) = report.cleanup_error {
                    eprintln!("客户端分流快照清理失败：{e}");
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! { biased; _ = stop.cancelled() => return, result = work => {
            if let Err(e) = result { eprintln!("客户端规则同步失败：{e:#}"); }
        } }
    }
}

async fn routing_modules(State(app): State<App>) -> ApiResult<Json<Vec<RoutingModule>>> {
    Ok(Json(routing_read(
        &app.store.lock().unwrap().conn,
        "modules",
    )?))
}

fn edit_modules(
    app: &App,
    edit: impl FnOnce(&mut Vec<RoutingModule>) -> ApiResult<()>,
) -> ApiResult<()> {
    let store = app.store.lock().unwrap();
    let mut modules = routing_read(&store.conn, "modules")?;
    edit(&mut modules)?;
    routing_write(&store.conn, "modules", &modules)?;
    Ok(())
}

async fn save_routing_module(
    State(app): State<App>,
    body: axum::body::Bytes,
) -> ApiResult<Json<RoutingModule>> {
    let mut module = modules::module_from_json(&body)?;
    if module.id.is_empty() {
        module.id = id();
    }
    modules::validate_module(&module)?;
    edit_modules(&app, |modules| {
        if let Some(slot) = modules.iter_mut().find(|m| m.id == module.id) {
            *slot = module.clone();
        } else {
            modules.push(module.clone());
        }
        Ok(())
    })?;
    Ok(Json(module))
}

async fn delete_routing_module(
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    edit_modules(&app, |modules| {
        let index = modules
            .iter()
            .position(|m| m.id == id)
            .ok_or_else(|| error(StatusCode::NOT_FOUND, "未找到模块"))?;
        modules.remove(index);
        Ok(())
    })?;
    Ok(Json(json!({"id":id})))
}

async fn reset_routing_modules(State(app): State<App>) -> ApiResult<Json<Value>> {
    edit_modules(&app, |modules| {
        modules::reset_presets(modules);
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModulesRawUpdate {
    content: String,
}

async fn routing_modules_raw(State(app): State<App>) -> ApiResult<Json<Value>> {
    let modules: Vec<RoutingModule> = routing_read(&app.store.lock().unwrap().conn, "modules")?;
    let yaml = serde_yaml_ng::to_string(&modules).context(StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({"content":yaml})))
}

async fn save_routing_modules_raw(
    State(app): State<App>,
    input: Result<Json<ModulesRawUpdate>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(input) = input.map_err(routing_json_error)?;
    ensure!(input.content.len() <= 512 * 1024, "YAML 内容不能超过 512 KiB");
    let modules = modules::modules_from_yaml(&input.content)?;
    routing_write(&app.store.lock().unwrap().conn, "modules", &modules)?;
    Ok(Json(json!({"count":modules.len()})))
}

fn routing_routes(lock: RoutingSyncLock) -> Router<App> {
    Router::new()
        .merge(routing_api::routes())
        .route("/api/routing/sources", get(routing_sources))
        .route(
            "/api/routing/sources/settings",
            axum::routing::put(save_routing_settings),
        )
        .route("/api/routing/sync", post(start_routing_sync))
        .route(
            "/api/routing/modules",
            get(routing_modules).post(save_routing_module),
        )
        .route("/api/routing/modules/{id}", delete(delete_routing_module))
        .route(
            "/api/routing/modules/reset-presets",
            post(reset_routing_modules),
        )
        .route(
            "/api/routing/modules/raw",
            get(routing_modules_raw).put(save_routing_modules_raw),
        )
        .layer(Extension(lock))
}

#[derive(Deserialize)]
struct LocalInput {
    host: String,
    #[serde(default)]
    name: String,
}
async fn local_node(
    State(app): State<App>,
    Json(input): Json<LocalInput>,
) -> ApiResult<Json<Value>> {
    let dir = app.token_file.parent().unwrap();
    let mut local = app.local_agent.lock().await;
    if dir.join("local-system-node").exists() && chain_panel::local_agent::node_id(dir).is_none() {
        return Err(error(
            StatusCode::CONFLICT,
            "系统本机身份文件无效，请修复 local-system-node",
        ));
    }
    if let Some(id) = chain_panel::local_agent::node_id(dir) {
        if !app
            .store
            .lock()
            .unwrap()
            .doc
            .nodes
            .iter()
            .any(|n| n.id == id)
        {
            if dir.join("local-system-node").exists() {
                let recovery = std::fs::read(dir.join("local-system-identity.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .ok_or_else(|| {
                        error(
                            StatusCode::CONFLICT,
                            "本机接入记录缺失，请在本机运行 chainctl install 更新接入信息后重试",
                        )
                    })?;
                let hash = recovery["token_hash"]
                    .as_str()
                    .filter(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
                    .filter(|_| recovery["id"] == id)
                    .ok_or_else(|| {
                        error(
                            StatusCode::CONFLICT,
                            "本机恢复信息无效，请在本机运行 chainctl install",
                        )
                    })?;
                let node = NodeInput {
                    name: "本机".into(),
                    host: input.host.clone(),
                    target: String::new(),
                    server_name: String::new(),
                };
                validate_node(&node)?;
                edit(&app, |doc| {
                    doc.nodes.push(Node {
                        id: id.clone(),
                        name: node.name,
                        host: node.host,
                        reality: Reality::new(node.target, node.server_name),
                        token_hash: hash.into(),
                        seen: 0,
                        report: Report::default(),
                        desired: None,
                    });
                    Ok(())
                })?;
                return Ok(Json(json!({"id":id})));
            }
            local.stop().await;
            std::fs::remove_file(dir.join("local-agent.json"))?;
        } else {
            local.ensure(dir, &app.local_url, &app.xray).await?;
            return Ok(Json(json!({"id":id})));
        }
    }
    let input = NodeInput {
        name: if input.name.trim().is_empty() {
            "控制台本机".into()
        } else {
            input.name
        },
        host: input.host,
        target: String::new(),
        server_name: String::new(),
    };
    validate_node(&input)?;
    chain_panel::local_agent::binary()?;
    let identity = chain_panel::local_agent::Identity {
        id: id(),
        token: secret(),
    };
    let saved = edit(&app, |d| {
        d.nodes.push(Node {
            id: identity.id.clone(),
            name: input.name,
            host: input.host,
            reality: Reality::new(input.target, input.server_name),
            token_hash: digest(&identity.token),
            seen: 0,
            report: Report::default(),
            desired: None,
        });
        chain_panel::local_agent::save(dir, &identity)?;
        Ok(())
    });
    if let Err(error) = saved {
        let _ = std::fs::remove_file(dir.join("local-agent.json"));
        return Err(error);
    }
    local.ensure(dir, &app.local_url, &app.xray).await?;
    Ok(Json(json!({"id":identity.id})))
}
#[derive(Deserialize)]
struct NodeInput {
    name: String,
    host: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    server_name: String,
}
fn validate_node(n: &NodeInput) -> Result<()> {
    ensure!(
        !n.name.trim().is_empty() && n.name.len() <= 120,
        "节点名称不能为空或过长"
    );
    ensure!(
        host_valid(&n.host),
        "节点地址应为 IP 或域名，不含协议和端口"
    );
    if !n.target.is_empty() || !n.server_name.is_empty() {
        target(&n.target)?;
        ensure!(host_valid(&n.server_name), "REALITY server name 无效");
    }
    Ok(())
}
async fn add_node(State(app): State<App>, Json(input): Json<NodeInput>) -> ApiResult<Json<Value>> {
    validate_node(&input)?;
    let token = secret();
    let node_id = id();
    edit(&app, |d| {
        d.nodes.push(Node {
            id: node_id.clone(),
            name: input.name,
            host: input.host,
            reality: Reality::new(input.target, input.server_name),
            token_hash: digest(&token),
            seen: 0,
            report: Report::default(),
            desired: None,
        });
        Ok(())
    })?;
    Ok(Json(json!({"id":node_id,"token":token})))
}

async fn update_node(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<NodeInput>,
) -> ApiResult<Json<Value>> {
    validate_node(&input)?;
    edit(&app, |d| {
        let n = d
            .nodes
            .iter_mut()
            .find(|n| n.id == id)
            .context("节点不存在")?;
        n.name = input.name;
        n.host = input.host;
        n.reality.target = input.target;
        n.reality.server_name = input.server_name;
        d.checks.clear();
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
async fn remove_node(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    if chain_panel::local_agent::node_id(app.token_file.parent().unwrap()).as_deref()
        == Some(id.as_str())
    {
        return Err(error(
            StatusCode::CONFLICT,
            "本机由控制台管理，不能删除服务器记录；可删除其代理",
        ));
    }
    edit(&app, |d| {
        ensure!(
            !d.lines
                .iter()
                .chain(d.applied_lines.iter())
                .any(|l| l.hops.iter().any(|h| h.node_id == id)),
            "节点仍被草稿或已发布线路引用；请移除线路并发布后再删除"
        );
        ensure!(d.nodes.iter().any(|n| n.id == id), "节点不存在");
        ensure!(
            !d.legacy_configs
                .iter()
                .chain(d.applied_legacy_configs.iter())
                .any(|p| p.node_id == id),
            "节点仍有旧代理配置，请移除并发布后再删除节点"
        );
        d.nodes.retain(|n| n.id != id);
        Ok(())
    })?;
    app.traffic_uploads.lock().unwrap().remove(&id);
    Ok(Json(json!({"ok":true})))
}
async fn rotate_node(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    if chain_panel::local_agent::node_id(app.token_file.parent().unwrap()).as_deref()
        == Some(id.as_str())
    {
        return Err(error(
            StatusCode::CONFLICT,
            "本机凭据由控制台管理，无需重新接入",
        ));
    }
    let token = secret();
    edit(&app, |d| {
        d.nodes
            .iter_mut()
            .find(|n| n.id == id)
            .context("节点不存在")?
            .token_hash = digest(&token);
        Ok(())
    })?;
    Ok(Json(json!({"token":token})))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExternalInput {
    #[serde(default)]
    name: String,
    url: String,
}
fn normalize_external(raw_name: &str, raw_url: &str) -> Result<(String, String)> {
    let (url, imported_name) = chain_panel::external::import(raw_url)?;
    let name = if !raw_name.trim().is_empty() {
        raw_name.trim().to_owned()
    } else if !imported_name.trim().is_empty() {
        imported_name.trim().to_owned()
    } else {
        url::Url::parse(&url)?
            .host_str()
            .unwrap_or("外部代理")
            .to_owned()
    };
    ensure!(!name.is_empty() && name.len() <= 120, "名称无效");
    Ok((name, url))
}
async fn add_external(
    State(app): State<App>,
    Json(input): Json<ExternalInput>,
) -> ApiResult<Json<Value>> {
    let (name, url) = normalize_external(&input.name, &input.url)?;
    let item = External { id: id(), name, url };
    edit(&app, |d| {
        d.externals.push(item.clone());
        Ok(())
    })?;
    Ok(Json(json!(item)))
}
#[derive(Deserialize)]
struct BatchExternalInput { urls: Vec<String> }
async fn batch_external(State(app):State<App>,Json(input):Json<BatchExternalInput>)->ApiResult<Json<Value>> {
    if input.urls.is_empty() || input.urls.len()>500 {return Err(error(StatusCode::BAD_REQUEST,"一次导入 1–500 条链接"));}
    let mut values=Vec::new();
    for value in input.urls {
        let (name, url) = normalize_external("", &value)?;
        values.push(External{id:id(),name,url});
    }
    edit(&app,|doc|{doc.externals.extend(values.clone());Ok(())})?;
    Ok(Json(json!(values)))
}
async fn remove_external(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    edit(&app, |d| {
        ensure!(
            !d.lines
                .iter()
                .chain(d.applied_lines.iter())
                .any(|l| l.proxy_chain().contains(&format!("external:{id}"))),
            "外部节点仍被草稿或已发布线路引用"
        );
        ensure!(
            !d.exit_groups
                .iter()
                .chain(d.applied_exit_groups.iter())
                .any(|g| g.external_ids.contains(&id)),
            "外部节点仍被高可用落地组引用，请先从落地组移出"
        );
        d.externals.retain(|e| e.id != id);
        for sub in &mut d.subscriptions { sub.external_ids.retain(|member| member != &id); }
        for r in &mut d.resources.resources {r.members.retain(|m|m!=&format!("external:{id}"));}
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}

#[derive(Deserialize)]
struct ExitGroupInput {
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default)]
    strategy: ExitStrategy,
    external_ids: Vec<String>,
    #[serde(default = "default_exit_check_url")]
    check_url: String,
    #[serde(default = "default_exit_interval")]
    interval_secs: u32,
}

async fn save_exit_group(State(app): State<App>, Json(input): Json<ExitGroupInput>) -> ApiResult<Json<Value>> {
    let path_id = input.id.clone();
    save_exit_group_inner(&app, path_id, input).await
}
async fn update_exit_group(State(app): State<App>, Path(id): Path<String>, Json(input): Json<ExitGroupInput>) -> ApiResult<Json<Value>> {
    save_exit_group_inner(&app, Some(id), input).await
}
async fn save_exit_group_inner(app: &App, path_id: Option<String>, input: ExitGroupInput) -> ApiResult<Json<Value>> {
    let group_id = path_id.clone().unwrap_or_else(id);
    let group = ExitGroup {
        id: group_id.clone(),
        name: input.name.trim().to_owned(),
        strategy: input.strategy,
        external_ids: input.external_ids,
        check_url: if input.check_url.trim().is_empty() { default_exit_check_url() } else { input.check_url.trim().to_owned() },
        interval_secs: input.interval_secs,
    };
    let saved = edit(app, |d| {
        if let Some(existing_id) = &path_id {
            ensure!(d.exit_groups.iter().any(|g| &g.id == existing_id), "高可用落地组不存在");
        } else {
            ensure!(d.exit_groups.len() < 200, "最多创建 200 个高可用落地组");
        }
        validate_exit_group(d, &group)?;
        if let Some(slot) = d.exit_groups.iter_mut().find(|g| g.id == group.id) {
            *slot = group.clone();
        } else {
            d.exit_groups.push(group.clone());
        }
        compile(d)?;
        Ok(group)
    })?;
    Ok(Json(json!(saved)))
}
async fn remove_exit_group(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    edit(&app, |d| {
        ensure!(d.exit_groups.iter().any(|g| g.id == id), "高可用落地组不存在");
        let target = format!("exit_group:{id}");
        ensure!(
            !d.lines.iter().chain(&d.applied_lines).any(|l| l.proxy_chain().contains(&target)),
            "该高可用落地组仍被草稿或已发布线路引用，请先调整线路出口"
        );
        d.exit_groups.retain(|g| g.id != id);
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
async fn update_external(State(app): State<App>, Path(id): Path<String>, Json(input): Json<ExternalInput>) -> ApiResult<Json<Value>> {
    let (name, url) = normalize_external(&input.name, &input.url)?;
    let item = edit(&app, |d| {
        let external = d.externals.iter_mut().find(|e| e.id == id).context("外部代理不存在")?;
        external.name = name; external.url = url;
        let item = external.clone();
        compile(d)?;
        Ok(item)
    })?;
    Ok(Json(json!(item)))
}
#[derive(Deserialize)]
struct HopInput {
    node_id: String,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    uuid: Option<String>,
}
#[derive(Deserialize)]
struct LineInput {
    #[serde(default)]
    request_id: Option<String>,
    copy_policy_from: Option<String>,
    #[serde(default)]
    pending_import_id: Option<String>,
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default)]
    kind: Kind,
    hops: Vec<HopInput>,
    #[serde(default)]
    chain: Vec<String>,
    #[serde(default = "yes")]
    enabled: bool,
    #[serde(default)]
    access: Option<Access>,
    #[serde(default)]
    limits: Option<LimitsInput>,
}

fn deterministic_line_uuid(req_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("line-request:{req_id}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}
fn yes() -> bool {
    true
}
async fn save_line(State(app): State<App>, Json(input): Json<LineInput>) -> ApiResult<Json<Value>> {
    let line = edit(&app, |d| {
        let line = put_line(d, input)?;
        compile(d)?;
        Ok(line)
    })?;
    Ok(Json(json!(line)))
}
async fn clone_line(app: State<App>, input: Json<LineInput>) -> ApiResult<Json<Value>> {
    if input.copy_policy_from.is_none() {
        return Err(error(StatusCode::BAD_REQUEST, "克隆代理需要指定源线路"));
    }
    save_line(app, input).await
}
async fn save_lines(
    State(app): State<App>,
    Json(inputs): Json<Vec<LineInput>>,
) -> ApiResult<Json<Value>> {
    if inputs.is_empty() || inputs.len() > 16 || inputs.iter().any(|input| input.id.is_some()) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "批量创建接受 1–16 条新代理，不接受已有线路 ID",
        ));
    }
    let lines = edit(&app, |d| {
        let lines = inputs
            .into_iter()
            .map(|input| put_line(d, input))
            .collect::<Result<Vec<_>>>()?;
        compile(d)?;
        Ok(lines)
    })?;
    Ok(Json(json!(lines)))
}
fn put_line(d: &mut Document, input: LineInput) -> Result<Line> {
    if let Some(id) = &input.pending_import_id {
        ensure!(d.pending_imports.iter().any(|p| &p.id == id), "待配置项目不存在");
        d.pending_imports.retain(|p| &p.id != id);
    }
    let existing = input
        .id
        .as_ref()
        .and_then(|id| d.lines.iter().find(|l| &l.id == id))
        .cloned();
    ensure!(input.id.is_none() || existing.is_some(), "线路不存在");
    let mut requested_line_id = None;
    if existing.is_none()
        && let Some(req_id) = input.request_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
    {
        ensure!(
            req_id.len() <= 120 && !req_id.chars().any(char::is_control),
            "请求幂等标识须为 1–120 字节且不含控制字符"
        );
        let derived = deterministic_line_uuid(req_id);
        if let Some(mut already) = d.lines.iter().find(|l| l.id == derived).cloned() {
            let expected_proto = input.access.as_ref().map_or(&Protocol::Vless, |a| &a.protocol);
            let hops_match = already.hops.len() == input.hops.len()
                && already
                    .hops
                    .iter()
                    .zip(&input.hops)
                    .all(|(a, b)| a.node_id == b.node_id && b.port.is_none_or(|p| p == a.port));
            if already.name != input.name
                || !hops_match
                || already.chain != input.chain
                || already.enabled != input.enabled
                || &already.access.protocol != expected_proto
            {
                return Err(anyhow::anyhow!("该 request_id 已用于创建不同配置的代理线路")
                    .context(StatusCode::CONFLICT));
            }
            if already.access.tls.mode == "manual" {
                already.access.tls.key.clear();
            }
            return Ok(already);
        }
        requested_line_id = Some(derived);
    }
    let mut access = input.access.or_else(|| existing.as_ref().map(|l| l.access.clone())).unwrap_or_default();
    if access.tls.mode != "auto" || access.tls.challenge == "http-01" {
        access.tls.challenge.clear();
    }
    access.tls.cert_domain = access.tls.cert_domain.trim().to_owned();
    if access.tls.mode != "auto" || access.tls.challenge != "dns-cloudflare" {
        access.tls.cert_domain.clear();
    }
    let host = access.publish_host.trim();
    access.publish_host = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(host).to_owned();
    let mut inherited_tls_key = false;
    if let Some(source_id) = &input.copy_policy_from {
        ensure!(existing.is_none(), "仅新建线路可以复制访问限制策略");
        let source = d.lines.iter().find(|line| &line.id == source_id).context("克隆源线路不存在")?;
        if access.tls.mode == "manual" && access.tls.key.is_empty() {
            // Federation snapshots omit the private key. Reuse it only for the same certificate.
            ensure!(source.access.tls.mode == "manual" && source.access.tls.cert.trim() == access.tls.cert.trim(),
                "更换手动证书时请填写匹配的私钥 PEM");
            access.tls.key.clone_from(&source.access.tls.key);
            inherited_tls_key = true;
        }
    }
    let reality = access.protocol == Protocol::Vless
        && !matches!(access.tls.mode.as_str(), "auto" | "manual");
    if existing.is_none() && reality {
        let cover = access.reality.as_ref().context("新建 REALITY 必须明确选择目标与 SNI")?;
        target(&cover.target)?;
        ensure!(host_valid(&cover.server_name), "REALITY SNI 无效");
    }
    let line_id = existing.as_ref().map(|l| l.id.clone()).or(requested_line_id).unwrap_or_else(id);
    let mut used: BTreeSet<(String, u16)> = d
        .lines
        .iter()
        .filter(|l| l.id != line_id)
        .flat_map(|l| l.hops.iter().map(|h| (h.node_id.clone(), h.port)))
        .collect();
    let mut hops = vec![];
    for (index, h) in input.hops.into_iter().enumerate() {
        let occupied: BTreeSet<u16> = d
            .nodes
            .iter()
            .find(|n| n.id == h.node_id)
            .and_then(|n| n.report.system["listening_ports"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_u64().and_then(|p| u16::try_from(p).ok()))
            .collect();
        let old = existing
            .as_ref()
            .and_then(|l| l.hops.iter().find(|o| o.node_id == h.node_id));
        let default_reality_port = index == 0 && reality && h.port.is_none() && old.is_none()
            && (input.copy_policy_from.is_none() || access.shared_port);
        if default_reality_port && !access.shared_port {
            ensure!(!used.contains(&(h.node_id.clone(), 443)) && !occupied.contains(&443),
                "REALITY 默认使用公网 TCP 443，但 443 已被占用；请配置统一 443 入口或明确填写其他端口。未自动改用高位端口");
        }
        let port = h
            .port
            .or((index == 0 && access.shared_port).then_some(443))
            .or(old.map(|h| h.port))
            .or(default_reality_port.then_some(443))
            .or_else(|| {
                (20000..50000)
                    .find(|p| !used.contains(&(h.node_id.clone(), *p)) && !occupied.contains(p))
            })
            .context("没有可分配的端口")?;
        used.insert((h.node_id.clone(), port));
        hops.push(Hop {
            node_id: h.node_id,
            port,
            uuid: h.uuid.filter(|value| !value.is_empty()).or_else(|| old.map(|h| h.uuid.clone())).unwrap_or_else(id),
        });
    }
    if let Some(old) = existing.as_ref().map(|l| &l.access).filter(|old| old.protocol == access.protocol) {
        if access.password.is_empty() { access.password = old.password.clone(); }
        if access.username.is_empty() { access.username = old.username.clone(); }
        if access.method.is_empty() { access.method = old.method.clone(); }
    }
    chain_panel::access::fill_credentials(&mut access);
    let mut limits = existing.as_ref().map(|line| line.limits.clone()).unwrap_or_default();
    if let Some(update) = input.limits { limits = update.apply_to(&limits); }
    let mut line = Line {
        id: line_id.clone(),
        name: input.name,
        kind: input.kind,
        hops,
        chain: input.chain,
        enabled: input.enabled,
        access,
        limits,
    };
    let policy = d.access_policies.get(input.copy_policy_from.as_ref().unwrap_or(&line_id));
    if let Some(entry) = line.hops.first().and_then(|h| d.nodes.iter().find(|n| n.id == h.node_id)) {
        let cert_dom = chain_panel::website::tls_cert_domain(&line.access.tls);
        let need_dns_cf = line.access.tls.mode == "auto" && line.access.tls.challenge == "dns-cloudflare";
        let need_dns_ready = need_dns_cf && !node_has_usable_cert(entry, cert_dom);
        require_entry_agent_all(
            entry,
            line.access.transport.network == "ws",
            policy.is_some_and(|p| p.max_client_ips.is_some()),
            policy.is_some_and(|p| !p.exempt_client_ips.is_empty()),
            line.limits.quota_cycle == QuotaCycle::OneTime || line.limits.quota_reset_at > 0,
            false,
            need_dns_cf,
            need_dns_ready,
        )?;
    }
    d.lines.retain(|l| l.id != line_id);
    d.lines.push(line.clone());
    if let Some(policy) = input.copy_policy_from.and_then(|source| d.access_policies.get(&source).cloned()) {
        d.access_policies.insert(line_id.clone(), policy);
    }
    d.checks.remove(&line_id);
    if inherited_tls_key { line.access.tls.key.clear(); }
    Ok(line)
}
async fn import_legacy(
    State(app): State<App>,
    Json(mut input): Json<chain_panel::legacy::Import>,
) -> ApiResult<Json<Value>> {
    if input.preserve_config {
        for source in &mut input.sources {
            if !source.error.is_empty() {
                continue;
            }
            let profile = LegacyConfig {
                id: id(),
                node_id: input.node_id.clone(),
                name: source.name.clone(),
                config: source.config.clone(),
                asset_dir: source.asset_dir.clone(),
                source_inbounds: source.source_inbounds.clone(),
                enabled: true,
            };
            if let Err(error) = validate_legacy_config(&app, &profile).await {
                source.error = format!("{error:#}");
            }
        }
    }
    if input.preview {
        let mut doc = app.store.lock().unwrap().doc.clone();
        if doc.busy() {
            return Err(error(StatusCode::CONFLICT, "请等待发布完成"));
        }
        return Ok(Json(chain_panel::legacy::import(&mut doc, &input)?));
    }
    Ok(Json(edit(&app, |doc| {
        chain_panel::legacy::import(doc, &input)
    })?))
}

async fn validate_legacy_config(app: &App, profile: &LegacyConfig) -> Result<()> {
    chain_panel::legacy_config::validate(profile)?;
    if !profile.enabled {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("config.json");
    atomic_write(
        &path,
        &serde_json::to_vec(&chain_panel::legacy_config::runtime_config(profile))?,
    )?;
    validate_legacy(&app.xray, &path, &profile.asset_dir).await
}

async fn get_legacy_config(
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<Json<LegacyConfig>> {
    let doc = &app.store.lock().unwrap().doc;
    Ok(Json(
        doc.legacy_configs
            .iter()
            .find(|p| p.id == id)
            .context("旧配置不存在")?
            .clone(),
    ))
}

async fn save_legacy_config(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<LegacyConfig>,
) -> ApiResult<Json<Value>> {
    if input.id != id {
        return Err(error(StatusCode::BAD_REQUEST, "旧配置 ID 不一致"));
    }
    validate_legacy_config(&app, &input).await?;
    edit(&app, |doc| {
        let old = doc
            .legacy_configs
            .iter_mut()
            .find(|p| p.id == id)
            .context("旧配置不存在")?;
        *old = input;
        compile(doc)?;
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}

async fn delete_legacy_config(
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    edit(&app, |doc| {
        doc.legacy_configs.retain(|p| p.id != id);
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}

async fn remove_pending_import(
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    edit(&app, |doc| {
        doc.pending_imports.retain(|p| p.id != id);
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}

async fn check_reality(
    State(app): State<App>,
    Json(input): Json<RealityTarget>,
) -> ApiResult<Json<Value>> {
    let _guard = app
        .probe_lock
        .try_lock()
        .map_err(|_| error(StatusCode::CONFLICT, "已有检测正在运行"))?;
    Ok(Json(chain_panel::runtime::check_reality(&input).await?))
}
async fn remove_line(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    rental_api::delete_one(State(app), Path(id)).await
}
fn changed(doc: &Document, configs: &BTreeMap<String, Value>) -> BTreeSet<String> {
    doc.nodes
        .iter()
        .filter(|n| {
            let config = &configs[&n.id];
            (n.desired.is_some()
                || !config["inbounds"].as_array().unwrap().is_empty()
                || config["_chain"].as_array().is_some_and(|v| !v.is_empty())
                || config["_legacy"].as_array().is_some_and(|v| !v.is_empty()))
                && (n.desired.as_ref().map(|v| &v.config) != Some(config)
                    || !n.report.applied
                    || !n.report.running
                    || n.desired.as_ref().map(|v| &v.revision) != Some(&n.report.revision))
        })
        .map(|n| n.id.clone())
        .collect()
}
async fn preview(State(app): State<App>) -> ApiResult<Json<Value>> {
    let doc = &app.store.lock().unwrap().doc;
    Ok(Json(publication_preview(doc)?))
}
fn publication_preview(doc: &Document) -> Result<Value> {
    let configs = compile(doc)?;
    let affected = changed(doc, &configs);
    let restarting: BTreeSet<_> = doc
        .nodes
        .iter()
        .filter(|n| affected.contains(&n.id))
        .filter(|n| {
            let Some(old) = &n.desired else { return true };
            !chain_panel::gateway::same_core_config(&old.config, &configs[&n.id])
                || !chain_panel::gateway::same_listeners(
                    &chain_panel::gateway::specs(&old.config).unwrap_or_default(),
                    &chain_panel::gateway::specs(&configs[&n.id]).unwrap_or_default(),
                )
                || !n.report.running
                || !n.report.applied
        })
        .map(|n| n.id.clone())
        .collect();
    let nodes:Vec<Value>=doc.nodes.iter().filter(|n|affected.contains(&n.id)).map(|n|json!({"id":n.id,"name":n.name,"online":now().saturating_sub(n.seen)<15,
        "ports":doc.lines.iter().filter(|l|l.enabled).flat_map(|l|l.hops.iter()).filter(|h|h.node_id==n.id).map(|h|h.port).collect::<BTreeSet<_>>()})).collect();
    let lines: BTreeSet<String> = doc
        .lines
        .iter()
        .chain(doc.applied_lines.iter())
        .filter(|l| l.hops.iter().any(|h| restarting.contains(&h.node_id)))
        .map(|l| l.name.clone())
        .collect();
    let affected_ids: BTreeSet<_> = doc
        .lines
        .iter()
        .chain(doc.applied_lines.iter())
        .filter(|l| l.hops.iter().any(|h| restarting.contains(&h.node_id)))
        .map(|l| l.id.clone())
        .collect();
    let legacy: BTreeSet<_> = doc.legacy_configs.iter().chain(doc.applied_legacy_configs.iter())
        .filter(|p| restarting.contains(&p.node_id)).map(|p| p.name.clone()).collect();
    Ok(json!({"nodes":nodes,"affected_lines":lines,"affected_line_ids":affected_ids,"affected_legacy_configs":legacy,"message":if restarting.is_empty(){"流量和限速设置会在线更新，无需重启线路。"}else{"应用会重启受影响服务器上由本平台管理的实例；共享该实例的线路会短暂重连。"}}))
}
fn node_has_usable_cert(node: &Node, cert_domain: &str) -> bool {
    let at = now();
    node.report.system["certificate_expiry"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|row| row["name"].as_str() == Some(cert_domain) && row["expires_at"].as_u64().unwrap_or(0) > at + 30 * 86_400)
}

fn require_entry_agent_first_use(node: &Node) -> Result<()> {
    require_entry_agent_all(node, false, false, false, false, true, false, false)
}

fn require_entry_agent(node: &Node, ws: bool, limited: bool, exempt: bool, quota: bool) -> Result<()> {
    require_entry_agent_all(node, ws, limited, exempt, quota, false, false, false)
}

fn require_entry_agent_all(
    node: &Node,
    ws: bool,
    limited: bool,
    exempt: bool,
    quota: bool,
    first_use: bool,
    dns_cloudflare: bool,
    dns_cloudflare_ready: bool,
) -> Result<()> {
    if node.seen == 0 || now().saturating_sub(node.seen) >= 15 { return Ok(()); }
    for (needed, key, version, feature) in [
        (ws, "ws_inbound_version", 1, "WebSocket 入站"),
        (limited || exempt, "client_ip_limit_version", if exempt { 2 } else { 1 }, "在线 IP 限制或豁免"),
        (quota, "quota_cycle_version", 1, "流量重置或一次性额度"),
        (first_use, "first_use_rental_version", 1, "首次连接激活计期"),
        (dns_cloudflare, "dns_cloudflare_version", 1, "Cloudflare DNS-01 自动证书"),
    ] {
        ensure!(!needed || node.report.system[key].as_u64().unwrap_or(0) >= version,
            "请先升级节点 {} 的 Agent，再使用{}", node.name, feature);
    }
    if dns_cloudflare_ready {
        ensure!(
            node.report.system["dns_cloudflare_ready"] == true,
            "节点 {} 未检测到可读的 Cloudflare DNS-01 凭据（请配置 /etc/chain-agent/cloudflare.ini）",
            node.name
        );
    }
    Ok(())
}

fn require_config_agent(node: &Node, config: &Value) -> Result<()> {
    require_config_agent_checked(node, config, true)
}

fn require_config_agent_checked(node: &Node, config: &Value, check_dns_ready: bool) -> Result<()> {
    let specs = config["_chain"].as_array().map(Vec::as_slice).unwrap_or_default();
    let dns_specs: Vec<_> = specs
        .iter()
        .filter(|s| s["tls"]["mode"] == "auto" && s["tls"]["challenge"] == "dns-cloudflare")
        .collect();
    let need_ready = check_dns_ready && dns_specs.iter().any(|s| {
        let cert_dom = s["tls"]["cert_domain"]
            .as_str()
            .filter(|v| !v.is_empty())
            .or_else(|| s["tls"]["domain"].as_str())
            .unwrap_or("");
        !node_has_usable_cert(node, cert_dom)
    });
    require_entry_agent_all(
        node,
        config["inbounds"].as_array().is_some_and(|rows| rows.iter().any(|i| i["streamSettings"]["network"] == "ws")),
        specs.iter().any(|s| !s["access_policy"]["policy"]["max_client_ips"].is_null()),
        specs.iter().any(|s| s["access_policy"]["policy"]["exempt_client_ips"].as_array().is_some_and(|ips| !ips.is_empty())),
        specs.iter().any(|s| s["limits"]["quota_cycle"] == "one_time" || s["limits"]["quota_reset_at"].as_u64().unwrap_or(0) > 0),
        specs.iter().any(|s| s["lease"]["activation_nonce"].as_u64().unwrap_or(0) > 0 && s["lease"]["cycle_anchor"].as_u64().unwrap_or(0) == 0),
        !dns_specs.is_empty(),
        need_ready,
    )
}

fn authorize_publication(doc: &Document, role: Role) -> Result<()> {
    if role == Role::Ops {
        let leased: BTreeSet<_> = doc.lines.iter().chain(&doc.applied_lines).filter(|l| chain_panel::plans::lease(doc, &l.id).is_some()).map(|l| &l.id).collect();
        for id in leased {
            let old = doc.applied_lines.iter().find(|l| &l.id == id);
            let draft = doc.lines.iter().find(|l| &l.id == id);
            ensure!(matches!((old, draft), (Some(old), Some(draft)) if old.limits == draft.limits && old.enabled == draft.enabled), "运维不能通过发布改变已出租代理的额度、启停或删除状态，请由管理员确认");
        }
    }
    Ok(())
}
async fn publish(State(app): State<App>, Extension(actor): Extension<Actor>) -> ApiResult<Json<Value>> {
    let _probe_guard = app
        .probe_lock
        .try_lock()
        .map_err(|_| error(StatusCode::CONFLICT, "正在执行整链探测，请完成后发布"))?;
    let job = edit(&app, |d| {
        authorize_publication(d, actor.role)?;
        let configs = compile(d)?;
        let affected = changed(d, &configs);
        for node in d.nodes.iter().filter(|n| affected.contains(&n.id)) {
            require_config_agent(node, &configs[&node.id])?;
            if node.seen > 0
                && configs[&node.id]["_chain"]
                    .as_array()
                    .is_some_and(|s| !s.is_empty())
            {
                ensure!(
                    node.report.system["gateway_version"].as_u64().unwrap_or(0) >= 2,
                    "{} 的 Agent 版本过旧，请先更新 Agent 后再应用",
                    node.name
                );
            }
        }
        let mut order = vec![];
        for line in &d.lines {
            for h in line.hops.iter().rev() {
                if affected.contains(&h.node_id) && !order.contains(&h.node_id) {
                    order.push(h.node_id.clone());
                }
            }
        }
        for id in &affected {
            if !order.contains(id) {
                order.push(id.clone());
            }
        }
        let job_id = id();
        let before = d
            .nodes
            .iter()
            .filter(|n| affected.contains(&n.id))
            .map(|n| (n.id.clone(), n.desired.clone()))
            .collect();
        let target = affected
            .iter()
            .map(|node| {
                (
                    node.clone(),
                    Desired {
                        revision: format!("{job_id}-{node}"),
                        config: configs[node].clone(),
                    },
                )
            })
            .collect();
        let mut nodes = d.nodes.clone();
        for n in &mut nodes {
            n.token_hash.clear();
            n.desired = None;
            n.report = Report::default();
        }
        let job = Job {
            actor: Some(actor.clone()),
            legacy_configs: d.legacy_configs.clone(),
            id: job_id,
            state: "publishing".into(),
            started: now(),
            events: vec![Event {
                at: now(),
                message: format!("开始发布，影响 {} 个节点", affected.len()),
            }],
            before,
            target,
            order,
            lines: d.lines.clone(),
            nodes,
            externals: d.externals.clone(),
            exit_groups: d.exit_groups.clone(),
        };
        d.jobs.push(job.clone());
        if d.jobs.len() > 20 {
            d.jobs.remove(0);
        }
        Ok(job)
    })?;
    let job_id = job.id.clone();
    drop(_probe_guard);
    tokio::spawn(async move {
        run_publish(app, job, false).await;
    });
    Ok(Json(json!({"job_id":job_id})))
}
fn log_event(app: &App, id: &str, message: String) {
    let mut s = app.store.lock().unwrap();
    let Some(index) = s.doc.jobs.iter().position(|j| j.id == id) else { return };
    s.doc.jobs[index].events.push(Event { at: now(), message });
    if let Err(e) = s.save() {
        s.doc.jobs[index].events.pop();
        publish_storage_error(app, &mut s.doc.jobs[index], format!("记录发布事件失败: {e:#}"));
    }
}
fn publish_storage_error(app: &App, job: &mut Job, message: String) {
    eprintln!("{message}");
    if let Err(e) = chain_panel::diagnostics::append(&app.token_file.parent().unwrap().join("diagnostics.log"), &message) {
        eprintln!("写入发布诊断日志失败: {e:#}");
    }
    job.events.push(Event { at: now(), message });
}
fn finish_job(job: &mut Job, outcome: &str, message: String) {
    job.state = outcome.into();
    if outcome != "degraded" { job.before.clear(); }
    job.target.clear();
    job.lines.clear();
    job.nodes.clear();
    job.externals.clear();
    job.exit_groups.clear();
    job.legacy_configs.clear();
    job.events.push(Event { at: now(), message });
}
async fn push(app: &App, node_id: &str, desired: Desired) -> Result<()> {
    {
        let mut s = app.store.lock().unwrap();
        let mut next = s.doc.clone();
        let node = next
            .nodes
            .iter_mut()
            .find(|n| n.id == node_id)
            .context("节点已删除")?;
        node.desired = Some(desired.clone());
        s.commit(next)?;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(app.apply_timeout);
    loop {
        {
            let s = app.store.lock().unwrap();
            let node = s
                .doc
                .nodes
                .iter()
                .find(|n| n.id == node_id)
                .context("节点不存在")?;
            if node.report.revision == desired.revision {
                ensure!(
                    node.report.applied && node.report.running,
                    "节点应用失败: {}",
                    node.report.error
                );
                return Ok(());
            }
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "节点未在 {} 秒内确认（离线或应用超时）",
            app.apply_timeout
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}
async fn run_publish(app: App, job: Job, recovery: bool) {
    let mut attempted = vec![];
    let mut failure = if recovery {
        Some("控制台重启，恢复发布前配置".to_string())
    } else {
        None
    };
    if !recovery {
        for node in &job.order {
            attempted.push(node.clone());
            log_event(&app, &job.id, format!("向节点 {} 下发配置", node));
            if let Err(e) = push(&app, node, job.target[node].clone()).await {
                failure = Some(format!("{e:#}"));
                break;
            }
            log_event(&app, &job.id, format!("节点 {} 已应用", node));
        }
    } else {
        attempted = job.order.clone();
    }
    let outcome = if let Some(reason) = failure {
        log_event(&app, &job.id, format!("发布未完成: {reason}；开始恢复"));
        {
            let mut s = app.store.lock().unwrap();
            if let Some(index) = s.doc.jobs.iter().position(|j| j.id == job.id) {
                let mut next = s.doc.clone();
                next.jobs[index].state = "rolling_back".into();
                if let Err(e) = s.commit(next) {
                    publish_storage_error(&app, &mut s.doc.jobs[index], format!("保存恢复进度失败: {e:#}"));
                }
            }
        }
        let mut restored = true;
        for node in attempted.iter().rev() {
            let old = job.before[node]
                .as_ref()
                .map(|d| d.config.clone())
                .unwrap_or_else(empty_config);
            let desired = Desired {
                revision: format!("restore-{}-{}", job.id, id()),
                config: old,
            };
            match push(&app, node, desired).await {
                Ok(()) => log_event(&app, &job.id, format!("节点 {node} 已恢复")),
                Err(e) => {
                    restored = false;
                    log_event(
                        &app,
                        &job.id,
                        format!("节点 {node} 尚未确认恢复: {e}；恢复配置保留，等待 Agent 重连"),
                    );
                }
            }
        }
        if restored { "rolled_back" } else { "degraded" }
    } else {
        "applied"
    };
    let mut s = app.store.lock().unwrap();
    let mut next = s.doc.clone();
    if outcome == "applied" {
        next.applied_lines = job.lines;
        next.applied_nodes = job.nodes;
        next.applied_externals = job.externals;
        next.applied_exit_groups = job.exit_groups;
        next.applied_legacy_configs = job.legacy_configs;
        next.checks.clear();
    }
    if let Some(index) = next.jobs.iter().position(|j| j.id == job.id) {
        let message = if outcome == "applied" { "配置已应用；请继续执行整链诊断".into() } else { format!("发布结果: {outcome}") };
        finish_job(&mut next.jobs[index], outcome, message);
        if let Err(e) = s.commit(next) {
            publish_storage_error(&app, &mut s.doc.jobs[index], format!("保存发布结果失败: {e:#}"));
        }
    }
}
fn reporting_node(doc: &Document, id: &str, headers: &HeaderMap) -> ApiResult<usize> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    doc.nodes
        .iter()
        .position(|n| n.id == id && equal(&digest(token), &n.token_hash))
        .ok_or_else(|| error(StatusCode::UNAUTHORIZED, "节点身份无效"))
}

fn durable_traffic_changed(old: &BTreeMap<String, Traffic>, new: &BTreeMap<String, Traffic>) -> bool {
    old.len() != new.len()
        || new.iter().any(|(k, b)| {
            old.get(k).is_none_or(|a| {
                a.total_upload != b.total_upload
                    || a.total_download != b.total_download
                    || a.charged != b.charged
                    || a.cycle_start != b.cycle_start
                    || a.cycle_end != b.cycle_end
                    || a.blocked != b.blocked
                    || a.epoch != b.epoch
                    || a.activated_nonce != b.activated_nonce
                    || a.activated_at != b.activated_at
            })
        })
}

fn materialize_node_first_use(doc: &mut Document, node_index: usize, at: u64) -> Result<bool> {
    let node_id = doc.nodes[node_index].id.clone();
    let activated: Vec<(String, Traffic)> = doc.nodes[node_index]
        .report
        .traffic
        .iter()
        .filter(|(_, row)| row.activated_nonce > 0 && row.activated_at > 0)
        .map(|(id, row)| (id.clone(), row.clone()))
        .collect();
    let mut materialized_ids = Vec::new();
    for (line_id, row) in activated {
        let is_entry = doc
            .applied_lines
            .iter()
            .find(|l| l.id == line_id)
            .and_then(|l| l.hops.first())
            .is_some_and(|h| h.node_id == node_id);
        if !is_entry {
            continue;
        }
        if let Some(rental) = doc.rentals.get_mut(&line_id)
            && chain_panel::rental::materialize_first_use(rental, &row, at)?
        {
            let expires_at = rental.expires_at;
            if let Some(payment) = doc.payments.iter_mut().rev().find(|p| p.line_id == line_id && p.expires_at == 0) {
                payment.expires_at = expires_at;
            }
            materialized_ids.push(line_id);
        }
    }
    if materialized_ids.is_empty() {
        return Ok(false);
    }
    patch_deployed_specs(doc, DeployedPatch::Lease(&materialized_ids))?;
    Ok(true)
}

async fn traffic_page(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    bytes: axum::body::Bytes,
) -> ApiResult<StatusCode> {
    let page: Page = serde_json::from_slice(&bytes)?;
    let mut s = app.store.lock().unwrap();
    let node = reporting_node(&s.doc, &id, &headers)?;
    let mut uploads = app.traffic_uploads.lock().unwrap();
    let upload = uploads
        .get_mut(&id)
        .ok_or_else(|| error(StatusCode::CONFLICT, "请先发送节点心跳"))?;
    let rows = upload
        .receive(page, bytes.len())
        .map_err(|e| error(StatusCode::CONFLICT, &e.to_string()))?;
    if let Some(rows) = rows {
        let changed = durable_traffic_changed(&s.doc.nodes[node].report.traffic, &rows);
        let mut candidate = s.doc.clone();
        candidate.nodes[node].report.traffic = rows;
        let materialized = match materialize_node_first_use(&mut candidate, node, now()) {
            Ok(flag) => flag,
            Err(e) => {
                upload.discard();
                return Err(error(StatusCode::SERVICE_UNAVAILABLE, &format!("首连激活结算失败: {e:#}")));
            }
        };
        if !upload.first_persisted || materialized {
            if let Err(e) = s.commit(candidate) {
                upload.discard();
                return Err(error(StatusCode::SERVICE_UNAVAILABLE, &format!("保存流量快照失败: {e}")));
            }
            upload.first_persisted = true;
            upload.dirty = false;
        } else {
            s.doc = candidate;
            if changed {
                upload.dirty = true;
            }
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn heartbeat(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<Heartbeat<Report>>,
) -> ApiResult<Json<Option<Desired>>> {
    record_report(&app, id, headers, input.report, Some(input.session))
}
async fn sync(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(report): Json<Report>,
) -> ApiResult<Json<Option<Desired>>> {
    record_report(&app, id, headers, report, None)
}

fn record_report(app: &App, id: String, headers: HeaderMap, mut report: Report, session: Option<uuid::Uuid>) -> ApiResult<Json<Option<Desired>>> {
    let mut s = app.store.lock().unwrap();
    let node = reporting_node(&s.doc, &id, &headers)?;
    let n = &mut s.doc.nodes[node];
    report.error = report.error.chars().take(2000).collect();
    report.revision = report.revision.chars().take(180).collect();
    let compile_changed = report.revision != n.report.revision || report.applied != n.report.applied || report.running != n.report.running
        || ["listening_ports", "ephemeral_port_range"].iter().any(|key| report.system.get(*key) != n.report.system.get(*key));
    let persist = if let Some(session) = session {
        if !report.traffic.is_empty() { return Err(error(StatusCode::BAD_REQUEST, "请通过流量分页上报统计")); }
        let mut uploads = app.traffic_uploads.lock().unwrap();
        let slot = uploads.entry(id).or_insert_with(|| Incoming::new(session));
        if slot.session != session { *slot = Incoming::new(session); }
        report.traffic = std::mem::take(&mut n.report.traffic);
        report.revision != n.report.revision || report.applied != n.report.applied
            || report.running != n.report.running || report.error != n.report.error
            || report.system["agent_version"] != n.report.system["agent_version"]
    } else {
        app.traffic_uploads.lock().unwrap().remove(&id);
        report != n.report
    };
    let mut candidate = s.doc.clone();
    let at = now();
    candidate.nodes[node].report = report;
    candidate.nodes[node].seen = at;
    let materialized = if session.is_none() {
        materialize_node_first_use(&mut candidate, node, at)?
    } else {
        false
    };
    if materialized {
        s.commit(candidate)?;
    } else {
        s.doc = candidate;
    }
    let n = &s.doc.nodes[node];
    let desired = n.desired.as_ref().map(|desired| {
        require_config_agent_checked(n, &desired.config, false).map(|()| desired.clone())
    }).transpose();
    if compile_changed { s.compiled.configs.take(); }
    if let Some(job) = s.doc.jobs.last().filter(|j| j.state == "degraded") {
        let restored = job.before.iter().all(|(id, old)| {
            s.doc
                .nodes
                .iter()
                .find(|n| &n.id == id)
                .map(|n| {
                    n.desired.as_ref().map(|d| d.config.clone())
                        == Some(
                            old.as_ref()
                                .map(|d| d.config.clone())
                                .unwrap_or_else(empty_config),
                        )
                        && n.report.applied
                        && n.report.running
                        && n.desired.as_ref().map(|d| &d.revision) == Some(&n.report.revision)
                })
                .unwrap_or(false)
        });
        if restored {
            let mut next = s.doc.clone();
            finish_job(next.jobs.last_mut().unwrap(), "rolled_back", "离线节点已重新连接，全部恢复配置均已确认".into());
            if let Err(e) = s.commit(next) {
                publish_storage_error(app, s.doc.jobs.last_mut().unwrap(), format!("保存发布结果失败: {e:#}"));
                return Err(e.into());
            }
            return Ok(Json(desired?));
        }
    }
    // Heartbeats stay in memory; only version/result changes require a database write.
    if persist || materialized {
        s.save()?;
    }
    Ok(Json(desired?))
}
async fn diagnose(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(request): Json<ProbeRequest>,
) -> ApiResult<Json<Value>> {
    let _guard = app
        .probe_lock
        .try_lock()
        .map_err(|_| error(StatusCode::CONFLICT, "已有探测正在进行"))?;
    let doc = {
        let s = app.store.lock().unwrap();
        if s.doc.busy() {
            return Err(error(StatusCode::CONFLICT, "发布期间不能进行诊断"));
        }
        s.doc.applied_view()
    };
    let line = doc
        .lines
        .iter()
        .find(|l| l.id == id)
        .ok_or_else(|| error(StatusCode::BAD_REQUEST, "请先发布该线路"))?;
    let local_node = chain_panel::local_agent::node_id(app.token_file.parent().unwrap());
    let result = match tokio::time::timeout(
        Duration::from_secs(40),
        probe(&app.xray, line, &doc, &request, local_node.as_deref()),
    )
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => json!({"ok":false,"detail":format!("{e:#}"),"checked_at":now()}),
        Err(_) => {
            json!({"ok":false,"detail":"探测超时；UDP/TCP 回显模式需要目标提供相应回显服务","checked_at":now()})
        }
    };
    {
        let mut s = app.store.lock().unwrap();
        monitor_api::record_manual_probe(&mut s.doc, line, &request, result.clone());
        s.doc.checks.insert(id, result.clone());
        s.save()?;
    }
    Ok(Json(result))
}

static WEB: include_dir::Dir<'_> = include_dir::include_dir!("$CHAIN_EMBED_WEB");

async fn web_asset(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with("api/") {
        return error(StatusCode::NOT_FOUND, "接口不存在").into_response();
    }
    let path = if path.is_empty() || matches!(path, "admin" | "admin/" | "query" | "query/") {
        "index.html"
    } else {
        path
    };
    let Some(file) = WEB.get_file(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = if path.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if path.ends_with(".js") {
        "text/javascript; charset=utf-8"
    } else if path.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else if path.ends_with(".webmanifest") {
        "application/manifest+json; charset=utf-8"
    } else if path.ends_with(".json") {
        "application/json; charset=utf-8"
    } else if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".ico") {
        "image/x-icon"
    } else {
        "application/octet-stream"
    };
    ([(axum::http::header::CONTENT_TYPE, mime)], file.contents()).into_response()
}

#[cfg(test)]
mod web_tests {
    use super::*;

    struct RoutingTestRequest(reqwest::RequestBuilder, Option<Router>);
    impl RoutingTestRequest {
        fn json(self, value: &impl serde::Serialize) -> Self {
            Self(self.0.json(value), self.1)
        }
        async fn send(self) -> Result<reqwest::Response> {
            use hyper::service::Service;
            let Some(router) = self.1 else { return Ok(self.0.send().await?); };
            let request: axum::http::Request<reqwest::Body> = self.0.build()?.try_into()?;
            let response = hyper_util::service::TowerToHyperService::new(router)
                .call(request.map(axum::body::Body::new)).await?;
            let (parts, body) = response.into_parts();
            Ok(axum::http::Response::from_parts(parts, axum::body::to_bytes(body, 1024 * 1024).await?).into())
        }
    }

    #[tokio::test]
    async fn client_routing_admin_api_persists_separately_and_reports_upstream_failure()
    -> Result<()> {
        use reqwest::Method;
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("panel.db");
        let app = fleet_api::tests::app(dir.path());
        {
            let mut store = app.store.lock().unwrap();
            store.conn = open_panel_database(&db)?;
            store.commit(rental_public::tests::document())?;
        }
        let document_body =
            || {
                app.store.lock().unwrap().conn.query_row(
                    "SELECT body FROM state WHERE id=1",
                    [],
                    |r| r.get::<_, String>(0),
                )
            };
        let original = document_body()?;
        app.sessions.lock().unwrap().insert(
            digest("batch3"),
            Session {
                actor: Actor::admin(),
                expires: now() + 300,
                delegated_by: None,
            },
        );
        for role in [Role::Ops, Role::Finance, Role::Viewer] {
            let id = format!("{role:?}");
            let actor = Actor {
                id: id.clone(),
                name: id.clone(),
                role,
            };
            app.store
                .lock()
                .unwrap()
                .doc
                .operator_members
                .push(OperatorMember {
                    id: id.clone(),
                    name: id.clone(),
                    role,
                    token_hash: String::new(),
                    created_at: now(),
                    revoked_at: 0,
                });
            app.sessions.lock().unwrap().insert(
                digest(&id),
                Session {
                    actor,
                    expires: now() + 300,
                    delegated_by: None,
                },
            );
        }
        let lock = RoutingSyncLock::default();
        let router = routing_routes(lock.clone())
            .layer(middleware::from_fn_with_state(app.clone(), guard))
            .with_state(app.clone());
        let stop = tokio_util::sync::CancellationToken::new();
        let (addr, in_process, server) = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => {
                let addr = listener.local_addr()?.to_string();
                let shutdown = stop.clone().cancelled_owned();
                let server = tokio::spawn(async move {
                    axum::serve(listener, router).with_graceful_shutdown(shutdown).await
                });
                (addr, None, Some(server))
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied =>
                ("localhost".into(), Some(router), None),
            Err(e) => return Err(e.into()),
        };
        let client = reqwest::Client::builder().no_proxy().build()?;
        let request = |method, path: &str, user: &str| {
            RoutingTestRequest(client
                .request(method, format!("http://{addr}/api/routing/{path}"))
                .header("x-chain-request", "1")
                .header("cookie", format!("chain_session={user}")), in_process.clone())
        };
        let admin = |method, path: &str| request(method, path, "batch3");
        for (method, path) in [
            (Method::GET, "sources"),
            (Method::PUT, "sources/settings"),
            (Method::POST, "sync"),
            (Method::GET, "modules"),
            (Method::POST, "modules"),
            (Method::DELETE, "modules/id"),
            (Method::POST, "modules/reset-presets"),
            (Method::GET, "modules/raw"),
            (Method::PUT, "modules/raw"),
            (Method::GET, "profiles"),
            (Method::POST, "profiles"),
            (Method::DELETE, "profiles/id"),
            (Method::POST, "profiles/reset-presets"),
            (Method::GET, "profiles/raw"),
            (Method::PUT, "profiles/raw"),
            (Method::POST, "preview"),
        ] {
            for user in ["Ops", "Finance", "Viewer"] {
                assert_eq!(
                    request(method.clone(), path, user).send().await?.status(),
                    StatusCode::FORBIDDEN
                );
            }
            assert_eq!(
                request(method, path, "").send().await?.status(),
                StatusCode::UNAUTHORIZED
            );
        }
        let initial: Value = admin(Method::GET, "sources").send().await?.json().await?;
        assert_eq!(initial["sources"].as_array().unwrap().len(), 44);
        assert_eq!(initial["settings"]["interval_hours"], 24);
        assert_eq!(initial["settings"]["auto_sync"], true);
        assert_eq!(initial["active_snapshot_id"], Value::Null);
        let mut settings = json!({"auto_sync":false,"interval_hours":168,"mirror":"jsdelivr",
            "custom_sources":[{"set_id":"local-test","name":"SSRF","behavior":"classical","url":"https://localhost/test.list"}]});
        admin(Method::PUT, "sources/settings")
            .json(&settings)
            .send()
            .await?
            .error_for_status()?;
        settings["interval_hours"] = json!(0);
        assert_eq!(
            admin(Method::PUT, "sources/settings")
                .json(&settings)
                .send()
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            admin(Method::POST, "sync")
                .json(&json!({"source_ids":["typo"]}))
                .send()
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        let select = json!({"source_ids":["local-test"]});
        {
            let _guard = lock.lock().await;
            let view: Value = admin(Method::GET, "sources").send().await?.json().await?;
            assert_eq!(view["syncing"], true);
            assert_eq!(
                admin(Method::POST, "sync")
                    .json(&select)
                    .send()
                    .await?
                    .status(),
                StatusCode::CONFLICT
            );
        }
        let failed = admin(Method::POST, "sync").json(&select).send().await?;
        assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
        let failed: Value = failed.json().await?;
        assert_eq!(failed["success"], false);
        assert!(failed["error"].as_str().unwrap().contains("local-test"));
        assert_eq!(failed["results"][0]["set_id"], "local-test");
        let view: Value = admin(Method::GET, "sources").send().await?.json().await?;
        let source = view["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["set_id"] == "local-test")
            .unwrap();
        assert_eq!(source["last_error"], failed["results"][0]["last_error"]);
        assert!(source["last_error"].as_str().unwrap().contains("公网"));
        assert_eq!(view["syncing"], false);
        assert_eq!(view["settings"]["interval_hours"], 168);

        let raw: Value = admin(Method::GET, "modules/raw").send().await?.json().await?;
        let yaml = raw["content"].as_str().unwrap().to_owned();
        assert_eq!(modules::modules_from_yaml(&yaml)?, modules::presets());
        let put_yaml = |text: String| {
            admin(Method::PUT, "modules/raw").json(&json!({"content": text}))
        };
        let invalid = yaml.replace("DOMAIN-SUFFIX,qiludev.com,DIRECT", "MATCH,DIRECT");
        let response = put_yaml(invalid).send().await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.text().await?.contains("齐鲁内网"));
        assert_eq!(
            admin(Method::GET, "modules/raw")
                .send()
                .await?
                .json::<Value>()
                .await?["content"],
            yaml
        );
        let mut custom = modules::presets().remove(1);
        custom.id.clear();
        custom.name = "测试出站".into();
        let saved: RoutingModule = admin(Method::POST, "modules")
            .json(&custom)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert!(uuid::Uuid::parse_str(&saved.id).is_ok());
        let mut edited = saved.clone();
        edited.name = "已编辑".into();
        admin(Method::POST, "modules")
            .json(&edited)
            .send()
            .await?
            .error_for_status()?;
        admin(Method::DELETE, "modules/desktop-wired-nic")
            .send()
            .await?
            .error_for_status()?;
        admin(Method::POST, "modules/reset-presets")
            .send()
            .await?
            .error_for_status()?;
        let mut items: Vec<RoutingModule> =
            admin(Method::GET, "modules").send().await?.json().await?;
        assert_eq!(items.len(), 7);
        assert!(items.contains(&edited) && items.contains(&modules::presets().remove(1)));
        items.reverse();
        put_yaml(serde_yaml_ng::to_string(&items)?)
            .send()
            .await?
            .error_for_status()?;
        assert_eq!(
            routing_read::<Vec<RoutingModule>>(&open_panel_database(&db)?, "modules")?,
            items
        );
        put_yaml("[]".into()).send().await?.error_for_status()?;
        assert!(
            routing_read::<Vec<RoutingModule>>(&open_panel_database(&db)?, "modules")?.is_empty()
        );
        assert_eq!(document_body()?, original);
        stop.cancel();
        if let Some(server) = server { server.await??; }
        Ok(())
    }

    fn country_router(app: &App) -> Router {
        app.sessions.lock().unwrap().insert(digest("batch2"), Session {
            actor: Actor::admin(), expires: now() + 300, delegated_by: None,
        });
        countries_routes().route("/api/state", get(state_view))
            .layer(middleware::from_fn_with_state(app.clone(), guard)).with_state(app.clone())
    }

    async fn country_request(router: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        use axum::body::{Body, to_bytes};
        use hyper::service::Service;
        let request = Request::builder().method(method).uri(path).header("cookie", "chain_session=batch2")
            .header("content-type","application/json").header("x-chain-request","1")
            .body(if body.is_null() { Body::empty() } else { Body::from(body.to_string()) }).unwrap();
        let response = hyper_util::service::TowerToHyperService::new(router.clone()).call(request).await.unwrap();
        let status = response.status();
        (status, serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap())
    }

    #[tokio::test]
    async fn client_routing_overrides_leave_publication_and_desired_revision_intact() {
        let dir = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(dir.path());
        let router = country_router(&app);
        let mut doc = rental_public::tests::document();
        doc.nodes[0].name = "香港".into();
        for line in &mut doc.lines {
            line.access.tls.mode = "auto".into();
        }
        doc.externals.push(External { id:"uk".into(), name:"sharon-hk-bage-uk".into(), url:"trojan://pass@relay.example:443".into() });
        doc.lines[0].chain = vec!["external:uk".into()];
        doc.applied_lines = doc.lines.clone();
        doc.applied_externals = doc.externals.clone();
        doc.nodes[0].desired = Some(Desired { revision:"published-revision".into(), config:compile(&doc).unwrap()["server"].clone() });
        doc.applied_nodes = doc.nodes.clone();
        app.store.lock().unwrap().commit(doc).unwrap();

        let baseline = snapshot(&app.store.lock().unwrap());
        assert_eq!(baseline["lines"][0]["published"], true);
        assert_eq!(baseline["nodes"][0]["desired_revision"], "published-revision");
        assert_eq!(baseline["nodes"][0]["country"]["code"], "HK");
        assert_eq!(baseline["lines"][0]["country"]["code"], "GB");
        assert_eq!(baseline["externals"][0]["country"]["code"], "GB");
        let targets = ["line:one", "external:uk", "node:server"];
        for (input, expected) in [(Some("lu"), "LU"), (None, "GB")] {
            let (status, _) = country_request(&router, "POST", "/api/routing/countries",
                json!({"targets":targets,"country":input})).await;
            assert_eq!(status, StatusCode::OK);
            let (status, view) = country_request(&router, "GET", "/api/state", Value::Null).await;
            assert_eq!(status, StatusCode::OK);
            let snapshot = snapshot(&app.store.lock().unwrap());
            assert_eq!(snapshot["lines"][0]["published"], true);
            assert_eq!(snapshot["nodes"][0]["desired_revision"], baseline["nodes"][0]["desired_revision"]);
            assert_eq!(view["lines"][0], snapshot["lines"][0]);
            assert_eq!(view["lines"][0]["country"]["code"], expected);
            assert_eq!(view["externals"][0]["country"]["code"], expected);
            assert_eq!(view["nodes"][0]["country"]["code"], if input.is_some() { "LU" } else { "HK" });
            assert_eq!(view["lines"][0]["country"]["source"], if input.is_some() { "manual" } else { "name" });
            for role in [Role::Ops, Role::Finance, Role::Viewer] {
                let projected = chain_panel::security::state_for(view.clone(), &Actor { role, ..Actor::admin() });
                assert!(projected["lines"][0].get("country").is_none() && projected["nodes"][0].get("country").is_none());
                assert!(!role.allows("GET","/api/routing/countries/raw") && !role.allows("POST","/api/routing/countries"));
            }
        }
    }

    #[tokio::test]
    async fn client_routing_yaml_rejects_bad_writes_detects_conflicts_and_recovers() {
        const RAW: &str = "/api/routing/countries/raw";
        const UPDATE: &str = "/api/routing/countries";
        let dir = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(dir.path());
        app.store.lock().unwrap().doc = rental_public::tests::document();
        let router = country_router(&app);
        let path = app.countries_path();
        let (status, initial) = country_request(&router, "GET", RAW, Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(initial["path"], json!(path));
        assert!(!path.exists());
        let yaml = "# keep my comment\noverrides: {'line:one': uk}\ncustom_keywords: {'My Keyword': hk}\n";
        let (status, saved) = country_request(&router, "PUT", RAW, json!({"content":yaml,"expected_etag":initial["etag"]})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(saved["etag"], digest(yaml));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), yaml);
        for (route, body) in [
            (RAW,json!({"content":"overrides:\n  'line:one': \"unterminated\n"})),
            (RAW,json!({"content":"overrides: {bad: US}"})),
            (RAW,json!({"content":"overrides: {'node:n': ABC}"})),
            (RAW,json!({"content":"typo: {}"})),
            (RAW,json!({"content":" ".repeat(256 * 1024 + 1)})),
            (UPDATE,json!({"targets":["line:one","bad:two"],"country":"US"})),
            (UPDATE,json!({"targets":["external:ok"],"country":"9U"})),
            (UPDATE,json!({"targets":["line:one"],"country":123})),
        ] {
            let method = if route == RAW { "PUT" } else { "POST" };
            let (status, body) = country_request(&router, method, route, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(!body["error"].as_str().unwrap().is_empty());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), yaml);
        }
        let external_edit = yaml.replace("uk", "jp");
        std::fs::write(&path, &external_edit).unwrap();
        let (status, err) = country_request(&router, "PUT", RAW, json!({"content":yaml,"expected_etag":saved["etag"]})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(err["error"], "配置文件已在外部修改，请刷新后重试");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), external_edit);
        assert_eq!(country_request(&router,"GET","/api/state",Value::Null).await.1["lines"][0]["country"]["code"], "JP");
        let broken = "overrides:\n  'line:one': \"jp\n";
        std::fs::write(&path, broken).unwrap();
        let (status, view) = country_request(&router, "GET", "/api/state", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(view["lines"][0]["country"]["code"], "JP");
        let (_, raw) = country_request(&router, "GET", RAW, Value::Null).await;
        assert!(raw["error"].as_str().unwrap().contains("at line"), "{raw}");
        assert_eq!(view["countries_error"], raw["error"]);
        assert_eq!(raw["content"], broken);
        assert_eq!(raw["etag"], digest(broken));
        assert_eq!(country_request(&router, "POST", UPDATE, json!({"targets":["line:one"],"country":null})).await.0, StatusCode::CONFLICT);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        assert_eq!(country_request(&router, "PUT", RAW, json!({"content":yaml,"expected_etag":raw["etag"]})).await.0, StatusCode::OK);
        let (_, view) = country_request(&router, "GET", "/api/state", Value::Null).await;
        assert!(view.get("countries_error").is_none());
        assert_eq!(view["lines"][0]["country"]["code"], "GB");
        assert_eq!(country_request(&router, "POST", UPDATE, json!({"targets":["line:one"],"country":""})).await.0, StatusCode::OK);
        let (_, raw) = country_request(&router, "GET", RAW, Value::Null).await;
        let cfg: CountriesConfig = serde_yaml_ng::from_str(raw["content"].as_str().unwrap()).unwrap();
        assert_eq!(cfg.custom_keywords["my keyword"], "HK");
        assert!(cfg.overrides.is_empty() && raw["error"].is_null());
    }

    #[test]
    fn client_ip_uses_the_same_prefix_for_trusted_headers_and_direct_peers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", "2606:4700:a:b::1111".parse().unwrap());
        let forwarded = client_ip(&headers, Some("::ffff:127.0.0.1".parse().unwrap()));
        let direct = client_ip(&HeaderMap::new(), Some("2606:4700:a:b::2222".parse().unwrap()));
        assert_eq!(forwarded, direct);
        assert_eq!(direct.to_string(), "2606:4700:a:b::");
        assert_eq!(client_ip(&headers, Some("::ffff:1.1.1.1".parse().unwrap())).to_string(), "1.1.1.1");
        headers.remove("x-real-ip");
        headers.append("x-forwarded-for", "192.0.2.3".parse().unwrap());
        headers.append("x-forwarded-for", "192.0.2.4, 2606:4700:a:b::3333".parse().unwrap());
        assert_eq!(client_ip(&headers, Some("::ffff:127.0.0.1".parse().unwrap())), direct);
    }

    #[test]
    fn batch3_legacy_database_migrates_atomically_and_audit_writes_only_its_table() {
        use chain_panel::resources::{Ledger, Resource};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("panel.db");
        let mut old = Document::default();
        let at = now();
        old.subscriptions.push(serde_json::from_value(json!({"id":"s","token_hash":"token","name":"订阅","created":at,"line_ids":[],
            "clients":[{"key":"hwid:h","ip":"192.0.2.1","user_agent":"app","last_seen":at,"first_seen":at,"pulls":7}],
            "rejected":[{"at":at,"ip":"192.0.2.2","user_agent":"x","reason":"denied"}]})).unwrap());
        let key = "plan:test";
        old.customer_plans.push(chain_panel::plans::Plan { id:"test".into(), name:"套餐".into(), customer_id:"c".into(), monthly_gib:1.0, members:vec![] });
        old.resources.resources.push(Resource { id:key.into(), ..Default::default() });
        old.resources.ledgers.insert(key.into(), Ledger {cycle:10, ..Default::default()});
        old.customer_ledgers.insert(key.into(), Ledger {cycle:20, ..Default::default()});
        for i in 0..=MAX_OPERATOR_AUDIT {
            old.operator_audit.push(OperatorAudit { id:i.to_string(), at, actor:Actor::admin(), method:"POST".into(),
                path:"/api/preview".into(), target:None, response_status:Some(200) });
        }
        let body = serde_json::to_string(&old).unwrap();
        {
            let legacy = Connection::open(&path).unwrap();
            legacy.execute_batch("CREATE TABLE state(id INTEGER PRIMARY KEY,body TEXT NOT NULL)").unwrap();
            legacy.execute("INSERT INTO state VALUES(1,?1)", [&body]).unwrap();
        }
        let conn = open_panel_database(&path).unwrap();
        conn.execute_batch("CREATE TRIGGER fail_migration BEFORE INSERT ON resource_ledgers BEGIN SELECT RAISE(ABORT,'migration failed'); END").unwrap();
        assert!(load_document(&conn).is_err());
        assert_eq!(conn.query_row("SELECT body FROM state", [], |r| r.get::<_,String>(0)).unwrap(), body);
        assert_eq!(conn.query_row("SELECT count(*) FROM subscription_runtime", [], |r| r.get::<_,usize>(0)).unwrap(), 0);
        conn.execute_batch("DROP TRIGGER fail_migration").unwrap();
        let doc = load_document(&conn).unwrap();
        assert_eq!(doc.subscriptions, old.subscriptions);
        assert_eq!((doc.resources.ledgers[key].cycle, doc.customer_ledgers[key].cycle), (10,20));
        assert_eq!((doc.operator_audit.len(), doc.operator_audit[0].id.as_str()), (MAX_OPERATOR_AUDIT,"1"));
        let main: Document = serde_json::from_str(&conn.query_row("SELECT body FROM state", [], |r| r.get::<_,String>(0)).unwrap()).unwrap();
        assert!(main.operator_audit.is_empty() && main.customer_ledgers.is_empty() && main.resources.ledgers.is_empty());
        assert!(main.subscriptions[0].clients.is_empty() && main.subscriptions[0].rejected.is_empty());
        conn.execute_batch("CREATE TRIGGER protect_config BEFORE UPDATE ON state BEGIN SELECT RAISE(ABORT,'audit rewrote config'); END").unwrap();
        let app = fleet_api::tests::app(dir.path());
        *app.store.lock().unwrap() = Store {conn, doc, compiled:Default::default()};
        let audit = || record_operator_audit(&app, Actor::admin(), "POST".into(), "/api/preview".into(), None, 200);
        audit().unwrap();
        app.store.lock().unwrap().conn.execute_batch("CREATE TRIGGER fail_trim BEFORE DELETE ON operator_audit_log BEGIN SELECT RAISE(ABORT,'trim failed'); END").unwrap();
        assert!(audit().is_err());
        let mut store = app.store.lock().unwrap();
        let restored = load_document(&store.conn).unwrap();
        assert_eq!(restored.operator_audit[0].id, "2");
        assert_eq!(restored.operator_audit.len(), MAX_OPERATOR_AUDIT);
        assert_eq!(serde_json::to_value(&restored).unwrap(), serde_json::to_value(&store.doc).unwrap());
        let backup = dir.path().join("backup.db");
        store.conn.execute("VACUUM INTO ?1", [backup.to_str().unwrap()]).unwrap();
        assert_eq!(serde_json::to_value(load_document(&Connection::open(backup).unwrap()).unwrap()).unwrap(), serde_json::to_value(restored).unwrap());
        store.conn.execute_batch("DROP TRIGGER protect_config").unwrap();
        store.doc.subscriptions.clear();
        store.doc.customer_plans.clear();
        store.doc.resources.resources.clear();
        store.doc.customer_ledgers.clear();
        store.doc.resources.ledgers.clear();
        store.save().unwrap();
        assert_eq!(store.conn.query_row("SELECT (SELECT count(*) FROM subscription_runtime)+(SELECT count(*) FROM resource_ledgers)", [], |r| r.get::<_,usize>(0)).unwrap(), 0);
    }

    #[tokio::test]
    async fn batch3_publish_commit_failure_keeps_applied_snapshot_and_recovery_data() {
        let dir = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(dir.path());
        let mut doc = rental_public::tests::document();
        let old = doc.applied_lines.clone();
        doc.lines[0].name = "new".into();
        let job = Job { id:id(), actor:None, state:"publishing".into(), started:now(), events:vec![], order:vec![],
            before:BTreeMap::from([("server".into(),None)]), target:BTreeMap::from([("server".into(),Desired {revision:"new".into(),config:json!({})})]),
            lines:doc.lines.clone(), nodes:doc.nodes.clone(), externals:vec![], exit_groups:vec![], legacy_configs:vec![] };
        doc.jobs.push(job.clone());
        {
            let mut store = app.store.lock().unwrap();
            store.commit(doc).unwrap();
            store.conn.execute_batch("PRAGMA query_only=ON").unwrap();
        }
        run_publish(app.clone(), job.clone(), false).await;
        {
            let store = app.store.lock().unwrap();
            assert_eq!(store.doc.applied_lines, old);
            assert_eq!(store.doc.jobs[0].state, "publishing");
            assert!(!store.doc.jobs[0].before.is_empty() && !store.doc.jobs[0].target.is_empty());
            assert!(store.doc.jobs[0].events.last().unwrap().message.contains("保存发布结果失败"));
            assert_eq!(load_document(&store.conn).unwrap().applied_lines, old);
            store.conn.execute_batch("PRAGMA query_only=OFF").unwrap();
        }
        run_publish(app.clone(), job.clone(), false).await;
        let store = app.store.lock().unwrap();
        let saved = load_document(&store.conn).unwrap();
        assert_eq!(saved.applied_lines, job.lines);
        let done = &saved.jobs[0];
        assert_eq!(done.state, "applied");
        assert!(done.before.is_empty() && done.target.is_empty() && done.lines.is_empty() && done.nodes.is_empty());
        let mut recovered = job;
        finish_job(&mut recovered, "degraded", "等待恢复".into());
        assert!(!recovered.before.is_empty() && recovered.target.is_empty());
        finish_job(&mut recovered, "rolled_back", "已恢复".into());
        assert!(recovered.before.is_empty());
    }

    #[test]
    fn batch3_state_reuses_compilation_and_invalidates_on_draft_or_port_changes() {
        let dir = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(dir.path());
        let node = rental_public::tests::document().nodes.remove(0);
        edit(&app, |doc| { doc.nodes.push(node); Ok(()) }).unwrap();
        {
            let store = app.store.lock().unwrap();
            assert!(snapshot(&store).get("compile_error").is_none());
            assert!(store.compiled.configs.get().unwrap().is_ok());
        }
        edit(&app, |doc| {doc.nodes[0].report.system = json!({"listening_ports":"invalid"}); Ok(())}).unwrap();
        {
            let store = app.store.lock().unwrap();
            assert!(store.compiled.configs.get().is_none());
            assert!(snapshot(&store)["compile_error"].as_str().unwrap().contains("监听端口"));
        }
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer fixture".parse().unwrap());
        app.store.lock().unwrap().doc.nodes[0].token_hash = digest("fixture");
        let response = record_report(&app, "server".into(), headers, Report { system: json!({"listening_ports":[]}), ..Default::default() }, Some(uuid::Uuid::new_v4())).unwrap();
        assert!(response.0.is_none());
        let store = app.store.lock().unwrap();
        assert!(store.compiled.configs.get().is_none());
        assert!(snapshot(&store).get("compile_error").is_none());
    }

    #[test]
    fn reconnecting_agent_must_support_the_staged_config_before_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(dir.path());
        let config = json!({"inbounds":[{"streamSettings":{"network":"ws"}}],
            "_chain":[{"limits":{"quota_cycle":"one_time"},"access_policy":{"policy":{"exempt_client_ips":["192.0.2.1"]}}}]});
        let mut node = rental_public::tests::document().nodes.remove(0);
        node.token_hash = digest("fixture");
        node.seen = 0;
        node.desired = Some(Desired { revision:"staged".into(), config:config.clone() });
        let id = node.id.clone();
        let name = node.name.clone();
        app.store.lock().unwrap().doc.nodes.push(node);
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer fixture".parse().unwrap());
        let send = |system: Value| record_report(&app, id.clone(), headers.clone(),
            Report {revision:"staged".into(), system, ..Default::default()}, None);
        let mut system = json!({"client_ip_limit_version":1});
        for (key, version, feature) in [
            ("ws_inbound_version", 1, "WebSocket"), ("client_ip_limit_version", 2, "IP"), ("quota_cycle_version", 1, "流量重置"),
        ] {
            let error = send(system.clone()).err().unwrap().1;
            assert!(error.contains(&format!("请先升级节点 {name} 的 Agent")) && error.contains(feature));
            let store = app.store.lock().unwrap();
            assert!(store.doc.nodes[0].seen > 0);
            assert_eq!(store.doc.nodes[0].report.system, system);
            assert_eq!(store.doc.nodes[0].desired.as_ref().unwrap().config, config);
            system[key] = json!(version);
        }
        assert_eq!(send(system).unwrap().0.unwrap().config, config);
    }

    #[test]
    fn reality_default_port_and_publication_cannot_silently_fall_back() {
        let node = Node { id:"node".into(),name:"node".into(),host:"proxy.example".into(),
            reality:Reality::new(String::new(),String::new()),token_hash:String::new(),seen:0,report:Report::default(),desired:None };
        let mut doc = Document { nodes:vec![node],..Default::default() };
        let input = json!({"name":"proxy","kind":"vless","hops":[{"node_id":"node"}],
            "access":{"reality":{"target":"cover.example:443","server_name":"cover.example"}}});
        let first = put_line(&mut doc,serde_json::from_value(input.clone()).unwrap()).unwrap();
        assert_eq!(first.hops[0].port,443);
        assert!(put_line(&mut doc,serde_json::from_value(input.clone()).unwrap()).err().unwrap().to_string().contains("443"));
        let mut explicit = input.clone(); explicit["hops"][0]["port"] = json!(24443);
        let second = put_line(&mut doc,serde_json::from_value(explicit).unwrap()).unwrap();
        let mut edit = serde_json::to_value(&second).unwrap(); edit["hops"][0].as_object_mut().unwrap().remove("port");
        assert_eq!(put_line(&mut doc,serde_json::from_value(edit).unwrap()).unwrap().hops[0].port,24443);
        doc.lines.clear(); doc.nodes[0].report.system["listening_ports"] = json!([443]);
        assert!(put_line(&mut doc,serde_json::from_value(input.clone()).unwrap()).is_err());
        let mut missing = input; missing["access"] = json!({});
        assert!(put_line(&mut doc,serde_json::from_value(missing).unwrap()).is_err());
    }

    #[test]
    fn reality_node_defaults_require_no_cover_domain_until_a_line_is_created() {
        let mut input: NodeInput = serde_json::from_value(json!({"name":"node","host":"proxy.example"})).unwrap();
        assert!(input.target.is_empty() && input.server_name.is_empty());
        validate_node(&input).unwrap();
        input.target = "cover.example:443".into();
        assert!(validate_node(&input).is_err());
        input.server_name = "cover.example".into();
        validate_node(&input).unwrap();
        input.target.clear();
        assert!(validate_node(&input).is_err());
    }

    #[tokio::test]
    async fn p0_clone_commits_new_identity_and_source_policy_together() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = fleet_api::tests::app(dir.path());
        let mut node = rental_public::tests::document().nodes.remove(0);
        node.reality = Reality::new("origin.example:443".into(), "origin.example".into());
        app.store.lock().unwrap().doc.nodes.push(node);
        let create = |input: Value| save_line(State(app.clone()), Json(serde_json::from_value(input).unwrap()));
        let clone_line_request = |input: Value| clone_line(State(app.clone()), Json(serde_json::from_value(input).unwrap()));
        let mut input = json!({"name":"源","hops":[{"node_id":"server"}],"access":{"shared_port":true,
            "publish_host":"  [2001:db8::12]  ", "publish_port":8443,
            "reality":{"target":"cover.example:443","server_name":"cover.example"}}});
        let Json(source) = create(input.clone()).await.unwrap();
        assert!(clone_line_request(input.clone()).await.unwrap_err().1.contains("需要指定源线路"));
        assert_eq!(source["access"]["publish_host"], "2001:db8::12");
        let source_id = source["id"].as_str().unwrap();
        let policy = chain_panel::rules::Policy { max_connections: Some(5), ..Default::default() };
        edit(&app, |doc| {
            doc.access_policies.insert(source_id.into(), policy.clone());
            doc.rentals.insert(source_id.into(), Rental { expires_at: 123, ..Default::default() });
            Ok(())
        }).unwrap();
        input["copy_policy_from"] = json!(source_id);
        input["name"] = json!("源 · 副本");
        input["access"]["publish_port"] = Value::Null;
        input["access"]["shared_port"] = json!(false);
        let Json(clone) = clone_line_request(input.clone()).await.unwrap();
        assert_ne!(clone["id"], source["id"]);
        assert_ne!(clone["hops"][0]["uuid"], source["hops"][0]["uuid"]);
        assert_ne!(clone["hops"][0]["port"], source["hops"][0]["port"]);
        assert_ne!(clone["access"]["password"], source["access"]["password"]);
        assert_eq!(clone["access"]["publish_host"], source["access"]["publish_host"]);
        assert!(clone["access"].get("publish_port").is_none());
        let clone_id = clone["id"].as_str().unwrap();
        for (host, port, error) in [("https://bad.example", 1, "公网发布地址"), ("bad.example/path", 1, "公网发布地址"),
            ("bad.example:443", 1, "公网发布地址"), ("ok.example", 0, "公网发布端口")] {
            let mut invalid = input.clone();
            invalid["access"]["publish_host"] = json!(host);
            invalid["access"]["publish_port"] = json!(port);
            assert!(create(invalid).await.unwrap_err().1.contains(error));
        }
        input["copy_policy_from"] = json!("deleted-source");
        assert!(create(input).await.unwrap_err().1.contains("克隆源线路不存在"));
        let store = app.store.lock().unwrap();
        let saved = load_document(&store.conn)?;
        assert_eq!(saved.lines.len(), 2);
        assert_eq!(saved.access_policies.len(), 2);
        assert_eq!(saved.access_policies[clone_id], policy);
        assert!(!saved.rentals.contains_key(clone_id));
        Ok(())
    }

    #[tokio::test]
    async fn p0_clone_reuses_redacted_manual_key_on_the_source_panel() -> Result<()> {
        use openssl::{asn1::Asn1Time, bn::BigNum, hash::MessageDigest, pkey::PKey, x509::{X509, X509NameBuilder}};
        let key = PKey::generate_ed25519()?;
        let mut name = X509NameBuilder::new()?;
        name.append_entry_by_text("CN", "origin.example")?;
        let name = name.build();
        let mut cert = X509::builder()?;
        cert.set_version(2)?;
        cert.set_serial_number(BigNum::from_u32(1)?.to_asn1_integer()?.as_ref())?;
        cert.set_subject_name(&name)?;
        cert.set_issuer_name(&name)?;
        cert.set_pubkey(&key)?;
        cert.set_not_before(Asn1Time::days_from_now(0)?.as_ref())?;
        cert.set_not_after(Asn1Time::days_from_now(1)?.as_ref())?;
        cert.sign(&key, MessageDigest::null())?;
        let tls = Tls {mode:"manual".into(), domain:"origin.example".into(),
            cert:String::from_utf8(cert.build().to_pem()?)?, key:String::from_utf8(key.private_key_to_pem_pkcs8()?)?,
            ..Default::default()};
        let dir = tempfile::tempdir()?;
        let app = fleet_api::tests::app(dir.path());
        let mut doc = rental_public::tests::document();
        doc.lines.truncate(1);
        doc.lines[0].access.tls = tls.clone();
        app.store.lock().unwrap().doc = doc;
        let mut input = json!({"copy_policy_from":"one","name":"远端副本","hops":[{"node_id":"server"}],
            "access":{"protocol":"trojan","tls":{"mode":"manual","domain":tls.domain,"cert":tls.cert}}});
        let clone = |input: Value| clone_line(State(app.clone()), Json(serde_json::from_value(input).unwrap()));
        let Json(reply) = clone(input.clone()).await.unwrap();
        assert_eq!(reply["access"]["tls"]["key"], "");
        let saved = load_document(&app.store.lock().unwrap().conn)?;
        assert_eq!(saved.lines.iter().find(|l| l.id == reply["id"]).unwrap().access.tls, tls);
        input["access"]["tls"]["cert"] = json!("different certificate");
        assert!(clone(input).await.unwrap_err().1.contains("请填写匹配的私钥"));
        assert_eq!(app.store.lock().unwrap().doc.lines.len(), 2);
        Ok(())
    }

    #[test]
    fn custom_proxy_credentials_survive_create_edit_compile_and_export() {
        for protocol in ["vless", "vmess", "tuic", "shadowsocks", "http", "socks", "trojan", "hysteria2"] {
            let node = Node { id: "node".into(), name: "node".into(), host: "proxy.example".into(),
                reality: Reality::new("example.com:443".into(), "example.com".into()),
                token_hash: String::new(), seen: 0, report: Report::default(), desired: None };
            let reality = serde_json::to_value(&node.reality).unwrap();
            let mut doc = Document { nodes: vec![node], ..Default::default() };
            let original = "00000000-0000-4000-8000-000000000001";
            let access = json!({"protocol":protocol,"username":"original-user","password":" original :密码@/?# ",
                "reality":if protocol == "vless" {json!({"target":"example.com:443","server_name":"example.com"})} else {Value::Null},
                "method":if protocol == "shadowsocks" {"aes-256-gcm"} else {""},
                "tls":{"mode":if matches!(protocol,"trojan"|"hysteria2"|"tuic") {"auto"} else {"off"},"domain":"proxy.example"}});
            let line = put_line(&mut doc, serde_json::from_value(json!({"name":"proxy","kind":"vless",
                "hops":[{"node_id":"node","port":24443,"uuid":original}],"access":access})).unwrap()).unwrap();
            compile(&doc).unwrap();
            let link = share(&line, &doc).unwrap();
            assert_eq!(line.hops[0].uuid, original);
            let mut edit = serde_json::to_value(&line).unwrap();
            edit["hops"][0]["uuid"] = json!("");
            for key in ["username", "password", "method"] { edit["access"][key] = json!(""); }
            let saved = put_line(&mut doc, serde_json::from_value(edit).unwrap()).unwrap();
            compile(&doc).unwrap();
            assert_eq!(saved.access, line.access);
            assert_eq!(saved.hops[0].uuid, original);
            assert_eq!(share(&saved, &doc).unwrap(), link, "{protocol}");
            let mut edit = serde_json::to_value(&saved).unwrap();
            let replacement = "00000000-0000-4000-8000-000000000002";
            edit["hops"][0]["uuid"] = json!(replacement);
            edit["access"]["password"] = json!(" replacement ");
            let changed = put_line(&mut doc, serde_json::from_value(edit.clone()).unwrap()).unwrap();
            compile(&doc).unwrap();
            assert_eq!(changed.hops[0].uuid, replacement);
            assert_eq!(changed.access.password, " replacement ");
            assert_ne!(share(&changed, &doc).unwrap(), link);
            let exported = chain_panel::access::mihomo_node(&changed, &doc).unwrap();
            if matches!(protocol, "vless" | "vmess" | "tuic") { assert_eq!(exported["uuid"], replacement); }
            if !matches!(protocol, "vless" | "vmess") { assert_eq!(exported["password"], " replacement "); }
            assert_eq!(serde_json::to_value(&doc.nodes[0].reality).unwrap(), reality);
            edit["hops"][0]["uuid"] = json!("invalid-uuid");
            put_line(&mut doc, serde_json::from_value(edit).unwrap()).unwrap();
            assert!(compile(&doc).is_err());
        }
    }

    #[test]
    fn business_storage_syncs_the_wal_at_commit() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_panel_database(&dir.path().join("panel.db")).unwrap();
        assert_eq!(conn.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        assert_eq!(conn.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0)).unwrap(), "wal");
    }

    #[test]
    fn ops_publication_preserves_independent_and_shared_entitlements() {
        let line: Line = serde_json::from_value(json!({"id":"line","name":"line","kind":"vless","enabled":true,"hops":[]})).unwrap();
        for shared in [false, true] {
            let mut doc = Document { lines: vec![line.clone()], applied_lines: vec![line.clone()], ..Default::default() };
            if shared {
                doc.customer_plans.push(chain_panel::plans::Plan { id:"plan".into(), name:"plan".into(), customer_id:"customer".into(), monthly_gib:10.0,
                    members: vec![chain_panel::plans::Member { id:"member".into(), name:"member".into(), line_ids:vec![line.id.clone()], monthly_gib:None }] });
            }
            doc.rentals.insert(if shared { "plan:plan" } else { "line" }.into(), Rental::default());
            assert!(authorize_publication(&doc, Role::Ops).is_ok());
            doc.lines[0].limits.monthly_gib = Some(1.0);
            assert!(authorize_publication(&doc, Role::Ops).is_err());
            assert!(authorize_publication(&doc, Role::Admin).is_ok());
            doc.lines[0] = line.clone();
            doc.lines[0].enabled = false;
            assert!(authorize_publication(&doc, Role::Ops).is_err());
            doc.lines.clear();
            assert!(authorize_publication(&doc, Role::Ops).is_err());
            doc.lines.push(line.clone());
            doc.applied_lines.clear();
            assert!(authorize_publication(&doc, Role::Ops).is_err(), "首次发布已出租线路需管理员确认");
        }
    }

    #[test]
    fn legacy_profile_publication_and_snapshot_keep_secrets_out_of_summary() {
        let node = Node {
            id: id(),
            name: "node".into(),
            host: "127.0.0.1".into(),
            reality: Reality::new("example.com:443".into(), "example.com".into()),
            token_hash: String::new(),
            seen: 0,
            report: Report::default(),
            desired: None,
        };
        let profile = LegacyConfig {
            id: id(),
            node_id: node.id.clone(),
            name: "imported".into(),
            enabled: true,
            asset_dir: String::new(),
            source_inbounds: Vec::new(),
            config: json!({"inbounds":[{"port":12345,"protocol":"shadowsocks","settings":{"password":"must-stay-private"}}],
                "outbounds":[{"protocol":"freedom"}]}),
        };
        let doc = Document {
            nodes: vec![node],
            legacy_configs: vec![profile.clone()],
            ..Default::default()
        };
        let mut store = Store { conn: Connection::open_in_memory().unwrap(), doc, compiled: Default::default() };
        let doc = &store.doc;
        let configs = compile(&doc).unwrap();
        assert!(changed(&doc, &configs).contains(&profile.node_id));
        let summary = snapshot(&store);
        assert!(!summary.to_string().contains("must-stay-private"));
        assert_eq!(summary["legacy_configs"][0]["published"], false);
        store.doc.applied_legacy_configs = vec![profile];
        assert_eq!(snapshot(&store)["legacy_configs"][0]["published"], false);
        let doc = &mut store.doc;
        doc.nodes[0].desired = Some(Desired {
            revision: "applied".into(),
            config: configs[&doc.nodes[0].id].clone(),
        });
        doc.nodes[0].report.revision = "applied".into();
        doc.nodes[0].report.applied = true;
        doc.nodes[0].report.running = true;
        store.compiled.configs.take();
        assert_eq!(snapshot(&store)["legacy_configs"][0]["published"], true);
        assert_eq!(publication_preview(&store.doc).unwrap()["affected_legacy_configs"], json!([]));
        store.doc.legacy_configs[0].config["inbounds"][0]["port"] = json!(12346);
        assert_eq!(publication_preview(&store.doc).unwrap()["affected_legacy_configs"], json!(["imported"]));
        store.doc.legacy_configs.clear();
        store.compiled.configs.take();
        assert!(changed(&store.doc, &compile(&store.doc).unwrap()).contains(&store.doc.nodes[0].id));
        let summary = snapshot(&store);
        assert_eq!(summary["legacy_configs"][0]["pending_delete"], true);
        assert_eq!(summary["legacy_configs"][0]["published"], false);
        assert!(!summary.to_string().contains("must-stay-private"));
        assert_eq!(publication_preview(&store.doc).unwrap()["affected_legacy_configs"], json!(["imported"]));
        store.doc.applied_legacy_configs.clear();
        assert_eq!(snapshot(&store)["legacy_configs"], json!([]));
    }

    #[tokio::test]
    async fn public_and_admin_entrypoints_serve_the_app() {
        for path in ["/", "/admin", "/admin/", "/query", "/query/"] {
            let response = web_asset(path.parse().unwrap()).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(
                response.headers()["content-type"],
                "text/html; charset=utf-8"
            );
        }
        assert_eq!(
            web_asset("/api/missing".parse().unwrap()).await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn p0_static_manifest_and_icons_are_served_with_their_media_types() {
        let response = web_asset("/manifest.webmanifest".parse().unwrap()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/manifest+json; charset=utf-8");
        let bytes = axum::body::to_bytes(response.into_body(), 8192).await.unwrap();
        let manifest: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(manifest["start_url"], "/admin");
        for icon in manifest["icons"].as_array().unwrap() {
            let response = web_asset(icon["src"].as_str().unwrap().parse().unwrap()).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["content-type"], icon["type"].as_str().unwrap());
        }
        assert_eq!(web_asset("/assets/portal.js".parse().unwrap()).await.status(), StatusCode::OK);
    }
}

fn main() -> Result<()> {
    #[cfg(target_os = "macos")]
    chain_panel::runtime::watch_parent()?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<()> {
    let listen = std::env::var("CHAIN_LISTEN").unwrap_or_else(|_| "127.0.0.1:8088".into());
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("无法监听 {listen}；不会停止任何现有服务"))?;
    let mut local_address = listener.local_addr()?;
    if local_address.ip().is_unspecified() {
        local_address.set_ip(if local_address.is_ipv4() {
            std::net::Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::Ipv6Addr::LOCALHOST.into()
        });
    }
    let dir = PathBuf::from(std::env::var("CHAIN_DATA_DIR").unwrap_or_else(|_| "data".into()));
    private_dir(&dir, "chain-panel")?;
    let _lock = lock_dir(&dir)?;
    chain_panel::diagnostics::append(&dir.join("diagnostics.log"), "面板启动")?;
    let token_file = dir.join("admin-token");
    if !token_file.exists() {
        atomic_write(&token_file, secret().as_bytes())?;
    }
    let token = std::fs::read_to_string(&token_file)?;
    ensure!(token.trim().len() >= 32, "管理令牌至少需要 32 个字符");
    let conn = open_panel_database(&dir.join("panel.db"))?;
    let mut doc = load_document(&conn)?;
    chain_panel::rules::seed_presets(&mut doc.rule_sources);
    let app = App {
        traffic_uploads: Default::default(),
        diagnostics: Arc::new(diagnostics_api::Broker::default()),
        store: Arc::new(Mutex::new(Store { conn, doc, compiled: Default::default() })),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        tickets: Arc::new(Mutex::new(HashMap::new())),
        admin_hash: Arc::new(Mutex::new(digest(token.trim()))),
        token_file: token_file.clone(),
        auth: Arc::new(chain_panel::security::AuthState::default()),
        secure_cookie: std::env::var("CHAIN_SECURE_COOKIE").as_deref() == Ok("1"),
        xray: std::env::var("CHAIN_XRAY_BIN")
            .unwrap_or_else(|_| "xray".into())
            .into(),
        probe_lock: Arc::new(tokio::sync::Mutex::new(())),
        apply_timeout: std::env::var("CHAIN_APPLY_TIMEOUT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(240),
        local_agent: Arc::new(tokio::sync::Mutex::new(
            chain_panel::local_agent::LocalAgent::default(),
        )),
        local_url: format!("http://{local_address}"),
    };
    let interrupted: Vec<Job> = app
        .store
        .lock()
        .unwrap()
        .doc
        .jobs
        .iter()
        .filter(|j| matches!(j.state.as_str(), "publishing" | "rolling_back"))
        .cloned()
        .collect();
    for job in interrupted {
        let a = app.clone();
        tokio::spawn(async move {
            run_publish(a, job, true).await;
        });
    }
    ensure!(
        WEB.get_file("index.html").is_some(),
        "缺少前端构建：请先在 frontend/ 执行 npm ci && npm run build，再重新编译 chain-panel"
    );
    let routing_lock = RoutingSyncLock::default();
    let router = plans_api::routes(sharing_api::routes(diagnostics_api::routes(monitor_api::routes(fleet_api::routes(Router::new())))))
        .fallback(get(web_asset))
        .route("/api/login", post(login))
        .route("/api/auth/options", get(security_api::options))
        .route("/api/auth/passkey/start", post(security_api::login_start))
        .route("/api/auth/passkey/finish", post(security_api::login_finish))
        .route("/api/security/token", post(security_api::rotate))
        .route("/api/security/totp/start", post(security_api::totp_start))
        .route("/api/security/totp/finish", post(security_api::totp_finish))
        .route(
            "/api/security/totp/disable",
            post(security_api::totp_disable),
        )
        .route(
            "/api/security/passkey/start",
            post(security_api::register_start),
        )
        .route(
            "/api/security/passkey/finish",
            post(security_api::register_finish),
        )
        .route(
            "/api/security/passkey/remove",
            post(security_api::remove_passkey),
        )
        .route("/api/logout", post(logout))
        .route("/api/state", get(state_view))
        .merge(countries_routes())
        .merge(routing_routes(routing_lock.clone()))
        .route("/api/security/members", get(security_api::members).post(security_api::create_member))
        .route("/api/security/members/{id}/revoke", post(security_api::revoke_member))
        .route(
            "/api/security/automation-tokens",
            get(security_api::automation_tokens).post(security_api::create_automation_token),
        )
        .route(
            "/api/security/automation-tokens/{id}/revoke",
            post(security_api::revoke_automation_token),
        )
        .route("/api/security/audit", get(security_api::audit))
        .route("/api/security/sessions/{id}", delete(security_api::kick_session))
        .route("/api/customers", post(rental_api::save_customer))
        .route("/api/customers/{id}", delete(rental_api::delete_customer))
        .route("/api/rentals/renew", post(rental_api::renew))
        .route("/api/rentals/orders", post(rental_api::create_order))
        .route("/api/rentals/orders/by-request/{id}", get(rental_api::order_by_request))
        .route("/api/rentals/orders/{id}/confirm", post(rental_api::confirm_order))
        .route("/api/rentals/orders/{id}/cancel", post(rental_api::cancel_order))
        .route("/api/rentals/adjustments", post(rental_api::adjust))
        .route("/api/rentals/adjustments/by-request/{id}", get(rental_api::adjustment_by_request))
        .route("/api/rentals/contact", post(rental_api::save_contact))
        .route("/api/rentals/{id}", post(rental_api::save_rental))
        .route(
            "/api/rentals/{id}/query-link",
            post(rental_public::query_link),
        )
        .route("/api/public/lookup", post(rental_public::lookup))
        .route("/api/local-node", post(local_node))
        .route("/api/nodes", post(add_node))
        .route("/api/nodes/{id}", post(update_node).delete(remove_node))
        .route("/api/nodes/{id}/token", post(rotate_node))
        .route("/api/externals", post(add_external))
        .route("/api/externals/batch", post(batch_external))
        .route("/api/externals/{id}", delete(remove_external).post(update_external))
        .route("/api/exit-groups", post(save_exit_group))
        .route("/api/exit-groups/{id}", post(update_exit_group).delete(remove_exit_group))
        .route(
            "/api/externals/{id}/export",
            get(delivery_api::external_export),
        )
        .route("/api/lines", post(save_line))
        .route("/api/lines/clone", post(clone_line))
        .route("/api/legacy-import", post(import_legacy).layer(DefaultBodyLimit::max(16 * 1024 * 1024)))
        .route(
            "/api/legacy-configs/{id}",
            get(get_legacy_config)
                .put(save_legacy_config)
                .delete(delete_legacy_config)
                .layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route("/api/legacy-import/{id}", delete(remove_pending_import))
        .route("/api/lines/batch", post(save_lines))
        .route("/api/lines/operate", post(rental_api::operate_route))
        .route("/api/reality/check", post(check_reality))
        .route("/api/lines/{id}", delete(remove_line))
        .route("/api/lines/{id}/probe", post(diagnose))
        .route("/api/lines/{id}/export", get(delivery_api::export))
        .route("/api/subscriptions", post(delivery_api::subscribe))
        .route("/api/subscriptions/{id}", post(delivery_api::update_subscription).put(delivery_api::update_subscription).delete(delivery_api::revoke))
        .route("/api/subscriptions/{id}/unbind-client", post(delivery_api::unbind_client))
        .route("/api/subscriptions/{id}/rotate", post(delivery_api::rotate_subscription))
        .route("/api/subscriptions/{id}/reset", post(delivery_api::reset_subscription_clients))
        .route("/subscription/{token}", get(delivery_api::subscription))
        .route("/api/preview", post(preview))
        .route("/api/publish", post(publish))
        .route("/api/agent/{id}/sync", post(sync))
        .route("/api/agent/{id}/heartbeat", post(heartbeat))
        .route("/api/agent/{id}/traffic", post(traffic_page).layer(DefaultBodyLimit::max(traffic_sync::PAGE_BYTES)))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app.clone());
    let local_app = app.clone();
    let monitor_stop = tokio_util::sync::CancellationToken::new();
    let routing_task = tokio::spawn(routing_schedule(app.clone(), routing_lock, monitor_stop.clone()));
    let rules_task = tokio::spawn(sharing_api::run(app.clone(), monitor_stop.clone()));
    let monitor_task = tokio::spawn(monitor_api::run(app.clone(), monitor_stop.clone()));
    let local_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        let mut ticks = 0u64;
        loop {
            interval.tick().await;
            ticks = ticks.wrapping_add(1);
            local_app.traffic_uploads.lock().unwrap().values_mut().for_each(Incoming::expire);
            if ticks % 6 == 0 {
                flush_traffic_if_dirty(&local_app);
            }
            let _ = chain_panel::diagnostics::maintain(local_app.token_file.parent().unwrap());
            if let Err(error) = local_app
                .local_agent
                .lock()
                .await
                .ensure(
                    local_app.token_file.parent().unwrap(),
                    &local_app.local_url,
                    &local_app.xray,
                )
                .await
            {
                eprintln!("本机 Agent: {error:#}");
                let _ = chain_panel::diagnostics::append(&local_app.token_file.parent().unwrap().join("diagnostics.log"), &format!("本机 Agent: {error:#}"));
            }
        }
    });
    eprintln!(
        "Chain Panel: http://{listen}；首次登录令牌位于 {}",
        token_file.display()
    );
    let result = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let mut sig =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
        tokio::select! {_=tokio::signal::ctrl_c()=>{},_=sig.recv()=>{}}
    })
    .await;
    local_task.abort();
    let _ = local_task.await;
    monitor_stop.cancel();
    let _ = monitor_task.await;
    let _ = rules_task.await;
    let _ = routing_task.await;
    app.local_agent.lock().await.stop().await;
    flush_traffic_if_dirty(&app);
    let _ = app.store.lock().unwrap().conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    result?;
    Ok(())
}

fn flush_traffic_if_dirty(app: &App) {
    if !app.traffic_uploads.lock().unwrap().values().any(|u| u.dirty) {
        return;
    }
    let mut s = app.store.lock().unwrap();
    let mut uploads = app.traffic_uploads.lock().unwrap();
    if !uploads.values().any(|u| u.dirty) {
        return;
    }
    if let Err(e) = s.save() {
        eprintln!("定期保存流量快照失败: {e}");
    } else {
        uploads.values_mut().for_each(|u| u.dirty = false);
    }
}
