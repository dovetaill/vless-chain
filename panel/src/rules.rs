//! Server-side destination allowlists. Client process names and loose keyword rules are not identities.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const DEFAULT_PROXY_CONNECTIONS: usize = 4096;
pub const MAX_PROXY_CONNECTIONS: usize = 20_480;
pub const MAX_CLIENT_IPS: usize = 1024;
const DNS_CACHE_TTL: Duration = Duration::from_secs(30);
const DNS_CACHE_MAX: usize = 4096;

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
#[serde(default)]
pub struct Policy {
    pub restricted: bool,
    pub sources: Vec<String>,
    pub domains: Vec<String>,
    pub denied_ports: Vec<u16>,
    pub udp: String,
    pub udp_ports: Vec<u16>,
    pub max_connections: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_client_ips: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exempt_client_ips: Vec<String>,
}

#[derive(Clone, Default, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct CompiledPolicy {
    pub policy: Policy,
    pub exact: BTreeSet<String>,
    pub suffix: BTreeSet<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exempt_nets: Vec<ipnet::IpNet>,
    #[serde(skip)]
    dns_cache: Arc<Mutex<BTreeMap<String, (IpAddr, Instant)>>>,
}

impl PartialEq for CompiledPolicy {
    fn eq(&self, other: &Self) -> bool {
        self.policy == other.policy && self.exact == other.exact && self.suffix == other.suffix && self.exempt_nets == other.exempt_nets
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Rules {
    pub exact: BTreeSet<String>,
    pub suffix: BTreeSet<String>,
    pub excluded: Vec<String>,
    pub excluded_count: usize,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Source {
    pub id: String,
    pub name: String,
    pub category: String,
    pub url: String,
    pub auto_apply: bool,
    pub checked_at: u64,
    pub applied_at: u64,
    pub error: String,
    pub active: Option<Rules>,
    pub pending: Option<Rules>,
}

pub fn remove_source(doc: &mut crate::model::Document, id: &str) -> Result<()> {
    let index = doc.rule_sources.iter().position(|s| s.id == id).context("规则源不存在")?;
    ensure!(!presets().iter().any(|s| s.id == id), "内置预设规则源不能删除");
    for (line_id, policy) in &doc.access_policies {
        if policy.sources.iter().any(|source| source == id)
            && let Some(line) = doc.lines.iter().chain(&doc.applied_lines).find(|line| &line.id == line_id)
        {
            anyhow::bail!("规则源仍被线路 {} 的访问策略引用，请先解除引用", line.name);
        }
    }
    // Older line deletions could leave a policy with no corresponding line to edit.
    for policy in doc.access_policies.values_mut() { policy.sources.retain(|source| source != id); }
    doc.rule_sources.remove(index);
    Ok(())
}

pub fn domain(text: &str) -> Result<String> {
    let text = text.trim().trim_end_matches('.');
    ensure!(
        !text.is_empty() && text.len() <= 253 && !text.contains(['/', ':', '@', '*', '\\']),
        "域名格式无效"
    );
    let value = match url::Host::parse(text)? {
        url::Host::Domain(d) => d,
        _ => anyhow::bail!("此处需要域名，不能填写 IP"),
    };
    ensure!(crate::compiler::domain_valid(&value), "域名格式无效");
    Ok(value)
}
pub fn parse(text: &str) -> Result<Rules> {
    let value: serde_yaml_ng::Value = serde_yaml_ng::from_str(text)?;
    let payload = value
        .get("payload")
        .and_then(|v| v.as_sequence())
        .context("规则文件需要 payload 列表")?;
    ensure!(
        !payload.is_empty() && payload.len() <= 100_000,
        "规则为空或超过 100000 项"
    );
    let mut result = Rules::default();
    for value in payload {
        let value = value.as_str().context("规则条目必须是字符串")?.trim();
        let (kind, body) = value.split_once(',').unwrap_or(("DOMAIN-LIST", value));
        let entry = match kind {
            "DOMAIN" => domain(body).map(|d| (false, d)),
            "DOMAIN-SUFFIX" => domain(body).map(|d| (true, d)),
            "DOMAIN-LIST" => {
                domain(body.strip_prefix("+.").unwrap_or(body)).map(|d| (body.starts_with("+."), d))
            }
            _ => Err(anyhow::anyhow!("严格模式不采用此规则类型")),
        };
        match entry {
            Ok((true, d)) => {
                result.suffix.insert(d);
            }
            Ok((false, d)) => {
                result.exact.insert(d);
            }
            Err(_) => {
                result.excluded_count += 1;
                if result.excluded.len() < 100 {
                    result.excluded.push(value.chars().take(300).collect());
                }
            }
        }
    }
    ensure!(
        !result.exact.is_empty() || !result.suffix.is_empty(),
        "没有可供严格白名单使用的域名条目"
    );
    Ok(result)
}
fn exempt_networks(entries: &[String]) -> Result<Vec<ipnet::IpNet>> {
    ensure!(entries.len() <= 64, "豁免 IP / 网段最多 64 项");
    let mut nets = BTreeSet::new();
    for entry in entries {
        let entry = entry.trim();
        let net = if entry.contains('/') {
            entry.parse::<ipnet::IpNet>().with_context(|| format!("豁免网段无效：{entry}"))?.trunc()
        } else {
            entry.parse::<IpAddr>().with_context(|| format!("豁免 IP 无效：{entry}"))?.to_canonical().into()
        };
        let net = if let ipnet::IpNet::V6(v6) = net && let Some(v4) = v6.network().to_ipv4_mapped() {
            ipnet::IpNet::new(v4.into(), v6.prefix_len() - 96)?
        } else { net };
        ensure!(net.prefix_len() != 0, "不可豁免全部 IP：{entry}");
        nets.insert(net);
    }
    Ok(nets.into_iter().collect())
}

pub fn compile(doc: &crate::model::Document, id: &str) -> Result<CompiledPolicy> {
    let policy = doc.access_policies.get(id).cloned().unwrap_or_default();
    ensure!(
        matches!(policy.udp.as_str(), "" | "allow" | "deny" | "ports"),
        "UDP 策略无效"
    );
    ensure!(
        policy.max_connections.is_none_or(|n| (1..=MAX_PROXY_CONNECTIONS).contains(&n)),
        "连接上限须为 1–{MAX_PROXY_CONNECTIONS}"
    );
    ensure!(
        policy.max_client_ips.is_none_or(|n| (1..=MAX_CLIENT_IPS).contains(&n)),
        "同时在线 IP 上限须为 1–{MAX_CLIENT_IPS}"
    );
    ensure!(
        policy
            .denied_ports
            .iter()
            .chain(&policy.udp_ports)
            .all(|p| *p > 0),
        "端口无效"
    );
    let mut result = CompiledPolicy {
        exempt_nets: exempt_networks(&policy.exempt_client_ips)?,
        policy: policy.clone(),
        ..Default::default()
    };
    result.policy.exempt_client_ips = result.exempt_nets.iter().map(|net| {
        if net.addr() == net.broadcast() { net.addr().to_string() } else { net.to_string() }
    }).collect();
    for d in &policy.domains {
        result.suffix.insert(domain(d)?);
    }
    for id in &policy.sources {
        let source = doc
            .rule_sources
            .iter()
            .find(|s| s.id == *id)
            .context("规则源不存在")?;
        if let Some(active) = &source.active {
            result.exact.extend(active.exact.clone());
            result.suffix.extend(active.suffix.clone());
        }
        // No active version means no permission; never fall back to unrestricted access.
    }
    Ok(result)
}
impl CompiledPolicy {
    pub fn allows_domain(&self, d: &str) -> bool {
        self.exact.contains(d)
            || d.split('.').enumerate().any(|(i, _)| {
                self.suffix
                    .contains(&d.split('.').skip(i).collect::<Vec<_>>().join("."))
            })
    }
    pub async fn destination(&self, kind: u8, address: &[u8], udp: bool, resolve_locally: bool) -> Result<(u8, Vec<u8>)> {
        ensure!(address.len() >= 2, "目标地址无效");
        let port = u16::from_be_bytes(address[address.len() - 2..].try_into()?);
        ensure!(
            port > 0 && !self.policy.denied_ports.contains(&port),
            "目标端口被禁止"
        );
        if udp {
            ensure!(
                self.policy.udp != "deny"
                    && (self.policy.udp != "ports" || self.policy.udp_ports.contains(&port)),
                "UDP 目标端口未放行"
            );
        }
        if !self.policy.restricted {
            return Ok((kind, address.to_vec()));
        }
        ensure!(
            kind == 3 && address.len() >= 3 && address[0] as usize + 3 == address.len(),
            "严格白名单拒绝无法确认域名的 IP 目标"
        );
        let d = domain(std::str::from_utf8(&address[1..address.len() - 2])?)?;
        ensure!(self.allows_domain(&d), "目标不在允许的网站中");
        if !resolve_locally {
            let mut bytes = vec![u8::try_from(d.len())?];
            bytes.extend(d.as_bytes());
            bytes.extend(port.to_be_bytes());
            return Ok((3, bytes));
        }
        // Cache short-lived public resolutions so QUIC/UDP bursts neither spawn blocking
        // getaddrinfo per packet nor flip target IPs mid-connection on round-robin DNS.
        let now = Instant::now();
        let ip = if let Some(ip) = self
            .dns_cache
            .lock()
            .unwrap()
            .get(&d)
            .and_then(|(ip, expires)| (*expires > now).then_some(*ip))
        {
            ip
        } else {
            let ip = public_resolution(tokio::net::lookup_host((d.as_str(), port)).await?)?;
            let mut cache = self.dns_cache.lock().unwrap();
            if cache.len() >= DNS_CACHE_MAX {
                cache.retain(|_, (_, expires)| *expires > now);
                if cache.len() >= DNS_CACHE_MAX {
                    cache.clear();
                }
            }
            cache.insert(d, (ip, now + DNS_CACHE_TTL));
            ip
        };
        let (kind, mut bytes) = match ip {
            IpAddr::V4(ip) => (1, ip.octets().to_vec()),
            IpAddr::V6(ip) => (4, ip.octets().to_vec()),
        };
        bytes.extend(port.to_be_bytes());
        Ok((kind, bytes))
    }
}
fn public_resolution(mut addresses: impl Iterator<Item = SocketAddr>) -> Result<IpAddr> {
    let first = addresses.next().context("白名单目标没有 DNS 结果")?.ip();
    ensure!(public_ip(first) && addresses.all(|a| public_ip(a.ip())), "白名单目标未解析到公网地址");
    Ok(first)
}
pub fn normalize_client_ip(ip: IpAddr) -> IpAddr {
    client_ip_network(ip).addr()
}

pub(crate) fn client_ip_network(ip: IpAddr) -> ipnet::IpNet {
    let ip = ip.to_canonical();
    if ip.is_ipv6() && public_ip(ip) {
        ipnet::IpNet::new(ip, 64).unwrap().trunc()
    } else {
        ip.into()
    }
}
pub fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let a = v.octets();
            !v.is_private()
                && !v.is_loopback()
                && !v.is_link_local()
                && !v.is_broadcast()
                && !v.is_documentation()
                && !v.is_unspecified()
                && !v.is_multicast()
                && a[0] != 0
                && a[0] < 240
                && !(a[0] == 100 && (64..=127).contains(&a[1]))
                && !(a[0] == 192 && a[1] == 0 && a[2] == 0 && !matches!(a[3], 9 | 10))
                && !(a[0] == 198 && (a[1] == 18 || a[1] == 19))
        }
        IpAddr::V6(v) => v.to_ipv4_mapped().map(public_ip_v4).unwrap_or_else(|| {
            let s = v.segments();
            (s[0] & 0xe000) == 0x2000 && !(s[0] == 0x2001 && (s[1] == 0xdb8 || s[1] < 0x200))
        }),
    }
}
fn public_ip_v4(ip: std::net::Ipv4Addr) -> bool {
    public_ip(ip.into())
}
pub async fn fetch(url: &str) -> Result<Rules> {
    let url = url::Url::parse(url)?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "规则源须为不含凭据的 HTTPS 地址"
    );
    let host = url.host_str().context("规则源缺少主机")?;
    let addresses: Vec<SocketAddr> =
        tokio::net::lookup_host((host, url.port_or_known_default().unwrap()))
            .await?
            .collect();
    ensure!(
        !addresses.is_empty() && addresses.iter().all(|a| public_ip(a.ip())),
        "规则源必须使用公网地址"
    );
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, &addresses)
        .build()?;
    let mut response = client.get(url).send().await?.error_for_status()?;
    ensure!(
        !response.status().is_redirection(),
        "规则源重定向未被允许，请填写最终地址"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 4 * 1024 * 1024,
            "规则文件超过 4MiB"
        );
        bytes.extend_from_slice(&chunk);
    }
    parse(std::str::from_utf8(&bytes)?)
}

// Small, explicit site lists where the upstream catalog has no independent strict rules.
// Keep shared suffixes (dyndns.org, docomo.ne.jp, google.com) out of these allowlists.
fn builtin_rules(key: &str) -> Option<Rules> {
    let (suffix, exact) = match key {
        "DAnime" => ("animestore.docomo.ne.jp", "id.smt.docomo.ne.jp"),
        "Getchu" => ("getchu.com", ""),
        "ErogameScape" => ("erogamescape.dyndns.org", ""),
        "MGStage" => ("mgstage.com", ""),
        "Mora" => ("mora.jp", ""),
        "MusicJP" => ("music.jp music-book.jp", ""),
        "DAM" => ("clubdam.com dam-karaoke.com", ""),
        "JoySound" => ("joysound.com joysound.cloud", ""),
        "GoogleSearch" => ("", "www.google.com www.google.co.jp www.google.com.hk www.google.co.uk www.google.de www.google.fr www.google.ca www.google.com.au www.google.com.tw www.google.com.sg encrypted.google.com accounts.google.com ssl.gstatic.com www.gstatic.com"),
        _ => return None,
    };
    Some(Rules {
        suffix: suffix.split_whitespace().map(str::to_owned).collect(),
        exact: exact.split_whitespace().map(str::to_owned).collect(),
        ..Default::default()
    })
}

pub fn seed_presets(sources: &mut Vec<Source>) {
    for preset in presets() {
        if let Some(source) = sources.iter_mut().find(|s| s.id == preset.id) {
            let obsolete_google = source.id == "preset-googlesearch"
                && source.url == "https://raw.githubusercontent.com/blackmatrix7/ios_rule_script/master/rule/Clash/GoogleSearch/GoogleSearch.yaml";
            if preset.pending.is_some() && (source.url.is_empty() || obsolete_google)
                && source.active.is_none() && source.pending.is_none() {
                source.url = preset.url;
                source.pending = preset.pending;
                source.error.clear();
                source.checked_at = 0;
            }
        } else {
            sources.push(preset);
        }
    }
}

pub fn presets() -> Vec<Source> {
    let groups = [
        (
            "流媒体",
            "Netflix:Netflix|Disney+:Disney|Hotstar:Hotstar|YouTube:YouTube|Prime Video:AmazonPrimeVideo|HBO Max:HBO|Hulu:Hulu|Paramount+:ParamountPlus|Discovery+:DiscoveryPlus|DAZN:DAZN|iQyi Oversea:iQIYIIntl|Bilibili 国际版:BiliBiliIntl|Spotify:Spotify|Twitch:Twitch|巴哈姆特动画疯:Bahamut|Viu / ViuTV:ViuTV|myTV SUPER:MyTVSuper|TVB Anywhere+:TVB|KKTV:KKTV|LINE TV:LineTV|ABEMA:Abema|U-NEXT:U-NEXT|TVer:TVer|niconico:Niconico|Hulu Japan:HuluJP|NHK+:NHK|dアニメストア:DAnime|radiko:Radiko",
        ),
        (
            "社交 / 社区",
            "TikTok:TikTok|Instagram:Instagram|Facebook / Messenger:Facebook|WhatsApp:Whatsapp|X（Twitter）:Twitter|Reddit:Reddit|Discord:Discord|Telegram:Telegram",
        ),
        (
            "其他",
            "Google 搜索:GoogleSearch|Google Play:GooglePlay|Wikipedia:Wikipedia|Steam:Steam|DMM / FANZA:DMM|Getchu:Getchu|批评空间:ErogameScape|MGStage:MGStage|DLsite:DLsite|Pixiv / FANBOX:Pixiv|mora:Mora|music.jp:MusicJP|カラオケ DAM:DAM|JOYSOUND:JoySound",
        ),
    ];
    let mut result = vec![];
    for (category, items) in groups {
        for item in items.split('|') {
            let (name, key) = item.split_once(':').unwrap();
            let builtin = builtin_rules(key);
            let url = if builtin.is_some() {
                String::new()
            } else {
                let meta = match key {
                    "Hotstar" => Some("hotstar"),
                    "MyTVSuper" => Some("mytvsuper"),
                    "U-NEXT" => Some("unext"),
                    "NHK" => Some("nhk"),
                    "Radiko" => Some("radiko"),
                    "GooglePlay" => Some("google-play"),
                    "DLsite" => Some("dlsite"),
                    _ => None,
                };
                match meta {
                    Some(slug) => format!(
                        "https://raw.githubusercontent.com/MetaCubeX/meta-rules-dat/meta/geo/geosite/classical/{slug}.yaml"
                    ),
                    None => format!(
                        "https://raw.githubusercontent.com/blackmatrix7/ios_rule_script/master/rule/Clash/{key}/{key}.yaml"
                    ),
                }
            };
            result.push(Source {
                id: format!("preset-{}", key.to_ascii_lowercase()),
                name: name.into(),
                category: category.into(),
                url,
                pending: builtin,
                ..Default::default()
            });
        }
    }
    for (name, key) in [
        ("ChatGPT / OpenAI", "openai"),
        ("Claude / Anthropic", "anthropic"),
        ("Gemini / Google AI", "google-ai"),
        ("Grok / xAI", "x-ai"),
    ] {
        result.push(Source {id:format!("ai-{key}"),name:name.into(),category:"AI".into(),url:format!("https://raw.githubusercontent.com/VPSDance/ai-proxy-rules/main/rules/clash/{key}.yaml"),..Default::default()});
    }
    result.push(Source {id:"ai-microsoft-copilot".into(),name:"Microsoft Copilot".into(),category:"AI".into(),url:"https://raw.githubusercontent.com/blackmatrix7/ios_rule_script/master/rule/Clash/Copilot/Copilot.yaml".into(),..Default::default()});
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_limits_validate_policy_bounds() {
        let mut doc = crate::model::Document::default();
        for (value, valid) in [(None, true), (Some(1), true), (Some(1024), true),
            (Some(20_480), true), (Some(0), false), (Some(20_481), false)] {
            doc.access_policies.entry("line".into()).or_default().max_connections = value;
            assert_eq!(compile(&doc, "line").is_ok(), valid);
        }
    }
    #[test]
    fn exempt_client_ips_normalize_exact_hosts_and_cidrs() -> Result<()> {
        let mut doc = crate::model::Document::default();
        let set = |doc: &mut crate::model::Document, entries: &[&str]| {
            doc.access_policies.entry("line".into()).or_default().exempt_client_ips = entries.iter().map(|s| s.to_string()).collect();
            compile(doc, "line")
        };
        let policy = set(&mut doc, &["203.0.113.5", "203.0.113.5/32", "::ffff:203.0.113.5/128", "198.51.100.42/24", "198.51.100.0/24",
            "2001:0db8::1/128", "2001:db8::1", "2001:db8:1::17/64"])?;
        assert_eq!(policy.policy.exempt_client_ips, ["198.51.100.0/24", "203.0.113.5", "2001:db8::1", "2001:db8:1::/64"]);
        let wire = serde_json::to_value(&policy)?;
        assert_eq!(serde_json::from_value::<CompiledPolicy>(wire)?, policy);
        for entries in [vec!["0.0.0.0/0"], vec!["::/0"], vec!["::ffff:0.0.0.0/96"], vec!["1.2.3.4/0"], vec!["not-an-ip"], vec!["::/129"], vec!["1.2.3.4"; 65]] {
            assert!(set(&mut doc, &entries).is_err(), "{entries:?}");
        }
        Ok(())
    }
    #[test]
    fn client_ip_limit_bounds() {
        let mut doc = crate::model::Document::default();
        let line = serde_json::from_value(serde_json::json!({
            "id":"line","name":"test","hops":[],"access":{"protocol":"vless"}
        })).unwrap();
        doc.lines.push(line);
        let unchanged = serde_json::to_value(compile(&doc, "line").unwrap()).unwrap();
        assert!(unchanged["policy"].get("max_client_ips").is_none());
        for (limit, valid) in [(None, true), (Some(0), false), (Some(1), true),
            (Some(MAX_CLIENT_IPS), true), (Some(MAX_CLIENT_IPS + 1), false)] {
            doc.access_policies.entry("line".into()).or_default().max_client_ips = limit;
            assert_eq!(compile(&doc, "line").is_ok(), valid);
        }
    }
    #[test]
    fn strict_rules_do_not_accept_keywords_or_processes() {
        let r=parse("payload:\n - DOMAIN-SUFFIX,example.com\n - DOMAIN,login.example.net\n - DOMAIN-KEYWORD,openai\n - PROCESS-NAME,ChatGPT\n - IP-CIDR,1.1.1.0/24\n").unwrap();
        assert_eq!(r.excluded_count, 3);
        let p = CompiledPolicy {
            exact: r.exact,
            suffix: r.suffix,
            ..Default::default()
        };
        assert!(p.allows_domain("a.example.com"));
        assert!(!p.allows_domain("notexample.com"));
        assert!(!p.allows_domain("example.com.attacker.net"));
        assert!(!public_ip("::ffff:127.0.0.1".parse().unwrap()));
    }
    #[test]
    fn complete_preset_catalog() {
        let p = presets();
        assert_eq!(p.len(), 55);
        assert_eq!(p.iter().map(|s| &s.id).collect::<BTreeSet<_>>().len(), 55);
        assert_eq!(p.iter().filter(|s| s.url.is_empty()).count(), 9);
        for source in p.iter().filter(|s| s.url.is_empty()) {
            let rules = source.pending.as_ref().unwrap();
            assert!(!rules.exact.is_empty() || !rules.suffix.is_empty());
            for d in rules.exact.iter().chain(&rules.suffix) { assert_eq!(domain(d).unwrap(), *d); }
            for broad in ["google.com", "docomo.ne.jp", "dyndns.org"] {
                assert!(!rules.suffix.contains(broad));
            }
        }

    }
    #[test]
    fn preset_upgrade_repairs_only_unconfigured_empty_sources() {
        let mut sources = presets();
        for s in &mut sources {
            if s.url.is_empty() { s.pending = None; s.error = "旧版本无规则".into(); }
            if s.id == "preset-googlesearch" { s.url = "https://raw.githubusercontent.com/blackmatrix7/ios_rule_script/master/rule/Clash/GoogleSearch/GoogleSearch.yaml".into(); }
        }
        sources.iter_mut().find(|s| s.id == "preset-getchu").unwrap().url = "https://custom.example/rules.yaml".into();
        sources.iter_mut().find(|s| s.id == "preset-mora").unwrap().active = Some(parse("payload: [DOMAIN,mora.jp]").unwrap());
        seed_presets(&mut sources);
        assert_eq!(sources.len(), 55);
        assert!(sources.iter().find(|s| s.id == "preset-googlesearch").unwrap().pending.is_some());
        assert!(sources.iter().find(|s| s.id == "preset-danime").unwrap().pending.is_some());
        let custom = sources.iter().find(|s| s.id == "preset-getchu").unwrap();
        assert_eq!(custom.url, "https://custom.example/rules.yaml");
        assert!(custom.pending.is_none());
        let active = sources.iter().find(|s| s.id == "preset-mora").unwrap();
        assert!(active.active.as_ref().unwrap().exact.contains("mora.jp"));
        assert!(active.pending.is_none());
        let before = serde_json::to_string(&sources).unwrap();
        seed_presets(&mut sources);
        assert_eq!(serde_json::to_string(&sources).unwrap(), before);
    }
    #[tokio::test]
    async fn forged_ip_and_ports_are_rejected_before_resolution() {
        let mut p = CompiledPolicy::default();
        p.policy.restricted = true;
        p.suffix.insert("example.com".into());
        assert!(
            p.destination(1, &[1, 1, 1, 1, 1, 187], false, true)
                .await
                .is_err()
        );
        let name = b"example.com.attacker.net";
        let mut addr = vec![name.len() as u8];
        addr.extend(name);
        addr.extend([1, 187]);
        assert!(p.destination(3, &addr, false, false).await.is_err());
        p.policy.restricted = false;
        p.policy.denied_ports = vec![25];
        assert!(p.destination(1, &[1, 1, 1, 1, 0, 25], false, true).await.is_err());
        p.policy.udp = "ports".into();
        p.policy.udp_ports = vec![53];
        assert!(p.destination(1, &[1, 1, 1, 1, 0, 53], true, true).await.is_ok());
        assert!(p.destination(1, &[1, 1, 1, 1, 1, 187], true, true).await.is_err());

        let mut cached = CompiledPolicy::default();
        cached.policy.restricted = true;
        cached.exact.insert("cached.example.com".into());
        let clean = cached.clone();
        cached.dns_cache.lock().unwrap().insert(
            "cached.example.com".into(),
            ("93.184.216.34".parse().unwrap(), Instant::now() + Duration::from_secs(30)),
        );
        assert_eq!(cached, clean, "DNS 缓存不应触发配置变更重下发");
        let host = b"cached.example.com";
        let mut req = vec![host.len() as u8];
        req.extend_from_slice(host);
        req.extend_from_slice(&443u16.to_be_bytes());
        assert_eq!(
            cached.destination(3, &req, true, true).await.unwrap(),
            (1, vec![93, 184, 216, 34, 1, 187])
        );
        let mut mixed_case = req.clone();
        mixed_case[1..=host.len()].make_ascii_uppercase();
        assert_eq!(cached.destination(3, &mixed_case, true, false).await.unwrap(), (3, req));
        assert!(cached.destination(1, &[1, 1, 1, 1, 1, 187], false, false).await.is_err());
        assert!(public_resolution(["1.1.1.1:443", "127.0.0.1:443"].map(|s| s.parse().unwrap()).into_iter()).is_err());
    }

    #[test]
    fn normalize_client_ip_groups_global_ipv6_and_mapped_ipv4() {
        let normalized = |s: &str| normalize_client_ip(s.parse().unwrap()).to_string();
        assert_eq!(normalized("::ffff:192.0.2.1"), "192.0.2.1");
        assert_eq!(normalized("2606:4700:1:2:3:4:5:6"), normalized("2606:4700:1:2::77"));
        assert_eq!(normalized("2606:4700:1:2::77"), "2606:4700:1:2::");
        for ip in ["::1", "::", "fe80::1", "fd12::3"] { assert_eq!(normalized(ip), ip); }
    }
}
