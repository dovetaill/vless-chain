use crate::model::*;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use url::Url;

pub fn label_valid(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}
pub fn domain_valid(domain: &str) -> bool {
    !domain.is_empty()
        && domain.len() <= 253
        && domain.contains('.')
        && domain.parse::<std::net::IpAddr>().is_err()
        && domain.split('.').all(label_valid)
}
pub fn host_valid(host: &str) -> bool {
    !host.is_empty()
        && (host.parse::<std::net::IpAddr>().is_ok()
            || (host.len() <= 253 && host.split('.').all(label_valid)))
}
pub fn target(value: &str) -> Result<(String, u16)> {
    let u = Url::parse(&format!("tcp://{value}"))?;
    ensure!(
        u.username().is_empty()
            && u.password().is_none()
            && u.path().is_empty()
            && u.query().is_none()
            && u.fragment().is_none(),
        "目标必须为 host:port"
    );
    let host = u
        .host_str()
        .context("目标缺少地址")?
        .trim_matches(['[', ']'])
        .to_string();
    ensure!(host_valid(&host), "目标地址无效");
    let port = u.port().context("目标缺少端口")?;
    ensure!(port > 0, "端口必须大于 0");
    Ok((host, port))
}
pub fn address(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}
pub fn external_outbound(link: &str, tag: &str) -> Result<Value> {
    if link.starts_with("mihomo://") {
        return crate::external::native_outbound(link, tag);
    }
    if let Some(outbound) = crate::external::extended_outbound(link, tag)? { return Ok(outbound); }
    if !link.starts_with("vless://") {
        return crate::access::external(link, tag);
    }
    let u = Url::parse(link).context("VLESS 链接格式错误")?;
    ensure!(
        u.scheme() == "vless" && u.password().is_none(),
        "仅支持 vless:// 链接"
    );
    let uuid = uuid::Uuid::parse_str(u.username())
        .context("VLESS UUID 无效")?
        .to_string();
    let host = u
        .host_str()
        .context("链接缺少地址")?
        .trim_matches(['[', ']']);
    ensure!(host_valid(host), "链接地址无效");
    let port = u.port().context("链接缺少端口")?;
    ensure!(port > 0, "链接端口无效");
    let q: BTreeMap<String, String> = u.query_pairs().into_owned().collect();
    if let Some(udp) = q.get("udp") {
        ensure!(
            matches!(udp.as_str(), "true" | "false" | "1" | "0"),
            "udp 参数无效"
        );
    }
    let get = |key: &str, default: &str| q.get(key).cloned().unwrap_or_else(|| default.to_string());
    ensure!(
        get("encryption", "none") == "none",
        "仅支持 encryption=none"
    );
    let network = get("type", "tcp");
    ensure!(
        matches!(network.as_str(), "tcp" | "raw" | "xhttp" | "ws"),
        "外部落地支持 TCP/raw、XHTTP 或 WebSocket"
    );
    let security = get("security", "");
    let mut stream = json!({"network": network, "security": security});
    match security.as_str() {
        "reality" => {
            let key = get("pbk", "");
            ensure!(
                !key.is_empty() && !get("sni", "").is_empty(),
                "REALITY 链接缺少 pbk 或 sni"
            );
            stream["realitySettings"] = json!({"serverName": get("sni", ""), "publicKey": key,
                "shortId": get("sid", ""), "fingerprint": get("fp", "chrome"), "spiderX": get("spx", "/")});
            if !get("pqv", "").is_empty() {
                stream["realitySettings"]["mldsa65Verify"] = json!(get("pqv", ""));
            }
        }
        "tls" => {
            stream["tlsSettings"] =
                json!({"serverName": get("sni", host), "fingerprint": get("fp", "chrome")});
            crate::access::external_tls(&mut stream, &u, false)?;
        }
        _ => bail!("外部落地必须使用 TLS 或 REALITY"),
    }
    if network == "xhttp" {
        stream["xhttpSettings"] =
            json!({"path": get("path", "/"), "host": get("host", ""), "mode": get("mode", "auto")});
        if let Some(extra) = q.get("extra") {
            let extra: Value =
                serde_json::from_str(extra).context("XHTTP extra 必须是 JSON 对象")?;
            ensure!(extra.is_object(), "XHTTP extra 必须是 JSON 对象");
            stream["xhttpSettings"]["extra"] = extra;
        }
    } else if network == "ws" {
        ensure!(security == "tls", "WebSocket 需要 TLS");
        stream["wsSettings"] = json!({"path":get("path", "/"),"host":get("host", "")});
    }
    if let Some(tfo) = q.get("tfo") {
        ensure!(
            matches!(tfo.as_str(), "true" | "false" | "1" | "0"),
            "tfo 参数无效"
        );
        stream["sockopt"] = json!({"tcpFastOpen": matches!(tfo.as_str(), "true" | "1")});
    }
    let flow = get("flow", "");
    ensure!(
        flow.is_empty() || flow == "xtls-rprx-vision",
        "不支持此 VLESS flow"
    );
    ensure!(
        matches!(network.as_str(), "tcp" | "raw") || flow.is_empty(),
        "XHTTP / WebSocket 不应设置 Vision flow"
    );
    let mut user = json!({"id":uuid,"encryption":"none"});
    if network != "ws" { user["flow"] = json!(flow); }
    Ok(json!({"tag":tag,"protocol":"vless","settings":{"vnext":[{"address":host,"port":port,"users":[user]}]},"streamSettings":stream}))
}
pub fn share(line: &Line, doc: &Document) -> Result<String> {
    share_with(line, doc, crate::access::public_endpoint)
}

pub fn share_internal(line: &Line, doc: &Document) -> Result<String> {
    share_with(line, doc, crate::access::internal_endpoint)
}

fn share_with(line: &Line, doc: &Document, endpoint: fn(&Line, &Node) -> (String, u16)) -> Result<String> {
    let h = line.hops.first().context("线路没有入口")?;
    let node = doc
        .nodes
        .iter()
        .find(|n| n.id == h.node_id)
        .context("入口节点不存在")?;
    let (host, port) = endpoint(line, node);
    if line.access.protocol != Protocol::Vless {
        return crate::access::share_at(line, node, udp_supported(line, doc)?, (host, port));
    }
    let mut u = Url::parse(&format!("vless://{}@{}", h.uuid, address(&host, port)))?;
    let tls = matches!(line.access.tls.mode.as_str(), "auto" | "manual");
    u.query_pairs_mut().extend_pairs([
        ("type", line.access.transport.network.as_str()),
        ("security", if tls { "tls" } else { "reality" }),
        ("encryption", "none"),
        ("sni", line.access.server_name(node)),
        ("fp", "chrome"),
    ]);
    if line.access.transport.network == "tcp" {
        u.query_pairs_mut().append_pair("flow", "xtls-rprx-vision");
    } else if line.access.transport.network == "ws" {
        crate::access::append_ws_query(&mut u, &line.access.transport);
    } else {
        u.query_pairs_mut().extend_pairs([
            ("path", line.access.transport.path.as_str()),
            ("host", line.access.transport.host.as_str()),
            ("mode", line.access.transport.mode.as_str()),
        ]);
    }
    if !tls {
        let (_, public_key, short_id) = line.access.reality_credentials(node);
        u.query_pairs_mut()
            .extend_pairs([("pbk", public_key), ("sid", short_id)]);
    }
    if !udp_supported(line, doc)? {
        u.query_pairs_mut().append_pair("udp", "false");
    }
    u.set_fragment(Some(&line.name));
    Ok(u.to_string())
}
pub fn empty_config() -> Value {
    // Give a half-closed peer time to finish its reply without stalling HTTP/1.0 or pinning metered slots.
    json!({
        "log": {"loglevel": log_level()},
        "policy": {"levels": {"0": {"handshake": 8, "connIdle": 300, "uplinkOnly": 1, "downlinkOnly": 1}}},
        "inbounds": [],
        "outbounds": [{"tag": "blocked", "protocol": "blackhole"}],
        "routing": {"rules": []}
    })
}
fn apply_outbound_keepalive(outbound: &mut Value) {
    if matches!(
        outbound["protocol"].as_str(),
        Some("vless" | "vmess" | "trojan" | "shadowsocks" | "socks" | "http")
    ) && outbound["streamSettings"]["network"] != "hysteria"
    {
        if !outbound["streamSettings"].is_object() {
            outbound["streamSettings"] = json!({});
        }
        if !outbound["streamSettings"]["sockopt"].is_object() {
            outbound["streamSettings"]["sockopt"] = json!({});
        }
        let sockopt = outbound["streamSettings"]["sockopt"].as_object_mut().unwrap();
        sockopt.entry("tcpKeepAliveInterval").or_insert_with(|| json!(30));
        sockopt.entry("tcpNoDelay").or_insert_with(|| json!(true));
    }
}
fn vless_in(node: &Node, hop: &Hop, tag: &str) -> Value {
    json!({"tag":tag,"listen":"0.0.0.0","port":hop.port,"protocol":"vless", "settings":{"clients":[{"id":hop.uuid,"flow":"xtls-rprx-vision"}],"decryption":"none"},
        "streamSettings":{"network":"tcp","security":"reality","realitySettings":{"show":false,"target":node.reality.target,
            "serverNames":[node.reality.server_name],"privateKey":node.reality.private_key,"shortIds":[node.reality.short_id]}}})
}
pub fn guard_reality(config: &mut Value, inbound: &mut Value, port: u16) -> Result<()> {
    let reality = &mut inbound["streamSettings"]["realitySettings"];
    let destination = reality["target"].as_str().context("缺少 REALITY target")?.to_string();
    target(&destination)?;
    let names = reality["serverNames"].as_array().context("缺少 REALITY SNI")?;
    let domains: Vec<_> = names.iter().filter_map(Value::as_str).map(|name| format!("full:{name}")).collect();
    ensure!(!domains.is_empty(), "缺少 REALITY SNI");
    reality["target"] = json!(format!("127.0.0.1:{port}"));
    let tag = format!("{}-reality-target", inbound["tag"].as_str().context("缺少入站 tag")?);
    // A domain destination would match the allow rule even when sniffing finds no SNI.
    config["inbounds"].as_array_mut().unwrap().push(json!({
        "tag":tag,"listen":"127.0.0.1","port":port,"protocol":"dokodemo-door",
        "settings":{"address":"127.0.0.1","port":9,"network":"tcp"},
        "sniffing":{"enabled":true,"destOverride":["tls"],"routeOnly":true}
    }));
    config["outbounds"].as_array_mut().unwrap().push(json!({
        "tag":tag,"protocol":"freedom","settings":{"redirect":destination}
    }));
    config["routing"]["rules"].as_array_mut().unwrap().extend([
        json!({"type":"field","inboundTag":[tag],"domain":domains,"outboundTag":tag}),
        json!({"type":"field","inboundTag":[tag],"outboundTag":"blocked"}),
    ]);
    Ok(())
}
fn vless_out(node: &Node, hop: &Hop, tag: &str) -> Value {
    let mut out = json!({"tag":tag,"protocol":"vless","settings":{"vnext":[{"address":node.host,"port":hop.port,
        "users":[{"id":hop.uuid,"encryption":"none","flow":"xtls-rprx-vision"}]}]},
        "streamSettings":{"network":"tcp","security":"reality","realitySettings":{"serverName":node.reality.server_name,
            "publicKey":node.reality.public_key,"shortId":node.reality.short_id,"fingerprint":"chrome"}}});
    apply_outbound_keepalive(&mut out);
    out
}
fn host_reservation_key(node: &Node) -> Option<String> {
    let host = node.host.trim();
    (!host.is_empty()).then(|| format!("host:{}", host.to_ascii_lowercase()))
}
fn config_ports(config: &Value) -> BTreeSet<u16> {
    let mut out = BTreeSet::new();
    for (entries, fields) in [
        (&config["inbounds"], &["port"][..]),
        (&config["_mihomo"]["listeners"], &["port"][..]),
        (&config["_chain"], &["port", "backend", "probe_backend", "fallback_port"][..]),
    ] {
        for entry in entries.as_array().into_iter().flatten() {
            for field in fields {
                if let Some(port) = entry[field].as_u64().and_then(|p| u16::try_from(p).ok()) {
                    out.insert(port);
                }
            }
        }
    }
    for entry in config["_chain"].as_array().into_iter().flatten() {
        for field in ["port", "probe_port", "backend"] {
            if let Some(port) = entry["meter"][field].as_u64().and_then(|p| u16::try_from(p).ok()) {
                out.insert(port);
            }
        }
    }
    out
}
fn backend_port(
    reserved: &mut BTreeMap<String, BTreeSet<u16>>,
    legacy_ranges: &BTreeMap<String, Vec<(u16, u16)>>,
    node: &Node,
) -> Result<u16> {
    let range = &node.report.system["ephemeral_port_range"];
    let ephemeral = range[0]
        .as_u64()
        .zip(range[1].as_u64())
        .filter(|(low, high)| *low > 0 && low <= high && *high <= 65535)
        .unwrap_or((32768, 60999));
    let host_key = host_reservation_key(node);
    let legacy = legacy_ranges.get(&node.id).map(Vec::as_slice).unwrap_or(&[]);
    // macOS reserves 49152–65535 for outgoing connections; keep Linux's existing choices first.
    let port = (50000..65535).chain(30000..50000)
        .find(|p| {
            !(ephemeral.0..=ephemeral.1).contains(&u64::from(*p))
                && !reserved.get(&node.id).is_some_and(|s| s.contains(p))
                && !host_key.as_ref().and_then(|k| reserved.get(k)).is_some_and(|s| s.contains(p))
                && !crate::legacy_config::port_in_ranges(legacy, *p)
        })
        .context("没有可供内部接入使用的端口：30000–65534 必须避开已用端口及系统临时端口范围")?;
    reserved.entry(node.id.clone()).or_default().insert(port);
    if let Some(key) = host_key {
        reserved.entry(key).or_default().insert(port);
    }
    Ok(port)
}
fn mihomo_config(config: &mut Value) -> &mut Value {
    config.as_object_mut().unwrap().entry("_mihomo").or_insert_with(|| {
        json!({
            "mode": "rule",
            "log-level": "warning",
            "tcp-concurrent": true,
            "keep-alive-interval": 30,
            "listeners": [],
            "proxies": [],
            "rules": ["MATCH,REJECT"]
        })
    })
}

pub fn external_pool_ids(doc: &Document, external_id: &str) -> BTreeSet<String> {
    let target = format!("external:{external_id}");
    doc.resources
        .resources
        .iter()
        .filter(|r| r.members.iter().any(|m| m == &target))
        .map(|r| r.id.clone())
        .collect()
}

pub fn validate_exit_group(doc: &Document, group: &ExitGroup) -> Result<()> {
    let name = group.name.trim();
    ensure!(
        !name.is_empty() && name.len() <= 80 && !name.chars().any(char::is_control),
        "高可用落地组名称须为 1–80 字节且不含控制字符"
    );
    ensure!(
        (2..=16).contains(&group.external_ids.len()),
        "高可用落地组须包含 2–16 个外部落地节点"
    );
    let mut seen = BTreeSet::new();
    let mut expected_pools: Option<BTreeSet<String>> = None;
    for ext_id in &group.external_ids {
        ensure!(seen.insert(ext_id.as_str()), "高可用落地组包含重复的外部节点");
        let ext = doc
            .externals
            .iter()
            .find(|e| e.id == *ext_id)
            .context("高可用落地组引用了不存在的外部代理")?;
        crate::external::mihomo(&ext.url, "check")?;
        let pools = external_pool_ids(doc, ext_id);
        if let Some(prev) = &expected_pools {
            ensure!(
                prev == &pools,
                "同一高可用落地组的成员必须属于相同的资源额度池（或均未绑定资源池），以免计费错位"
            );
        } else {
            expected_pools = Some(pools);
        }
    }
    let url = Url::parse(&group.check_url).context("高可用检测地址无效")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "高可用检测地址须为不含凭据的 HTTP/HTTPS URL"
    );
    ensure!(
        (10..=3600).contains(&group.interval_secs),
        "高可用检测间隔须为 10–3600 秒"
    );
    Ok(())
}
pub fn needs_mihomo(outbound: &Value) -> bool {
    // Keep SS handshakes, QUIC sessions and nested HTTPS TLS in the same core.
    matches!(
        outbound["protocol"].as_str(),
        Some("tuic" | "hysteria" | "shadowsocks" | "mihomo")
    ) || outbound["protocol"] == "http" && outbound["streamSettings"]["security"] == "tls"
}
fn udp_after(udp: bool, protocol: &str, supported: bool, index: usize) -> Result<bool> {
    if matches!(protocol, "hysteria2" | "tuic" | "hysteria" | "wireguard" | "shadowquic") {
        ensure!(
            udp,
            "第 {} 跳 {} 需要 UDP，前面的代理路径仅支持 TCP；请调整链式顺序",
            index + 1,
            protocol
        );
    }
    Ok(supported
        && match protocol {
            "http" => false,
            "socks" | "socks5" | "shadowsocks" | "ss" => udp,
            _ => true,
        })
}
pub fn udp_supported(line: &Line, doc: &Document) -> Result<bool> {
    fn visit(
        line: &Line,
        doc: &Document,
        visited: &mut BTreeSet<String>,
        cache: &mut BTreeMap<String, (String, bool)>,
    ) -> Result<bool> {
        ensure!(
            visited.len() < 16 && visited.insert(line.id.clone()),
            "链式代理不能循环引用或超过 16 层"
        );
        let mut udp = true;
        for (index, reference) in line.proxy_chain().iter().enumerate() {
            let (protocol, supported) = if let Some(id) = reference.strip_prefix("line:") {
                let next = doc
                    .lines
                    .iter()
                    .find(|l| l.id == id)
                    .context("引用的代理不存在")?;
                let proto = serde_json::to_value(&next.access.protocol)?
                    .as_str()
                    .unwrap()
                    .to_owned();
                let ok = visit(next, doc, visited, cache)?;
                (proto, ok)
            } else if let Some(group_id) = reference.strip_prefix("exit_group:") {
                ensure!(
                    index + 1 == line.proxy_chain().len(),
                    "高可用落地组仅可作为链式代理的最后一跳"
                );
                let group = doc
                    .exit_groups
                    .iter()
                    .find(|g| g.id == group_id)
                    .context("高可用落地组不存在")?;
                validate_exit_group(doc, group)?;
                let mut all_udp = true;
                for ext_id in &group.external_ids {
                    let pair = if let Some(cached) = cache.get(ext_id) {
                        cached.clone()
                    } else {
                        let proxy = doc
                            .externals
                            .iter()
                            .find(|e| e.id == *ext_id)
                            .context("外部代理不存在")?;
                        let proxy = crate::external::mihomo(&proxy.url, "capability")?;
                        let pair = (
                            proxy["type"].as_str().unwrap().to_owned(),
                            proxy["udp"].as_bool().unwrap_or(true),
                        );
                        cache.insert(ext_id.clone(), pair.clone());
                        pair
                    };
                    all_udp &= udp_after(udp, &pair.0, pair.1, index)?;
                }
                udp = all_udp;
                continue;
            } else {
                let id = reference.strip_prefix("external:").context("链式代理引用无效")?;
                if let Some(cached) = cache.get(id) {
                    cached.clone()
                } else {
                    let proxy = doc
                        .externals
                        .iter()
                        .find(|e| e.id == id)
                        .context("外部代理不存在")?;
                    let proxy = crate::external::mihomo(&proxy.url, "capability")?;
                    let pair = (
                        proxy["type"].as_str().unwrap().to_owned(),
                        proxy["udp"].as_bool().unwrap_or(true),
                    );
                    cache.insert(id.to_owned(), pair.clone());
                    pair
                }
            };
            udp = udp_after(udp, &protocol, supported, index)?;
        }
        visited.remove(&line.id);
        Ok(udp && line.access.protocol != Protocol::Http
            && !doc.access_policies.get(&line.id).is_some_and(|p| p.udp == "deny"))
    }
    visit(line, doc, &mut BTreeSet::new(), &mut BTreeMap::new())
}
pub fn target_lines(doc: &Document, ids: &[String]) -> Result<BTreeSet<String>> {
    let mut lines = BTreeSet::new();
    for id in ids {
        if id.starts_with("plan:") {
            let plan = doc.customer_plans.iter().find(|p| p.key() == *id).context("共享套餐不存在")?;
            lines.extend(plan.lines().cloned());
        } else { lines.insert(id.clone()); }
    }
    ensure!(lines.iter().all(|id| doc.lines.iter().any(|line| line.id == *id)), "关联代理已删除，请核对服务范围");
    Ok(lines)
}

pub enum DeployedPatch<'a> {
    Sharing,
    Access(&'a str, &'a crate::rules::CompiledPolicy),
    Lease(&'a [String]),
    Enabled(&'a [String], bool),
    Limits(&'a [String], &'a LimitsInput),
    ResetQuota(&'a [String]),
}

pub fn patch_deployed_specs(doc: &mut Document, patch: DeployedPatch<'_>) -> Result<()> {
    let selected = match patch {
        DeployedPatch::Sharing | DeployedPatch::Access(..) => None,
        DeployedPatch::Lease(ids) | DeployedPatch::Enabled(ids, _) | DeployedPatch::Limits(ids, _)
        | DeployedPatch::ResetQuota(ids) => {
            Some(target_lines(doc, ids)?)
        }
    };
    let active_view = doc.applied_view();
    let sharing = matches!(patch, DeployedPatch::Sharing | DeployedPatch::Access(..));
    let mut updates = Vec::new();
    let mut applied_limits = Vec::new();
    for (line_index, line) in doc.applied_lines.iter().enumerate() {
        if selected.as_ref().is_some_and(|ids| !ids.contains(&line.id)) { continue; }
        let entry = line.hops.first().and_then(|hop| {
            let (n, node) = doc.nodes.iter().enumerate().find(|(_, node)| node.id == hop.node_id)?;
            let specs = node.desired.as_ref()?.config["_chain"].as_array()?;
            let (i, spec) = specs.iter().enumerate().find(|(_, spec)| spec["id"] == line.id)?;
            Some((n, i, spec))
        });
        let Some((n, i, spec)) = entry else {
            ensure!(selected.is_none(), "入口节点未部署所选代理：{}", line.id);
            continue;
        };
        let mut next = spec.clone();
        if matches!(patch, DeployedPatch::ResetQuota(_)) {
            let mut limits = line.limits.clone();
            limits.quota_reset_at = doc.lines.iter().find(|draft| draft.id == line.id).unwrap().limits.quota_reset_at;
            next["limits"]["quota_reset_at"] = json!(limits.quota_reset_at);
            applied_limits.push((line_index, limits));
            if next != *spec { updates.push((n, i, next)); }
            continue;
        }
        next["resource_ids"] = json!(crate::resources::pools(&active_view, line));
        if sharing {
            next["access_policy"] = match patch {
                DeployedPatch::Access(key, policy) if key == line.id => json!(policy),
                _ => json!(crate::rules::compile(&active_view, &line.id)?),
            };
            next["multiplier"] = json!(crate::resources::multiplier(&active_view, line)?);
        } else {
            next["lease"] = json!(crate::plans::lease(doc, &line.id).map(Rental::policy));
            match patch {
                DeployedPatch::Enabled(_, enabled) => next["enabled"] = json!(enabled),
                DeployedPatch::Limits(_, limits) => {
                    let limits = limits.apply_to(&line.limits);
                    next["limits"] = json!(limits);
                    applied_limits.push((line_index, limits));
                }
                _ => {}
            }
        }
        if next != *spec { updates.push((n, i, next)); }
    }
    // Rule auto-apply can keep its failure status, so finish all fallible work before writing.
    let mut changed_nodes = BTreeSet::new();
    for (n, i, spec) in updates {
        let desired = doc.nodes[n].desired.as_mut().unwrap();
        desired.config["_chain"][i] = spec;
        if changed_nodes.insert(n) { desired.revision = format!("operating-{}", id()); }
    }
    for (index, limits) in applied_limits { doc.applied_lines[index].limits = limits; }
    if let (Some(ids), DeployedPatch::Enabled(_, enabled)) = (selected, patch) {
        for line in doc.applied_lines.iter_mut().filter(|line| ids.contains(&line.id)) {
            line.enabled = enabled;
        }
    }
    Ok(())
}

pub fn compile(doc: &Document) -> Result<BTreeMap<String, Value>> {
    fn check_chain(line: &Line, doc: &Document, visited: &mut BTreeSet<String>) -> Result<()> {
        ensure!(
            visited.len() < 16 && visited.insert(line.id.clone()),
            "链式代理不能循环引用或超过 16 层"
        );
        let chain = line.proxy_chain();
        ensure!(chain.len() <= 8, "最多选择 8 个链式代理");
        let mut unique = BTreeSet::new();
        for (index, reference) in chain.iter().enumerate() {
            ensure!(
                unique.insert(reference.clone()),
                "链式代理不能重复选择同一个代理"
            );
            if let Some(id) = reference.strip_prefix("line:") {
                ensure!(crate::plans::for_line(doc, id).is_none(), "客户套餐线路不能作为链式出口，以免重复记账");
                let next = doc
                    .lines
                    .iter()
                    .find(|l| l.id == id)
                    .context("引用的代理不存在")?;
                check_chain(next, doc, visited)?;
            } else if let Some(group_id) = reference.strip_prefix("exit_group:") {
                ensure!(
                    index + 1 == chain.len(),
                    "高可用落地组仅可作为链式代理的最后一跳"
                );
                ensure!(
                    doc.exit_groups.iter().any(|g| g.id == group_id),
                    "高可用落地组不存在"
                );
            } else {
                ensure!(reference.starts_with("external:"), "链式代理引用无效");
            }
        }
        visited.remove(&line.id);
        Ok(())
    }
    for line in &doc.lines {
        check_chain(line, doc, &mut BTreeSet::new())?;
    }
    let mut configs: BTreeMap<String, Value> = doc
        .nodes
        .iter()
        .map(|n| (n.id.clone(), empty_config()))
        .collect();
    let mut ports = BTreeSet::new();
    let mut shared_names = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let mut reserved: BTreeMap<String, BTreeSet<u16>> = BTreeMap::new();
    for node in &doc.nodes {
        let used = reserved.entry(node.id.clone()).or_default();
        if let Some(ports) = node.report.system.get("listening_ports") {
            *used = serde_json::from_value(ports.clone())
                .with_context(|| format!("节点 {} 上报的监听端口无效", node.name))?;
        }
        // These listeners belong to the active configuration and are reused on a hot publish.
        if let Some(active) = &node.desired
            && node.report.running && node.report.applied && node.report.revision == active.revision
        {
            for port in config_ports(&active.config) {
                used.remove(&port);
            }
        }
        // Multiple agents sharing the same host/IP must never steal another node's active ports.
        if let Some(host_key) = host_reservation_key(node) {
            for other in &doc.nodes {
                if other.id != node.id
                    && host_reservation_key(other).as_deref() == Some(host_key.as_str())
                    && let Some(active) = &other.desired
                {
                    used.extend(config_ports(&active.config));
                }
            }
        }
    }
    for line in &doc.lines {
        for hop in &line.hops {
            reserved.entry(hop.node_id.clone()).or_default().insert(hop.port);
            if let Some(node) = doc.nodes.iter().find(|n| n.id == hop.node_id)
                && let Some(host_key) = host_reservation_key(node)
            {
                reserved.entry(host_key).or_default().insert(hop.port);
            }
        }
    }
    let legacy_ranges = crate::legacy_config::node_ranges(doc)?;
    for group in &doc.exit_groups {
        validate_exit_group(doc, group)?;
    }
    let mut ordered: Vec<_> = doc.lines.iter().collect();
    ordered.sort_by(|a, b| a.id.cmp(&b.id));
    for line in ordered {
        ensure!(ids.insert(&line.id), "线路 ID 重复");
        ensure!(
            !line.name.trim().is_empty() && line.name.len() <= 120,
            "线路名称不能为空或超过 120 字节"
        );
        ensure!(
            !line.hops.is_empty() && line.hops.len() <= 8,
            "每条线路需要 1–8 个受管节点"
        );
        let mut visited = BTreeSet::new();
        for (hop_index, h) in line.hops.iter().enumerate() {
            ensure!(
                visited.insert(&h.node_id),
                "线路 {} 包含循环或重复节点",
                line.name
            );
            ensure!(h.port > 0, "端口必须大于 0");
            uuid::Uuid::parse_str(&h.uuid).context("节点接入 UUID 无效")?;
            ensure!(configs.contains_key(&h.node_id), "线路引用了不存在的节点");
            // Reserve disabled lines too: enabling must not silently steal another line's port.
            let fresh = ports.insert((&h.node_id, h.port));
            if line.access.shared_port && hop_index == 0 {
                ensure!(
                    !doc.lines.iter().any(|other| other.hops.iter().enumerate().any(|(index, hop)|
                        hop.node_id == h.node_id && hop.port == h.port
                            && !(other.access.shared_port && index == 0))),
                    "443 已被独立入口占用"
                );
                let node = doc.nodes.iter().find(|n| n.id == h.node_id).unwrap();
                let name = line.access.server_name(node).to_ascii_lowercase();
                ensure!(domain_valid(&name), "统一 443 入口的 SNI 必须是合法域名");
                ensure!(
                    shared_names.insert((h.node_id.clone(), name.clone())),
                    "统一 443 的 SNI {name} 重复；不同传输请使用不同 SNI 或独立端口"
                );
            } else {
                ensure!(fresh, "同一节点端口 {} 被多条线路占用", h.port);
            }
        }
        let chain = line.proxy_chain();
        let mut external = Vec::new();
        let mut links = Vec::new();
        let mut terminal_group: Option<&ExitGroup> = None;
        for (index, reference) in chain.iter().enumerate() {
            if let Some(group_id) = reference.strip_prefix("exit_group:") {
                ensure!(
                    index + 1 == chain.len(),
                    "高可用落地组仅可作为链式代理的最后一跳"
                );
                let group = doc
                    .exit_groups
                    .iter()
                    .find(|g| g.id == group_id)
                    .context("高可用落地组不存在")?;
                terminal_group = Some(group);
                break;
            }
            let link = if let Some(id) = reference.strip_prefix("external:") {
                doc.externals
                    .iter()
                    .find(|e| e.id == id)
                    .context("外部代理不存在")?
                    .url
                    .clone()
            } else {
                let next = doc
                    .lines
                    .iter()
                    .find(|l| Some(l.id.as_str()) == reference.strip_prefix("line:"))
                    .context("引用的代理不存在")?;
                share_internal(next, doc)?
            };
            let tag = if index + 1 == chain.len() {
                format!("line-{}-out", line.id)
            } else {
                format!("line-{}-chain-{index}", line.id)
            };
            let mut outbound = external_outbound(&link, &tag)?;
            if index > 0 {
                outbound["streamSettings"]["sockopt"]["dialerProxy"] =
                    json!(format!("line-{}-chain-{}", line.id, index - 1));
            }
            external.push(outbound);
            links.push(link);
        }
        udp_supported(line, doc)?;
        let sidecar_chain = terminal_group.is_some() || external.iter().any(needs_mihomo);
        if !sidecar_chain {
            for outbound in &mut external {
                apply_outbound_keepalive(outbound);
            }
        }
        crate::access::validate_line(line)?;
        for (i, hop) in line.hops.iter().enumerate() {
            let node = doc.nodes.iter().find(|n| n.id == hop.node_id).unwrap();
            let in_tag = format!("line-{}-in", line.id);
            let probe_tag = format!("line-{}-probe-in", line.id);
            let out_tag = format!("line-{}-out", line.id);
            let bridge_password = hex::encode(Sha256::digest(format!("socks-bridge:{}:{}", node.token_hash, hop.uuid)));
            let mut meter = None;
            let mut inbound = if i == 0 && line.access.protocol != Protocol::Vless {
                crate::access::inbound(line, hop, &in_tag)
            } else {
                vless_in(node, hop, &in_tag)
            };
            if i == 0
                && line.access.protocol == Protocol::Vless
                && matches!(line.access.tls.mode.as_str(), "auto" | "manual")
            {
                let tls = &line.access.tls;
                let certificates = if tls.mode == "manual" {
                    json!([{"certificate":tls.cert.lines().collect::<Vec<_>>(),"key":tls.key.lines().collect::<Vec<_>>() }])
                } else {
                    json!([])
                };
                inbound["streamSettings"] = json!({"network":"tcp","security":"tls",
                    "tlsSettings":{"minVersion":"1.2","certificates":certificates}});
            }
            let mut outbound = if let Some(next) = line.hops.get(i + 1) {
                vless_out(
                    doc.nodes.iter().find(|n| n.id == next.node_id).unwrap(),
                    next,
                    &out_tag,
                )
            } else if let Some(last) = external.last() {
                last.clone()
            } else {
                json!({"tag":out_tag,"protocol":"freedom"})
            };
            let config = configs.get_mut(&node.id).unwrap();
            if i + 1 == line.hops.len() && sidecar_chain {
                // One bridge per chain keeps each hop's dialer and QUIC sessions isolated.
                let port = backend_port(&mut reserved, &legacy_ranges, node)?;
                let sidecar = mihomo_config(config);
                for (index, (link, original)) in links.iter().zip(&external).enumerate() {
                    let mut proxy =
                        crate::external::mihomo(link, original["tag"].as_str().unwrap())?;
                    if proxy["type"] != "http" && proxy.get("udp").is_none() {
                        proxy["udp"] = json!(true);
                    }
                    if index > 0 {
                        let previous = &external[index - 1];
                        proxy["dialer-proxy"] = previous["tag"].clone();
                        if proxy["type"] == "hysteria2"
                            && previous["protocol"] == "shadowsocks"
                            && previous["settings"]["servers"][0]["method"].as_str().is_some_and(|m| m.starts_with("2022-"))
                        {
                            // QUIC's receive buffer excludes SS2022 overhead. A SOCKS hop strips
                            // that framing before QUIC reads it, including larger PMTU probes.
                            let bridge_port = backend_port(&mut reserved, &legacy_ranges, node)?;
                            let bridge = format!("{}-udp-bridge", original["tag"].as_str().unwrap());
                            sidecar["listeners"].as_array_mut().unwrap().push(json!({"name":bridge,"type":"socks","listen":"127.0.0.1","port":bridge_port,"udp":true,"proxy":previous["tag"],"users":[{"username":line.id,"password":bridge_password}]}));
                            sidecar["proxies"].as_array_mut().unwrap().push(json!({"name":bridge,"type":"socks5","server":"127.0.0.1","port":bridge_port,"udp":true,"username":line.id,"password":bridge_password}));
                            proxy["dialer-proxy"] = json!(bridge);
                        }
                    }
                    sidecar["proxies"].as_array_mut().unwrap().push(proxy);
                }
                if let Some(group) = terminal_group {
                    let mut member_tags = Vec::with_capacity(group.external_ids.len());
                    for (cand_idx, ext_id) in group.external_ids.iter().enumerate() {
                        let ext = doc.externals.iter().find(|e| e.id == *ext_id).unwrap();
                        let cand_tag = format!("line-{}-eg-{cand_idx}", line.id);
                        let mut proxy = crate::external::mihomo(&ext.url, &cand_tag)?;
                        if proxy["type"] != "http" && proxy.get("udp").is_none() {
                            proxy["udp"] = json!(true);
                        }
                        if let Some(previous) = external.last() {
                            proxy["dialer-proxy"] = previous["tag"].clone();
                            if proxy["type"] == "hysteria2"
                                && previous["protocol"] == "shadowsocks"
                                && previous["settings"]["servers"][0]["method"]
                                    .as_str()
                                    .is_some_and(|m| m.starts_with("2022-"))
                            {
                                let bridge_port = backend_port(&mut reserved, &legacy_ranges, node)?;
                                let bridge = format!("{cand_tag}-udp-bridge");
                                sidecar["listeners"].as_array_mut().unwrap().push(json!({"name":bridge,"type":"socks","listen":"127.0.0.1","port":bridge_port,"udp":true,"proxy":previous["tag"],"users":[{"username":line.id,"password":bridge_password}]}));
                                sidecar["proxies"].as_array_mut().unwrap().push(json!({"name":bridge,"type":"socks5","server":"127.0.0.1","port":bridge_port,"udp":true,"username":line.id,"password":bridge_password}));
                                proxy["dialer-proxy"] = json!(bridge);
                            }
                        }
                        member_tags.push(cand_tag);
                        sidecar["proxies"].as_array_mut().unwrap().push(proxy);
                    }
                    let group_type = match group.strategy {
                        ExitStrategy::Failover => "fallback",
                        ExitStrategy::UrlTest => "url-test",
                    };
                    if sidecar.get("proxy-groups").is_none() {
                        sidecar["proxy-groups"] = json!([]);
                    }
                    sidecar["proxy-groups"].as_array_mut().unwrap().push(json!({
                        "name": out_tag,
                        "type": group_type,
                        "proxies": member_tags,
                        "url": group.check_url,
                        "interval": group.interval_secs,
                    }));
                }
                sidecar["listeners"].as_array_mut().unwrap().push(json!({"name":out_tag,"type":"socks","listen":"127.0.0.1","port":port,"udp":true,"proxy":out_tag,"users":[{"username":line.id,"password":bridge_password}]}));
                outbound = json!({"tag":out_tag,"protocol":"socks","settings":{"servers":[{"address":"127.0.0.1","port":port,"users":[{"user":line.id,"pass":bridge_password}]}]}});
            }
            if i == 0 {
                if line.access.protocol == Protocol::Vless {
                    if let Some(reality) = &line.access.reality {
                        if inbound["streamSettings"]["security"] == "reality" {
                            let (private_key, _, short_id) = line.access.reality_credentials(node);
                            inbound["streamSettings"]["realitySettings"]["privateKey"] =
                                json!(private_key);
                            inbound["streamSettings"]["realitySettings"]["shortIds"] =
                                json!([short_id]);
                            inbound["streamSettings"]["realitySettings"]["target"] =
                                json!(reality.target);
                            inbound["streamSettings"]["realitySettings"]["serverNames"] =
                                json!([reality.server_name]);
                            for (key, value) in [
                                ("limitFallbackUpload", &reality.limit_fallback_upload),
                                ("limitFallbackDownload", &reality.limit_fallback_download),
                            ] {
                                if let Some(value) = value {
                                    inbound["streamSettings"]["realitySettings"][key] =
                                        json!(value);
                                }
                            }
                        }
                    }
                    if line.access.transport.network != "tcp" {
                        inbound["settings"]["clients"][0]
                            .as_object_mut()
                            .unwrap()
                            .remove("flow");
                    }
                }
                let transport = &line.access.transport;
                if transport.network == "ws" {
                    if line.access.protocol != Protocol::Vless {
                        inbound["streamSettings"] = json!({"security":"none"});
                    }
                    inbound["streamSettings"]["network"] = json!("ws");
                    inbound["streamSettings"]["wsSettings"] = json!({"path":transport.path,"host":transport.host});
                } else if transport.network == "xhttp" {
                    inbound["streamSettings"]["network"] = json!("xhttp");
                    inbound["streamSettings"]["xhttpSettings"] = json!({"path":transport.path,"host":transport.host,"mode":"auto"});
                }
                let fallback_port = if !line.access.fallback.is_empty() {
                    let port = backend_port(&mut reserved, &legacy_ranges, node)?;
                    inbound["settings"]["fallbacks"] =
                        json!([{"dest":format!("127.0.0.1:{port}"),"xver":0}]);
                    inbound["streamSettings"]["tlsSettings"]["alpn"] = json!(["h2", "http/1.1"]);
                    Some(port)
                } else {
                    None
                };
                let port = if line.access.shared_port {
                    let port = backend_port(&mut reserved, &legacy_ranges, node)?;
                    if config.get("_ingress").is_none() {
                        config["_ingress"] = json!([]);
                    }
                    config["_ingress"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"sni":line.access.server_name(node),"port":port}));
                    port
                } else {
                    hop.port
                };
                let backend = backend_port(&mut reserved, &legacy_ranges, node)?;
                let probe_backend = backend_port(&mut reserved, &legacy_ranges, node)?;
                let mut probe_in_port = probe_backend;
                inbound["listen"] = json!("127.0.0.1");
                inbound["port"] = json!(backend);
                if matches!(line.access.protocol, Protocol::Tuic | Protocol::Hysteria2) {
                    let socks = backend_port(&mut reserved, &legacy_ranges, node)?;
                    probe_in_port = backend_port(&mut reserved, &legacy_ranges, node)?;
                    inbound["port"] = json!(socks);
                    inbound["settings"]["auth"] = json!("password");
                    inbound["settings"]["accounts"] = json!([{"user":line.id,"pass":bridge_password}]);
                    let sidecar = mihomo_config(config);
                    for (tag, port, socks) in [(&in_tag, backend, socks), (&probe_tag, probe_backend, probe_in_port)] {
                        let mut listener = json!({"name":tag,"type":if line.access.protocol == Protocol::Tuic {"tuic"} else {"hysteria2"},"listen":"127.0.0.1","port":port,"users":{&hop.uuid:&line.access.password},"certificate":line.access.tls.cert,"private-key":line.access.tls.key,"alpn":["h3"],"proxy":tag});
                        if line.access.protocol == Protocol::Tuic {
                            listener["congestion-controller"] = json!("bbr");
                        }
                        sidecar["listeners"].as_array_mut().unwrap().push(listener);
                        sidecar["proxies"].as_array_mut().unwrap().push(json!({"name":tag,"type":"socks5","server":"127.0.0.1","port":socks,"udp":true,"username":line.id,"password":bridge_password}));
                    }
                }
                if config.get("_chain").is_none() {
                    config["_chain"] = json!([]);
                }
                let probe_port = backend_port(&mut reserved, &legacy_ranges, node)?;
                let main_meter = crate::meter::Spec {
                    port: backend_port(&mut reserved, &legacy_ranges, node)?,
                    probe_port: Some(probe_port),
                    backend: backend_port(&mut reserved, &legacy_ranges, node)?,
                    password: hop.uuid.clone(),
                };
                config["_chain"].as_array_mut().unwrap().push(json!({
                    "id":line.id,"port":port,"backend":backend,"probe_backend":probe_backend,"kind":line.kind,
                    "chained_egress":line.hops.len() > 1 || !chain.is_empty(),
                    "xhttp":inbound["streamSettings"]["network"] == "xhttp",
                    "listen":if line.access.shared_port {"127.0.0.1"} else {"::"},
                    "proxy_protocol":line.access.shared_port,
                    "fallback_port":fallback_port,"fallback_target":line.access.fallback,
                    "protocol":line.access.protocol,"network":if matches!(line.access.protocol,Protocol::Hysteria2|Protocol::Tuic) {"udp"} else if matches!(line.access.protocol,Protocol::Socks|Protocol::Shadowsocks) {"tcp,udp"} else {"tcp"},
                    "limits":line.limits,"tls":line.access.tls,
                    "enabled":line.enabled,"lease":crate::plans::lease(doc,&line.id).map(Rental::policy),"meter":main_meter,
                    "multiplier":crate::resources::multiplier(doc,line)?,
                    "resource_ids":crate::resources::pools(doc,line),
                    "access_policy":crate::rules::compile(doc,&line.id)?,
                }));
                meter = Some((main_meter, probe_port, probe_in_port));
            }
            let guard = if inbound["streamSettings"]["security"] == "reality" {
                Some(backend_port(&mut reserved, &legacy_ranges, node)?)
            } else { None };
            // Keep the public inbound first for existing consumers of compiled configs.
            let index = config["inbounds"].as_array().unwrap().len();
            config["inbounds"].as_array_mut().unwrap().push(inbound.clone());
            let direct = outbound["protocol"] == "freedom";
            config["outbounds"].as_array_mut().unwrap().push(outbound);
            if i + 1 == line.hops.len() && external.len() > 1 && !sidecar_chain {
                config["outbounds"]
                    .as_array_mut()
                    .unwrap()
                    .extend_from_slice(&external[..external.len() - 1]);
            }
            if let Some(port) = guard {
                guard_reality(config, &mut inbound, port)?;
                config["inbounds"][index] = inbound.clone();
            }
            let egress_in = if let Some((meter, probe_port, probe_in_port)) = meter {
                let bridge_in = format!("line-{}-meter-in", line.id);
                inbound["tag"] = json!(probe_tag);
                inbound["port"] = json!(probe_in_port);
                config["inbounds"].as_array_mut().unwrap().push(inbound);
                config["inbounds"].as_array_mut().unwrap().push(json!({
                    "tag":bridge_in,"listen":"127.0.0.1","port":meter.backend,"protocol":"socks",
                    "settings":{"auth":"password","accounts":[{"user":line.id,"pass":meter.password}],"udp":true,"ip":"127.0.0.1"}
                }));
                for (tag, suffix, port) in [(&in_tag, "meter-out", meter.port), (&probe_tag, "probe-meter-out", probe_port)] {
                    let bridge_out = format!("line-{}-{suffix}", line.id);
                    config["outbounds"].as_array_mut().unwrap().push(json!({
                        "tag":bridge_out,"protocol":"socks","settings":{"servers":[{"address":"127.0.0.1","port":port,"users":[{"user":line.id,"pass":meter.password}]}]}
                    }));
                    config["routing"]["rules"].as_array_mut().unwrap().push(
                        json!({"type":"field","inboundTag":[tag],"outboundTag":bridge_out}));
                }
                bridge_in
            } else {
                in_tag
            };
            if direct {
                config["routing"]["domainStrategy"] = json!("IPOnDemand");
                config["routing"]["rules"].as_array_mut().unwrap().push(json!({
                    "type":"field","inboundTag":[egress_in],
                    "ip":["127.0.0.0/8","169.254.0.0/16","100.100.100.200/32","::1/128","fe80::/10"],
                    "outboundTag":"blocked"
                }));
            }
            config["routing"]["rules"].as_array_mut().unwrap()
                .push(json!({"type":"field","inboundTag":[egress_in],"outboundTag":out_tag}));
        }
    }
    crate::legacy_config::attach(doc, &mut configs)?;
    Ok(configs)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Document {
        let mut d = Document::default();
        for n in ["a", "b", "c"] {
            d.nodes.push(Node {
                id: n.into(),
                name: n.into(),
                host: format!("{n}.example.com"),
                reality: Reality::new("example.com:443".into(), "example.com".into()),
                token_hash: String::new(),
                seen: 0,
                report: Report::default(),
                desired: None,
            });
        }
        d.lines.push(Line {
            id: id(),
            name: "线路一".into(),
            kind: Kind::Vless,
            hops: ["a", "b", "c"]
                .iter()
                .map(|n| Hop {
                    node_id: n.to_string(),
                    port: 24443,
                    uuid: id(),
                })
                .collect(),
            chain: vec![],
            enabled: true,
            access: Access::default(),
            limits: Limits::default(),
        });
        d
    }
    #[test]
    fn publish_overrides_change_delivery_but_preserve_internal_chain_and_legacy_json() -> Result<()> {
        use crate::access::{internal_endpoint, mihomo_node, public_endpoint};
        let mut d = fixture();
        d.lines[0].hops.truncate(1);
        let legacy = serde_json::to_value(&d.lines[0])?;
        assert!(legacy["access"].get("publish_host").is_none());
        assert!(legacy["access"].get("publish_port").is_none());
        let applied: Line = serde_json::from_value(legacy.clone())?;
        assert_eq!(d.lines[0], applied);
        assert_eq!(serde_json::to_value(&applied)?, legacy);

        let mut client = applied.clone();
        client.id = "entry".into();
        client.hops[0].node_id = "b".into();
        client.chain = vec![format!("line:{}", applied.id)];
        d.lines.push(client);
        let before = compile(&d)?;
        let line = &mut d.lines[0];
        assert_eq!(internal_endpoint(line, &d.nodes[0]), ("a.example.com".into(), 24443));
        line.access.host = "origin.example".into();
        line.access.publish_port = Some(8443);
        assert_eq!(public_endpoint(line, &d.nodes[0]), ("origin.example".into(), 8443));
        line.access.publish_host = "2001:db8::10".into();
        line.access.publish_port = None;
        assert_eq!(public_endpoint(line, &d.nodes[0]), ("2001:db8::10".into(), 24443));
        line.access.publish_port = Some(8443);
        line.access.transport.network = "xhttp".into();
        line.access.transport.host = "transport.example".into();
        let line = &d.lines[0];
        let public = mihomo_node(line, &d)?;
        assert_eq!(public["server"], "2001:db8::10");
        assert_eq!(public["port"], 8443);
        assert_eq!(public["servername"], d.nodes[0].reality.server_name);
        assert_eq!(public["xhttp-opts"]["host"], "transport.example");
        let url = Url::parse(&share(line, &d)?)?;
        assert_eq!(url.host_str(), Some("[2001:db8::10]"));
        assert_eq!(url.port(), Some(8443));
        let cfg = compile(&d)?;
        let out = cfg["b"]["outbounds"].as_array().unwrap().iter().find(|o| o["tag"] == "line-entry-out").unwrap();
        let peer = &out["settings"]["vnext"][0];
        assert_eq!(peer["address"], "origin.example");
        assert_eq!(peer["port"], 24443);
        d.lines[0] = applied;
        d.lines[0].access.publish_host = "cdn.example".into();
        d.lines[0].access.publish_port = Some(8443);
        assert_eq!(compile(&d)?, before);
        Ok(())
    }

    #[test]
    fn reality_empty_node_requires_an_explicit_line_target() {
        let mut d = fixture();
        d.nodes.truncate(1);
        d.nodes[0].reality.target.clear();
        d.nodes[0].reality.server_name.clear();
        d.lines[0].hops.truncate(1);
        assert!(compile(&d).is_err());
        d.lines[0].access.reality = Some(serde_json::from_value(json!({"target":"cover.example:443","server_name":"cover.example"})).unwrap());
        assert!(compile(&d).is_ok());
        d.lines[0].access.reality.as_mut().unwrap().server_name.clear();
        assert!(compile(&d).is_err());
        d.lines[0].access.reality = None;
        d.lines[0].access.protocol = Protocol::Shadowsocks;
        d.lines[0].access.method = "aes-128-gcm".into();
        d.lines[0].access.password = "test-password".into();
        assert!(compile(&d).is_ok());
        d.lines.clear();
        assert!(compile(&d).is_ok());
    }

    #[test]
    fn reality_guard_covers_each_hop_without_changing_client_sni() {
        let d = fixture();
        let configs = compile(&d).unwrap();
        for config in configs.values() {
            let inbound = &config["inbounds"][0];
            let guard = &config["inbounds"][1];
            assert_eq!(inbound["streamSettings"]["realitySettings"]["serverNames"], json!(["example.com"]));
            assert_eq!(guard["listen"], "127.0.0.1");
            assert_eq!(guard["settings"]["address"], "127.0.0.1");
            assert_eq!(guard["sniffing"]["routeOnly"], true);
            assert_eq!(config["routing"]["rules"][0]["domain"], json!(["full:example.com"]));
            assert_eq!(config["routing"]["rules"][1]["outboundTag"], "blocked");
            assert_eq!(config["outbounds"][2]["settings"]["redirect"], "example.com:443");
        }
    }
    #[test]
    fn backend_ports_cannot_collide_with_kernel_ephemeral_connections_and_stay_node_isolated() {
        let mut d = fixture();
        let mut reserved = BTreeMap::new();
        let legacy = BTreeMap::new();
        assert_eq!(backend_port(&mut reserved, &legacy, &d.nodes[0]).unwrap(), 61000);
        assert_eq!(backend_port(&mut reserved, &legacy, &d.nodes[0]).unwrap(), 61001);
        assert_eq!(backend_port(&mut reserved, &legacy, &d.nodes[1]).unwrap(), 61000);
        d.nodes[0].report.system = json!({"ephemeral_port_range":[60000,65535]});
        assert_eq!(backend_port(&mut reserved, &legacy, &d.nodes[0]).unwrap(), 50000);
        d.nodes[0].report.system["ephemeral_port_range"] = json!([49152, 65535]);
        assert_eq!(backend_port(&mut reserved, &legacy, &d.nodes[0]).unwrap(), 30000);
        d.nodes[0].report.system["ephemeral_port_range"] = json!([30000, 65535]);
        assert!(
            backend_port(&mut reserved, &legacy, &d.nodes[0])
                .unwrap_err()
                .to_string()
                .contains("系统临时端口")
        );
    }

    #[test]
    fn same_host_nodes_never_overlap_internal_ports_across_staggered_publishes() {
        let mut d = fixture();
        d.nodes.truncate(2);
        for n in &mut d.nodes {
            n.host = "127.0.0.1".into();
        }
        d.lines[0].id = "z-first".into();
        d.lines[0].hops = vec![Hop { node_id: "a".into(), port: 24001, uuid: id() }];
        let first = compile(&d).unwrap();
        let active_a = config_ports(&first["a"]);
        let list: Vec<u16> = active_a.iter().copied().collect();
        for n in &mut d.nodes {
            n.report.system = json!({"listening_ports": list});
        }
        d.nodes[0].report.running = true;
        d.nodes[0].report.applied = true;
        d.nodes[0].report.revision = "r1".into();
        d.nodes[0].desired = Some(Desired { revision: "r1".into(), config: first["a"].clone() });

        let mut line_b = d.lines[0].clone();
        line_b.id = "a-second".into();
        line_b.hops = vec![Hop { node_id: "b".into(), port: 24002, uuid: id() }];
        let mut line_ab = d.lines[0].clone();
        line_ab.id = "m-third".into();
        line_ab.hops = vec![
            Hop { node_id: "a".into(), port: 24003, uuid: id() },
            Hop { node_id: "b".into(), port: 24004, uuid: id() },
        ];
        d.lines.push(line_b);
        d.lines.push(line_ab);

        let second = compile(&d).unwrap();
        let ports_a = config_ports(&second["a"]);
        let ports_b = config_ports(&second["b"]);
        assert!(ports_a.is_disjoint(&ports_b), "same-host nodes overlapped: a={ports_a:?} b={ports_b:?}");
        assert!(active_a.is_subset(&ports_a), "node a did not reuse its active ports");
    }

    #[test]
    fn authenticated_payload_crosses_meter_and_operational_updates_keep_core_config() {
        let mut d = fixture();
        d.lines[0].hops.truncate(1);
        let active = compile(&d).unwrap();
        let config = &active["a"];
        let spec = crate::gateway::specs(config).unwrap().remove(0);
        let meter = spec.meter.as_ref().unwrap();
        let id = &d.lines[0].id;
        let rules = config["routing"]["rules"].as_array().unwrap();
        assert!(
            rules
                .iter()
                .any(|r| r["inboundTag"][0] == format!("line-{id}-in")
                    && r["outboundTag"] == format!("line-{id}-meter-out"))
        );
        assert!(
            rules
                .iter()
                .any(|r| r["inboundTag"][0] == format!("line-{id}-meter-in")
                    && r["outboundTag"] == format!("line-{id}-out"))
        );
        assert_ne!(meter.port, meter.backend);
        assert_ne!(meter.port, spec.port);
        assert!(!spec.chained_egress);
        let probe_tag = format!("line-{id}-probe-in");
        let probe_out = format!("line-{id}-probe-meter-out");
        let probe = config["inbounds"].as_array().unwrap().iter().find(|i| i["tag"] == probe_tag).unwrap();
        assert_eq!(probe["port"], json!(spec.probe_backend.unwrap()));
        assert_eq!(probe["streamSettings"], config["inbounds"][0]["streamSettings"]);
        let out = config["outbounds"].as_array().unwrap().iter().find(|o| o["tag"] == probe_out).unwrap();
        assert_eq!(out["settings"]["servers"][0]["port"], json!(meter.probe_port.unwrap()));
        assert_eq!(out["settings"]["servers"][0]["users"][0], json!({"user":id,"pass":meter.password}));
        assert!(rules.iter().any(|r| r["inboundTag"][0] == probe_tag && r["outboundTag"] == probe_out));
        let exit = format!("line-{id}-meter-in");
        let route = rules.iter().position(|r| r["inboundTag"][0] == exit && r["outboundTag"] == format!("line-{id}-out")).unwrap();
        assert_eq!(rules[route - 1]["inboundTag"], json!([exit]));
        assert_eq!(rules[route - 1]["outboundTag"], "blocked");
        assert_eq!(meter.password, d.lines[0].hops[0].uuid);
        d.lines[0].enabled = false;
        d.lines[0].limits.monthly_gib = Some(100.0);
        let stopped = compile(&d).unwrap();
        assert_eq!(
            crate::gateway::xray_config(config),
            crate::gateway::xray_config(&stopped["a"])
        );
        assert!(crate::gateway::same_listeners(
            &[spec],
            &crate::gateway::specs(&stopped["a"]).unwrap()
        ));
    }
    #[test]
    fn udp_capability_follows_local_references_and_exports() {
        let mut d = fixture();
        d.lines[0].hops.truncate(1);
        d.externals.push(External {
            id: "http".into(),
            name: "http".into(),
            url: "http://proxy.example:8080".into(),
        });
        d.externals.push(External {
            id: "hy2".into(),
            name: "hy2".into(),
            url: "hysteria2://secret@quic.example:443".into(),
        });
        d.lines[0].chain = vec!["external:http".into()];
        assert!(!udp_supported(&d.lines[0], &d).unwrap());
        assert_eq!(
            crate::access::mihomo_node(&d.lines[0], &d).unwrap()["udp"],
            false
        );
        assert_eq!(
            crate::external::mihomo(&share(&d.lines[0], &d).unwrap(), "test").unwrap()["udp"],
            false
        );
        let mut second = d.lines[0].clone();
        second.id = id();
        second.hops[0].port += 1;
        second.chain = vec![format!("line:{}", d.lines[0].id), "external:hy2".into()];
        d.lines.push(second);
        assert!(compile(&d).unwrap_err().to_string().contains("需要 UDP"));
        d.lines[0].chain.clear();
        assert!(udp_supported(&d.lines[1], &d).unwrap());
        assert!(compile(&d).is_ok());
        d.access_policies.entry(d.lines[0].id.clone()).or_default().udp = "deny".into();
        assert!(!udp_supported(&d.lines[0], &d).unwrap());
        assert!(udp_supported(&d.lines[1], &d).is_err());
    }
    #[test]
    fn quic_ingress_uses_udp_listener_and_loopback_socks_bridge() {
        for (protocol, kind) in [(Protocol::Hysteria2, "hysteria2"), (Protocol::Tuic, "tuic")] {
            let mut d = fixture();
            d.lines[0].hops.truncate(1);
            d.lines[0].access.protocol = protocol;
            d.lines[0].access.password = "test-password".into();
            d.lines[0].access.tls.mode = "auto".into();
            d.lines[0].access.tls.domain = "cert.example.com".into();
            let c = compile(&d).unwrap();
            let listener = &c["a"]["_mihomo"]["listeners"][0];
            assert_eq!(listener["type"], kind);
            assert_eq!(listener["listen"], "127.0.0.1");
            assert_eq!(listener["port"], c["a"]["_chain"][0]["backend"]);
            assert_eq!(c["a"]["inbounds"][0]["protocol"], "socks");
            assert_eq!(
                c["a"]["inbounds"][0]["port"],
                c["a"]["_mihomo"]["proxies"][0]["port"]
            );
            assert_eq!(c["a"]["_chain"][0]["network"], "udp");
            for (tag_suffix, backend) in [("in", "backend"), ("probe-in", "probe_backend")] {
                let tag = format!("line-{}-{tag_suffix}", d.lines[0].id);
                let find = |key: &str| c["a"]["_mihomo"][key].as_array().unwrap().iter().find(|i| i["name"] == tag).unwrap();
                let proxy = find("proxies");
                assert_eq!(find("listeners")["port"], c["a"]["_chain"][0][backend]);
                let inbound = c["a"]["inbounds"].as_array().unwrap().iter().find(|i| i["tag"] == tag).unwrap();
                assert_eq!(inbound["port"], proxy["port"]);
                assert_eq!(inbound["settings"]["auth"], "password");
                assert_eq!(inbound["settings"]["accounts"][0]["user"], proxy["username"]);
                assert_eq!(inbound["settings"]["accounts"][0]["pass"], proxy["password"]);
                assert!(!proxy["password"].as_str().unwrap().is_empty());
            }
        }
    }
    #[test]
    fn native_imports_compile_to_sidecar() {
        let nodes: Vec<Value> = serde_json::from_str(include_str!("external/fixtures.json")).unwrap();
        for mut node in nodes {
            let mut doc = fixture();
            doc.lines[0].hops.truncate(1);
            let (url,name) = crate::external::import(&node.to_string()).unwrap();
            doc.externals.push(External { id:"native".into(),name,url });
            doc.lines[0].chain = vec!["external:native".into()];
            let configs = compile(&doc).unwrap();
            let proxy = &configs["a"]["_mihomo"]["proxies"][0];
            node["name"] = proxy["name"].clone();
            if node.get("udp").is_none() { node["udp"] = json!(true); }
            assert_eq!(proxy,&node);
            assert!(configs["a"]["outbounds"].as_array().unwrap().iter().all(|v| v["protocol"] != "mihomo"));
        }
    }
    #[test]
    fn quic_requires_udp_from_the_complete_preceding_path() {
        let http = udp_after(true, "http", true, 0).unwrap();
        let socks = udp_after(http, "socks", true, 1).unwrap();
        let vless = udp_after(http, "vless", true, 1).unwrap();
        for protocol in ["hysteria2", "tuic"] {
            assert!(udp_after(http, protocol, true, 1).is_err());
            assert!(udp_after(socks, protocol, true, 2).is_err());
            assert!(udp_after(vless, protocol, true, 2).unwrap());
        }
        assert!(!socks);
        assert!(!udp_after(true, "vless", false, 0).unwrap());
    }
    #[test]
    fn https_export_preserves_sni_and_uses_managed_chain() {
        let mut d = fixture();
        d.lines[0].hops.truncate(1);
        d.lines[0].access.protocol = Protocol::Http;
        d.lines[0].access.host = "192.0.2.1".into();
        d.lines[0].access.username = "user".into();
        d.lines[0].access.password = "password".into();
        d.lines[0].access.tls.mode = "auto".into();
        d.lines[0].access.tls.domain = "cert.example.com".into();
        let link = share(&d.lines[0], &d).unwrap();
        let out = external_outbound(&link, "test").unwrap();
        assert_eq!(out["settings"]["servers"][0]["address"], "192.0.2.1");
        assert_eq!(
            out["streamSettings"]["tlsSettings"]["serverName"],
            "cert.example.com"
        );
        assert_eq!(
            crate::external::mihomo(&link, "test").unwrap()["sni"],
            "cert.example.com"
        );
        d.externals.push(External {
            id: "https".into(),
            name: "https".into(),
            url: link,
        });
        d.lines[0].chain = vec!["external:https".into()];
        let c = compile(&d).unwrap();
        assert_eq!(c["a"]["outbounds"][1]["protocol"], "socks");
        assert_eq!(c["a"]["_mihomo"]["proxies"][0]["sni"], "cert.example.com");
        for protocol in ["shadowsocks", "hysteria", "tuic"] {
            assert!(needs_mihomo(&json!({"protocol":protocol})));
        }
        assert!(!needs_mihomo(&json!({"protocol":"vless"})));
    }
    #[test]
    fn ss2022_hysteria_udp_bridge_preserves_the_complete_chain() {
        let mut d = fixture();
        d.lines[0].hops.truncate(1);
        for (id, url) in [
            ("first", "socks5://127.0.0.1:1080"),
            ("ss", "ss://2022-blake3-aes-128-gcm:YWFhYWFhYWFhYWFhYWFhYQ%3D%3D@ss.example.com:443"),
            ("hy", "hysteria2://secret@hy.example.com:443"),
        ] {
            d.externals.push(External { id: id.into(), name: id.into(), url: url.into() });
        }
        d.lines[0].chain = vec!["external:first".into(), "external:ss".into(), "external:hy".into()];
        let c = compile(&d).unwrap();
        let sidecar = &c["a"]["_mihomo"];
        let proxies = sidecar["proxies"].as_array().unwrap();
        let ss = proxies.iter().find(|p| p["type"] == "ss").unwrap();
        let hy = proxies.iter().find(|p| p["type"] == "hysteria2").unwrap();
        assert_eq!(ss["dialer-proxy"], proxies[0]["name"]);
        let bridge = proxies.iter().find(|p| p["name"] == hy["dialer-proxy"]).unwrap();
        assert_eq!(bridge["type"], "socks5");
        assert_eq!(bridge["server"], "127.0.0.1");
        let listener = sidecar["listeners"].as_array().unwrap().iter().find(|l| l["port"] == bridge["port"]).unwrap();
        assert_eq!(listener["listen"], "127.0.0.1");
        assert_eq!(listener["proxy"], ss["name"]);
        assert_eq!(listener["udp"], true);
        assert_ne!(listener["port"], c["a"]["_chain"][0]["port"]);
        // This internal compatibility bridge is not an additional billable hop.
        assert_eq!(c["a"]["_chain"][0]["multiplier"], 4);
    }
    #[test]
    fn xhttp_and_custom_reality_roundtrip_without_vision_flow() {
        let mut d = fixture();
        d.lines[0].hops.truncate(1);
        d.lines[0].access.transport = Transport {
            network: "xhttp".into(),
            path: "/proxy/test".into(),
            host: "cover.example.com".into(),
            mode: "packet-up".into(),
        };
        d.lines[0].access.reality = Some(RealityTarget {
            target: "cover.example.com:8443".into(),
            server_name: "cover.example.com".into(),
            credentials: None,
            limit_fallback_upload: None,
            limit_fallback_download: None,
        });
        let c = compile(&d).unwrap();
        let inbound = &c["a"]["inbounds"][0];
        assert_eq!(inbound["streamSettings"]["network"], "xhttp");
        assert_eq!(
            inbound["streamSettings"]["realitySettings"]["target"],
            format!("127.0.0.1:{}", c["a"]["inbounds"][1]["port"])
        );
        assert!(c["a"]["outbounds"].as_array().unwrap().iter().any(|out| out["settings"]["redirect"] == "cover.example.com:8443"));
        assert!(inbound["settings"]["clients"][0].get("flow").is_none());
        let node = crate::access::mihomo_node(&d.lines[0], &d).unwrap();
        assert_eq!(node["servername"], "cover.example.com");
        assert_eq!(node["xhttp-opts"]["path"], "/proxy/test");
        assert!(node.get("flow").is_none());
        let link = share(&d.lines[0], &d).unwrap();
        assert!(!link.contains("flow="));
        let outbound = external_outbound(&link, "test").unwrap();
        assert_eq!(
            outbound["streamSettings"]["xhttpSettings"]["mode"],
            "packet-up"
        );
    }
    #[test]
    fn tls_websocket_roundtrips_through_shared_ingress_exports_and_chain() -> Result<()> {
        for (protocol, name) in [(Protocol::Vless, "vless"), (Protocol::Trojan, "trojan"), (Protocol::Vmess, "vmess")] {
            let mut d = fixture();
            let line = &mut d.lines[0];
            line.hops.truncate(1);
            line.hops[0].port = 443;
            line.access.protocol = protocol;
            line.access.shared_port = true;
            line.access.password = "password".into();
            line.access.tls = Tls { mode:"auto".into(), domain:"origin.example".into(), ..Default::default() };
            line.access.publish_host = "cdn.example".into();
            line.access.publish_port = Some(8443);
            line.access.transport = Transport { network:"ws".into(), path:"/proxy/流".into(), ..Default::default() };
            let mut chained = line.clone();
            chained.id = "via-ws".into();
            chained.hops[0].node_id = "b".into();
            chained.access = Access::default();
            chained.chain = vec![format!("line:{}", line.id)];
            d.lines.push(chained);
            for host in ["", "edge.example"] {
                d.lines[0].access.transport.host = host.into();
                let line = &d.lines[0];
                let cfg = compile(&d)?;
                let spec = &cfg["a"]["_chain"][0];
                assert_eq!(cfg["a"]["_ingress"], json!([{"sni":"origin.example","port":spec["port"]}]));
                assert_eq!((spec["listen"].as_str(), spec["proxy_protocol"].as_bool()), (Some("127.0.0.1"), Some(true)));
                let ws = json!({"path":"/proxy/流","host":host});
                for (suffix, backend) in [("in", "backend"), ("probe-in", "probe_backend")] {
                    let tag = format!("line-{}-{suffix}", line.id);
                    let inbound = cfg["a"]["inbounds"].as_array().unwrap().iter().find(|i| i["tag"] == tag).unwrap();
                    assert_eq!(inbound["port"], spec[backend]);
                    assert_eq!(inbound["protocol"], name);
                    assert_eq!(inbound["streamSettings"]["network"], "ws");
                    assert_eq!(inbound["streamSettings"]["wsSettings"], ws);
                    assert_eq!(inbound["streamSettings"]["security"], if name == "vless" { "tls" } else { "none" });
                    assert!(inbound["settings"]["clients"][0].get("flow").is_none());
                }
                let via = cfg["b"]["outbounds"].as_array().unwrap().iter().find(|o| o["tag"] == "line-via-ws-out").unwrap();
                assert_eq!(via["protocol"], name);
                let server_key = if name == "trojan" { "servers" } else { "vnext" };
                assert_eq!(via["settings"][server_key][0]["address"], "origin.example");
                assert_eq!(via["settings"][server_key][0]["port"], 443);
                assert_eq!(via["streamSettings"]["wsSettings"], ws);
                let link = share(line, &d)?;
                if name != "vmess" {
                    let url = Url::parse(&link)?;
                    let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
                    assert_eq!(query["type"], "ws");
                    assert!(!query.contains_key("flow") && !query.contains_key("mode"));
                    assert_eq!(query.get("host").map(String::as_str), (!host.is_empty()).then_some(host));
                }
                let outbound = external_outbound(&link, "probe")?;
                assert_eq!(outbound["protocol"], name);
                assert_eq!(outbound["settings"][server_key][0]["address"], "cdn.example");
                assert_eq!(outbound["settings"][server_key][0]["port"], 8443);
                assert_eq!(outbound["streamSettings"]["wsSettings"], ws);
                assert_eq!(outbound["streamSettings"]["tlsSettings"]["serverName"], "origin.example");
                let node = crate::access::mihomo_node(line, &d)?;
                assert_eq!(node["network"], "ws");
                assert_eq!(node["ws-opts"]["path"], "/proxy/流");
                assert_eq!(node["ws-opts"]["headers"]["Host"].as_str(), (!host.is_empty()).then_some(host));
                assert_eq!(crate::external::mihomo(&link, "probe")?["ws-opts"], node["ws-opts"]);
                let (_, _, body) = crate::access::SubscriptionFormat::Singbox.render(&[line], &d)?;
                let converted: Value = serde_json::from_str(&body)?;
                let out = &converted["outbounds"][0];
                assert_eq!(out["transport"]["type"], "ws");
                assert_eq!(out["transport"]["path"], "/proxy/流");
                assert_eq!(out["transport"].get("headers"), node["ws-opts"].get("headers"));
                assert_eq!(out["tls"]["server_name"], "origin.example");
            }
            d.lines[0].access.transport = Transport::default();
            assert_eq!(compile(&d)?["a"]["_ingress"][0]["sni"], "origin.example");
        }
        Ok(())
    }

    #[test]
    fn ws_validation_requires_supported_tls_and_shares_xhttp_path_rules() -> Result<()> {
        let mut doc = fixture();
        let line = &mut doc.lines[0];
        line.hops.truncate(1);
        line.access.transport.network = "ws".into();
        for protocol in [Protocol::Vless, Protocol::Vmess, Protocol::Trojan] {
            line.access.protocol = protocol;
            line.access.tls.mode = "off".into();
            assert!(crate::access::validate_line(line).unwrap_err().to_string().contains("WebSocket"));
        }
        line.access.tls = Tls { mode:"auto".into(), domain:"origin.example".into(), ..Default::default() };
        for protocol in [Protocol::Http, Protocol::Socks, Protocol::Shadowsocks, Protocol::Tuic, Protocol::Hysteria2] {
            line.access.protocol = protocol;
            assert!(crate::access::validate_line(line).unwrap_err().to_string().contains("WebSocket"));
        }
        line.access.protocol = Protocol::Vless;
        for network in ["xhttp", "ws"] {
            line.access.transport.network = network.into();
            for bad in ["", "no-slash", "/p?q", "/p#f", "/p\n", &format!("/{}", "a".repeat(256))] {
                line.access.transport.path = bad.into();
                assert!(crate::access::validate_line(line).is_err(), "{network}: {bad:?}");
            }
            line.access.transport.path = format!("/{}", "a".repeat(255));
            line.access.transport.host = "example.com:80".into();
            assert!(crate::access::validate_line(line).is_err());
            line.access.transport.host.clear();
            crate::access::validate_line(line)?;
        }
        line.access.fallback = "builtin".into();
        assert!(crate::access::validate_line(line).unwrap_err().to_string().contains("回落"));
        line.access.fallback.clear();
        line.access.shared_port = true;
        assert!(crate::access::validate_line(line).unwrap_err().to_string().contains("443"));
        line.hops[0].port = 443;
        line.access.protocol = Protocol::Vmess;
        line.access.transport = Transport::default();
        line.access.tls.mode = "off".into();
        assert!(crate::access::validate_line(line).unwrap_err().to_string().contains("443"));
        line.access.tls = Tls {mode:"manual".into(),domain:"127.0.0.1".into(),..Default::default()};
        assert!(compile(&doc).unwrap_err().to_string().contains("SNI"));
        Ok(())
    }

    #[test]
    fn shared_ingress_sni_change_requires_runtime_apply() -> Result<()> {
        let mut doc = fixture();
        doc.lines[0].hops[0].port = 443;
        doc.lines[0].access.shared_port = true;
        let config = compile(&doc)?.remove("a").unwrap();
        let mut next = config.clone();
        next["_chain"][0]["limits"]["quota_reset_at"] = json!(123);
        assert!(crate::gateway::same_core_config(&config, &next));
        next["_ingress"][0]["sni"] = json!("new.example");
        assert!(crate::gateway::same_listeners(&crate::gateway::specs(&config)?, &crate::gateway::specs(&next)?));
        assert!(!crate::gateway::same_core_config(&config, &next));
        Ok(())
    }

    #[test]
    fn shared_443_keeps_unique_sni_and_loopback_backends() {
        let mut d = fixture();
        d.lines[0].hops.truncate(1);
        d.lines[0].hops[0].port = 443;
        d.lines[0].access.shared_port = true;
        let mut tls = d.lines[0].clone();
        tls.id = id();
        tls.access.tls = Tls {
            mode: "auto".into(),
            domain: "own.example.com".into(),
            ..Default::default()
        };
        tls.access.fallback = "builtin".into();
        d.lines.push(tls);
        let c = compile(&d).unwrap();
        assert_eq!(c["a"]["_ingress"].as_array().unwrap().len(), 2);
        for spec in crate::gateway::specs(&c["a"]).unwrap() {
            assert_eq!(spec.listen, "127.0.0.1");
            assert_ne!(spec.port, 443);
        }
        let duplicate = d.lines[0].access.clone();
        d.lines[1].access = duplicate;
        assert!(compile(&d).unwrap_err().to_string().contains("SNI"));
        d.lines[1].access.shared_port = false;
        assert!(compile(&d).is_err());
    }

    #[test]
    fn shared_443_collides_with_a_second_hop_in_both_line_orders() {
        let mut d = fixture();
        d.lines[0].hops.truncate(2);
        for hop in &mut d.lines[0].hops { hop.port = 443; }
        d.lines[0].access.shared_port = true;
        let mut ingress = d.lines[0].clone();
        ingress.hops.remove(0);
        d.lines.push(ingress);
        for (a, b) in [("a", "z"), ("z", "a")] {
            d.lines[0].id = a.into();
            d.lines[1].id = b.into();
            assert!(compile(&d).unwrap_err().to_string().contains("443 已被独立入口占用"));
        }
        d.lines[0].hops[1].port = 24443;
        assert!(compile(&d).unwrap()["a"]["_chain"][0]["chained_egress"] == true);
    }

    #[test]
    fn host_listeners_are_reserved_and_running_internal_ports_are_reused() {
        let mut d = fixture();
        d.lines[0].hops.truncate(1);
        d.nodes[0].report.system = json!({"listening_ports":[61000,61001]});
        let config = compile(&d).unwrap().remove("a").unwrap();
        let spec = crate::gateway::specs(&config).unwrap().remove(0);
        assert_eq!(spec.backend, 61002);
        let live = &mut d.nodes[0];
        let ports = live.report.system["listening_ports"].as_array_mut().unwrap();
        for i in config["inbounds"].as_array().unwrap() { ports.push(i["port"].clone()); }
        let meter = spec.meter.unwrap();
        ports.extend([json!(meter.port), json!(meter.probe_port.unwrap())]);
        live.report.applied = true;
        live.report.running = true;
        live.report.revision = "live".into();
        live.desired = Some(Desired {revision:"live".into(),config:config.clone()});
        assert_eq!(compile(&d).unwrap()["a"], config);
    }
    #[test]
    fn ordered_proxy_chain_uses_each_transport_and_rejects_cycles() {
        let mut d = fixture();
        d.lines[0].hops.truncate(1);
        for name in ["one", "two"] {
            d.externals.push(External {
                id: name.into(),
                name: name.into(),
                url: format!(
                    "vless://{}@{name}.example.com:443?security=tls&type=tcp",
                    id()
                ),
            });
        }
        d.lines[0].chain = vec!["external:one".into(), "external:two".into()];
        let c = compile(&d).unwrap();
        let out = &c["a"]["outbounds"];
        assert_eq!(out[1]["settings"]["vnext"][0]["address"], "two.example.com");
        assert_eq!(out[2]["settings"]["vnext"][0]["address"], "one.example.com");
        assert_eq!(
            out[1]["streamSettings"]["sockopt"]["dialerProxy"],
            out[2]["tag"]
        );
        assert_eq!(out[1]["streamSettings"]["sockopt"]["tcpKeepAliveInterval"], 30);
        assert_eq!(out[1]["streamSettings"]["sockopt"]["tcpNoDelay"], true);
        assert_eq!(out[2]["streamSettings"]["sockopt"]["tcpKeepAliveInterval"], 30);
        assert_eq!(c["a"]["policy"]["levels"]["0"], json!({
            "handshake": 8, "connIdle": 300, "uplinkOnly": 1, "downlinkOnly": 1
        }));
        d.lines[0].chain = vec![format!("line:{}", d.lines[0].id)];
        assert!(compile(&d).unwrap_err().to_string().contains("循环"));
        d.lines[0].chain = vec!["external:one".into(), "external:one".into()];
        assert!(compile(&d).is_err());
    }
    #[test]
    fn legacy_documents_keep_vless_defaults_and_credentials() {
        let document = fixture();
        let original = share(&document.lines[0], &document).unwrap();
        let mut value = serde_json::to_value(document).unwrap();
        value.as_object_mut().unwrap().remove("security");
        value.as_object_mut().unwrap().remove("subscriptions");
        for line in value["lines"].as_array_mut().unwrap() {
            line.as_object_mut().unwrap().remove("access");
            line.as_object_mut().unwrap().remove("limits");
        }
        for node in value["nodes"].as_array_mut().unwrap() {
            node["report"].as_object_mut().unwrap().remove("traffic");
            node["report"].as_object_mut().unwrap().remove("system");
        }
        let restored: Document = serde_json::from_value(value).unwrap();
        assert_eq!(share(&restored.lines[0], &restored).unwrap(), original);
        assert_eq!(restored.lines[0].access.protocol, Protocol::Vless);
        assert!(restored.lines[0].limits.monthly_gib.is_none());
        compile(&restored).unwrap();
    }
    #[test]
    fn three_hops_route_through_actual_next_node() {
        let d = fixture();
        let c = compile(&d).unwrap();
        assert_eq!(
            c["a"]["outbounds"][1]["settings"]["vnext"][0]["address"],
            "b.example.com"
        );
        assert_eq!(
            c["b"]["outbounds"][1]["settings"]["vnext"][0]["address"],
            "c.example.com"
        );
        assert_eq!(c["c"]["outbounds"][1]["protocol"], "freedom");
        assert_eq!(c["a"]["outbounds"][0]["protocol"], "blackhole");
    }
    #[test]
    fn reject_cycles_missing_nodes_and_port_collisions() {
        let mut d = fixture();
        d.lines[0].hops[2].node_id = "a".into();
        assert!(compile(&d).is_err());
        d.lines[0].hops[2].node_id = "missing".into();
        assert!(compile(&d).is_err());
        d = fixture();
        let mut second = d.lines[0].clone();
        second.id = id();
        d.lines.push(second);
        assert!(compile(&d).is_err());
        for h in &mut d.lines[1].hops {
            h.port += 1;
        }
        assert!(compile(&d).is_ok());
    }
    #[test]
    fn exported_share_roundtrips_and_entry_credentials_stay_stable() {
        let mut d = fixture();
        let before = share(&d.lines[0], &d).unwrap();
        d.lines[0].hops.swap(1, 2);
        assert_eq!(share(&d.lines[0], &d).unwrap(), before);
        let parsed = external_outbound(&before, "test").unwrap();
        assert_eq!(
            parsed["settings"]["vnext"][0]["users"][0]["id"],
            d.lines[0].hops[0].uuid
        );
    }
    #[test]
    fn tls_vision_entry_keeps_internal_reality_chain_and_exports_tls() {
        let mut d = fixture();
        d.lines[0].access.tls = Tls {
            mode: "auto".into(),
            domain: "entry.example.com".into(),
            ..Tls::default()
        };
        let configs = compile(&d).unwrap();
        assert_eq!(
            configs["a"]["inbounds"][0]["streamSettings"]["security"],
            "tls"
        );
        assert_eq!(
            configs["b"]["inbounds"][0]["streamSettings"]["security"],
            "reality"
        );
        assert_eq!(
            configs["a"]["outbounds"][1]["streamSettings"]["security"],
            "reality"
        );
        let link = share(&d.lines[0], &d).unwrap();
        let outbound = external_outbound(&link, "test").unwrap();
        assert_eq!(outbound["streamSettings"]["security"], "tls");
        assert_eq!(
            outbound["streamSettings"]["tlsSettings"]["serverName"],
            "entry.example.com"
        );
        assert!(!link.contains("pbk=") && !link.contains("sid="));
        let node = crate::access::mihomo_node(&d.lines[0], &d).unwrap();
        assert_eq!(node["servername"], "entry.example.com");
        assert_eq!(node["flow"], "xtls-rprx-vision");
        assert!(node.get("reality-opts").is_none());
        d.lines[0].access.tls.domain = "127.0.0.1".into();
        assert!(compile(&d).is_err());
        d.lines[0].access.tls.mode = "manual".into();
        assert!(compile(&d).is_err());
    }
    #[test]
    fn domain_entry_defaults_to_reality_and_exports_matching_keys() {
        let mut d = fixture();
        d.lines[0].access.host = "proxy.example.com".into();
        let c = compile(&d).unwrap();
        assert_eq!(
            c["a"]["inbounds"][0]["streamSettings"]["security"],
            "reality"
        );
        let node = crate::access::mihomo_node(&d.lines[0], &d).unwrap();
        assert_eq!(node["server"], "proxy.example.com");
        assert_eq!(node["servername"], d.nodes[0].reality.server_name);
        assert_eq!(
            node["reality-opts"]["public-key"],
            d.nodes[0].reality.public_key
        );
        assert_eq!(
            node["reality-opts"]["short-id"],
            d.nodes[0].reality.short_id
        );
        let out = external_outbound(&share(&d.lines[0], &d).unwrap(), "test").unwrap();
        assert_eq!(out["streamSettings"]["security"], "reality");
    }
    #[test]
    fn retired_forward_and_website_entries_do_not_break_legacy_document_load() {
        let mut raw = serde_json::to_value(fixture()).unwrap();
        let vless_id = raw["lines"][0]["id"].as_str().unwrap().to_string();
        raw["lines"].as_array_mut().unwrap().push(serde_json::json!({
            "id": "retired-web",
            "name": "旧站点",
            "kind": "website",
            "hops": [{"node_id": "a", "port": 8443, "uuid": ""}]
        }));
        raw["applied_lines"] = serde_json::json!([{
            "id": "retired-fwd",
            "name": "旧转发",
            "kind": "forward",
            "hops": [{"node_id": "a", "port": 9000, "uuid": ""}]
        }]);
        let doc: Document = serde_json::from_value(raw).unwrap();
        assert_eq!(doc.lines.len(), 1);
        assert_eq!(doc.lines[0].id, vless_id);
        assert!(doc.applied_lines.is_empty());
    }
    #[test]
    fn rejects_plaintext_external_and_bad_destination() {
        assert!(
            external_outbound(
                &format!("vless://{}@example.com:443?security=none", id()),
                "x"
            )
            .is_err()
        );
        for s in [
            "example.com",
            "user@example.com:80",
            "example.com:80/path",
            "example.com:0",
        ] {
            assert!(target(s).is_err(), "{s}");
        }
    }

    #[test]
    fn exit_group_compiles_failover_validates_pools_udp_and_mihomo_kernel() -> Result<()> {
        let mut doc = fixture();
        doc.externals = vec![
            External { id: "primary".into(), name: "JP-Primary".into(), url: "trojan://secret1@jp1.example:443?sni=jp1.example".into() },
            External { id: "backup".into(), name: "JP-Backup".into(), url: "trojan://secret2@jp2.example:443?sni=jp2.example".into() },
            External { id: "tcp-only".into(), name: "HTTP-Exit".into(), url: "https://u:p@web.example:443".into() },
        ];
        doc.exit_groups.push(ExitGroup {
            id: "ha".into(),
            name: "日本主备".into(),
            strategy: ExitStrategy::Failover,
            external_ids: vec!["primary".into(), "backup".into()],
            check_url: default_exit_check_url(),
            interval_secs: 120,
        });
        doc.lines[0].chain = vec!["exit_group:ha".into()];
        assert!(udp_supported(&doc.lines[0], &doc)?);
        assert_eq!(crate::resources::multiplier(&doc, &doc.lines[0])?, 4);
        let compiled = compile(&doc)?;
        let mihomo = &compiled["c"]["_mihomo"];
        assert_eq!(mihomo["proxy-groups"][0]["type"], "fallback");
        assert_eq!(mihomo["proxy-groups"][0]["proxies"].as_array().unwrap().len(), 2);
        if std::path::Path::new("/usr/local/bin/mihomo").is_file() {
            let dir = tempfile::tempdir()?;
            let cfg = dir.path().join("mihomo.json");
            std::fs::write(&cfg, serde_json::to_vec(mihomo)?)?;
            let out = std::process::Command::new("/usr/local/bin/mihomo")
                .args(["-d", dir.path().to_str().unwrap(), "-t", "-f", cfg.to_str().unwrap()])
                .output()?;
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        }

        doc.lines[0].chain = vec!["exit_group:ha".into(), "external:primary".into()];
        assert!(compile(&doc).is_err());
        doc.lines[0].chain = vec!["exit_group:ha".into()];

        doc.exit_groups[0].external_ids.push("tcp-only".into());
        assert!(!udp_supported(&doc.lines[0], &doc)?);

        doc.resources.resources.push(serde_json::from_value(json!({
            "id": "pool-a", "name": "Pool A", "members": ["external:primary"],
            "reset_day": 1, "reset_hour": 0, "timezone": "UTC"
        }))?);
        assert!(compile(&doc).unwrap_err().to_string().contains("相同的资源额度池"));
        Ok(())
    }
}
