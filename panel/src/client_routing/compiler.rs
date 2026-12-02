use super::{
    country::{self, CountriesConfig, CountryTag},
    modules::{self, RoutingModule, RuleStage::*},
    operands, predicate,
    sync::{self, Behavior, CustomRuleSource, Settings, SyncStatus},
    valid_id, valid_name,
};
use crate::model::{Document, External, Line};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    ffi::CString,
    fs::File,
    io::{self, Read},
    net::IpAddr,
    os::fd::{AsRawFd, FromRawFd},
    path::Path,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    Minimal,
    Complex,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeliveryMode {
    HybridProviders,
    SingleFileInline,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BaseRouting {
    Whitelist,
    GfwOnly,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GroupType {
    Select,
    UrlTest,
    Fallback,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoutingProfile {
    pub id: String,
    pub name: String,
    pub mode: Mode,
    pub delivery_mode: DeliveryMode,
    pub region_group_type: GroupType,
    pub base_routing: BaseRouting,
    pub auto_test_group: bool,
    pub sticky_claude: bool,
    pub sticky_openai: bool,
    pub sticky_google_ai: bool,
    pub enabled_module_ids: Vec<String>,
    pub enabled_services: Vec<String>,
    pub custom_rules: Vec<String>,
    pub ai_cn_direct: bool,
    pub ai_global_proxy: bool,
    pub clash_rule_patches: bool,
    pub adblock_reject: bool,
    pub apple_icloud_direct: bool,
    pub block_overseas_quic: bool,
    pub enable_geodata_rules: bool,
    pub dns_enabled: bool,
    pub sniffer_enabled: bool,
    pub ipv6: bool,
    pub allow_lan: bool,
}

const SERVICES: &[(&str, &str)] = &[
    ("ai", "🧚 AI 专线"),
    ("youtube", "📹 YouTube"),
    ("netflix", "🎥 Netflix"),
    ("disney", "🐹 Disney+"),
    ("spotify", "🎵 Spotify"),
    ("tiktok", "🎶 TikTok"),
    ("bilibili", "📺 Bilibili"),
    ("bahamut", "📺 巴哈姆特"),
    ("emby", "🎬 Emby"),
    ("telegram", "📲 Telegram"),
    ("discord", "🤖 Discord"),
    ("github", "👨‍💻 GitHub"),
    ("microsoft", "Ⓜ️ 微软服务"),
    ("apple", "🍎 苹果服务"),
    ("games", "🎮 游戏平台"),
    ("adblock", "🛑 广告拦截"),
];
const SERVICE_SETS: &[(&str, &[&str])] = &[
    ("github", &["svc-github"]),
    ("telegram", &["svc-telegram", "ls-telegramcidr"]),
    ("discord", &["svc-discord"]),
    ("emby", &["cr-emby"]),
    ("youtube", &["media-youtube"]),
    ("netflix", &["media-netflix"]),
    ("disney", &["media-disney"]),
    ("bahamut", &["media-bahamut"]),
    ("bilibili", &["media-bilibili"]),
    ("spotify", &["media-spotify"]),
    ("tiktok", &["media-tiktok"]),
    ("microsoft", &["svc-onedrive", "svc-microsoft"]),
    ("apple", &["svc-apple"]),
    ("games", &["cr-steam-download", "svc-games"]),
];

pub fn is_service_set(id: &str) -> bool {
    id == "media-global" || SERVICE_SETS.iter().any(|(_, ids)| ids.contains(&id))
}

const REGIONS: [&str; 9] = ["HK", "TW", "JP", "SG", "US", "GB", "DE", "FR", "KR"];
const OTHER: &str = "🌍 其他地区";
static REGION_GROUPS: std::sync::LazyLock<Vec<(&str, String)>> = std::sync::LazyLock::new(|| {
    REGIONS
        .into_iter()
        .map(|code| {
            (
                code,
                format!(
                    "{} {}节点",
                    country::country_flag(code),
                    country::country_name(code)
                ),
            )
        })
        .chain([("", OTHER.to_owned())])
        .collect()
});
const FINAL: &str = "🐟 漏网之鱼";
const RULE_ACTIONS: &[&str] = &[
    "DIRECT",
    "REJECT",
    "REJECT-DROP",
    "PASS",
    "PASS-RULE",
    "COMPATIBLE",
];
const BUILTINS: &[&str] = &[
    "DIRECT",
    "REJECT",
    "REJECT-DROP",
    "REJECT-NO-DROP",
    "REJECT-TINYGIF",
    "PASS",
    "PASS-RULE",
    "COMPATIBLE",
    "GLOBAL",
    "DNS",
];
const CHECK_URL: &str = "https://www.gstatic.com/generate_204";

impl Default for RoutingProfile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            mode: Mode::Minimal,
            delivery_mode: DeliveryMode::HybridProviders,
            region_group_type: GroupType::UrlTest,
            base_routing: BaseRouting::Whitelist,
            auto_test_group: true,
            sticky_claude: true,
            sticky_openai: true,
            sticky_google_ai: false,
            enabled_module_ids: modules::presets()
                .into_iter()
                .filter(|m| m.default_enabled)
                .map(|m| m.id)
                .collect(),
            enabled_services: SERVICES.iter().map(|(id, _)| (*id).into()).collect(),
            custom_rules: vec![],
            ai_cn_direct: true,
            ai_global_proxy: true,
            clash_rule_patches: true,
            adblock_reject: true,
            apple_icloud_direct: true,
            block_overseas_quic: false,
            enable_geodata_rules: false,
            dns_enabled: true,
            sniffer_enabled: true,
            ipv6: false,
            allow_lan: true,
        }
    }
}

pub fn preset_profiles() -> Vec<RoutingProfile> {
    vec![
        RoutingProfile {
            id: "preset-minimal".into(),
            name: "⚡ 极简防漂移懒人模板".into(),
            ..Default::default()
        },
        RoutingProfile {
            id: "preset-complex".into(),
            name: "🎬 全能流媒体与国家地区分流模板".into(),
            mode: Mode::Complex,
            ..Default::default()
        },
    ]
}

impl RoutingProfile {
    fn auto_group(&self) -> &'static str {
        if self.mode == Mode::Complex {
            "♻️ 自动选择"
        } else {
            "自动选择"
        }
    }
    fn named_groups(&self, has_auto: bool) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.main_group())
            .chain(has_auto.then(|| self.auto_group()))
            .chain((self.mode == Mode::Complex).then_some(FINAL))
            .chain(self.sticky().map(|(name, _)| name))
            .chain(SERVICES.iter().filter_map(|(id, _)| self.service(id)))
    }
    fn main_group(&self) -> &'static str {
        match self.mode {
            Mode::Minimal => "手动切换",
            Mode::Complex => "🚀 节点选择",
        }
    }
    fn service(&self, id: &str) -> Option<&'static str> {
        if self.mode == Mode::Complex && self.enabled_services.iter().any(|s| s == id) {
            SERVICES.iter().find(|s| s.0 == id).map(|s| s.1)
        } else {
            None
        }
    }
    fn sticky(&self) -> impl Iterator<Item = (&'static str, &'static [&'static str])> {
        [
            (
                self.sticky_claude,
                "Claude",
                &["ai-anthropic", "cr-claude-extra"][..],
            ),
            (self.sticky_openai, "OpenAI", &["ai-openai"][..]),
            (self.sticky_google_ai, "Gemini", &["ai-google"][..]),
        ]
        .into_iter()
        .filter_map(|(enabled, name, sets)| enabled.then_some((name, sets)))
    }
}

// Split from the right so nested predicates and regex commas remain intact.
fn rule_parts(line: &str) -> Result<(&str, &str, bool)> {
    let line = line.trim();
    let (body, flag) = line.rsplit_once(',').context("规则缺少目标动作")?;
    let no_resolve = flag.trim() == "no-resolve";
    let (condition, target) = if no_resolve {
        body.rsplit_once(',').context("规则缺少目标动作")?
    } else {
        (body, flag)
    };
    Ok((condition.trim(), target.trim(), no_resolve))
}

pub fn validate_profile<'a>(
    profile: &RoutingProfile,
    modules: &'a [RoutingModule],
    known_source: impl Fn(&str) -> bool,
) -> Result<modules::ModuleRules<'a>> {
    validate_profile_inner(profile, modules, known_source, true, &mut Vec::new())
}

fn validate_profile_inner<'a>(
    profile: &RoutingProfile,
    modules: &'a [RoutingModule],
    known_source: impl Fn(&str) -> bool,
    strict_modules: bool,
    missing_modules: &mut Vec<String>,
) -> Result<modules::ModuleRules<'a>> {
    ensure!(
        valid_id(&profile.id),
        "模板 id 须为 1–64 个小写字母、数字、- 或 _"
    );
    ensure!(
        !profile.name.trim().is_empty() && profile.name.chars().count() <= 120,
        "模板名称须为 1–120 个字符"
    );
    for id in &profile.enabled_module_ids {
        if !modules.iter().any(|m| &m.id == id) {
            ensure!(
                !strict_modules,
                "模板「{}」引用的模块 {id} 不存在",
                profile.name
            );
            missing_modules.push(id.clone());
        }
    }
    for id in &profile.enabled_services {
        ensure!(SERVICES.iter().any(|s| s.0 == id), "未知业务组 {id}");
    }
    let selected = profile.enabled_module_ids.iter().cloned().collect();
    let collected = modules::module_rules(modules, Some(&selected), true);
    for (i, line) in profile.custom_rules.iter().enumerate() {
        (|| -> Result<()> {
            let (condition, target, flag) = rule_parts(line)?;
            ensure!(
                valid_name(target)
                    && (matches!(target, "$AI" | "$PROXY")
                        || RULE_ACTIONS.contains(&target)
                        || profile
                            .named_groups(profile.auto_test_group)
                            .any(|name| name == target)
                        || profile.mode == Mode::Complex
                            && REGION_GROUPS.iter().any(|(_, name)| name == target)
                        || collected
                            .local_proxies
                            .iter()
                            .any(|p| p["name"].as_str() == Some(target))),
                "目标策略不存在：{target}"
            );
            if let Some(id) = condition.strip_prefix("RULE-SET,") {
                ensure!(known_source(id), "未知规则集 {id}");
            } else {
                predicate(
                    &format!("{condition}{}", if flag { ",no-resolve" } else { "" }),
                    false,
                    0,
                )?;
            }
            Ok(())
        })()
        .with_context(|| format!("模板「{}」自定义规则第 {} 行：{line}", profile.name, i + 1))?;
    }
    Ok(collected)
}

// Open each component relative to its already-open parent. A concurrent rename or
// symlink substitution cannot redirect a subscriber's read outside the snapshot.
fn open_child(dir: &File, name: &str, flags: i32) -> io::Result<File> {
    let name = CString::new(name)?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

pub struct Snapshot<'a> {
    dir: Option<File>,
    status: &'a SyncStatus,
}

impl<'a> Snapshot<'a> {
    pub fn open(data_dir: &Path, status: &'a SyncStatus) -> Result<Self> {
        let Some(id) = status.active_snapshot_id.as_deref() else {
            return Ok(Self { dir: None, status });
        };
        ensure!(
            Path::new(id).file_name().and_then(|s| s.to_str()) == Some(id),
            "活动快照 ID 无效"
        );
        let mut dir = File::open(data_dir)?;
        for component in ["client-routing", "snapshots", id] {
            dir = open_child(&dir, component, libc::O_DIRECTORY)
                .with_context(|| format!("打开快照目录 {component}"))?;
        }
        Ok(Self {
            dir: Some(dir),
            status,
        })
    }
    fn file(&self, id: &str) -> Result<Option<File>> {
        let Some(dir) = &self.dir else {
            return Ok(None);
        };
        match open_child(dir, &format!("{id}.yaml"), 0) {
            Ok(file) => {
                ensure!(file.metadata()?.is_file(), "规则集 {id} 必须是普通文件");
                Ok(Some(file))
            }
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    && !self
                        .status
                        .sources
                        .get(id)
                        .is_some_and(|s| s.sha256.is_some()) =>
            {
                Ok(None)
            }
            Err(e) => Err(e).with_context(|| format!("打开规则集 {id}")),
        }
    }
    pub fn content(&self, id: &str) -> Result<Option<Vec<u8>>> {
        ensure!(valid_id(id), "规则源 ID 无效");
        if let Some(mut file) = self.file(id)? {
            let mut data = Vec::new();
            file.read_to_end(&mut data)?;
            Ok(Some(data))
        } else {
            Ok(sync::bootstrap_ruleset(id).map(|s| s.as_bytes().to_vec()))
        }
    }
}

pub struct RuleLibrary<'a> {
    snapshot: Snapshot<'a>,
    sources: BTreeMap<String, CustomRuleSource>,
}

#[derive(Deserialize, Serialize)]
struct Payload {
    payload: Vec<String>,
}

impl<'a> RuleLibrary<'a> {
    pub fn open(dir: &Path, status: &'a SyncStatus, settings: &Settings) -> Result<Self> {
        let snapshot = Snapshot::open(dir, status)?;
        let sources = sync::catalog(settings)
            .into_iter()
            .map(|e| (e.source.set_id.clone(), e.source))
            .collect();
        Ok(Self { snapshot, sources })
    }
    fn source(&self, id: &str) -> Result<&CustomRuleSource> {
        self.sources
            .get(id)
            .with_context(|| format!("未知规则源 {id}"))
    }
    fn behavior(&self, id: &str) -> Result<Behavior> {
        let source = self.source(id)?;
        Ok(self
            .snapshot
            .status
            .sources
            .get(id)
            .filter(|s| s.sha256.is_some())
            .map_or(source.behavior, |s| s.behavior))
    }
    fn payload(&self, id: &str) -> Result<(Vec<String>, bool)> {
        let data: Payload = if let Some(file) = self.snapshot.file(id)? {
            serde_yaml_ng::from_reader(io::BufReader::new(file))
                .with_context(|| format!("解析快照 {id}.yaml"))?
        } else {
            let Some(seed) = sync::bootstrap_ruleset(id) else {
                return Ok((vec![], false));
            };
            return Ok((serde_yaml_ng::from_str::<Payload>(seed)?.payload, false));
        };
        Ok((data.payload, true))
    }
}

#[derive(Serialize)]
struct Group {
    name: String,
    #[serde(rename = "type")]
    kind: GroupType,
    proxies: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    interval: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tolerance: Option<u32>,
}
impl Group {
    fn new(name: &str, kind: GroupType, proxies: Vec<String>) -> Self {
        let test = kind != GroupType::Select;
        Self {
            name: name.into(),
            kind,
            proxies,
            url: test.then_some(CHECK_URL),
            interval: test.then_some(300),
            tolerance: (kind == GroupType::UrlTest).then_some(50),
        }
    }
}

struct Export {
    id: String,
    name: String,
    country: CountryTag,
    proxy: Value,
}
struct Region<'a> {
    code: &'a str,
    name: String,
    indices: Vec<usize>,
}
fn restricted(code: &str) -> bool {
    matches!(code, "CN" | "HK" | "MO" | "RU" | "BY")
}

fn build_groups(
    profile: &RoutingProfile,
    nodes: &mut [Export],
    locals: &[&Value],
    warnings: &mut Vec<String>,
) -> Result<Vec<Group>> {
    let complex = profile.mode == Mode::Complex;
    let main = profile.main_group();
    let auto = profile.auto_group();
    let has_auto = profile.auto_test_group && nodes.len() > 1;
    let mut regions = Vec::new();
    if complex {
        for (code, name) in REGION_GROUPS.iter() {
            let indices: Vec<_> = nodes
                .iter()
                .enumerate()
                .filter_map(|(i, n)| {
                    let country = n.country.code.as_deref().unwrap_or("");
                    (country == *code || (code.is_empty() && !REGIONS.contains(&country)))
                        .then_some(i)
                })
                .collect();
            if !indices.is_empty() {
                regions.push(Region {
                    code,
                    name: name.clone(),
                    indices,
                });
            }
        }
    }
    let mut reserved: HashSet<String> = BUILTINS.iter().map(|s| (*s).into()).collect();
    reserved.extend(profile.named_groups(has_auto).map(str::to_owned));
    reserved.extend(regions.iter().map(|r| r.name.clone()));
    for local in locals {
        let name = local["name"].as_str().context("本地出站缺少名称")?;
        ensure!(
            reserved.insert(name.to_owned()),
            "本地出站 {name} 与其他出站或策略组重名"
        );
    }
    for n in nodes.iter_mut() {
        while !reserved.insert(n.name.clone()) {
            n.name = format!("{} · {}", n.name, n.id);
        }
        n.proxy["name"] = json!(n.name);
    }
    let all: Vec<_> = nodes.iter().map(|n| n.name.clone()).collect();
    let mut main_members = Vec::new();
    if has_auto {
        main_members.push(auto.into());
    }
    main_members.extend(regions.iter().map(|r| r.name.clone()));
    main_members.extend(all.iter().cloned());
    let mut groups = vec![Group::new(main, GroupType::Select, main_members)];
    if has_auto {
        groups.push(Group::new(auto, GroupType::UrlTest, all.clone()));
    }
    for r in &regions {
        groups.push(Group::new(
            &r.name,
            profile.region_group_type,
            r.indices.iter().map(|&i| nodes[i].name.clone()).collect(),
        ));
    }
    let mut ai_nodes: Vec<_> = nodes
        .iter()
        .filter(|n| n.country.code.as_deref().is_some_and(|c| !restricted(c)))
        .map(|n| n.name.clone())
        .collect();
    ai_nodes.extend(
        nodes
            .iter()
            .filter(|n| n.country.code.is_none())
            .map(|n| n.name.clone()),
    );
    if ai_nodes.is_empty() && (profile.sticky().next().is_some() || profile.service("ai").is_some())
    {
        warnings
            .push("所有选中节点均位于 AI 受限地区，AI 策略组已回退使用本订阅的全部代理节点".into());
        ai_nodes.clone_from(&all);
    }
    for (name, _) in profile.sticky() {
        groups.push(Group::new(name, GroupType::Select, ai_nodes.clone()));
    }
    for &(id, name) in SERVICES
        .iter()
        .filter(|(id, _)| profile.service(id).is_some())
    {
        let mut members: Vec<String> = vec![];
        let preferred = match id {
            "netflix" | "disney" => &["SG", "JP", "TW", "US"][..],
            "bilibili" => &["HK", "TW"][..],
            "bahamut" => &["TW", "HK"][..],
            _ => &[],
        };
        if matches!(id, "bilibili" | "microsoft" | "apple" | "games") {
            members.push("DIRECT".into());
        }
        for code in preferred {
            if let Some(r) = regions.iter().find(|r| r.code == *code) {
                members.push(r.name.clone());
            }
        }
        match id {
            "ai" => {
                members.extend(
                    regions
                        .iter()
                        .filter(|r| {
                            r.indices.iter().all(|&i| {
                                nodes[i]
                                    .country
                                    .code
                                    .as_deref()
                                    .is_some_and(|c| !restricted(c))
                            })
                        })
                        .map(|r| r.name.clone()),
                );
                members.extend(ai_nodes.iter().cloned());
                members.push(main.into());
            }
            "adblock" => members.extend(["REJECT".into(), "DIRECT".into()]),
            "tiktok" => {
                let (first, last): (Vec<_>, Vec<_>) = regions.iter().partition(|r| {
                    r.indices.iter().all(|&i| {
                        !matches!(nodes[i].country.code.as_deref(), Some("CN" | "HK") | None)
                    })
                });
                members.extend(first.into_iter().map(|r| r.name.clone()));
                members.push(main.into());
                members.extend(last.into_iter().map(|r| r.name.clone()));
            }
            _ => {
                members.push(main.into());
                if preferred.is_empty() {
                    members.extend(regions.iter().map(|r| r.name.clone()));
                }
            }
        }
        groups.push(Group::new(name, GroupType::Select, members));
    }
    if complex {
        groups.push(Group::new(
            FINAL,
            GroupType::Select,
            vec![main.into(), "DIRECT".into()],
        ));
    }
    Ok(groups)
}

fn needs_geodata(condition: &str) -> bool {
    match condition
        .split_once(',')
        .map(|(kind, rest)| (kind.trim(), rest))
    {
        Some(("IP-ASN" | "GEOSITE" | "GEOIP", _)) => true,
        Some(("AND" | "OR" | "NOT", body)) => {
            logical_children(body).is_some_and(|parts| parts.into_iter().any(needs_geodata))
        }
        _ => false,
    }
}

// Keep the original bytes (and ETag) when the snapshot needs no transformation.
pub fn without_provider_geodata(bytes: Vec<u8>) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(&bytes)?;
    if !["GEOIP", "GEOSITE", "IP-ASN"]
        .iter()
        .any(|kind| text.contains(kind))
    {
        return Ok(bytes);
    }
    let mut data: Payload = serde_yaml_ng::from_str(text)?;
    let count = data.payload.len();
    data.payload.retain(|rule| !needs_geodata(rule));
    if data.payload.len() == count {
        return Ok(bytes);
    }
    Ok(serde_yaml_ng::to_string(&data)?.into_bytes())
}

fn logical_children(body: &str) -> Option<Vec<&str>> {
    operands(body.trim().strip_prefix('(')?.strip_suffix(')')?).ok()
}

fn domain_predicate(entry: &str, patterns: &mut BTreeMap<String, String>) -> String {
    let (prefix, name) = if let Some(name) = entry.strip_prefix("+.") {
        ("+", name)
    } else if let Some(name) = entry.strip_prefix('.') {
        (".", name)
    } else {
        ("", entry)
    };
    if !name.contains('*') {
        return match prefix {
            "+" => format!("DOMAIN-SUFFIX,{name}"),
            "." => format!("DOMAIN-WILDCARD,*.{name}"),
            _ => format!("DOMAIN,{name}"),
        };
    }
    // Domain providers match '*' within exactly one label; DOMAIN-WILDCARD can cross dots.
    let labels = name
        .split('.')
        .map(|label| if label == "*" { "[^.]+" } else { label })
        .collect::<Vec<_>>()
        .join(r"\.");
    let start = match prefix {
        "+" => r"([^.]+\.)*",
        "." => r"([^.]+\.)+",
        _ => "",
    };
    let regex = format!("^{start}{labels}$");
    patterns.insert(regex.clone(), entry.into());
    format!("DOMAIN-REGEX,{regex}")
}

fn targeted(condition: &str, target: &str, no_resolve: bool) -> String {
    let (condition, flag) = condition
        .strip_suffix(",no-resolve")
        .map_or((condition, no_resolve), |c| (c, true));
    format!(
        "{condition},{target}{}",
        if flag { ",no-resolve" } else { "" }
    )
}

#[derive(Default)]
struct Rules {
    lines: Vec<String>,
    providers: BTreeMap<String, Value>,
    domain_patterns: BTreeMap<String, String>,
    protected_ai: HashSet<String>,
    unsynced: BTreeSet<String>,
    filtered_geo: BTreeSet<String>,
    fallback_targets: BTreeSet<String>,
    skipped_media_global: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum SetUse {
    Inline,
    Sticky,
    GlobalAi,
    Service,
    Provider,
    AuthoredSet,
}

struct RuleWriter<'a> {
    profile: &'a RoutingProfile,
    library: &'a RuleLibrary<'a>,
    provider_base: Option<&'a str>,
    available_targets: &'a HashSet<&'a str>,
    rules: Rules,
}
impl RuleWriter<'_> {
    fn mount(&mut self, id: &str, target: &str, flag: bool, local: bool) -> Result<()> {
        let source = self.library.source(id)?;
        let (url, format) = if let Some(base) = self.provider_base.filter(|_| local) {
            (format!("{base}/{id}.yaml"), "yaml")
        } else {
            let upstream = url::Url::parse(&source.url)?;
            let format = if upstream.path().to_ascii_lowercase().ends_with(".list") {
                "text"
            } else {
                "yaml"
            };
            (source.url.clone(), format)
        };
        self.rules.providers.insert(
            id.into(),
            json!({"type":"http","interval":86400,"format":format,
            "path":format!("./ruleset/{id}.yaml"),"behavior":self.library.behavior(id)?,"url":url}),
        );
        self.rules
            .lines
            .push(targeted(&format!("RULE-SET,{id}"), target, flag));
        Ok(())
    }
    fn set(&mut self, id: &str, target: &str, usage: SetUse, flag: bool) -> Result<()> {
        let behavior = self.library.behavior(id)?;
        let hybrid = self.profile.delivery_mode == DeliveryMode::HybridProviders;
        if (usage == SetUse::Provider || usage == SetUse::AuthoredSet) && hybrid {
            let local = self.library.snapshot.file(id)?.is_some();
            if !local {
                self.rules.unsynced.insert(id.into());
            }
            return self.mount(id, target, flag, local);
        }
        let (mut items, local) = self.library.payload(id)?;
        ensure!(
            usage != SetUse::AuthoredSet || !items.is_empty(),
            "自定义规则集 {id} 尚无本地内容，请先同步后导出单文件"
        );
        if !local {
            self.rules.unsynced.insert(id.into());
        }
        let original_count = items.len();
        if id == "media-global" && usage == SetUse::Service && !hybrid && original_count > 2000 {
            self.rules.skipped_media_global = true;
            return Ok(());
        }
        if behavior == Behavior::Classical && !self.profile.enable_geodata_rules {
            items.retain(|p| !needs_geodata(p));
            if items.len() != original_count {
                self.rules.filtered_geo.insert(id.into());
            }
        }
        if usage == SetUse::Service
            && hybrid
            && original_count > 300
            && (items.len() == original_count || (local && self.provider_base.is_some()))
        {
            return self.mount(id, target, flag, local);
        }
        for entry in items {
            let condition = match behavior {
                Behavior::Classical => entry,
                Behavior::Domain => domain_predicate(&entry, &mut self.rules.domain_patterns),
                Behavior::Ipcidr => format!(
                    "{},{entry},no-resolve",
                    if entry.contains(':') {
                        "IP-CIDR6"
                    } else {
                        "IP-CIDR"
                    }
                ),
            };
            if usage == SetUse::Sticky && !self.rules.protected_ai.insert(condition.clone())
                || usage == SetUse::GlobalAi && self.rules.protected_ai.contains(&condition)
            {
                continue;
            }
            self.rules.lines.push(targeted(&condition, target, flag));
        }
        Ok(())
    }
    fn authored(&mut self, lines: &[&str]) -> Result<()> {
        for line in lines {
            let (cond, action, flag) = rule_parts(line)?;
            let main = self.profile.main_group();
            let target = match action {
                "$PROXY" => main,
                "$AI" => self.profile.service("ai").unwrap_or(main),
                other if self.available_targets.contains(other) => other,
                other
                    if other == self.profile.auto_group()
                        || REGION_GROUPS.iter().any(|(_, name)| name == other)
                        || SERVICES.iter().any(|(_, name)| *name == other) =>
                {
                    self.rules.fallback_targets.insert(other.to_owned());
                    main
                }
                other => other,
            };
            if let Some(id) = cond.strip_prefix("RULE-SET,") {
                self.set(id, target, SetUse::AuthoredSet, flag)?;
            } else {
                self.rules.lines.push(targeted(cond, target, flag));
            }
        }
        Ok(())
    }
}

const LAN: &[&str] = &[
    "DOMAIN-SUFFIX,local,DIRECT",
    "DOMAIN-SUFFIX,lan,DIRECT",
    "DOMAIN-SUFFIX,localhost,DIRECT",
    "IP-CIDR,127.0.0.0/8,DIRECT,no-resolve",
    "IP-CIDR,10.0.0.0/8,DIRECT,no-resolve",
    "IP-CIDR,172.16.0.0/12,DIRECT,no-resolve",
    "IP-CIDR,192.168.0.0/16,DIRECT,no-resolve",
    "IP-CIDR,100.64.0.0/10,DIRECT,no-resolve",
    "IP-CIDR,169.254.0.0/16,DIRECT,no-resolve",
    "IP-CIDR6,::1/128,DIRECT,no-resolve",
    "IP-CIDR6,fc00::/7,DIRECT,no-resolve",
    "IP-CIDR6,fe80::/10,DIRECT,no-resolve",
];

fn assemble_rules<'a>(
    profile: &'a RoutingProfile,
    modules: &modules::ModuleRules<'_>,
    library: &'a RuleLibrary<'a>,
    base: Option<&'a str>,
    available_targets: &'a HashSet<&'a str>,
) -> Result<Rules> {
    let mut w = RuleWriter {
        profile,
        library,
        provider_base: base,
        available_targets,
        rules: Rules::default(),
    };
    let stage = |s| modules.stages.get(&s).map_or(&[][..], Vec::as_slice);
    let main = profile.main_group();
    let block = profile.service("adblock").unwrap_or("REJECT");
    w.authored(stage(Stage1Intranet))?;
    w.rules.lines.extend(LAN.iter().map(|s| s.to_string()));

    w.authored(stage(Stage2DirectKeep))?;
    w.set("ls-applications", "DIRECT", SetUse::Inline, false)?;
    if profile.clash_rule_patches {
        w.set("cr-custom-direct", "DIRECT", SetUse::Inline, false)?;
    }

    w.authored(stage(Stage3BlockPatch))?;
    w.authored(
        &profile
            .custom_rules
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    )?;
    if profile.block_overseas_quic {
        w.set("cr-quic", "REJECT", SetUse::Inline, false)?;
    }
    if profile.clash_rule_patches {
        w.set("cr-security", block, SetUse::Inline, false)?;
        w.set("cr-custom-proxy", main, SetUse::Inline, false)?;
    }

    for (target, sets) in profile.sticky() {
        for id in sets {
            w.set(id, target, SetUse::Sticky, false)?;
        }
    }
    w.authored(stage(Stage4Ai))?;
    if profile.ai_cn_direct {
        w.set("ai-cn", "DIRECT", SetUse::Inline, false)?;
    }
    if profile.ai_global_proxy {
        w.set(
            "ai-global",
            profile.service("ai").unwrap_or(main),
            SetUse::GlobalAi,
            false,
        )?;
    }

    w.authored(stage(Stage5Service))?;
    for &(service, sets) in SERVICE_SETS {
        if let Some(group) = profile.service(service) {
            for &id in sets {
                w.set(
                    id,
                    if id == "cr-steam-download" {
                        "DIRECT"
                    } else {
                        group
                    },
                    SetUse::Service,
                    false,
                )?;
            }
        }
    }
    if profile.mode == Mode::Complex {
        w.set("media-global", main, SetUse::Service, false)?;
    }

    let hybrid = profile.delivery_mode == DeliveryMode::HybridProviders;
    if hybrid && profile.adblock_reject {
        w.set("ls-reject", block, SetUse::Provider, false)?;
    }
    if hybrid && profile.apple_icloud_direct && profile.service("apple").is_none() {
        for id in ["ls-icloud", "ls-apple"] {
            w.set(id, "DIRECT", SetUse::Provider, false)?;
        }
    }
    w.set("ls-private", "DIRECT", SetUse::Provider, false)?;
    w.set("ls-lancidr", "DIRECT", SetUse::Provider, true)?;
    let whitelist = profile.base_routing == BaseRouting::Whitelist;
    if whitelist {
        w.set("ls-google", main, SetUse::Provider, false)?;
        if hybrid {
            w.set("ls-proxy", main, SetUse::Provider, false)?;
            w.set("ls-direct", "DIRECT", SetUse::Provider, false)?;
        } else {
            w.set("ls-gfw", main, SetUse::Inline, false)?;
        }
    } else {
        w.set("ls-tld-not-cn", main, SetUse::Provider, false)?;
        w.set("ls-gfw", main, SetUse::Provider, false)?;
    }
    if hybrid || whitelist {
        w.set("ls-cncidr", "DIRECT", SetUse::Provider, true)?;
    }
    if profile.enable_geodata_rules {
        w.rules.lines.push("GEOIP,CN,DIRECT,no-resolve".into());
    }
    let final_target = if !whitelist {
        "DIRECT"
    } else if profile.mode == Mode::Complex {
        FINAL
    } else {
        main
    };
    w.rules.lines.push(format!("MATCH,{final_target}"));
    Ok(w.rules)
}

fn check_references(
    groups: &[Group],
    proxies: &[Value],
    locals: usize,
    rules: &Rules,
) -> Result<()> {
    let mut targets: HashSet<&str> = RULE_ACTIONS.iter().copied().collect();
    targets.extend(
        proxies[..locals]
            .iter()
            .map(|p| p["name"].as_str().unwrap()),
    );
    let by_name: BTreeMap<_, _> = groups.iter().map(|g| (g.name.as_str(), g)).collect();
    targets.extend(by_name.keys());
    let mut members: HashSet<&str> = ["DIRECT", "REJECT"].into();
    members.extend(by_name.keys());
    members.extend(
        proxies[locals..]
            .iter()
            .map(|p| p["name"].as_str().unwrap()),
    );
    fn visit<'a>(
        g: &'a Group,
        groups: &BTreeMap<&str, &'a Group>,
        members: &HashSet<&str>,
        path: &mut HashSet<&'a str>,
        done: &mut HashSet<&'a str>,
    ) -> Result<()> {
        if done.contains(g.name.as_str()) {
            return Ok(());
        }
        ensure!(path.insert(&g.name), "策略组 {} 出现循环引用", g.name);
        ensure!(!g.proxies.is_empty(), "策略组 {} 为空", g.name);
        for name in &g.proxies {
            ensure!(
                members.contains(name.as_str()),
                "策略组 {} 引用了不存在的 {name}",
                g.name
            );
            if let Some(next) = groups.get(name.as_str()) {
                visit(next, groups, members, path, done)?;
            }
        }
        path.remove(g.name.as_str());
        done.insert(&g.name);
        Ok(())
    }
    let (mut path, mut done) = (HashSet::new(), HashSet::new());
    for g in groups {
        visit(g, &by_name, &members, &mut path, &mut done)?;
    }
    ensure!(!rules.lines.is_empty(), "规则为空");
    for (i, line) in rules.lines.iter().enumerate() {
        let (cond, target, _) = rule_parts(line)?;
        ensure!(
            targets.contains(target),
            "第 {} 条规则引用了不存在的策略「{target}」：{line}",
            i + 1
        );
        ensure!(
            (cond == "MATCH") == (i + 1 == rules.lines.len()),
            "只允许末尾一条 MATCH"
        );
        if let Some(id) = cond.strip_prefix("RULE-SET,") {
            ensure!(
                rules.providers.contains_key(id),
                "RULE-SET {id} 缺少 Provider"
            );
        }
    }
    Ok(())
}

#[derive(Default, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchQuery {
    pub domain: Option<String>,
    pub ip: Option<IpAddr>,
    pub process_name: Option<String>,
    pub port: Option<u16>,
    pub network: Option<String>,
}
#[derive(Debug, Serialize)]
pub struct MatchResult {
    pub index: usize,
    pub rule: String,
    pub target: String,
}

fn glob(pattern: &str, name: &str) -> bool {
    let (p, n) = (pattern.as_bytes(), name.as_bytes());
    let (mut i, mut j, mut star, mut retry) = (0, 0, None, 0);
    while j < n.len() {
        if i < p.len() && (p[i] == b'?' || p[i].eq_ignore_ascii_case(&n[j])) {
            i += 1;
            j += 1;
        } else if p.get(i) == Some(&b'*') {
            star = Some(i);
            i += 1;
            retry = j;
        } else if let Some(s) = star {
            i = s + 1;
            retry += 1;
            j = retry;
        } else {
            return false;
        }
    }
    p[i..].iter().all(|&b| b == b'*')
}

fn domain_entry(pattern: &str, domain: &str) -> bool {
    if domain.is_empty() {
        return false;
    }
    let name = pattern.trim_start_matches("+.").trim_start_matches('.');
    let mut parts = domain.rsplit('.');
    for label in name.rsplit('.') {
        if !parts
            .next()
            .is_some_and(|p| label == "*" || label.eq_ignore_ascii_case(p))
        {
            return false;
        }
    }
    pattern.starts_with("+.") || parts.next().is_some() == pattern.starts_with('.')
}

fn match_condition(
    condition: &str,
    q: &MatchQuery,
    patterns: &BTreeMap<String, String>,
) -> Option<bool> {
    if condition == "MATCH" {
        return Some(true);
    }
    let (kind, value) = condition.trim_end_matches(",no-resolve").split_once(',')?;
    let (kind, value) = (kind.trim(), value.trim());
    let domain = q.domain.as_deref().unwrap_or("").trim_end_matches('.');
    Some(match kind.trim() {
        "DOMAIN" => !domain.is_empty() && domain.eq_ignore_ascii_case(value),
        "DOMAIN-SUFFIX" => !domain.is_empty() && domain_entry(&format!("+.{value}"), domain),
        "DOMAIN-KEYWORD" => !domain.is_empty() && domain.to_lowercase().contains(&value.to_lowercase()),
        "DOMAIN-WILDCARD" => !domain.is_empty() && glob(value, domain),
        "DOMAIN-REGEX" => {
            if domain.is_empty() {
                false
            } else {
                domain_entry(patterns.get(value)?, domain)
            }
        }
        "GEOSITE" => {
            if domain.is_empty() {
                false
            } else {
                return None;
            }
        }
        "IP-CIDR" | "IP-CIDR6" | "SRC-IP-CIDR" => {
            q.ip.is_some_and(|ip| value.parse::<ipnet::IpNet>().is_ok_and(|n| n.contains(&ip)))
        }
        "GEOIP" | "IP-ASN" => {
            if q.ip.is_none() {
                false
            } else {
                return None;
            }
        }
        "PROCESS-NAME" => q
            .process_name
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case(value)),
        "NETWORK" => q
            .network
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(value)),
        "DST-PORT" | "SRC-PORT" => q.port.is_some_and(|p| {
            value.split('/').any(|range| {
            let (min,max) = range.split_once('-').unwrap_or((range, range));
            matches!((min.parse::<u16>(), max.parse::<u16>()), (Ok(a), Ok(b)) if a <= p && p <= b)
        })
        }),
        "AND" | "OR" | "NOT" => {
            let mut unknown = false;
            for part in logical_children(value)? {
                match match_condition(part, q, patterns) {
                    Some(v) if kind == "NOT" => return Some(!v),
                    Some(v) if kind == "AND" && !v || kind == "OR" && v => return Some(v),
                    None => unknown = true,
                    _ => {}
                }
            }
            if unknown {
                return None;
            }
            kind == "AND"
        }
        _ => return None,
    })
}

fn test_rule_match(
    rules: &Rules,
    library: &RuleLibrary,
    q: &MatchQuery,
    warnings: &mut Vec<String>,
) -> Result<Option<MatchResult>> {
    let mut unavailable = BTreeSet::new();
    let mut unsupported = BTreeSet::new();
    let mut result = None;
    for (index, rule) in rules.lines.iter().enumerate() {
        let (condition, target, _) = rule_parts(rule)?;
        let mut matches = |cond: &str| match match_condition(cond, q, &rules.domain_patterns) {
            Some(value) => value,
            None => {
                unsupported.insert(cond.split(',').next().unwrap().to_owned());
                false
            }
        };
        let provider = condition.strip_prefix("RULE-SET,");
        let hit = if let Some(payload) =
            provider.and_then(|id| rules.providers[id]["payload"].as_array())
        {
            payload.iter().any(|p| matches(p.as_str().unwrap()))
        } else if let Some(id) = provider {
            let (items, _) = library.payload(id)?;
            if items.is_empty() {
                unavailable.insert(id);
            }
            let behavior = library.behavior(id)?;
            items.iter().any(|entry| match behavior {
                Behavior::Domain => q
                    .domain
                    .as_deref()
                    .is_some_and(|d| domain_entry(entry, d.trim_end_matches('.'))),
                Behavior::Ipcidr => q
                    .ip
                    .is_some_and(|ip| entry.parse::<ipnet::IpNet>().is_ok_and(|n| n.contains(&ip))),
                Behavior::Classical => {
                    !(rules.filtered_geo.contains(id) && needs_geodata(entry)) && matches(entry)
                }
            })
        } else {
            matches(condition)
        };
        if hit {
            result = Some(MatchResult {
                index,
                rule: rule.clone(),
                target: target.into(),
            });
            break;
        }
    }
    if !unavailable.is_empty() {
        warnings.push(format!(
            "命中测试缺少本地规则集：{}",
            unavailable.into_iter().collect::<Vec<_>>().join("、")
        ));
    }
    if !unsupported.is_empty() {
        warnings.push(format!(
            "命中测试未模拟以下谓词：{}",
            unsupported.into_iter().collect::<Vec<_>>().join("、")
        ));
    }
    Ok(result)
}

#[derive(Serialize)]
pub struct Compiled {
    pub yaml: String,
    pub group_names: Vec<String>,
    pub rule_count: usize,
    pub provider_count: usize,
    pub warnings: Vec<String>,
    pub match_result: Option<MatchResult>,
}

pub struct CompileInput<'a> {
    pub doc: &'a Document,
    pub lines: &'a [&'a Line],
    pub externals: &'a [External],
    pub countries: &'a CountriesConfig,
    pub modules: &'a [RoutingModule],
    pub library: &'a RuleLibrary<'a>,
    pub provider_base_url: Option<&'a str>,
    pub test_query: Option<&'a MatchQuery>,
}

pub fn compile_profile(profile: &RoutingProfile, input: CompileInput<'_>) -> Result<Compiled> {
    let mut missing_modules = Vec::new();
    let modules = validate_profile_inner(
        profile,
        input.modules,
        |id| input.library.sources.contains_key(id),
        false,
        &mut missing_modules,
    )?;
    let mut warnings = Vec::new();
    if !missing_modules.is_empty() {
        warnings.push(format!(
            "模板引用的部分模块已删除，本次已自动跳过：{}",
            missing_modules.join("、")
        ));
    }
    if modules
        .local_proxies
        .iter()
        .any(|p| p.get("interface-name").is_some())
    {
        warnings.push("当前模板启用了桌面端网卡绑定模块（interface-name），请仅在具备对应网卡名称的桌面端使用".into());
    }
    let mut nodes = Vec::with_capacity(input.lines.len() + input.externals.len());
    for line in input.lines {
        nodes.push(Export {
            id: line.id.clone(),
            name: line.name.clone(),
            country: country::resolve_line(line, input.doc, input.countries),
            proxy: crate::access::mihomo_node(line, input.doc)?,
        });
    }
    for ext in input.externals {
        nodes.push(Export {
            id: ext.id.clone(),
            name: ext.name.clone(),
            country: country::resolve_external(ext, input.countries),
            proxy: crate::external::mihomo(&ext.url, &ext.name)?,
        });
    }
    ensure!(!nodes.is_empty(), "没有已应用且启用的代理线路或外部代理");
    let groups = build_groups(profile, &mut nodes, &modules.local_proxies, &mut warnings)?;
    let proxies: Vec<_> = modules
        .local_proxies
        .iter()
        .map(|p| (*p).clone())
        .chain(nodes.into_iter().map(|n| n.proxy))
        .collect();
    let mut available_targets: HashSet<&str> = RULE_ACTIONS.iter().copied().collect();
    available_targets.extend(groups.iter().map(|g| g.name.as_str()));
    available_targets.extend(
        modules
            .local_proxies
            .iter()
            .filter_map(|p| p["name"].as_str()),
    );
    let rules = assemble_rules(
        profile,
        &modules,
        input.library,
        input.provider_base_url,
        &available_targets,
    )?;
    if !rules.fallback_targets.is_empty() {
        warnings.push(format!(
            "当前订阅节点未生成以下策略组，对应自定义规则已自动回退至「{}」：{}",
            profile.main_group(),
            rules
                .fallback_targets
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("、")
        ));
    }
    if !rules.unsynced.is_empty() {
        warnings.push(format!("以下规则集尚未同步，请在后台执行一次同步。内联仅使用可用种子，托管 Provider 暂用上游地址：{}",
            rules.unsynced.iter().cloned().collect::<Vec<_>>().join("、")));
    }
    if !rules.filtered_geo.is_empty() {
        warnings.push(format!(
            "GeoData 已关闭，以下上游规则集已过滤数据库谓词：{}",
            rules
                .filtered_geo
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("、")
        ));
    }
    if rules.skipped_media_global {
        warnings.push("media-global 超过 2000 条，单文件使用国内外底表与兜底规则承接".into());
    }
    if !rules.providers.is_empty() && input.provider_base_url.is_none() {
        warnings.push("独立下载使用上游 Provider 地址，绑定订阅后可使用面板托管地址".into());
    }
    let mut config = json!({"mixed-port":7890,"allow-lan":profile.allow_lan,"mode":"rule","log-level":"info","ipv6":profile.ipv6,
        "unified-delay":true,"tcp-concurrent":true,"keep-alive-interval":30,"external-controller":"127.0.0.1:9090",
        "profile":{"store-selected":true,"store-fake-ip":true},"proxies":proxies,"proxy-groups":groups,"rules":rules.lines});
    if profile.allow_lan {
        config["lan-allowed-ips"] = json!([
            "127.0.0.0/8",
            "10.0.0.0/8",
            "172.16.0.0/12",
            "192.168.0.0/16",
            "::1/128"
        ]);
    }
    if profile.dns_enabled {
        let mut seen = HashSet::new();
        let filters: Vec<_> = modules
            .fake_ip_filter
            .iter()
            .copied()
            .chain([
                "+.lan",
                "+.local",
                "localhost.ptlogin2.qq.com",
                "+.msftconnecttest.com",
                "+.msftncsi.com",
                "time.*.com",
                "ntp.*.com",
                "+.pool.ntp.org",
                "stun.*.*",
                "stun.*.*.*",
                "+.3gppnetwork.org",
            ])
            .filter(|s| seen.insert(*s))
            .collect();
        let resolvers = [
            "https://dns.alidns.com/dns-query",
            "https://doh.pub/dns-query",
        ];
        config["dns"] = json!({"enable":true,"respect-rules":true,"ipv6":profile.ipv6,"enhanced-mode":"fake-ip",
            "fake-ip-range":"198.18.0.1/16","default-nameserver":["223.5.5.5","119.29.29.29"],"proxy-server-nameserver":resolvers,"nameserver":resolvers,"fake-ip-filter":filters});
    }
    if profile.sniffer_enabled {
        config["sniffer"] = json!({"enable":true,"parse-pure-ip":true,"sniff":{"HTTP":{"ports":[80,"8080-8880"],"override-destination":true},
            "TLS":{"ports":[443,8443]},"QUIC":{"ports":[443,8443]}}});
    }
    if profile.enable_geodata_rules
        || rules
            .lines
            .iter()
            .any(|r| rule_parts(r).is_ok_and(|(c, _, _)| needs_geodata(c)))
    {
        let url = "https://testingcf.jsdelivr.net/gh/MetaCubeX/meta-rules-dat@release";
        config["geox-url"] = json!({"mmdb":format!("{url}/country.mmdb"),"geosite":format!("{url}/geosite.dat"),"asn":format!("{url}/GeoLite2-ASN.mmdb")});
    }
    if !rules.providers.is_empty() {
        config["rule-providers"] = json!(rules.providers);
    }
    check_references(&groups, &proxies, modules.local_proxies.len(), &rules)?;
    let match_result = if let Some(query) = input.test_query {
        test_rule_match(&rules, input.library, query, &mut warnings)?
    } else {
        None
    };
    Ok(Compiled {
        yaml: serde_yaml_ng::to_string(&config)?,
        group_names: groups.into_iter().map(|g| g.name).collect(),
        rule_count: rules.lines.len(),
        provider_count: rules.providers.len(),
        warnings,
        match_result,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};
    use tempfile::TempDir;

    struct Fixture {
        tmp: TempDir,
        status: SyncStatus,
    }
    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            fs::create_dir_all(tmp.path().join("client-routing/snapshots/test")).unwrap();
            Self {
                tmp,
                status: SyncStatus {
                    active_snapshot_id: Some("test".into()),
                    ..Default::default()
                },
            }
        }
        fn set(&self, id: &str, entries: &[impl AsRef<str>]) {
            let entries: Vec<_> = entries.iter().map(AsRef::as_ref).collect();
            fs::write(
                self.tmp
                    .path()
                    .join(format!("client-routing/snapshots/test/{id}.yaml")),
                serde_yaml_ng::to_string(&json!({"payload":entries})).unwrap(),
            )
            .unwrap();
        }
        fn library(&self) -> RuleLibrary<'_> {
            RuleLibrary::open(self.tmp.path(), &self.status, &Settings::default()).unwrap()
        }
        fn doc(names: &[&str]) -> Document {
            Document {
                externals: names
                    .iter()
                    .enumerate()
                    .map(|(i, n)| External {
                        id: format!("e{i}"),
                        name: n.to_string(),
                        url: "https://relay.example:443".into(),
                    })
                    .collect(),
                ..Default::default()
            }
        }
        fn compile(
            &self,
            p: &RoutingProfile,
            doc: &Document,
            q: Option<&MatchQuery>,
        ) -> Result<Compiled> {
            compile_profile(
                p,
                CompileInput {
                    doc,
                    lines: &doc.lines.iter().collect::<Vec<_>>(),
                    externals: &doc.externals,
                    countries: &Default::default(),
                    modules: &modules::presets(),
                    library: &self.library(),
                    provider_base_url: Some("https://panel.example/ruleset/read-only"),
                    test_query: q,
                },
            )
        }
    }
    fn config(c: &Compiled) -> Value {
        serde_yaml_ng::from_str(&c.yaml).unwrap()
    }
    fn domain(name: &str) -> MatchQuery {
        MatchQuery {
            domain: Some(name.into()),
            ..Default::default()
        }
    }

    #[test]
    fn minimal_stage_precedence_filters_and_no_shadowed_ai() -> Result<()> {
        let f = Fixture::new();
        f.set(
            "cr-claude-extra",
            &[
                "DOMAIN-SUFFIX,claude.ai",
                "DOMAIN-SUFFIX,claudeusercontent.com",
            ],
        );
        f.set("cr-security", &["DOMAIN,zzhc.vnet.cn"]);
        f.set("ls-reject", &["+.vnet.cn"]);
        let doc = Fixture::doc(&["美国"]);
        let mut p = preset_profiles().remove(0);
        p.enabled_module_ids.push("office-qilu-intranet".into());
        for (q, expected) in [
            ("claude.ai", "Claude"),
            ("api.anthropic.com", "Claude"),
            ("claudeusercontent.com", "Claude"),
            ("chatgpt.com", "OpenAI"),
            ("openai.com", "OpenAI"),
            ("zzhc.vnet.cn", "DIRECT"),
            ("codecenter.iqilu.com", "DIRECT"),
        ] {
            let mut query = domain(q);
            if q == "codecenter.iqilu.com" {
                query.process_name = Some("aria2c.exe".into());
            }
            let c = f.compile(&p, &doc, Some(&query))?;
            assert_eq!(c.match_result.as_ref().unwrap().target, expected, "{q}");
            if q == "codecenter.iqilu.com" {
                assert!(
                    c.match_result
                        .as_ref()
                        .unwrap()
                        .rule
                        .starts_with("DOMAIN-SUFFIX,codecenter.iqilu.com,")
                );
                assert!(
                    config(&c)["dns"]["fake-ip-filter"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("+.iqilu.com"))
                );
                assert_eq!(c.yaml.matches("DOMAIN-SUFFIX,claude.ai,").count(), 1);
                assert_eq!(c.yaml.matches("DOMAIN-SUFFIX,openai.com,").count(), 1);
            }
        }
        p.enabled_module_ids.push("telecom-volte-block".into());
        assert_eq!(
            f.compile(&p, &doc, Some(&domain("zzhc.vnet.cn")))?
                .match_result
                .unwrap()
                .target,
            "REJECT"
        );
        Ok(())
    }

    #[test]
    fn regions_follow_exit_and_ai_preserves_available_nodes() -> Result<()> {
        let f = Fixture::new();
        let p = preset_profiles().remove(1);
        let c = f.compile(&p, &Fixture::doc(&["美国 A", "美国 B"]), None)?;
        let names = c
            .group_names
            .iter()
            .filter(|s| s.ends_with("节点"))
            .collect::<Vec<_>>();
        assert_eq!(names, ["🇺🇸 美国节点"]);
        assert!(!c.yaml.contains(OTHER));
        for (hosts, expected) in [
            (vec!["香港"], vec!["香港"]),
            (vec!["未知入口", "香港", "伦敦"], vec!["伦敦", "未知入口"]),
        ] {
            let c = f.compile(&p, &Fixture::doc(&hosts), None)?;
            let cfg = config(&c);
            for name in ["Claude", "OpenAI", "🧚 AI 专线"] {
                let g = cfg["proxy-groups"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|g| g["name"] == name)
                    .unwrap();
                if name == "🧚 AI 专线" {
                    assert!(
                        g["proxies"]
                            .as_array()
                            .unwrap()
                            .contains(&json!(expected[0]))
                    );
                } else {
                    assert_eq!(g["proxies"], json!(expected));
                }
                assert!(!g["proxies"].as_array().unwrap().contains(&json!("REJECT")));
            }
            assert_eq!(
                c.warnings.iter().any(|s| s.contains("回退")),
                hosts.len() == 1
            );
        }
        let mut doc = Fixture::doc(&["英国"]);
        doc.nodes.push(serde_json::from_value(json!({"id":"hk","name":"香港","host":"hk.example","token_hash":"fixture",
            "reality":{"target":"","server_name":"","private_key":"","public_key":"","short_id":""}}))?);
        doc.lines.push(serde_json::from_value(json!({"id":"uk-exit","name":"香港入口","kind":"vless","chain":["external:e0"],
            "hops":[{"node_id":"hk","port":443,"uuid":"00000000-0000-4000-8000-000000000001"}],"access":{"protocol":"http"}}))?);
        let cfg = config(&f.compile(&p, &doc, None)?);
        for name in ["🇬🇧 英国节点", "Claude", "OpenAI"] {
            let g = cfg["proxy-groups"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["name"] == name)
                .unwrap();
            assert!(
                g["proxies"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("香港入口"))
            );
        }
        Ok(())
    }

    #[test]
    fn geodata_provider_thresholds_custom_rules_and_reference_closure() -> Result<()> {
        let f = Fixture::new();
        let doc = Fixture::doc(&["DIRECT", "手动切换", "有线直连", "Claude"]);
        f.set("cr-quic", &["AND,((NETWORK,udp),(NOT,((GEOIP,CN))))"]);
        f.set(
            "cr-security",
            &[
                "IP-ASN,123,no-resolve",
                "GEOSITE,ads",
                "GEOIP,US",
                "DOMAIN,blocked.example",
            ],
        );
        f.set(
            "media-global",
            &(0..2001)
                .map(|i| format!("DOMAIN,media{i}.example"))
                .collect::<Vec<_>>(),
        );
        f.set(
            "svc-games",
            &(0..301)
                .map(|i| format!("DOMAIN,g{i}.example"))
                .collect::<Vec<_>>(),
        );
        let mut p = preset_profiles().remove(1);
        p.block_overseas_quic = true;
        p.enabled_module_ids.push("desktop-wired-nic".into());
        let c = f.compile(&p, &doc, None)?;
        assert!(c.warnings.iter().any(|w| w.contains("interface-name")));
        let cfg = config(&c);
        assert!(
            cfg["rule-providers"]["svc-games"]["url"]
                .as_str()
                .unwrap()
                .ends_with("/ruleset/read-only/svc-games.yaml")
        );
        assert!(
            cfg["rule-providers"]["ls-cncidr"]["url"]
                .as_str()
                .unwrap()
                .starts_with("https://raw.githubusercontent.com/")
        );
        assert!(
            !c.yaml.contains("GEOIP") && !c.yaml.contains("GEOSITE") && !c.yaml.contains("IP-ASN")
        );
        for g in cfg["proxy-groups"].as_array().unwrap() {
            assert!(
                !g["proxies"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("有线直连"))
            );
        }
        p.delivery_mode = DeliveryMode::SingleFileInline;
        let c = f.compile(&p, &doc, None)?;
        assert_eq!(c.provider_count, 0);
        assert!(!c.yaml.contains("media2000.example") && c.yaml.contains("g300.example"));
        p.enable_geodata_rules = true;
        let c = f.compile(&p, &doc, None)?;
        for cond in [
            "GEOIP,CN,DIRECT,no-resolve",
            "GEOSITE,ads",
            "IP-ASN,123",
            "(GEOIP,CN)",
            "geox-url:",
        ] {
            assert!(c.yaml.contains(cond));
        }
        p.enable_geodata_rules = false;
        p.custom_rules = vec!["GEOSITE,private,$AI".into()];
        let c = f.compile(&p, &doc, None)?;
        assert!(c.yaml.contains("GEOSITE,private,🧚 AI 专线") && c.yaml.contains("geox-url:"));
        p.custom_rules = vec!["DOMAIN,corp.example,不存在".into()];
        assert!(
            f.compile(&p, &doc, None)
                .err()
                .unwrap()
                .to_string()
                .contains("不存在")
        );
        p.custom_rules = vec!["MATCH,DIRECT".into()];
        assert!(f.compile(&p, &doc, None).is_err());
        Ok(())
    }

    #[test]
    fn first_match_handles_providers_cidr_domains_process_ports_and_network() -> Result<()> {
        let f = Fixture::new();
        f.set(
            "ls-reject",
            &[
                "*.one.example",
                ".sub.example",
                "+.suffix.example",
                "exact.example",
            ],
        );
        f.set("ls-lancidr", &["2001:db8::/32"]);
        let doc = Fixture::doc(&["JP"]);
        let mut p = preset_profiles().remove(0);
        p.custom_rules = [
            "DOMAIN-WILDCARD,*.wild.example,REJECT",
            "DOMAIN-KEYWORD,needle,DIRECT",
            "PROCESS-NAME,client,DIRECT",
            "DST-PORT,9000-9010/9200,REJECT",
            "NETWORK,udp,DIRECT",
        ]
        .map(String::from)
        .into();
        for (query, rule) in [
            (domain("hi.one.example"), "RULE-SET,ls-reject"),
            (domain("x.hi.one.example"), "MATCH,"),
            (domain("x.sub.example"), "RULE-SET,ls-reject"),
            (domain("sub.example"), "MATCH,"),
            (domain("x.y.wild.example"), "DOMAIN-WILDCARD,"),
            (domain("needle.example"), "DOMAIN-KEYWORD,"),
            (
                MatchQuery {
                    ip: Some("2001:db8::1".parse()?),
                    ..Default::default()
                },
                "RULE-SET,ls-lancidr",
            ),
            (
                MatchQuery {
                    process_name: Some("client".into()),
                    ..Default::default()
                },
                "PROCESS-NAME,",
            ),
            (
                MatchQuery {
                    port: Some(9009),
                    ..Default::default()
                },
                "DST-PORT,",
            ),
            (
                MatchQuery {
                    network: Some("UDP".into()),
                    ..Default::default()
                },
                "NETWORK,",
            ),
        ] {
            let c = f.compile(&p, &doc, Some(&query))?;
            let cfg = config(&c);
            let m = c.match_result.unwrap();
            assert!(m.rule.starts_with(rule), "{m:?}");
            assert_eq!(cfg["rules"][m.index], m.rule);
        }
        Ok(())
    }

    #[test]
    fn single_file_base_modes_and_authored_geodata_are_independent() -> Result<()> {
        let f = Fixture::new();
        f.set("ls-cncidr", &["203.0.113.0/24"]);
        f.set("ls-tld-not-cn", &["+.example.org"]);
        f.set("ls-direct", &["+.large-direct.example"]);
        f.set("ls-reject", &["+.large-block.example"]);
        let doc = Fixture::doc(&["美国"]);
        let mut p = preset_profiles().remove(0);
        p.delivery_mode = DeliveryMode::SingleFileInline;
        p.dns_enabled = false;
        p.sniffer_enabled = false;
        p.allow_lan = false;
        let c = f.compile(
            &p,
            &doc,
            Some(&MatchQuery {
                ip: Some("203.0.113.3".parse()?),
                ..Default::default()
            }),
        )?;
        assert_eq!(c.match_result.as_ref().unwrap().target, "DIRECT");
        let cfg = config(&c);
        for key in [
            "dns",
            "sniffer",
            "lan-allowed-ips",
            "rule-providers",
            "geox-url",
        ] {
            assert!(cfg.get(key).is_none());
        }
        assert!(
            !c.yaml.contains("large-direct.example") && !c.yaml.contains("large-block.example")
        );
        p.base_routing = BaseRouting::GfwOnly;
        let c = f.compile(&p, &doc, Some(&domain("sub.example.org")))?;
        assert_eq!(c.match_result.as_ref().unwrap().target, "手动切换");
        assert_eq!(
            config(&c)["rules"].as_array().unwrap().last(),
            Some(&json!("MATCH,DIRECT"))
        );
        let mut modules = modules::presets();
        modules
            .iter_mut()
            .find(|m| m.id == "overseas-ai-custom-supplement")
            .unwrap()
            .rules
            .push("IP-ASN,64496,$AI,no-resolve".into());
        let c = compile_profile(
            &p,
            CompileInput {
                doc: &doc,
                lines: &[],
                externals: &doc.externals,
                modules: &modules,
                countries: &Default::default(),
                library: &f.library(),
                provider_base_url: None,
                test_query: None,
            },
        )?;
        assert!(c.yaml.contains("IP-ASN,64496,手动切换,no-resolve"));
        assert!(
            config(&c)["geox-url"]["asn"]
                .as_str()
                .unwrap()
                .ends_with("/GeoLite2-ASN.mmdb")
        );
        let mut complex = preset_profiles().remove(1);
        complex.enabled_module_ids.push("deleted-module".into());
        complex
            .custom_rules
            .push("DOMAIN,tokyo.example,🇯🇵 日本节点".into());
        assert!(validate_profile(&complex, &modules::presets(), |_| true).is_err());
        f.set(
            "ai-openai",
            &["DOMAIN-REGEX,^chatgpt-async-webps-prod-\\S+-\\d+\\.webpubsub\\.azure\\.com$"],
        );
        let c = f.compile(
            &complex,
            &doc,
            Some(&MatchQuery {
                ip: Some("203.0.113.9".parse()?),
                ..Default::default()
            }),
        )?;
        assert!(c.warnings.iter().any(|w| w.contains("deleted-module")));
        assert!(c.warnings.iter().any(|w| w.contains("🇯🇵 日本节点")));
        assert!(!c.warnings.iter().any(|w| w.contains("DOMAIN-REGEX")));
        assert!(c.yaml.contains("DOMAIN,tokyo.example,🚀 节点选择"));
        Ok(())
    }

    #[test]
    fn snapshots_reject_symlinks_and_missing_published_files() -> Result<()> {
        use std::os::unix::fs::symlink;
        let mut f = Fixture::new();
        let root = f.tmp.path().join("client-routing/snapshots");
        let dir = root.join("test");
        fs::write(f.tmp.path().join("other"), b"outside snapshot")?;
        symlink(f.tmp.path().join("other"), dir.join("ls-private.yaml"))?;
        assert!(
            Snapshot::open(f.tmp.path(), &f.status)?
                .content("ls-private")
                .is_err()
        );
        fs::remove_file(dir.join("ls-private.yaml"))?;
        let mut state = sync::SourceStatus::unchecked(Behavior::Domain);
        state.sha256 = Some("previously-published".into());
        f.status.sources.insert("ls-private".into(), state);
        assert!(
            Snapshot::open(f.tmp.path(), &f.status)?
                .content("ls-private")
                .is_err()
        );
        symlink(&dir, root.join("alias"))?;
        f.status.active_snapshot_id = Some("alias".into());
        assert!(Snapshot::open(f.tmp.path(), &f.status).is_err());
        Ok(())
    }

    #[test]
    fn final_reference_check_rejects_empty_groups_cycles_and_dangling_rules() {
        let mut rules = Rules {
            lines: vec!["MATCH,DIRECT".into()],
            ..Default::default()
        };
        let group = |name: &str, members: &[&str]| {
            Group::new(
                name,
                GroupType::Select,
                members.iter().map(|s| s.to_string()).collect(),
            )
        };
        for groups in [
            vec![group("A", &[])],
            vec![group("A", &["A"])],
            vec![group("A", &["B"]), group("B", &["A"])],
            vec![group("A", &["missing"])],
        ] {
            assert!(check_references(&groups, &[], 0, &rules).is_err());
        }
        for lines in [
            vec!["MATCH,DIRECT", "MATCH,DIRECT"],
            vec!["RULE-SET,missing,DIRECT", "MATCH,DIRECT"],
            vec!["MATCH,absent"],
            vec!["DOMAIN,foo.example,DIRECT"],
        ] {
            rules.lines = lines.into_iter().map(str::to_owned).collect();
            assert!(check_references(&[], &[], 0, &rules).is_err());
        }
    }

    #[test]
    fn real_mihomo_accepts_clean_inline_and_cached_hybrid_profiles() -> Result<()> {
        let bin = Path::new("/usr/local/bin/mihomo");
        if !bin.is_file() {
            return Ok(());
        }
        let f = Fixture::new();
        for e in sync::catalog(&Settings::default()) {
            let example = match e.source.behavior {
                Behavior::Domain => "+.provider.example",
                Behavior::Ipcidr => "192.0.2.0/24",
                Behavior::Classical => "DOMAIN,provider.example",
            };
            f.set(&e.source.set_id, &[example]);
        }
        f.set(
            "svc-apple",
            &(0..301)
                .map(|i| format!("DOMAIN,apple{i}.example"))
                .collect::<Vec<_>>(),
        );
        let mixed: Vec<_> = (0..301)
            .map(|i| format!("DOMAIN,db{i}.example"))
            .chain(["IP-ASN,64496,no-resolve".into()])
            .collect();
        f.set("svc-games", &mixed);
        f.set(
            "cr-steam-download",
            &[
                "GEOSITE,category-games@cn",
                "IP-ASN,123,no-resolve",
                "IP-CIDR,192.0.2.0/24,no-resolve",
            ],
        );
        for mut p in preset_profiles() {
            p.enabled_module_ids
                .extend(["desktop-wired-nic".into(), "office-qilu-intranet".into()]);
            for mode in [
                DeliveryMode::HybridProviders,
                DeliveryMode::SingleFileInline,
            ] {
                p.delivery_mode = mode;
                let c = f.compile(
                    &p,
                    &Fixture::doc(&["日本", "美国", "香港"]),
                    Some(&domain("db300.example")),
                )?;
                let dir = tempfile::tempdir()?;
                if mode == DeliveryMode::HybridProviders {
                    fs::create_dir(dir.path().join("ruleset"))?;
                    if p.mode == Mode::Complex {
                        assert_eq!(
                            c.match_result.as_ref().unwrap().rule,
                            "RULE-SET,svc-games,🎮 游戏平台"
                        );
                        assert!(!c.yaml.contains("IP-ASN"));
                    }
                    for (id, provider) in config(&c)["rule-providers"].as_object().unwrap() {
                        assert_eq!(provider["type"], "http");
                        let file = format!("{id}.yaml");
                        let bytes = fs::read(
                            f.tmp
                                .path()
                                .join("client-routing/snapshots/test")
                                .join(&file),
                        )?;
                        let bytes = if is_service_set(id) && !p.enable_geodata_rules {
                            without_provider_geodata(bytes)?
                        } else {
                            bytes
                        };
                        fs::write(dir.path().join("ruleset").join(file), bytes)?;
                    }
                }
                let file = dir.path().join("config.yaml");
                fs::write(&file, c.yaml)?;
                let output = Command::new(bin)
                    .current_dir(dir.path())
                    .arg("-t")
                    .arg("-d")
                    .arg(dir.path())
                    .arg("-f")
                    .arg(file)
                    .output()?;
                assert!(
                    output.status.success(),
                    "{} {mode:?}: {} {}",
                    p.name,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(
                    !["ASN.mmdb", "country.mmdb", "geosite.dat"]
                        .iter()
                        .any(|f| dir.path().join(f).exists())
                );
            }
        }
        Ok(())
    }

    #[test]
    fn real_upstream_44_sets_and_user_topology_pass_mihomo() -> Result<()> {
        let Some(raw_dir) = std::env::var_os("CHAIN_UPSTREAM_FIXTURE_DIR") else {
            return Ok(());
        };
        let raw_dir = Path::new(&raw_dir);
        let bin = Path::new("/usr/local/bin/mihomo");
        ensure!(bin.is_file(), "缺少 /usr/local/bin/mihomo");
        let mut f = Fixture::new();
        for entry in sync::catalog(&Settings::default()) {
            let s = &entry.source;
            let filename = s.url.rsplit('/').next().unwrap();
            let local_file = match entry.category {
                "VPSDance/ai-proxy-rules" => raw_dir.join("ai-proxy-rules/rules/clash").join(filename),
                "Loyalsoldier/clash-rules" => raw_dir.join(format!("loyalsoldier-{filename}")),
                "cutethotw/ClashRule" => raw_dir.join("ClashRule/Rule").join(filename),
                "MetaCubeX/meta-rules-dat" => raw_dir.join("meta-rules").join(filename),
                other => anyhow::bail!("未知分类 {other}"),
            };
            let raw = fs::read(&local_file)
                .with_context(|| format!("读取真实上游夹具 {}", local_file.display()))?;
            let clean = sync::parse_and_sanitize_ruleset(filename, s.behavior, &raw)?;
            assert!(clean.count > 0, "{} 清洗后为空", s.set_id);
            let mut st = sync::SourceStatus::unchecked(s.behavior);
            st.sha256 = Some("real".into());
            st.count = clean.count;
            f.status.sources.insert(s.set_id.clone(), st);
            fs::write(
                f.tmp
                    .path()
                    .join(format!("client-routing/snapshots/test/{}.yaml", s.set_id)),
                clean.yaml,
            )?;
        }
        assert_eq!(f.status.sources.len(), 44);
        assert!(f.status.sources["ls-reject"].count > 200_000);
        assert!(f.status.sources["ls-direct"].count > 100_000);

        let mut doc = Fixture::doc(&[
            "US AT&T",
            "cdt-hk-hkt",
            "VLESS-zouter-jp-216",
            "bage-uk-exit",
        ]);
        doc.nodes.push(serde_json::from_value(json!({
            "id":"hk-entry","name":"sharon-hk","host":"sharon-hk.example","token_hash":"fixture",
            "reality":{"target":"","server_name":"","private_key":"","public_key":"","short_id":""}
        }))?);
        doc.lines.push(serde_json::from_value(json!({
            "id":"chain-uk","name":"sharon-hk-bage-uk · TLS + Vision","kind":"vless","enabled":true,
            "chain":["external:e3"],"hops":[{"node_id":"hk-entry","port":20007,"uuid":"094f1180-8741-469f-9599-3c51c01c0a03"}],
            "access":{"protocol":"http"}
        }))?);

        let mut minimal = preset_profiles().remove(0);
        minimal
            .enabled_module_ids
            .extend(["office-qilu-intranet".into(), "desktop-wired-nic".into()]);
        for (query, expected) in [
            (domain("claude.ai"), "Claude"),
            (domain("api.anthropic.com"), "Claude"),
            (domain("chatgpt.com"), "OpenAI"),
            (domain("codecenter.iqilu.com"), "DIRECT"),
            (domain("zzhc.vnet.cn"), "DIRECT"),
            (domain("passport.vivo.com.cn"), "DIRECT"),
            (domain("adlog.vivo.com.cn"), "REJECT"),
            (
                MatchQuery {
                    process_name: Some("iNode Client".into()),
                    ..Default::default()
                },
                "有线直连",
            ),
        ] {
            let c = f.compile(&minimal, &doc, Some(&query))?;
            assert_eq!(c.match_result.as_ref().unwrap().target, expected, "{query:?}");
        }

        for mut p in [minimal, preset_profiles().remove(1)] {
            for mode in [DeliveryMode::HybridProviders, DeliveryMode::SingleFileInline] {
                p.delivery_mode = mode;
                let c = f.compile(&p, &doc, None)?;
                let cfg = config(&c);
                let claude = cfg["proxy-groups"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|g| g["name"] == "Claude")
                    .unwrap()["proxies"]
                    .as_array()
                    .unwrap();
                assert!(claude.contains(&json!("sharon-hk-bage-uk · TLS + Vision")));
                assert!(!claude.contains(&json!("cdt-hk-hkt")));
                let dir = tempfile::tempdir()?;
                if mode == DeliveryMode::HybridProviders {
                    fs::create_dir(dir.path().join("ruleset"))?;
                    for (id, provider) in cfg["rule-providers"].as_object().unwrap() {
                        assert_eq!(provider["type"], "http");
                        let bytes = fs::read(
                            f.tmp
                                .path()
                                .join(format!("client-routing/snapshots/test/{id}.yaml")),
                        )?;
                        let bytes = if is_service_set(id) && !p.enable_geodata_rules {
                            without_provider_geodata(bytes)?
                        } else {
                            bytes
                        };
                        fs::write(dir.path().join(format!("ruleset/{id}.yaml")), bytes)?;
                    }
                }
                let file = dir.path().join("config.yaml");
                fs::write(&file, &c.yaml)?;
                let out = Command::new(bin)
                    .current_dir(dir.path())
                    .arg("-t")
                    .arg("-d")
                    .arg(dir.path())
                    .arg("-f")
                    .arg(&file)
                    .output()?;
                assert!(
                    out.status.success(),
                    "{} {mode:?}: {} {}",
                    p.name,
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
        Ok(())
    }
}
