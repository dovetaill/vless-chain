use super::{predicate, valid_domain, valid_domain_ext, valid_id};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, stream};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt, fs,
    future::Future,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::TempDir;
use url::{Host, Url};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 500_000;
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Behavior {
    Classical,
    Domain,
    Ipcidr,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mirror {
    Github,
    Jsdelivr,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CustomRuleSource {
    pub set_id: String,
    pub name: String,
    pub behavior: Behavior,
    pub url: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub auto_sync: bool,
    pub interval_hours: u32,
    pub mirror: Mirror,
    pub custom_sources: Vec<CustomRuleSource>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            auto_sync: true,
            interval_hours: 24,
            mirror: Mirror::Github,
            custom_sources: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct CatalogEntry {
    #[serde(flatten)]
    pub source: CustomRuleSource,
    pub category: &'static str,
}

pub fn catalog(settings: &Settings) -> Vec<CatalogEntry> {
    use Behavior::*;
    let mut entries = Vec::new();
    let mut add = |repo: &'static str, branch, path: String, id: &str, name: &str, behavior| {
        let url = match settings.mirror {
            Mirror::Github => format!("https://raw.githubusercontent.com/{repo}/{branch}/{path}"),
            Mirror::Jsdelivr => format!("https://cdn.jsdelivr.net/gh/{repo}@{branch}/{path}"),
        };
        entries.push(CatalogEntry {
            category: repo,
            source: CustomRuleSource {
                set_id: id.into(),
                name: name.into(),
                behavior,
                url,
            },
        });
    };
    for (id, slug) in [
        ("ai-cn", "cn"),
        ("ai-global", "global"),
        ("ai-openai", "openai"),
        ("ai-anthropic", "anthropic"),
        ("ai-google", "google-ai"),
        ("ai-xai", "x-ai"),
        ("ai-copilot", "copilot"),
        ("ai-cursor", "cursor"),
        ("ai-perplexity", "perplexity"),
    ] {
        add(
            "VPSDance/ai-proxy-rules",
            "main",
            format!("rules/clash/{slug}.yaml"),
            id,
            slug,
            Classical,
        );
    }
    for (slug, behavior) in [
        ("applications", Classical),
        ("private", Domain),
        ("reject", Domain),
        ("icloud", Domain),
        ("apple", Domain),
        ("google", Domain),
        ("proxy", Domain),
        ("direct", Domain),
        ("gfw", Domain),
        ("tld-not-cn", Domain),
        ("telegramcidr", Ipcidr),
        ("cncidr", Ipcidr),
        ("lancidr", Ipcidr),
    ] {
        add(
            "Loyalsoldier/clash-rules",
            "release",
            format!("{slug}.txt"),
            &format!("ls-{slug}"),
            slug,
            behavior,
        );
    }
    for (id, file) in [
        ("cr-security", "Security.yaml"),
        ("cr-custom-direct", "Custom_Direct.list"),
        ("cr-custom-proxy", "Custom_Proxy.list"),
        ("cr-emby", "Emby.yaml"),
        ("cr-steam-download", "Steam_Download.list"),
        ("cr-quic", "QUIC.list"),
        ("cr-claude-extra", "Claude.list"),
    ] {
        add(
            "cutethotw/ClashRule",
            "main",
            format!("Rule/{file}"),
            id,
            file,
            Classical,
        );
    }
    for (id, slug) in [
        ("media-youtube", "youtube"),
        ("media-netflix", "netflix"),
        ("media-disney", "disney"),
        ("media-spotify", "spotify"),
        ("media-tiktok", "tiktok"),
        ("media-bahamut", "bahamut"),
        ("media-bilibili", "bilibili"),
        ("media-global", "geolocation-!cn"),
        ("svc-telegram", "telegram"),
        ("svc-discord", "discord"),
        ("svc-github", "github"),
        ("svc-microsoft", "microsoft"),
        ("svc-onedrive", "onedrive"),
        ("svc-apple", "apple"),
        ("svc-games", "category-games"),
    ] {
        add(
            "MetaCubeX/meta-rules-dat",
            "meta",
            format!("geo/geosite/classical/{slug}.yaml"),
            id,
            slug,
            Classical,
        );
    }
    entries.extend(
        settings
            .custom_sources
            .iter()
            .cloned()
            .map(|source| CatalogEntry {
                source,
                category: "custom",
            }),
    );
    entries
}

pub fn validate_settings(settings: &Settings) -> Result<()> {
    ensure!(
        (1..=168).contains(&settings.interval_hours),
        "interval_hours 必须为 1..168"
    );
    let mut ids = HashSet::new();
    for entry in catalog(settings) {
        let source = entry.source;
        ensure!(
            ids.insert(source.set_id.clone()),
            "重复的 set_id：{}",
            source.set_id
        );
        if entry.category == "custom" {
            ensure!(
                valid_id(&source.set_id),
                "自定义源 set_id 无效：{}",
                source.set_id
            );
            ensure!(
                !source.name.trim().is_empty(),
                "规则源 {} 缺少名称",
                source.set_id
            );
            https_url(&source.url).with_context(|| format!("规则源 {}", source.set_id))?;
        }
    }
    Ok(())
}

fn https_url(value: &str) -> Result<Url> {
    let url = Url::parse(value)?;
    ensure!(
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "规则源须为不含凭据或片段的公网 HTTPS 地址"
    );
    match url.host() {
        Some(Host::Ipv4(ip)) => {
            ensure!(crate::rules::public_ip(ip.into()), "规则源必须使用公网地址")
        }
        Some(Host::Ipv6(ip)) => {
            ensure!(crate::rules::public_ip(ip.into()), "规则源必须使用公网地址")
        }
        _ => {}
    }
    Ok(url)
}

async fn fetch(url: Url) -> Result<Vec<u8>> {
    tokio::time::timeout(TIMEOUT, async {
        let mut client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none());
        if let Some(Host::Domain(host)) = url.host() {
            let addrs: Vec<_> =
                tokio::net::lookup_host((host, url.port_or_known_default().unwrap()))
                    .await?
                    .collect();
            ensure!(
                !addrs.is_empty() && addrs.iter().all(|a| crate::rules::public_ip(a.ip())),
                "规则源 DNS 必须全部为公网地址"
            );
            client = client.resolve_to_addrs(host, &addrs);
        }
        read_response(client.build()?.get(url).send().await?).await
    })
    .await
    .context("下载超时（30 秒）")?
}

async fn read_response(mut response: reqwest::Response) -> Result<Vec<u8>> {
    ensure!(
        response.status().is_success(),
        "上游 HTTP {}",
        response.status()
    );
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap()
        .trim();
    ensure!(
        !mime.eq_ignore_ascii_case("text/html")
            && !mime.eq_ignore_ascii_case("application/xhtml+xml"),
        "上游返回 HTML"
    );
    ensure!(
        response.content_length().unwrap_or(0) <= MAX_BYTES as u64,
        "规则文件超过 12 MiB"
    );
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(chunk.len() <= MAX_BYTES - body.len(), "规则文件超过 12 MiB");
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub struct CleanRuleset {
    pub yaml: String,
    pub count: usize,
}

struct Cleaner {
    behavior: Behavior,
    list: bool,
    seen: HashSet<String>,
    yaml: String,
    entries: usize,
    expanded_bytes: usize,
}

impl Cleaner {
    fn push(&mut self, item: &str) -> Result<()> {
        self.entries += 1;
        self.expanded_bytes += item.len();
        ensure!(self.entries <= MAX_ENTRIES, "规则条目超过 500000");
        ensure!(
            self.expanded_bytes <= MAX_BYTES,
            "展开的规则文件超过 16 MiB"
        );
        let item = item.trim();
        let rule = match self.behavior {
            Behavior::Domain => {
                let stripped = item
                    .strip_prefix("+.")
                    .or_else(|| item.strip_prefix('.'))
                    .unwrap_or(item);
                ensure!(
                    valid_domain_ext(stripped, true),
                    "无效域名 {item:?}"
                );
                item.to_owned()
            }
            Behavior::Ipcidr => {
                item.parse::<ipnet::IpNet>()
                    .with_context(|| format!("无效 CIDR {item:?}"))?;
                item.to_owned()
            }
            Behavior::Classical if self.list && !item.contains(',') => {
                let tld = item.rsplit('.').next().unwrap().to_ascii_lowercase();
                ensure!(
                    item.contains('.')
                        && valid_domain(item)
                        && matches!(Host::parse(item), Ok(Host::Domain(_)))
                        && !matches!(
                            tld.as_str(),
                            "localhost"
                                | "local"
                                | "localdomain"
                                | "lan"
                                | "internal"
                                | "test"
                                | "invalid"
                                | "example"
                                | "arpa"
                                | "onion"
                        ),
                    "无效裸公网域名 {item:?}"
                );
                format!("DOMAIN-SUFFIX,{item}")
            }
            Behavior::Classical => predicate(item, true, 0)?,
        };
        if !self.seen.contains(&rule) {
            self.yaml.push_str("  - '");
            if rule.contains('\'') {
                self.yaml.push_str(&rule.replace('\'', "''"));
            } else {
                self.yaml.push_str(&rule);
            }
            self.yaml.push_str("'\n");
            ensure!(self.yaml.len() <= MAX_BYTES, "清洗后的规则文件超过 12 MiB");
            self.seen.insert(rule);
        }
        Ok(())
    }
}

// Validate each scalar inside the YAML visitor. This preserves libyaml's line
// numbers (also for flow lists) and bounds alias expansion before allocation.
struct Payload<'a>(&'a mut Cleaner);
struct Item<'a>(&'a mut Cleaner);

impl<'de> DeserializeSeed<'de> for Payload<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}
impl<'de> Visitor<'de> for Payload<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("规则集 payload 列表")
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        let mut found = false;
        while let Some(key) = map.next_key::<String>()? {
            if key == "payload" {
                if found {
                    return Err(de::Error::duplicate_field("payload"));
                }
                found = true;
                map.next_value_seed(Payload(self.0))?;
            } else {
                map.next_value::<de::IgnoredAny>()?;
            }
        }
        if !found {
            return Err(de::Error::missing_field("payload"));
        }
        Ok(())
    }
    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<(), S::Error> {
        while seq.next_element_seed(Item(self.0))?.is_some() {}
        Ok(())
    }
}
impl<'de> DeserializeSeed<'de> for Item<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_str(self)
    }
}
impl Visitor<'_> for Item<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("单行规则")
    }
    fn visit_str<E: de::Error>(self, s: &str) -> Result<(), E> {
        self.0.push(s).map_err(E::custom)
    }
}

pub fn parse_and_sanitize_ruleset(
    filename: &str,
    behavior: Behavior,
    bytes: &[u8],
) -> Result<CleanRuleset> {
    ensure!(bytes.len() <= MAX_BYTES, "{filename} 超过 12 MiB");
    let text = std::str::from_utf8(bytes)
        .with_context(|| format!("{filename} 不是 UTF-8"))?
        .trim_start_matches('\u{feff}');
    ensure!(
        !text.trim_start().starts_with('<'),
        "{filename} 返回 HTML/XML"
    );
    let list = filename.to_ascii_lowercase().ends_with(".list");
    let mut cleaner = Cleaner {
        behavior,
        list,
        seen: HashSet::new(),
        yaml: String::from("payload:\n"),
        entries: 0,
        expanded_bytes: 0,
    };
    if list {
        for (i, line) in text.lines().enumerate() {
            let line = line.trim();
            if !line.is_empty() && !line.starts_with(['#', ';']) {
                cleaner
                    .push(line)
                    .with_context(|| format!("{filename} 第 {} 行", i + 1))?;
            }
        }
    } else {
        serde_yaml_ng::Deserializer::from_str(text)
            .deserialize_map(Payload(&mut cleaner))
            .with_context(|| filename.to_owned())?;
    }
    ensure!(!cleaner.seen.is_empty(), "{filename} 没有有效规则");
    Ok(CleanRuleset {
        yaml: cleaner.yaml,
        count: cleaner.seen.len(),
    })
}

/// In-memory provider payloads for an offline minimal profile, independent of
/// upstream sync status. Never record seed counts/digests as a successful fetch.
pub fn bootstrap_ruleset(set_id: &str) -> Option<&'static str> {
    Some(match set_id {
        "ls-private" => "payload:\n  - '+.lan'\n  - '+.local'\n  - 'localhost'\n",
        "ls-lancidr" => {
            "payload:\n  - '10.0.0.0/8'\n  - '172.16.0.0/12'\n  - '192.168.0.0/16'\n  - 'fc00::/7'\n"
        }
        "ai-cn" => "payload:\n  - 'DOMAIN-SUFFIX,deepseek.com'\n",
        "ai-openai" => {
            "payload:\n  - 'DOMAIN-SUFFIX,openai.com'\n  - 'DOMAIN-SUFFIX,chatgpt.com'\n"
        }
        "ai-anthropic" => {
            "payload:\n  - 'DOMAIN-SUFFIX,anthropic.com'\n  - 'DOMAIN-SUFFIX,claude.ai'\n"
        }
        "ai-global" => {
            "payload:\n  - 'DOMAIN-SUFFIX,openai.com'\n  - 'DOMAIN-SUFFIX,anthropic.com'\n"
        }
        _ => return None,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceStatus {
    pub checked_at: u64,
    pub updated_at: u64,
    pub sha256: Option<String>,
    pub count: usize,
    pub behavior: Behavior,
    pub last_error: Option<String>,
}

impl SourceStatus {
    pub fn unchecked(behavior: Behavior) -> Self {
        Self {
            checked_at: 0,
            updated_at: 0,
            sha256: None,
            count: 0,
            behavior,
            last_error: None,
        }
    }
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct SyncStatus {
    pub active_snapshot_id: Option<String>,
    pub last_sync_at: u64,
    pub sources: BTreeMap<String, SourceStatus>,
}

#[derive(Debug, Serialize)]
pub struct SyncReport {
    pub active_snapshot_id: Option<String>,
    pub last_sync_at: u64,
    pub success: bool,
    pub results: Vec<SourceResult>,
    pub cleanup_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SourceResult {
    pub set_id: String,
    pub success: bool,
    #[serde(flatten)]
    pub status: SourceStatus,
}

pub struct SyncPlan {
    sources: Vec<CustomRuleSource>,
    selected: BTreeSet<String>,
}

impl SyncPlan {
    pub fn new(settings: &Settings, ids: &[String]) -> Result<Self> {
        let sources: Vec<_> = catalog(settings)
            .into_iter()
            .map(|entry| entry.source)
            .collect();
        let all: BTreeSet<_> = sources.iter().map(|s| s.set_id.clone()).collect();
        let selected = if ids.is_empty() {
            all
        } else {
            let selected: BTreeSet<_> = ids.iter().cloned().collect();
            if let Some(id) = selected.difference(&all).next() {
                bail!("未知规则源 {id}");
            }
            selected
        };
        Ok(Self { sources, selected })
    }

    pub async fn prepare(self, data_dir: &Path, previous: SyncStatus) -> Result<PreparedSnapshot> {
        self.prepare_with(data_dir, previous, fetch).await
    }

    async fn prepare_with<F, Fut>(
        self,
        data_dir: &Path,
        mut status: SyncStatus,
        fetch: F,
    ) -> Result<PreparedSnapshot>
    where
        F: Fn(Url) -> Fut + Sync,
        Fut: Future<Output = Result<Vec<u8>>> + Send,
    {
        let root = snapshot_root(data_dir)?;
        let directory = tempfile::Builder::new()
            .prefix("snapshot-")
            .tempdir_in(&root)?;
        let current_ids: HashSet<_> = self.sources.iter().map(|s| s.set_id.as_str()).collect();
        status
            .sources
            .retain(|id, _| current_ids.contains(id.as_str()));
        let selected: Vec<_> = self
            .sources
            .into_iter()
            .filter(|s| self.selected.contains(&s.set_id))
            .collect();
        let fetch = &fetch;
        let downloads = stream::iter(selected)
            .map(|source| async move {
                let result = async {
                    let url = https_url(&source.url)?;
                    let filename = url
                        .path_segments()
                        .and_then(|mut p| p.next_back())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&source.set_id)
                        .to_owned();
                    let bytes = fetch(url).await?;
                    let behavior = source.behavior;
                    tokio::task::spawn_blocking(move || {
                        parse_and_sanitize_ruleset(&filename, behavior, &bytes)
                    })
                    .await?
                }
                .await;
                (source, result)
            })
            .buffer_unordered(4);
        tokio::pin!(downloads);
        let mut written = BTreeSet::new();
        let mut results = Vec::new();
        while let Some((source, result)) = downloads.next().await {
            let state = status
                .sources
                .entry(source.set_id.clone())
                .or_insert_with(|| SourceStatus::unchecked(source.behavior));
            state.checked_at = crate::model::now();
            match result {
                Ok(clean) => {
                    let count = clean.count;
                    let path = directory.path().join(format!("{}.yaml", source.set_id));
                    let digest = tokio::task::spawn_blocking(move || -> Result<String> {
                        let mut file = fs::File::create_new(&path)?;
                        file.write_all(clean.yaml.as_bytes())?;
                        file.sync_all()?;
                        Ok(hex::encode(Sha256::digest(clean.yaml.as_bytes())))
                    })
                    .await??;
                    if state.sha256.as_ref() != Some(&digest) || state.behavior != source.behavior {
                        state.updated_at = state.checked_at;
                    }
                    state.sha256 = Some(digest);
                    state.count = count;
                    state.behavior = source.behavior;
                    state.last_error = None;
                    written.insert(source.set_id.clone());
                }
                Err(err) => {
                    if state.sha256.is_none() {
                        state.behavior = source.behavior;
                    }
                    state.last_error = Some(format!("{err:#}"));
                }
            }
            results.push(SourceResult {
                set_id: source.set_id,
                success: state.last_error.is_none(),
                status: state.clone(),
            });
        }
        results.sort_by(|a, b| a.set_id.cmp(&b.set_id));
        let mut candidate = None;
        if !written.is_empty() {
            let inherit: Vec<_> = status
                .sources
                .iter()
                .filter(|(id, s)| s.sha256.is_some() && !written.contains(*id))
                .map(|(id, _)| format!("{id}.yaml"))
                .collect();
            let active = status.active_snapshot_id.clone();
            let target = directory.path().to_owned();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let root = target.parent().unwrap();
                if !inherit.is_empty() {
                    let previous = snapshot_path(root, active.as_deref().context("缺少活动快照")?)?;
                    for filename in inherit {
                        let source = previous.join(&filename);
                        ensure!(
                            fs::symlink_metadata(&source)?.is_file(),
                            "旧规则 {filename} 不是普通文件"
                        );
                        // Immutable regular files were fsynced at their original publication.
                        fs::hard_link(&source, target.join(&filename))
                            .with_context(|| format!("继承 {filename}"))?;
                    }
                }
                fs::File::open(&target)?.sync_all()?;
                fs::File::open(root)?.sync_all()?;
                Ok(())
            })
            .await??;
            status.active_snapshot_id = Some(
                directory
                    .path()
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned(),
            );
            candidate = Some(directory);
        }
        status.last_sync_at = crate::model::now();
        Ok(PreparedSnapshot {
            root,
            candidate,
            status,
            results,
        })
    }
}

fn snapshot_root(data_dir: &Path) -> Result<PathBuf> {
    let mut parent = data_dir.to_owned();
    for name in ["client-routing", "snapshots"] {
        let path = parent.join(name);
        match fs::create_dir(&path) {
            Ok(()) => fs::File::open(&parent)?.sync_all()?,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                ensure!(
                    fs::symlink_metadata(&path)?.is_dir(),
                    "{} 须为普通目录",
                    path.display()
                );
            }
            Err(e) => return Err(e.into()),
        }
        parent = path;
    }
    Ok(parent)
}

fn snapshot_path(root: &Path, id: &str) -> Result<PathBuf> {
    ensure!(
        Path::new(id).file_name().and_then(|n| n.to_str()) == Some(id),
        "活动快照 ID 无效"
    );
    let path = root.join(id);
    ensure!(
        fs::symlink_metadata(&path)?.is_dir(),
        "活动快照 {id} 不是普通目录"
    );
    Ok(path)
}

fn prune(root: &Path, active: Option<&str>) -> Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if active.is_none_or(|id| name != id) && entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())
                .with_context(|| format!("清理快照 {}", entry.path().display()))?;
        }
    }
    fs::File::open(root)?.sync_all()?;
    Ok(())
}

/// Reclaim candidates left by a crash before commit, or history left just after commit.
/// The caller holds the same sync mutex as prepare/publish.
pub fn recover_snapshots(data_dir: &Path, active: Option<&str>) -> Result<()> {
    let root = snapshot_root(data_dir)?;
    if let Some(id) = active {
        snapshot_path(&root, id)?;
    }
    prune(&root, active)
}

pub struct PreparedSnapshot {
    root: PathBuf,
    candidate: Option<TempDir>,
    status: SyncStatus,
    results: Vec<SourceResult>,
}

impl PreparedSnapshot {
    pub fn publish(self, commit: impl FnOnce(&SyncStatus) -> Result<()>) -> Result<SyncReport> {
        commit(&self.status)?;
        if let Some(dir) = self.candidate {
            let _path = dir.keep();
        }
        let active = self.status.active_snapshot_id;
        let cleanup_error = prune(&self.root, active.as_deref())
            .err()
            .map(|e| format!("{e:#}"));
        let success = self.results.iter().all(|r| r.success) && cleanup_error.is_none();
        let error = if let Some(err) = &cleanup_error {
            Some(format!("客户端分流快照清理失败：{err}"))
        } else {
            let failed: Vec<_> = self.results.iter().filter(|r| !r.success).collect();
            match failed.as_slice() {
                [] => None,
                [only] => Some(format!(
                    "规则源 {} 同步失败：{}",
                    only.set_id,
                    only.status.last_error.as_deref().unwrap_or("未知错误")
                )),
                [first, ..] => Some(format!(
                    "{} 个规则源同步失败（首个 {}：{}）",
                    failed.len(),
                    first.set_id,
                    first.status.last_error.as_deref().unwrap_or("未知错误")
                )),
            }
        };
        Ok(SyncReport {
            active_snapshot_id: active,
            last_sync_at: self.status.last_sync_at,
            success,
            results: self.results,
            cleanup_error,
            error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Behavior::*;

    #[test]
    fn catalog_mirrors_custom_ids_and_offline_providers() {
        for mirror in [Mirror::Github, Mirror::Jsdelivr] {
            let mut settings = Settings {
                mirror,
                ..Settings::default()
            };
            let entries = catalog(&settings);
            assert_eq!(entries.len(), 44);
            assert_eq!(
                entries
                    .iter()
                    .map(|e| &e.source.set_id)
                    .collect::<HashSet<_>>()
                    .len(),
                44
            );
            for entry in &entries {
                let s = &entry.source;
                assert!(s.url.starts_with(if mirror == Mirror::Github {
                    "https://raw.githubusercontent.com/"
                } else {
                    "https://cdn.jsdelivr.net/gh/"
                }));
                assert!(!s.url.ends_with("/AI.yaml") && !s.url.ends_with("/ChatGPT.list"));
                if let Some(seed) = bootstrap_ruleset(&s.set_id) {
                    assert!(
                        parse_and_sanitize_ruleset("seed.yaml", s.behavior, seed.as_bytes())
                            .unwrap()
                            .count
                            > 0
                    );
                }
            }
            assert!(bootstrap_ruleset("ls-private").is_some());
            let mut custom = entries[0].source.clone();
            settings.custom_sources.push(custom.clone());
            assert!(validate_settings(&settings).is_err());
            custom.set_id = "../escape".into();
            settings.custom_sources[0] = custom.clone();
            assert!(validate_settings(&settings).is_err());
            custom.set_id = "new-1".into();
            settings.custom_sources[0] = custom;
            validate_settings(&settings).unwrap();
            for url in [
                "http://example.com/list",
                "https://name@example.com/list",
                "https://[::1]/r",
                "https://[::ffff:127.0.0.1]/r",
                "https://169.254.169.254/r",
            ] {
                settings.custom_sources[0].url = url.into();
                assert!(validate_settings(&settings).is_err());
            }
        }
    }

    #[test]
    fn yaml_and_lists_keep_behavior_and_normalize_the_actual_quic_tree() {
        for (file, behavior, input, expected) in [
            (
                "private.txt",
                Domain,
                "payload: ['+.lan', '.example.com', '*.sub_ad.example.com', router.asus.com, '+.lan']",
                vec!["+.lan", ".example.com", "*.sub_ad.example.com", "router.asus.com"],
            ),
            (
                "lancidr.txt",
                Ipcidr,
                "payload:\n- 10.0.0.0/8\n- 'fc00::/7'",
                vec!["10.0.0.0/8", "fc00::/7"],
            ),
            (
                "ai.yaml",
                Classical,
                "payload: ['DOMAIN,sdk_log.example.com', 'DOMAIN-WILDCARD,*.api.example.com', 'SRC-IP-CIDR,192.168.1.0/24', 'IP-ASN,123', 'IP-CIDR6,2001:db8::/32,no-resolve']",
                vec![
                    "DOMAIN,sdk_log.example.com",
                    "DOMAIN-WILDCARD,*.api.example.com",
                    "SRC-IP-CIDR,192.168.1.0/24,no-resolve",
                    "IP-ASN,123,no-resolve",
                    "IP-CIDR6,2001:db8::/32,no-resolve",
                ],
            ),
            (
                "Custom_Proxy.list",
                Classical,
                "# note\r\n\r\n; more\r\nbangumi.moe\r\nDOMAIN-SUFFIX,bangumi.moe\r\n",
                vec!["DOMAIN-SUFFIX,bangumi.moe"],
            ),
            (
                "Steam_Download.list",
                Classical,
                "GEOSITE,category-games@cn\nIP-CIDR,45.121.184.0/24",
                vec![
                    "GEOSITE,category-games@cn",
                    "IP-CIDR,45.121.184.0/24,no-resolve",
                ],
            ),
            (
                "QUIC.list",
                Classical,
                "AND,(AND,(DST-PORT,443),(NETWORK,udp)),(NOT,(GEOIP,cn))",
                vec!["AND,((AND,((DST-PORT,443),(NETWORK,udp))),(NOT,((GEOIP,cn))))"],
            ),
            (
                "nested.yaml",
                Classical,
                "payload: ['OR,((IP-CIDR,192.0.2.0/24),(PROCESS-NAME,It''s fine))']",
                vec!["OR,((IP-CIDR,192.0.2.0/24,no-resolve),(PROCESS-NAME,It's fine))"],
            ),
        ] {
            let clean = parse_and_sanitize_ruleset(file, behavior, input.as_bytes()).unwrap();
            let yaml: BTreeMap<String, Vec<String>> = serde_yaml_ng::from_str(&clean.yaml).unwrap();
            assert_eq!(yaml["payload"], expected, "{file}");
            assert_eq!(clean.count, expected.len());
        }
    }

    #[test]
    fn rejects_dirty_empty_oversized_and_targeted_provider_rules() {
        for (file, behavior, input) in [
            ("a.yaml", Domain, "payload: ['+.bad..test']"),
            ("a.txt", Ipcidr, "payload: ['10.0.0.0/999']"),
            ("a.yaml", Classical, "payload: ['bangumi.moe']"),
            ("a.yaml", Classical, "payload: []"),
            ("a.list", Classical, "# only a comment\n"),
            ("a.list", Classical, "IP-CIDR,10.0.0.0/8,DIRECT"),
            ("a.list", Classical, "MATCH,DIRECT"),
            ("a.list", Classical, "127.0.0.1"),
            ("a.list", Classical, "secret.local"),
            ("a.yaml", Domain, "<!doctype html>"),
            (
                "a.yaml",
                Domain,
                "payload: [valid.test]\n---\npayload: [second.test]",
            ),
        ] {
            let err = parse_and_sanitize_ruleset(file, behavior, input.as_bytes())
                .err()
                .unwrap();
            assert!(format!("{err:#}").contains(file));
        }
        let err = parse_and_sanitize_ruleset("dirty.list", Classical, b"# note\r\n\r\nWHAT,broken")
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("dirty.list 第 3 行"));
        let err = parse_and_sanitize_ruleset(
            "dirty.yaml",
            Classical,
            b"payload:\n  # note\n  - 'UNKNOWN,a'",
        )
        .err()
        .unwrap();
        assert!(format!("{err:#}").contains("line 3"), "{err:#}");
        assert!(parse_and_sanitize_ruleset("a.yaml", Domain, &vec![b'x'; MAX_BYTES + 1]).is_err());
        let duplicates = "a.test\n".repeat(MAX_ENTRIES + 1);
        assert!(
            format!(
                "{:#}",
                parse_and_sanitize_ruleset("a.list", Domain, duplicates.as_bytes())
                    .err()
                    .unwrap()
            )
            .contains("500000")
        );
    }

    fn plan(ids: &[&str]) -> SyncPlan {
        SyncPlan::new(
            &Settings::default(),
            &ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>(),
        )
        .unwrap()
    }

    fn response(
        code: u16,
        content_type: &str,
        body: impl Into<reqwest::Body>,
    ) -> reqwest::Response {
        axum::http::Response::builder()
            .status(code)
            .header("content-type", content_type)
            .body(body.into())
            .unwrap()
            .into()
    }

    #[tokio::test]
    async fn reject_scale_is_written_and_fsynced_before_publication() {
        use std::fmt::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let mut body = "payload:\n".to_owned();
        for i in 0..207_910 {
            writeln!(body, "  - '+.ad{i}.example.com'").unwrap();
        }
        let candidate = plan(&["ls-reject"])
            .prepare_with(dir.path(), SyncStatus::default(), |_| {
                read_response(response(200, "text/plain", body.clone()))
            })
            .await
            .unwrap();
        let report = candidate
            .publish(|s| {
                let path = dir
                    .path()
                    .join("client-routing/snapshots")
                    .join(s.active_snapshot_id.as_ref().unwrap())
                    .join("ls-reject.yaml");
                let data = fs::read_to_string(path)?;
                assert_eq!(data, body);
                let status = &s.sources["ls-reject"];
                assert_eq!(status.count, 207_910);
                assert_eq!(
                    status.sha256.as_deref(),
                    Some(hex::encode(Sha256::digest(data.as_bytes())).as_str())
                );
                Ok(())
            })
            .unwrap();
        assert!(report.success);
    }

    #[tokio::test]
    async fn partial_and_failed_sync_inherit_verified_regular_files_and_reclaim_history() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("client-routing/snapshots");
        let ids = ["ls-reject", "ls-private", "ls-google", "ls-direct"];
        let mut status = SyncStatus::default();
        let initial = plan(&ids)
            .prepare_with(dir.path(), status.clone(), |_| async {
                Ok(b"payload: ['+.old.test']".to_vec())
            })
            .await
            .unwrap();
        initial
            .publish(|s| {
                status = s.clone();
                Ok(())
            })
            .unwrap();
        let original = status.clone();
        let old_id = status.active_snapshot_id.clone().unwrap();
        let mixed = plan(&ids[..3])
            .prepare_with(dir.path(), status.clone(), |url| {
                let reply = if url.path().ends_with("reject.txt") {
                    response(500, "text/plain", "unavailable")
                } else if url.path().ends_with("private.txt") {
                    response(200, "text/plain", "<html>error page</html>")
                } else {
                    response(200, "text/plain", "payload: ['+.new.test']")
                };
                read_response(reply)
            })
            .await
            .unwrap();
        assert!(root.join(&old_id).is_dir());
        let report = mixed
            .publish(|s| {
                status = s.clone();
                Ok(())
            })
            .unwrap();
        assert!(!report.success && report.cleanup_error.is_none());
        assert_eq!(report.results.len(), 3);
        assert_eq!(report.results.iter().filter(|r| r.success).count(), 1);
        assert!(
            status.sources["ls-reject"]
                .last_error
                .as_ref()
                .unwrap()
                .contains("500")
        );
        assert!(
            status.sources["ls-private"]
                .last_error
                .as_ref()
                .unwrap()
                .contains("HTML")
        );
        let active = root.join(status.active_snapshot_id.as_ref().unwrap());
        assert!(!root.join(&old_id).exists());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert!(fs::symlink_metadata(&active).unwrap().is_dir());
        for id in ids {
            let file = active.join(format!("{id}.yaml"));
            assert!(fs::symlink_metadata(&file).unwrap().is_file());
            let text = fs::read_to_string(file).unwrap();
            if id == "ls-google" {
                assert!(text.contains("new.test"));
            } else {
                assert!(text.contains("old.test"));
                assert_eq!(status.sources[id].sha256, original.sources[id].sha256);
                assert_eq!(
                    status.sources[id].updated_at,
                    original.sources[id].updated_at
                );
                assert_eq!(status.sources[id].count, 1);
            }
        }
        assert_eq!(
            status.sources["ls-direct"].checked_at,
            original.sources["ls-direct"].checked_at
        );
        let failed = plan(&["ls-reject"])
            .prepare_with(dir.path(), status.clone(), |_| {
                read_response(response(200, "text/html", "down"))
            })
            .await
            .unwrap()
            .publish(|s| {
                status = s.clone();
                Ok(())
            })
            .unwrap();
        assert!(!failed.success && failed.active_snapshot_id == report.active_snapshot_id);
        let aborted = plan(&["ls-private"])
            .prepare_with(dir.path(), status.clone(), |_| async {
                Ok(b"payload: [ok.test]".to_vec())
            })
            .await
            .unwrap();
        assert!(aborted.publish(|_| bail!("SQLite commit failed")).is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::create_dir(root.join("snapshot-interrupted")).unwrap();
        fs::create_dir(root.join("previous-generation")).unwrap();
        recover_snapshots(dir.path(), status.active_snapshot_id.as_deref()).unwrap();
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert!(active.join("ls-private.yaml").is_file());
    }

    #[tokio::test]
    async fn first_failure_keeps_active_unset_and_http_limits_apply_to_the_stream() {
        let dir = tempfile::tempdir().unwrap();
        let report = plan(&["ls-private"])
            .prepare_with(dir.path(), SyncStatus::default(), |_| {
                read_response(response(302, "text/plain", ""))
            })
            .await
            .unwrap()
            .publish(|_| Ok(()))
            .unwrap();
        assert!(report.active_snapshot_id.is_none() && !report.success);
        assert_eq!(report.results[0].status.count, 0);
        assert!(report.results[0].status.sha256.is_none());
        assert!(
            report.results[0]
                .status
                .last_error
                .as_ref()
                .unwrap()
                .contains("302")
        );
        let chunks = [
            Ok::<_, std::io::Error>(vec![b'x'; MAX_BYTES]),
            Ok(vec![b'x']),
        ];
        assert!(
            read_response(response(
                200,
                "text/plain",
                reqwest::Body::wrap_stream(stream::iter(chunks))
            ))
            .await
            .is_err()
        );
    }
}
