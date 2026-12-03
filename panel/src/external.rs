//! Import one proxy in share-link or Mihomo format, using the same outbound validation.
use crate::compiler::{address, external_outbound, host_valid};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use url::Url;
mod native;

pub fn is_share_link(input: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "vless://", "vmess://", "hysteria2://", "hy2://", "tuic://", "ss://",
        "trojan://", "http://", "https://", "socks://", "socks5://", "wireguard://", "wg://", "mihomo://",
    ];
    PREFIXES.iter().any(|prefix| input.starts_with(prefix))
}

pub(crate) fn subscription_uri(link: &str, name: &str) -> Result<String> {
    ensure!(!link.starts_with("mihomo://"),
        "节点 {name} 无法无损导出为标准分享链接，请使用 Mihomo 订阅");
    if let Some(encoded) = link.strip_prefix("vmess://") {
        let mut data: serde_json::Map<String, Value> = crate::access::b64(encoded)
            .and_then(|s| Ok(serde_json::from_str(&s)?))
            .with_context(|| format!("节点 {name} 的 VMess 分享链接无效，请使用 Mihomo 订阅"))?;
        if data.get("ps").and_then(Value::as_str) == Some(name) { return Ok(link.into()); }
        data.insert("ps".into(), json!(name));
        return Ok(format!("vmess://{}", base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&data)?)));
    }
    let (base, fragment) = link.split_once('#').unwrap_or((link, ""));
    if percent_decode_str(fragment).eq(name.bytes()) { return Ok(link.into()); }
    const ENCODE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-').remove(b'.').remove(b'_').remove(b'~');
    Ok(format!("{base}#{}", percent_encoding::utf8_percent_encode(name, ENCODE)))
}

fn text<'a>(node: &'a Value, key: &str, fallback: &'a str) -> Result<&'a str> {
    match node.get(key) {
        None | Some(Value::Null) => Ok(fallback),
        Some(Value::String(value)) => Ok(value),
        _ => bail!("{key} 必须是文本"),
    }
}
fn flag(node: &Value, key: &str, fallback: bool) -> Result<bool> {
    match node.get(key) {
        None | Some(Value::Null) => Ok(fallback),
        Some(Value::Bool(value)) => Ok(*value),
        _ => bail!("{key} 必须是 true 或 false"),
    }
}

pub fn import(input: &str) -> Result<(String, String)> {
    let input = input.trim();
    if input.starts_with("mihomo://") {
        let node = native::decode(input)?;
        return native::stored(&node);
    }
    if let Some(mut node) = parse_wireguard_input(input)? {
        native::normalize(&mut node)?;
        native::validate(&node)?;
        return native::stored(&node);
    }
    if let Some(node) = native::share_node(input)? {
        return native::stored(&node);
    }
    if is_share_link(input) {
        external_outbound(input, "check")?;
        if let Some(encoded) = input.strip_prefix("vmess://") {
            let data: Value = serde_json::from_str(&crate::access::b64(encoded)?)?;
            return Ok((input.into(), data["ps"].as_str().unwrap_or_default().into()));
        }
        let url = Url::parse(input)?;
        let name = percent_decode_str(url.fragment().unwrap_or(""))
            .decode_utf8()?
            .into_owned();
        return Ok((input.into(), name));
    }
    let mut node: Value =
        serde_yaml_ng::from_str(input).context("请输入分享链接或单个 Mihomo YAML/JSON 节点")?;
    if let Some(proxies) = node.get_mut("proxies") {
        node = proxies.take();
    }
    if let Some(nodes) = node.as_array_mut() {
        ensure!(nodes.len() == 1, "一次导入一个代理，请粘贴单个 Mihomo 节点");
        node = nodes.remove(0);
    }
    native::normalize(&mut node)?;
    let fields = node.as_object().context("Mihomo 节点必须是对象")?;
    let kind = text(&node, "type", "")?;
    ensure!(
        matches!(
            kind,
            "vless" | "trojan" | "ss" | "ssr" | "snell" | "wireguard" | "shadowquic"
                | "http" | "socks5" | "vmess" | "hysteria" | "hysteria2" | "tuic" | "anytls"
        ),
        "不支持此代理协议"
    );
    // Preserve the complete Mihomo node so plugin and transport fields reach the sidecar intact.
    if matches!(kind, "ssr" | "snell" | "wireguard" | "shadowquic" | "anytls" | "hysteria")
        || node.get("plugin").is_some() || node.get("plugin-opts").is_some()
        || matches!(text(&node,"network","tcp")?, "ws" | "grpc" | "h2" | "http")
        || kind == "hysteria2" && fields.keys().any(|k| ["obfs","ports","hop-interval","up","down","udp-mtu","handshake-timeout"].contains(&k.as_str()))
        || kind == "socks5" && flag(&node,"tls",false)?
        || matches!(kind, "vless" | "vmess" | "trojan") && flag(&node, "skip-cert-verify", false)?
        || kind == "vless"
            && node
                .get("reality-opts")
                .filter(|v| !v.is_null())
                .map(|r| flag(r, "support-x25519mlkem768", true))
                .transpose()?
                == Some(false)
    {
        native::validate(&node)?;
        return native::stored(&node);
    }
    // Reject unsupported settings instead of silently changing how the proxy connects.
    let common = ["name", "type", "server", "port", "udp", "tfo", "ip-version"];
    let specific: &[&str] = match kind {
        "vless" => &[
            "uuid",
            "tls",
            "flow",
            "network",
            "servername",
            "client-fingerprint",
            "skip-cert-verify",
            "reality-opts",
            "alpn",
            "xhttp-opts",
            "encryption",
            "packet-encoding",
        ],
        "trojan" => &[
            "password",
            "network",
            "tls",
            "sni",
            "client-fingerprint",
            "skip-cert-verify",
            "alpn",
        ],
        "ss" => &["cipher", "password"],
        "vmess" => &[
            "uuid",
            "alterId",
            "cipher",
            "network",
            "tls",
            "servername",
            "client-fingerprint",
            "skip-cert-verify",
            "alpn",
        ],
        "hysteria2" => &["password", "sni", "skip-cert-verify", "alpn"],
        "tuic" => &[
            "uuid",
            "password",
            "sni",
            "skip-cert-verify",
            "alpn",
            "congestion-controller",
            "udp-relay-mode",
        ],
        _ => &[
            "username",
            "password",
            "tls",
            "sni",
            "client-fingerprint",
            "skip-cert-verify",
            "alpn",
        ],
    };
    for key in fields.keys() {
        ensure!(
            common.contains(&key.as_str()) || specific.contains(&key.as_str()),
            "暂不能转换 Mihomo 参数：{key}"
        );
    }
    ensure!(
        text(&node, "ip-version", "dual")? == "dual",
        "暂不支持指定 ip-version"
    );
    ensure!(
        text(&node, "encryption", "none")? == "none",
        "仅支持 encryption: none"
    );
    ensure!(
        text(&node, "packet-encoding", "xudp")? == "xudp",
        "仅支持 packet-encoding: xudp"
    );
    let host = text(&node, "server", "")?;
    ensure!(host_valid(host), "代理地址无效");
    let port = node["port"]
        .as_u64()
        .filter(|p| *p > 0 && *p <= 65535)
        .context("port 必须是 1–65535 的整数")? as u16;
    if kind == "vmess" {
        flag(&node, "tls", false)?;
        for field in [
            "uuid",
            "cipher",
            "network",
            "servername",
            "client-fingerprint",
        ] {
            text(&node, field, "")?;
        }
        flag(&node, "tfo", false)?;
        flag(&node, "udp", true)?;
        ensure!(
            !flag(&node, "skip-cert-verify", false)?,
            "不支持跳过证书验证"
        );
        if let Some(alpn) = node.get("alpn") {
            ensure!(
                alpn.as_array()
                    .is_some_and(|v| v.iter().all(Value::is_string)),
                "alpn 必须是文本数组"
            );
        }
        let link = crate::access::vmess_link(&node)?;
        external_outbound(&link, "check")?;
        return Ok((link, text(&node, "name", "")?.into()));
    }
    let tls = flag(
        &node,
        "tls",
        matches!(kind, "trojan" | "hysteria2" | "tuic"),
    )?;
    let scheme = if kind == "http" && tls { "https" } else { kind };
    let mut url = Url::parse(&format!("{scheme}://{}", address(host, port)))?;
    let user = match kind {
        "vless" => text(&node, "uuid", "")?.to_owned(),
        "trojan" | "hysteria2" => text(&node, "password", "")?.to_owned(),
        "tuic" => text(&node, "uuid", "")?.to_owned(),
        "ss" => URL_SAFE_NO_PAD.encode(format!(
            "{}:{}",
            text(&node, "cipher", "")?,
            text(&node, "password", "")?
        )),
        _ => text(&node, "username", "")?.to_owned(),
    };
    url.set_username(&user)
        .map_err(|_| anyhow::anyhow!("代理账号无效"))?;
    if matches!(kind, "http" | "socks5" | "tuic") && !user.is_empty() {
        url.set_password(Some(text(&node, "password", "")?))
            .map_err(|_| anyhow::anyhow!("代理密码无效"))?;
    }
    let reality = node.get("reality-opts").filter(|v| !v.is_null());
    if kind == "vless" {
        ensure!(tls, "VLESS 落地需要 tls: true");
        url.query_pairs_mut()
            .append_pair("encryption", "none")
            .append_pair(
                "security",
                if reality.is_some() { "reality" } else { "tls" },
            )
            .append_pair("flow", text(&node, "flow", "")?);
    }
    if matches!(kind, "vless" | "trojan") {
        url.query_pairs_mut()
            .append_pair("type", text(&node, "network", "tcp")?);
    }
    if tls {
        url.query_pairs_mut()
            .append_pair("sni", text(&node, native::sni_field(kind), host)?)
            .append_pair(
                "allowInsecure",
                if flag(&node, "skip-cert-verify", false)? {
                    "true"
                } else {
                    "false"
                },
            );
        if !matches!(kind, "hysteria2" | "tuic") {
            url.query_pairs_mut()
                .append_pair("fp", text(&node, "client-fingerprint", "chrome")?);
        }
        if let Some(alpn) = node.get("alpn") {
            let values = alpn
                .as_array()
                .context("alpn 必须是文本数组")?
                .iter()
                .map(|v| v.as_str().context("alpn 必须是文本数组"))
                .collect::<Result<Vec<_>>>()?;
            url.query_pairs_mut().append_pair("alpn", &values.join(","));
        }
    }
    if kind == "tuic" {
        url.query_pairs_mut()
            .append_pair(
                "congestion_control",
                text(&node, "congestion-controller", "bbr")?,
            )
            .append_pair("udp_relay_mode", text(&node, "udp-relay-mode", "native")?);
    }
    if let Some(reality) = reality {
        for key in reality
            .as_object()
            .context("reality-opts 必须是对象")?
            .keys()
        {
            ensure!(
                [
                    "public-key",
                    "short-id",
                    "mldsa65-verify",
                    "spider-x",
                    "support-x25519mlkem768",
                ]
                .contains(&key.as_str()),
                "暂不能转换 reality-opts 参数：{key}"
            );
        }
        flag(reality, "support-x25519mlkem768", true)?;
        url.query_pairs_mut()
            .append_pair("pbk", text(reality, "public-key", "")?)
            .append_pair("sid", text(reality, "short-id", "")?)
            .append_pair("pqv", text(reality, "mldsa65-verify", "")?);
        if reality.get("spider-x").is_some() {
            url.query_pairs_mut().append_pair("spx", text(reality, "spider-x", "")?);
        }
    }
    if let Some(xhttp) = node.get("xhttp-opts") {
        for key in xhttp.as_object().context("xhttp-opts 必须是对象")?.keys() {
            ensure!(
                ["path", "host", "mode", "extra"].contains(&key.as_str()),
                "暂不能转换 xhttp-opts 参数：{key}"
            );
        }
        ensure!(
            text(&node, "network", "tcp")? == "xhttp",
            "xhttp-opts 需要 network: xhttp"
        );
        for (key, default) in [("path", "/"), ("host", ""), ("mode", "auto")] {
            url.query_pairs_mut()
                .append_pair(key, text(xhttp, key, default)?);
        }
        if let Some(extra) = xhttp.get("extra") {
            ensure!(extra.is_object(), "XHTTP extra 必须是对象");
            url.query_pairs_mut()
                .append_pair("extra", &serde_json::to_string(extra)?);
        }
    }
    for key in ["tfo", "udp"] {
        if node.get(key).is_some() {
            if matches!(kind, "hysteria2" | "tuic") {
                ensure!(key == "udp", "QUIC 节点不支持此参数：{key}");
            }
            url.query_pairs_mut().append_pair(
                key,
                if flag(&node, key, false)? {
                    "true"
                } else {
                    "false"
                },
            );
        }
    }
    let name = text(&node, "name", "")?.to_owned();
    url.set_fragment(Some(&name));
    external_outbound(url.as_str(), "check")?;
    Ok((url.into(), name))
}

pub fn mihomo(link: &str, name: &str) -> Result<Value> {
    if let Some(mut node) = native::share_node(link)? {
        node["name"] = json!(name);
        return Ok(node);
    }
    if link.starts_with("mihomo://") {
        let mut node = native::decode(link)?;
        node["name"] = json!(name);
        return Ok(node);
    }
    let out = external_outbound(link, "export")?;
    let q: std::collections::BTreeMap<String, String> = if link.starts_with("vmess://") {
        let value: Value =
            serde_json::from_str(&crate::access::b64(link.trim_start_matches("vmess://"))?)?;
        value["udp"]
            .as_bool()
            .map(|udp| [("udp".into(), udp.to_string())].into_iter().collect())
            .unwrap_or_default()
    } else {
        Url::parse(link)?.query_pairs().into_owned().collect()
    };
    let protocol = out["protocol"].as_str().context("代理协议无效")?;
    if protocol == "tuic" {
        let mut node = out["settings"].clone();
        node["name"] = json!(name);
        return Ok(node);
    }
    let server = if matches!(protocol, "vless" | "vmess") {
        &out["settings"]["vnext"][0]
    } else if protocol == "hysteria" {
        &out["settings"]
    } else {
        &out["settings"]["servers"][0]
    };
    let mut node = json!({"name":name,"type":match protocol {"shadowsocks"=>"ss","socks"=>"socks5","hysteria"=>"hysteria2",other=>other},"server":server["address"],"port":server["port"]});
    match protocol {
        "vless" => {
            node["uuid"] = server["users"][0]["id"].clone();
            if let Some(flow) = server["users"][0].get("flow") { node["flow"] = flow.clone(); }
            node["network"] = out["streamSettings"]["network"].clone();
        }
        "vmess" => {
            node["uuid"] = server["users"][0]["id"].clone();
            node["alterId"] = json!(0);
            node["cipher"] = server["users"][0]["security"].clone();
            node["network"] = json!("tcp");
            node["tls"] = json!(out["streamSettings"]["security"] == "tls");
            node["udp"] = json!(true);
            if let Some(tfo) = out["streamSettings"]["sockopt"].get("tcpFastOpen") {
                node["tfo"] = tfo.clone();
            }
        }
        "hysteria" => {
            node["password"] = out["streamSettings"]["hysteriaSettings"]["auth"].clone();
            node["udp"] = json!(true);
        }
        "shadowsocks" => {
            node["cipher"] = server["method"].clone();
            node["password"] = server["password"].clone();
        }
        "trojan" => {
            node["password"] = server["password"].clone();
        }
        _ => {
            if let Some(user) = server["users"].as_array().and_then(|v| v.first()) {
                node["username"] = user["user"].clone();
                node["password"] = user["pass"].clone();
            }
        }
    }
    let stream = &out["streamSettings"];
    if stream["network"] == "ws" {
        let ws = &stream["wsSettings"];
        crate::access::set_mihomo_ws(&mut node, ws["path"].as_str().unwrap(), ws["host"].as_str().unwrap());
    }
    if matches!(stream["security"].as_str(), Some("tls" | "reality")) {
        if protocol != "hysteria" {
            node["tls"] = json!(true);
        }
        let settings = if stream["security"] == "reality" {
            &stream["realitySettings"]
        } else {
            &stream["tlsSettings"]
        };
        node[native::sni_field(protocol)] = settings["serverName"].clone();
        if let Some(fp) = settings.get("fingerprint") {
            node["client-fingerprint"] = fp.clone();
        }
        if let Some(alpn) = settings.get("alpn") {
            node["alpn"] = alpn.clone();
        }
        node["skip-cert-verify"] = settings
            .get("allowInsecure")
            .cloned()
            .unwrap_or(json!(false));
        if stream["security"] == "reality" {
            node["reality-opts"] = json!({
                "public-key": settings["publicKey"],
                "short-id": settings["shortId"],
                "support-x25519mlkem768": true,
            });
            if let Some(pqv) = settings.get("mldsa65Verify") {
                node["reality-opts"]["mldsa65-verify"] = pqv.clone();
            }
            if q.contains_key("spx") {
                node["reality-opts"]["spider-x"] = settings["spiderX"].clone();
            }
        }
    }
    if let Some(xhttp) = stream.get("xhttpSettings") {
        node["xhttp-opts"] = json!({"path":xhttp["path"],"host":xhttp["host"],"mode":xhttp["mode"]});
    }
    for key in ["tfo", "udp"] {
        if let Some(value) = q.get(key) {
            node[key] = json!(value == "true" || value == "1");
        }
    }
    Ok(node)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clash_aliases_are_normalized_for_yaml_links_and_stored_nodes() {
        let uuid = "00000000-0000-4000-8000-000000000001";
        let node = json!({"name":"alias","type":"trojan","server":"proxy.example","port":443,"password":"test",
            "servername":"cover.example","tls":true,"network":"ws","ws-opts":{"early-data":512}});
        let encoded = format!("mihomo://{}", URL_SAFE_NO_PAD.encode(node.to_string()));
        for input in [node.to_string(), encoded] {
            let (stored, name) = import(&input).unwrap();
            let exported = mihomo(&stored, &name).unwrap();
            assert_eq!(exported["sni"], "cover.example");
            assert_eq!(exported["ws-opts"]["max-early-data"], 512);
            assert!(exported.get("servername").is_none() && exported.get("tls").is_none());
        }
        let mut conflicting = node.clone();
        conflicting["sni"] = json!("other.example");
        assert!(import(&conflicting.to_string()).is_err());
        conflicting = node;
        conflicting["tls"] = json!(false);
        assert!(import(&conflicting.to_string()).is_err());
        for network in ["ws", "tcp"] {
            let input = json!({"name":"v","type":"vless","server":"proxy.example","port":443,"tls":true,"uuid":uuid,
                "sni":"cover.example","network":network,"reality-opts":{"public-key":"public","short-id":"01","spider-x":"/crawl"}});
            let (link, name) = import(&input.to_string()).unwrap();
            let node = mihomo(&link, &name).unwrap();
            assert_eq!(node["servername"], "cover.example");
            assert_eq!(node["reality-opts"]["spider-x"], "/crawl");
            if network == "tcp" {
                assert_eq!(node["reality-opts"]["support-x25519mlkem768"], true);
                let (reimported, _) = import(&node.to_string()).unwrap();
                assert_eq!(reimported, link);
            }
        }
        let mut legacy_reality = json!({"name":"v","type":"vless","server":"proxy.example","port":443,"tls":true,"uuid":uuid,
            "servername":"cover.example","network":"tcp","reality-opts":{"public-key":"public","short-id":"01","support-x25519mlkem768":false}});
        let (legacy_link, _) = import(&legacy_reality.to_string()).unwrap();
        assert!(legacy_link.starts_with("mihomo://"));
        assert_eq!(mihomo(&legacy_link, "v").unwrap()["reality-opts"]["support-x25519mlkem768"], false);
        legacy_reality["reality-opts"]["support-x25519mlkem768"] = json!("invalid");
        assert!(import(&legacy_reality.to_string()).is_err());
        let ws = format!("vless://{uuid}@proxy.example:443?security=tls&type=ws&ed=512&eh=Sec-WebSocket-Protocol");
        let (link, _) = import(&ws).unwrap();
        let ws_opts = &mihomo(&link, "ws").unwrap()["ws-opts"];
        assert_eq!(ws_opts["max-early-data"], 512);
        assert_eq!(ws_opts["early-data-header-name"], "Sec-WebSocket-Protocol");
        assert!(import(&ws.replace("ed=512", "ed=invalid")).is_err());
        let xhttp = format!("vless://{uuid}@proxy.example:443?security=tls&type=xhttp&path=/rpc&extra=%7B%22scMaxEachPostBytes%22%3A1234%7D");
        assert_eq!(external_outbound(&xhttp, "x").unwrap()["streamSettings"]["xhttpSettings"]["extra"]["scMaxEachPostBytes"], 1234);
        assert_eq!(mihomo(&xhttp, "x").unwrap()["xhttp-opts"], json!({"path":"/rpc","host":"","mode":"auto"}));
    }

    #[test]
    fn wireguard_peer_endpoints_and_whole_ss_link_queries() {
        let key = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        let mut wg = json!({"type":"wireguard","ip":"10.0.0.2","private-key":key,
            "peers":[{"server":"peer.example","port":51820,"public-key":key,"allowed-ips":["0.0.0.0/0"]}]});
        assert!(import(&wg.to_string()).is_ok());
        for peers in [json!([]), json!([{}]), json!([{"server":"","port":1}]),
            json!([{"server":"peer.example","port":0}]), json!([{"server":"peer.example","port":65536}])] {
            wg["peers"] = peers;
            assert!(import(&wg.to_string()).is_err());
        }
        let payload = URL_SAFE_NO_PAD.encode("aes-128-gcm:test@proxy.example:8388");
        let link = format!("ss://{payload}?tfo=true&udp=false#whole");
        assert_eq!(import(&link).unwrap().1, "whole");
        let node = mihomo(&link, "whole").unwrap();
        assert_eq!(node["password"], "test");
        assert_eq!(node["udp"], false);
        assert_eq!(external_outbound(&link, "ss").unwrap()["streamSettings"]["sockopt"]["tcpFastOpen"], true);
        assert!(import(&link.replace("udp=false", "udp=invalid")).is_err());
    }

    #[test]
    fn mihomo_vless_import_and_export_preserve_connection_settings() {
        let input = "- {name: landing-a, server: a.example.com, port: 8443, type: vless, uuid: 00000000-0000-4000-8000-000000000001, tls: true, tfo: false, flow: xtls-rprx-vision, skip-cert-verify: false, servername: a.example.com, client-fingerprint: chrome, network: tcp}";
        let (link, name) = import(input).unwrap();
        let node = mihomo(&link, &name).unwrap();
        assert_eq!(node, serde_yaml_ng::from_str::<Value>(input).unwrap()[0]);
        let (again, _) = import(&format!("proxies:\n  - {}", node)).unwrap();
        assert_eq!(
            external_outbound(&again, "x").unwrap(),
            external_outbound(&link, "x").unwrap()
        );
        assert!(import(&format!("{input}\n{input}")).is_err());
        assert!(import(&input.replace("network: tcp", "network: invalid")).is_err());
        assert!(import(&input.replace("tls: true", "tls: true, dialer-proxy: hidden")).is_err());
        assert!(import(&input.replace("port: 8443", "port: 0")).is_err());
        let (self_signed, _) = import(&input.replace("skip-cert-verify: false", "skip-cert-verify: true")).unwrap();
        assert!(self_signed.starts_with("mihomo://"));
        assert_eq!(mihomo(&self_signed, "landing-a").unwrap()["skip-cert-verify"], true);
    }
    #[test]
    fn other_protocols_and_security_flags_round_trip() {
        for input in [
            "{name: ss, type: ss, server: proxy.example, port: 8388, cipher: aes-128-gcm, password: secret, tfo: false}",
            "{name: socks, type: socks5, server: proxy.example, port: 1080, username: user, password: secret}",
            "{name: http, type: http, server: proxy.example, port: 8080, username: user, password: secret}",
            "{name: trojan, type: trojan, server: proxy.example, port: 443, password: secret, skip-cert-verify: false, alpn: [h2]}",
            "{name: vmess, type: vmess, server: proxy.example, port: 443, uuid: 00000000-0000-4000-8000-000000000001, alterId: 0, cipher: auto, tls: true, servername: origin.example, alpn: [h2], tfo: false}",
            "{name: hy2, type: hysteria2, server: proxy.example, port: 443, password: 'secret:@?#', sni: origin.example, alpn: [h3]}",
            "{name: tuic, type: tuic, server: proxy.example, port: 443, uuid: 00000000-0000-4000-8000-000000000001, password: 'secret:@?#', sni: origin.example, alpn: [h3]}",
        ] {
            let (link, name) = import(input).unwrap();
            let node = mihomo(&link, &name).unwrap();
            let (again, _) = import(&node.to_string()).unwrap();
            assert_eq!(
                external_outbound(&again, "x").unwrap(),
                external_outbound(&link, "x").unwrap()
            );
            let mut disabled = node;
            disabled["udp"] = json!(false);
            let (link, _) = import(&disabled.to_string()).unwrap();
            assert_eq!(mihomo(&link, "test").unwrap()["udp"], false);
        }
    }

    #[test]
    fn mihomo_only_protocols_round_trip_without_dropping_fields() {
        let input = "{name: ssr, type: ssr, server: proxy.example, port: 443, cipher: aes-128-cfb, password: secret, obfs: tls1.2_ticket_auth, obfs-param: example.com, protocol: origin, protocol-param: user, udp: true}";
        let (link, name) = import(input).unwrap();
        assert!(link.starts_with("mihomo://"));
        let node = mihomo(&link, &name).unwrap();
        assert_eq!(node["type"], "ssr");
        assert_eq!(node["obfs-param"], "example.com");
        assert_eq!(node["protocol-param"], "user");
    }

    #[test]
    fn wireguard_warp_and_amneziawg_conf_and_uri_import_and_validate_in_mihomo() -> Result<()> {
        let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        let pubkey = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
        let conf = format!(
            "# WARP + AmneziaWG profile\n[Interface]\nPrivateKey = {key}\nAddress = 172.16.0.2/32, 2606:4700:110:8a36::2/128\nDNS = 1.1.1.1, 1.0.0.1\nMTU = 1280\nJc = 4\nJmin = 40\nJmax = 70\nS1 = 15\nS2 = 18\nH1 = 10203040\nH2 = 20304050\nH3 = 30405060\nH4 = 40506070\n\n[Peer]\nPublicKey = {pubkey}\nEndpoint = engage.cloudflareclient.com:2408\nReserved = 12, 34, 56\nPersistentKeepalive = 25\nAllowedIPs = 0.0.0.0/0, ::/0\n"
        );
        let (stored, name) = import(&conf)?;
        assert!(stored.starts_with("mihomo://"));
        assert_eq!(name, "engage.cloudflareclient.com");
        let node = mihomo(&stored, "WARP-AWG")?;
        assert_eq!(node["type"], "wireguard");
        assert_eq!(node["ip"], "172.16.0.2/32");
        assert_eq!(node["ipv6"], "2606:4700:110:8a36::2/128");
        assert_eq!(node["mtu"], 1280);
        assert_eq!(node["reserved"], json!([12, 34, 56]));
        assert_eq!(node["amnezia-wg-option"]["jc"], 4);
        assert_eq!(node["amnezia-wg-option"]["h1"], "10203040");

        let split_conf = format!(
            "[Interface]\nPrivateKey = {key}\nAddress = 10.66.66.2/24\n[Peer]\nPublicKey = {pubkey}\nEndpoint = 162.159.192.1:2408\nAllowedIPs = 10.66.0.0/16\n"
        );
        let (split_stored, _) = import(&split_conf)?;
        let split_node = mihomo(&split_stored, "WG-Split")?;
        assert_eq!(split_node["ip"], "10.66.66.2/24");
        assert_eq!(split_node["peers"][0]["allowed-ips"], json!(["10.66.0.0/16"]));

        let uri = format!(
            "wireguard://{}@162.159.192.1:2408?publickey={}&address=172.16.0.2/32,2606:4700:110::2/128&mtu=1280&reserved=AQID&jc=3&jmin=10&jmax=50#WARP-JP",
            percent_encoding::utf8_percent_encode(&key, percent_encoding::NON_ALPHANUMERIC),
            percent_encoding::utf8_percent_encode(&pubkey, percent_encoding::NON_ALPHANUMERIC),
        );
        let (uri_stored, uri_name) = import(&uri)?;
        assert_eq!(uri_name, "WARP-JP");
        let uri_node = mihomo(&uri_stored, &uri_name)?;
        assert_eq!(uri_node["reserved"], json!([1, 2, 3]));
        assert_eq!(uri_node["amnezia-wg-option"]["jc"], 3);

        assert!(import(&format!("wireguard://{key}@162.159.192.1:2408?publickey={pubkey}")).is_err());
        assert!(import("[Interface]\nPrivateKey = k\nAddress = 10.0.0.2/32\nPostUp = iptables -A FORWARD\n[Peer]\nPublicKey = p\nEndpoint = 162.159.192.1:2408\nAllowedIPs = 0.0.0.0/0\n").is_err());
        assert!(import("[Interface]\nPrivateKey = k\nAddress = 10.0.0.2/32\n[Peer]\nPublicKey = p\nEndpoint = bad host:2408\nAllowedIPs = 0.0.0.0/0\n").is_err());
        assert!(import("[Interface]\nPrivateKey = k\nAddress = 10.0.0.2/32\nUnknownKey = 1\n[Peer]\nPublicKey = p\nEndpoint = 162.159.192.1:2408\nAllowedIPs = 0.0.0.0/0\n").is_err());

        if std::path::Path::new("/usr/local/bin/mihomo").is_file() {
            let dir = tempfile::tempdir()?;
            let cfg = dir.path().join("config.yaml");
            let full = serde_yaml_ng::to_string(&json!({
                "mode": "rule",
                "proxies": [node, split_node, uri_node],
                "rules": ["MATCH,DIRECT"]
            }))?;
            std::fs::write(&cfg, full)?;
            let status = std::process::Command::new("/usr/local/bin/mihomo")
                .args(["-d", dir.path().to_str().unwrap(), "-t", "-f", cfg.to_str().unwrap()])
                .output()?;
            assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
        }
        Ok(())
    }
}

fn parse_wg_reserved(raw: &str) -> Result<Value> {
    let trimmed = raw.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.contains(',') {
        let bytes: Vec<u8> = trimmed
            .split(',')
            .map(|part| part.trim().parse::<u8>().context("WireGuard Reserved 字节须为 0–255"))
            .collect::<Result<_>>()?;
        ensure!(bytes.len() == 3, "WireGuard Reserved 必须包含 3 个字节");
        return Ok(json!(bytes));
    }
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE_NO_PAD};
    let bytes = STANDARD
        .decode(trimmed)
        .or_else(|_| URL_SAFE_NO_PAD.decode(trimmed.trim_end_matches('=')))
        .or_else(|_| STANDARD_NO_PAD.decode(trimmed.trim_end_matches('=')))
        .context("WireGuard Reserved 须为 3 个逗号分隔整数或 Base64")?;
    ensure!(bytes.len() == 3, "WireGuard Reserved 解码后必须为 3 字节");
    Ok(json!(bytes))
}

fn parse_wg_addresses(raw: &str, out: &mut serde_json::Map<String, Value>) -> Result<()> {
    let mut v4 = None;
    let mut v6 = None;
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (addr_str, normalized) = if let Some((ip, prefix)) = part.split_once('/') {
            let ip_trimmed = ip.trim();
            let max = if ip_trimmed.contains(':') { 128u8 } else { 32u8 };
            let len: u8 = prefix.trim().parse().context("WireGuard Address 子网掩码无效")?;
            ensure!(len <= max, "WireGuard Address 子网掩码超出范围");
            (ip_trimmed, format!("{ip_trimmed}/{len}"))
        } else {
            (part, part.to_owned())
        };
        match addr_str.parse::<std::net::IpAddr>().context("WireGuard Address IP 格式无效")? {
            std::net::IpAddr::V4(_) if v4.is_none() => v4 = Some(normalized),
            std::net::IpAddr::V6(_) if v6.is_none() => v6 = Some(normalized),
            _ => {}
        }
    }
    ensure!(v4.is_some() || v6.is_some(), "WireGuard 缺少有效的客户端内网 Address");
    if let Some(ip) = v4 { out.insert("ip".into(), json!(ip)); }
    if let Some(ipv6) = v6 { out.insert("ipv6".into(), json!(ipv6)); }
    Ok(())
}

fn insert_awg_option(awg: &mut serde_json::Map<String, Value>, key: &str, value: &str) -> Result<bool> {
    let k = key.to_ascii_lowercase();
    if matches!(k.as_str(), "jc" | "jmin" | "jmax" | "s1" | "s2" | "s3" | "s4") {
        let num: i64 = value.parse().with_context(|| format!("AmneziaWG {key} 必须是整数"))?;
        ensure!(num >= 0, "AmneziaWG {key} 不能为负数");
        awg.insert(k, json!(num));
        return Ok(true);
    }
    if matches!(k.as_str(), "h1" | "h2" | "h3" | "h4" | "i1" | "i2" | "i3" | "i4" | "i5" | "j1" | "j2" | "j3") {
        ensure!(!value.is_empty() && !value.chars().any(char::is_control), "AmneziaWG {key} 无效");
        awg.insert(k, json!(value));
        return Ok(true);
    }
    Ok(false)
}

fn parse_wireguard_input(input: &str) -> Result<Option<Value>> {
    if input.starts_with("wireguard://") || input.starts_with("wg://") {
        let url = Url::parse(input).context("WireGuard 链接格式无效")?;
        let host = url.host_str().context("WireGuard 链接缺少服务器地址")?.trim_matches(['[', ']']);
        ensure!(host_valid(host), "WireGuard 服务器地址无效");
        let port = url.port().unwrap_or(51820);
        ensure!(port > 0, "WireGuard 端口无效");
        let private_key = percent_decode_str(url.username()).decode_utf8()?.into_owned();
        ensure!(!private_key.is_empty(), "WireGuard 链接缺少私钥");
        let name = percent_decode_str(url.fragment().unwrap_or("")).decode_utf8()?.into_owned();
        let mut node = serde_json::Map::new();
        node.insert("type".into(), json!("wireguard"));
        node.insert("name".into(), json!(if name.is_empty() { host } else { &name }));
        node.insert("server".into(), json!(host));
        node.insert("port".into(), json!(port));
        node.insert("private-key".into(), json!(private_key));
        node.insert("udp".into(), json!(true));
        let mut awg = serde_json::Map::new();
        let mut has_address = false;
        for (raw_k, raw_v) in url.query_pairs() {
            let k = raw_k.to_ascii_lowercase();
            let v = raw_v.trim();
            match k.as_str() {
                "publickey" | "public-key" | "pbk" => { node.insert("public-key".into(), json!(v)); }
                "presharedkey" | "pre-shared-key" | "psk" if !v.is_empty() => { node.insert("pre-shared-key".into(), json!(v)); }
                "address" | "ip" => { parse_wg_addresses(v, &mut node)?; has_address = true; }
                "mtu" if !v.is_empty() => { node.insert("mtu".into(), json!(v.parse::<u16>().context("MTU 无效")?)); }
                "reserved" if !v.is_empty() => { node.insert("reserved".into(), parse_wg_reserved(v)?); }
                "udp" => {
                    ensure!(matches!(v, "true" | "false" | "1" | "0"), "udp 参数无效");
                    node.insert("udp".into(), json!(matches!(v, "true" | "1")));
                }
                "keepalive" | "persistentkeepalive" | "persistent-keepalive" if !v.is_empty() => {
                    node.insert("persistent-keepalive".into(), json!(v.parse::<u16>().context("Keepalive 无效")?));
                }
                "dns" if !v.is_empty() => {
                    let dns: Vec<String> = v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
                    if !dns.is_empty() {
                        node.insert("dns".into(), json!(dns));
                        node.insert("remote-dns-resolve".into(), json!(true));
                    }
                }
                _ => {
                    ensure!(insert_awg_option(&mut awg, &raw_k, v)?, "不支持 WireGuard 链接参数 {raw_k}");
                }
            }
        }
        ensure!(node.get("public-key").and_then(Value::as_str).is_some_and(|s| !s.is_empty()), "WireGuard 链接缺少 publickey");
        ensure!(has_address, "WireGuard 链接缺少客户端内网 address 参数");
        if !awg.is_empty() { node.insert("amnezia-wg-option".into(), Value::Object(awg)); }
        return Ok(Some(Value::Object(node)));
    }

    let has_interface = input.lines().any(|line| {
        let clean = line.split(['#', ';']).next().unwrap_or("").trim();
        clean.eq_ignore_ascii_case("[interface]")
    });
    if !has_interface {
        return Ok(None);
    }

    let mut section = "";
    let mut node = serde_json::Map::new();
    node.insert("type".into(), json!("wireguard"));
    node.insert("udp".into(), json!(true));
    let mut awg = serde_json::Map::new();
    let mut peers: Vec<serde_json::Map<String, Value>> = Vec::new();
    let mut keepalives: Vec<Option<u16>> = Vec::new();
    let mut name_comment = String::new();
    for (idx, raw_line) in input.lines().enumerate() {
        let trimmed = raw_line.trim();
        if idx == 0 && let Some(comment) = trimmed.strip_prefix('#').or_else(|| trimmed.strip_prefix(';')) {
            let candidate = comment.trim();
            if !candidate.is_empty() && candidate.len() <= 80 && !candidate.to_ascii_lowercase().contains("profile") {
                name_comment = candidate.to_owned();
            }
        }
        let clean = trimmed.split(['#', ';']).next().unwrap_or("").trim();
        if clean.is_empty() { continue; }
        if clean.starts_with('[') && clean.ends_with(']') {
            let header = &clean[1..clean.len() - 1].trim().to_ascii_lowercase();
            match header.as_str() {
                "interface" => section = "interface",
                "peer" => {
                    section = "peer";
                    peers.push(serde_json::Map::new());
                    keepalives.push(None);
                }
                other => bail!("不支持的 WireGuard 配置段落 [{other}]"),
            }
            continue;
        }
        let (key, value) = clean.split_once('=').with_context(|| format!("第 {} 行 WireGuard 配置缺少 '='", idx + 1))?;
        let key_trimmed = key.trim();
        let k = key_trimmed.to_ascii_lowercase();
        let v = value.trim();
        match section {
            "interface" => match k.as_str() {
                "privatekey" => { node.insert("private-key".into(), json!(v)); }
                "address" => parse_wg_addresses(v, &mut node)?,
                "mtu" => { node.insert("mtu".into(), json!(v.parse::<u16>().context("WireGuard MTU 无效")?)); }
                "dns" => {
                    let dns: Vec<String> = v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
                    if !dns.is_empty() {
                        node.insert("dns".into(), json!(dns));
                        node.insert("remote-dns-resolve".into(), json!(true));
                    }
                }
                "saveconfig" | "listenport" => {}
                "table" if v.is_empty() || matches!(v.to_ascii_lowercase().as_str(), "auto" | "off") => {}
                "table" | "fwmark" | "postup" | "postdown" | "preup" | "predown" => {
                    bail!("用户态 WireGuard 不支持内核路由表或脚本钩子参数 {key_trimmed}，请移除后再导入");
                }
                _ => {
                    ensure!(insert_awg_option(&mut awg, key_trimmed, v)?, "不支持的 WireGuard Interface 参数 {key_trimmed}");
                }
            },
            "peer" => {
                let peer = peers.last_mut().unwrap();
                match k.as_str() {
                    "publickey" => { peer.insert("public-key".into(), json!(v)); }
                    "presharedkey" if !v.is_empty() => { peer.insert("pre-shared-key".into(), json!(v)); }
                    "endpoint" => {
                        let (host, port) = crate::compiler::target(v).context("WireGuard Peer Endpoint 须为 host:port")?;
                        peer.insert("server".into(), json!(host));
                        peer.insert("port".into(), json!(port));
                    }
                    "allowedips" => {
                        let ips: Vec<String> = v
                            .split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|cidr| {
                                cidr.parse::<ipnet::IpNet>()
                                    .with_context(|| format!("WireGuard AllowedIPs 网段无效：{cidr}"))
                                    .map(|n| n.to_string())
                            })
                            .collect::<Result<_>>()?;
                        if !ips.is_empty() { peer.insert("allowed-ips".into(), json!(ips)); }
                    }
                    "persistentkeepalive" if !v.is_empty() => {
                        let secs: u16 = v.parse().context("PersistentKeepalive 无效")?;
                        if secs > 0 { *keepalives.last_mut().unwrap() = Some(secs); }
                    }
                    "reserved" if !v.is_empty() => { peer.insert("reserved".into(), parse_wg_reserved(v)?); }
                    _ => bail!("不支持的 WireGuard Peer 参数 {key_trimmed}"),
                }
            }
            _ => bail!("第 {} 行位于 [Interface] 或 [Peer] 段落之外", idx + 1),
        }
    }
    ensure!(!peers.is_empty(), "WireGuard 配置缺少 [Peer] 段落");
    ensure!(node.contains_key("ip") || node.contains_key("ipv6"), "WireGuard [Interface] 缺少 Address");
    for (idx, peer) in peers.iter().enumerate() {
        ensure!(
            peer.get("public-key").and_then(Value::as_str).is_some_and(|s| !s.is_empty()),
            "第 {} 个 [Peer] 缺少 PublicKey",
            idx + 1
        );
        ensure!(
            peer.contains_key("server") && peer.contains_key("port"),
            "第 {} 个 [Peer] 缺少 Endpoint",
            idx + 1
        );
        ensure!(
            peer.get("allowed-ips").and_then(Value::as_array).is_some_and(|a| !a.is_empty()),
            "第 {} 个 [Peer] 缺少 AllowedIPs",
            idx + 1
        );
    }
    let distinct_ka: std::collections::BTreeSet<u16> = keepalives.iter().flatten().copied().collect();
    ensure!(
        distinct_ka.len() <= 1 && (peers.len() == 1 || keepalives.iter().all(Option::is_some) || distinct_ka.is_empty()),
        "Mihomo 用户态 WireGuard 多 Peer 需使用一致的 PersistentKeepalive"
    );
    if let Some(&secs) = distinct_ka.iter().next() {
        node.insert("persistent-keepalive".into(), json!(secs));
    }
    let first_server = peers[0].get("server").and_then(Value::as_str).unwrap_or("wireguard").to_owned();
    node.insert("name".into(), json!(if name_comment.is_empty() { first_server } else { name_comment }));
    let default_full_tunnel = peers.len() == 1 && {
        let allowed: std::collections::BTreeSet<&str> = peers[0]["allowed-ips"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let wants_v4 = node.contains_key("ip");
        let wants_v6 = node.contains_key("ipv6");
        allowed.iter().all(|c| matches!(*c, "0.0.0.0/0" | "::/0"))
            && (!wants_v4 || allowed.contains("0.0.0.0/0"))
            && (!wants_v6 || allowed.contains("::/0"))
    };
    if default_full_tunnel {
        for (k, v) in peers.remove(0) {
            if k != "allowed-ips" { node.insert(k, v); }
        }
    } else {
        node.insert("peers".into(), json!(peers));
    }
    if !awg.is_empty() {
        node.insert("amnezia-wg-option".into(), Value::Object(awg));
    }
    Ok(Some(Value::Object(node)))
}

pub fn native_outbound(link: &str, tag: &str) -> Result<Value> {
    let node = native::decode(link)?;
    Ok(json!({"tag":tag,"protocol":"mihomo","settings":node}))
}

pub fn extended_outbound(link: &str, tag: &str) -> Result<Option<Value>> {
    Ok(native::share_node(link)?.map(|node| json!({"tag":tag,"protocol":"mihomo","settings":node})))
}
