//! Client-facing protocols and exports. Internal hops remain managed automatically.
use crate::{
    compiler::{address, domain_valid, host_valid},
    model::*,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE_NO_PAD},
};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use url::Url;

const SS_METHODS: &[&str] = &["2022-blake3-aes-128-gcm", "2022-blake3-aes-256-gcm", "aes-128-gcm", "aes-256-gcm", "chacha20-ietf-poly1305"];

fn decode(s: &str) -> Result<String> {
    Ok(percent_decode_str(s).decode_utf8()?.into_owned())
}
pub(crate) fn b64(s: &str) -> Result<String> {
    let bytes = URL_SAFE_NO_PAD
        .decode(s.trim_end_matches('='))
        .or_else(|_| STANDARD.decode(s))
        .or_else(|_| STANDARD_NO_PAD.decode(s.trim_end_matches('=')))?;
    Ok(String::from_utf8(bytes)?)
}
pub fn external_tls(stream: &mut Value, url: &Url, allow_insecure: bool) -> Result<()> {
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "allowInsecure" | "insecure" => {
                ensure!(
                    matches!(value.as_ref(), "true" | "false" | "1" | "0"),
                    "allowInsecure 参数无效"
                );
                let skip = matches!(value.as_ref(), "true" | "1");
                ensure!(
                    allow_insecure || !skip,
                    "当前 Xray 出站不支持跳过证书验证；如需使用自签证书请改为 Mihomo 节点"
                );
                if skip {
                    stream["tlsSettings"]["allowInsecure"] = json!(true);
                }
            }
            "alpn" => {
                stream["tlsSettings"]["alpn"] = json!(value.split(',').collect::<Vec<_>>());
            }
            "fp" => {
                stream["tlsSettings"]["fingerprint"] = json!(value);
            }
            _ => {}
        }
    }
    Ok(())
}
pub fn external(link: &str, tag: &str) -> Result<Value> {
    if let Some(encoded) = link.strip_prefix("vmess://") {
        let v: Value = serde_json::from_str(&b64(encoded)?)?;
        ensure!(
            v["udp"].is_null() || v["udp"].is_boolean(),
            "VMess udp 参数无效"
        );
        for field in ["net", "type", "scy", "tls", "sni", "fp", "alpn"] {
            ensure!(
                v[field].is_null() || v[field].is_string(),
                "VMess {field} 必须是文本"
            );
        }
        let host = v["add"].as_str().context("VMess 缺少地址")?;
        ensure!(host_valid(host), "VMess 地址无效");
        let port = v["port"]
            .as_u64()
            .or_else(|| v["port"].as_str()?.parse().ok())
            .filter(|p| *p > 0 && *p <= 65535)
            .context("VMess 端口无效")?;
        let uuid = uuid::Uuid::parse_str(v["id"].as_str().unwrap_or_default())?;
        ensure!(
            matches!(v["aid"].as_u64(), Some(0))
                || matches!(v["aid"].as_str(), Some("0"))
                || v["aid"].is_null(),
            "仅支持 VMess AEAD（alterId: 0）"
        );
        ensure!(
            matches!(v["net"].as_str(), None | Some("tcp" | "raw" | "ws")),
            "VMess 支持 TCP 或 TLS + WebSocket 传输"
        );
        ensure!(
            matches!(v["type"].as_str(), None | Some("" | "none")),
            "VMess 不支持此 TCP 伪装"
        );
        let cipher = v["scy"].as_str().unwrap_or("auto");
        ensure!(
            matches!(cipher, "auto" | "aes-128-gcm" | "chacha20-poly1305"),
            "VMess 加密方式无效"
        );
        let tls = v["tls"].as_str().unwrap_or("");
        ensure!(matches!(tls, "" | "none" | "tls"), "VMess TLS 模式无效");
        ensure!(
            matches!(v["allowInsecure"], Value::Null | Value::Bool(false))
                || matches!(v["allowInsecure"].as_str(), Some("false" | "0")),
            "不支持跳过证书验证"
        );
        let mut stream = json!({"network":"tcp","security":if tls == "tls" {"tls"} else {"none"}});
        if v["net"] == "ws" {
            ensure!(tls == "tls", "VMess WebSocket 入站链接需要 TLS");
            for field in ["path", "host"] {
                ensure!(v[field].is_null() || v[field].is_string(), "VMess {field} 必须是文本");
            }
            stream["network"] = json!("ws");
            stream["wsSettings"] = json!({"path":v["path"].as_str().unwrap_or("/"),"host":v["host"].as_str().unwrap_or("")});
        }
        if tls == "tls" {
            stream["tlsSettings"] = json!({"serverName":v["sni"].as_str().filter(|s|!s.is_empty()).unwrap_or(host),"fingerprint":v["fp"].as_str().unwrap_or("chrome")});
            if let Some(alpn) = v["alpn"].as_str().filter(|s| !s.is_empty()) {
                stream["tlsSettings"]["alpn"] = json!(alpn.split(',').collect::<Vec<_>>());
            }
        }
        ensure!(
            v["tfo"].is_null() || v["tfo"].is_boolean(),
            "VMess tfo 参数无效"
        );
        if let Some(tfo) = v["tfo"].as_bool() {
            stream["sockopt"] = json!({"tcpFastOpen":tfo});
        }
        return Ok(
            json!({"tag":tag,"protocol":"vmess","settings":{"vnext":[{"address":host,"port":port,"users":[{"id":uuid,"security":cipher,"alterId":0}]}]},"streamSettings":stream}),
        );
    }
    let mut u = Url::parse(link).context("请输入完整代理链接")?;
    if u.scheme() == "ss" && u.host_str().is_some() && u.username().is_empty() {
        let payload = link
            .trim_start_matches("ss://")
            .split(['?', '#'])
            .next()
            .unwrap_or_default();
        let mut decoded = Url::parse(&format!("ss://{}", b64(payload)?))?;
        decoded.set_query(u.query());
        decoded.set_fragment(u.fragment());
        u = decoded;
    }
    let host = u
        .host_str()
        .context("链接缺少地址")?
        .trim_matches(['[', ']']);
    ensure!(host_valid(host), "代理地址无效");
    let port = u
        .port_or_known_default()
        .or_else(|| matches!(u.scheme(), "hysteria2" | "hy2" | "tuic").then_some(443))
        .context("链接缺少端口")?;
    ensure!(port > 0, "端口必须大于 0");
    let user = decode(u.username())?;
    let pass = decode(u.password().unwrap_or_default())?;
    let q: std::collections::BTreeMap<String, String> = u.query_pairs().into_owned().collect();
    if let Some(value) = q.get("udp") {
        ensure!(
            matches!(value.as_str(), "true" | "false" | "1" | "0"),
            "udp 参数无效"
        );
    }
    let mut result = match u.scheme() {
        "hysteria2" | "hy2" | "tuic" => {
            for key in q.keys() {
                ensure!(
                    ["sni", "fp", "alpn", "insecure", "allowInsecure", "udp"]
                        .contains(&key.as_str())
                        || (u.scheme() == "tuic"
                            && ["congestion_control", "udp_relay_mode"].contains(&key.as_str())),
                    "暂不支持此 QUIC 参数：{key}"
                );
            }
            let sni = q.get("sni").map(String::as_str).unwrap_or(host);
            ensure!(host_valid(sni), "TLS server name 无效");
            let mut stream = json!({"network":"hysteria","security":"tls","tlsSettings":{"serverName":sni,"alpn":["h3"]},"hysteriaSettings":{"version":2,"auth":if u.password().is_some() {format!("{user}:{pass}")} else {user.clone()}}});
            external_tls(&mut stream, &u, true)?;
            if u.scheme() == "tuic" {
                let uuid = uuid::Uuid::parse_str(&user)?;
                ensure!(!pass.is_empty(), "TUIC v5 密码不能为空");
                let congestion = q
                    .get("congestion_control")
                    .map(String::as_str)
                    .unwrap_or("bbr");
                let relay = q
                    .get("udp_relay_mode")
                    .map(String::as_str)
                    .unwrap_or("native");
                ensure!(
                    matches!(congestion, "bbr" | "cubic" | "new_reno")
                        && matches!(relay, "native" | "quic"),
                    "TUIC 参数无效"
                );
                let skip = stream["tlsSettings"]["allowInsecure"].as_bool().unwrap_or(false);
                let mut settings = json!({"type":"tuic","server":host,"port":port,"uuid":uuid,"password":pass,"sni":sni,"alpn":stream["tlsSettings"]["alpn"],"skip-cert-verify":skip,"udp":!matches!(q.get("udp").map(String::as_str),Some("false" | "0")),"congestion-controller":congestion,"udp-relay-mode":relay});
                if let Some(fp) = stream["tlsSettings"].get("fingerprint") {
                    settings["client-fingerprint"] = fp.clone();
                }
                return Ok(
                    json!({"tag":tag,"protocol":"tuic","settings":settings}),
                );
            }
            ensure!(!user.is_empty(), "Hysteria 2 密码不能为空");
            return Ok(json!({"tag":tag,"protocol":"hysteria","settings":{"version":2,"address":host,"port":port},"streamSettings":stream}));
        }
        "http" | "https" | "socks" | "socks5" => {
            let mut server = json!({"address":host,"port":port});
            if !user.is_empty() {
                server["users"] = json!([{"user":user,"pass":pass}]);
            }
            let mut value = json!({"tag":tag,"protocol":if u.scheme().starts_with("http") {"http"} else {"socks"},"settings":{"servers":[server]}});
            if u.scheme() == "https" {
                let sni = q.get("sni").map(String::as_str).unwrap_or(host);
                value["streamSettings"] =
                    json!({"network":"tcp","security":"tls","tlsSettings":{"serverName":sni}});
            }
            value
        }
        "trojan" => {
            ensure!(
                !user.is_empty() && u.password().is_none(),
                "Trojan 链接密码无效"
            );
            let network = q.get("type").map(String::as_str).unwrap_or("tcp");
            ensure!(
                matches!(network, "tcp" | "raw" | "ws"),
                "Trojan 导入支持 TCP 或 WebSocket + TLS"
            );
            ensure!(
                q.get("security").is_none_or(|s| s == "tls"),
                "Trojan 导入需要 TLS"
            );
            let mut stream = json!({"network":"tcp","security":"tls","tlsSettings":{"serverName":q.get("sni").map(String::as_str).unwrap_or(host)}});
            if network == "ws" {
                stream["network"] = json!("ws");
                stream["wsSettings"] = json!({"path":q.get("path").map(String::as_str).unwrap_or("/"),"host":q.get("host").map(String::as_str).unwrap_or("")});
            }
            json!({"tag":tag,"protocol":"trojan","settings":{"servers":[{"address":host,"port":port,"password":user}]},"streamSettings":stream})
        }
        "ss" => {
            ensure!(
                q.iter()
                    .all(|(key, value)| matches!(key.as_str(), "tfo" | "udp")
                        || (key == "type" && value == "tcp")),
                "暂不支持该 Shadowsocks 参数；仅支持 type=tcp、tfo 和 udp"
            );
            let credential = if u.password().is_some() {
                format!("{user}:{pass}")
            } else {
                b64(&user)?
            };
            let (method, password) = credential
                .split_once(':')
                .context("Shadowsocks 链接缺少加密方式和密码")?;
            ensure!(
                SS_METHODS.contains(&method),
                "不支持此 Shadowsocks 加密方式"
            );
            ensure!(!password.is_empty(), "Shadowsocks 密码不能为空");
            json!({"tag":tag,"protocol":"shadowsocks","settings":{"servers":[{"address":host,"port":port,"method":method,"password":password}]}})
        }
        _ => bail!("不支持此代理协议"),
    };
    if result["streamSettings"]["security"] == "tls" {
        external_tls(&mut result["streamSettings"], &u, u.scheme() == "https")?;
    }
    if let Some(value) = q.get("tfo") {
        ensure!(
            matches!(value.as_str(), "true" | "false" | "1" | "0"),
            "tfo 参数无效"
        );
        if result.get("streamSettings").is_none() {
            result["streamSettings"] = json!({});
        }
        result["streamSettings"]["sockopt"] =
            json!({"tcpFastOpen":matches!(value.as_str(), "true" | "1")});
    }
    Ok(result)
}

fn validate_http_transport(transport: &Transport) -> Result<()> {
    ensure!(transport.path.starts_with('/') && transport.path.len() <= 256
        && !transport.path.chars().any(|c| c.is_control() || matches!(c, '?' | '#')),
        "传输路径必须以 / 开头，最长 256 字节，不含查询、片段或控制字符");
    ensure!(transport.host.is_empty() || host_valid(&transport.host), "传输 Host 无效");
    Ok(())
}

pub fn validate_line(line: &Line) -> Result<()> {
    ensure!(
        line.access.host.is_empty() || host_valid(&line.access.host),
        "代理访问地址无效"
    );
    ensure!(line.access.publish_host.is_empty() || host_valid(&line.access.publish_host),
        "公网发布地址必须是域名或 IP，不能包含协议、路径或端口");
    ensure!(line.access.publish_port != Some(0), "公网发布端口必须大于 0");
    for rate in [line.limits.upload_mbps, line.limits.download_mbps] {
        ensure!(
            rate.is_none_or(|r| r.is_finite() && r >= 0.001 && r <= 1_000_000.0),
            "带宽上限须为 0.001–1000000 Mbps；留空表示不限速"
        );
    }
    ensure!(
        line.limits
            .monthly_gib
            .is_none_or(|q| q.is_finite() && q > 0.0 && q <= 1_000_000_000.0),
        "流量额度须为正数 GiB；留空表示不限量"
    );
    let a = &line.access;
    match a.transport.network.as_str() {
        "tcp" => {}
        "xhttp" => {
            ensure!(a.protocol == Protocol::Vless, "XHTTP 传输仅用于 VLESS");
            ensure!(matches!(a.transport.mode.as_str(), "auto" | "packet-up" | "stream-up" | "stream-one"), "XHTTP 模式无效");
            validate_http_transport(&a.transport)?;
        }
        "ws" => {
            ensure!(a.tls_websocket_capable(), "WebSocket 仅支持已启用 TLS 的 VLESS、Trojan 或 VMess");
            validate_http_transport(&a.transport)?;
        }
        _ => bail!("仅支持 TCP / XHTTP / WebSocket 传输"),
    }
    if let Some(r) = &a.reality {
        crate::compiler::target(&r.target)?;
        ensure!(host_valid(&r.server_name), "REALITY SNI 无效");
        if let Some(keys) = &r.credentials {
            let private: [u8; 32] = URL_SAFE_NO_PAD
                .decode(&keys.private_key)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("REALITY 私钥长度无效"))?;
            let public =
                x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(private));
            ensure!(
                URL_SAFE_NO_PAD.encode(public.as_bytes()) == keys.public_key,
                "REALITY 公私钥不匹配"
            );
            ensure!(
                keys.short_id.len() <= 16
                    && keys.short_id.len() % 2 == 0
                    && keys.short_id.bytes().all(|c| c.is_ascii_hexdigit()),
                "REALITY short ID 无效"
            );
        }
    }
    if a.shared_port {
        ensure!(
            a.shared_port_capable() && line.hops.first().is_some_and(|h| h.port == 443),
            "统一 443 入口支持 VLESS、Trojan + TLS 和 VMess + TLS，监听端口必须为 443"
        );
    }
    if !a.fallback.is_empty() {
        ensure!(
            a.protocol == Protocol::Vless
                && a.transport.network == "tcp"
                && matches!(a.tls.mode.as_str(), "auto" | "manual"),
            "网站回落用于 VLESS TCP + TLS；REALITY 自动回落到目标站点"
        );
        if a.fallback != "builtin" {
            let url = Url::parse(&a.fallback)?;
            ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "回落网站需为不含认证、查询和片段的 HTTP/HTTPS 地址"
            );
        }
    }
    match line.access.protocol {
        Protocol::Http | Protocol::Socks => {
            ensure!(
                !line.access.username.is_empty() && !line.access.password.is_empty(),
                "HTTP/SOCKS5 入口需要用户名和密码"
            );
            ensure!(
                line.access.username.len() <= 128 && line.access.password.len() <= 128,
                "用户名和密码最长 128 字节"
            );
        }
        Protocol::Shadowsocks => {
            ensure!(
                SS_METHODS.contains(&line.access.method.as_str()),
                "不支持此 Shadowsocks 加密方式"
            );
            if line.access.method.starts_with("2022-") {
                let size = if line.access.method == "2022-blake3-aes-128-gcm" { 16 } else { 32 };
                ensure!(STANDARD.decode(&line.access.password).is_ok_and(|key| key.len() == size),
                    "此 SS2022 加密方式的密钥须为 {size} 字节的 Base64");
            } else {
                ensure!(!line.access.password.is_empty(), "Shadowsocks 密码不能为空");
            }
        }
        Protocol::Trojan | Protocol::Hysteria2 | Protocol::Tuic => {
            ensure!(!line.access.password.is_empty(), "代理密码不能为空");
            ensure!(
                matches!(line.access.tls.mode.as_str(), "auto" | "manual"),
                "Trojan / Hysteria 2 / TUIC 需要 TLS 证书"
            );
        }
        _ => {}
    }
    let tls = &line.access.tls;
    ensure!(
        matches!(tls.mode.as_str(), "" | "off" | "auto" | "manual"),
        "TLS 模式无效"
    );
    ensure!(
        matches!(tls.challenge.as_str(), "" | "http-01" | "dns-cloudflare"),
        "自动证书验证方式无效"
    );
    if tls.mode == "auto" {
        if let Some(bare) = tls.domain.strip_prefix("*.") {
            ensure!(
                !line.access.shared_port && tls.challenge == "dns-cloudflare" && domain_valid(bare),
                "通配符证书仅支持非统一 443 入口的 Cloudflare DNS-01 模式"
            );
        } else {
            ensure!(domain_valid(&tls.domain), "自动证书需要公网域名");
        }
        if !tls.cert_domain.is_empty() {
            ensure!(tls.challenge == "dns-cloudflare", "自定义证书申请域名仅用于 Cloudflare DNS-01 模式");
            if let Some(bare) = tls.cert_domain.strip_prefix("*.") {
                ensure!(
                    domain_valid(bare)
                        && tls
                            .domain
                            .strip_suffix(&format!(".{bare}"))
                            .is_some_and(crate::compiler::label_valid),
                    "通配符证书域名须匹配当前连接 SNI 的直接父级域名"
                );
            } else {
                ensure!(tls.cert_domain == tls.domain, "非通配符证书域名须与连接域名一致");
            }
        }
    } else if tls.mode == "manual" {
        ensure!(tls.cert_domain.is_empty(), "手动证书无需设置自动申请域名");
        ensure!(tls.domain.is_empty() || host_valid(&tls.domain), "TLS 域名或地址无效");
        crate::website::tls_config(&tls.cert, &tls.key)?;
    }
    Ok(())
}

pub fn fill_credentials(access: &mut Access) {
    if access.protocol == Protocol::Shadowsocks && access.method.is_empty() {
        access.method = "2022-blake3-aes-128-gcm".into();
    }
    if access.username.is_empty() {
        access.username = "chain".into();
    }
    if access.password.is_empty() {
        access.password = if access.protocol == Protocol::Shadowsocks && access.method == "2022-blake3-aes-128-gcm" {
            STANDARD.encode(rand::random::<[u8; 16]>())
        } else if access.protocol == Protocol::Shadowsocks && access.method == "2022-blake3-aes-256-gcm" {
            STANDARD.encode(rand::random::<[u8; 32]>())
        } else {
            secret()[..32].into()
        };
    }
}

pub fn inbound(line: &Line, hop: &Hop, tag: &str) -> Value {
    let a = &line.access;
    let (protocol, settings) = match a.protocol {
        Protocol::Http => (
            "http",
            json!({"accounts":[{"user":a.username,"pass":a.password}]}),
        ),
        Protocol::Socks => (
            "socks",
            json!({"auth":"password","accounts":[{"user":a.username,"pass":a.password}],"udp":true,"ip":"127.0.0.1"}),
        ),
        Protocol::Shadowsocks => (
            "shadowsocks",
            json!({"method":a.method,"password":a.password,"network":"tcp,udp"}),
        ),
        Protocol::Trojan => ("trojan", json!({"clients":[{"password":a.password}]})),
        Protocol::Vmess => ("vmess", json!({"clients":[{"id":hop.uuid,"alterId":0}]})),
        Protocol::Hysteria2 | Protocol::Tuic => (
            "socks",
            json!({"auth":"noauth","udp":true,"ip":"127.0.0.1"}),
        ),
        Protocol::Vless => unreachable!(),
    };
    json!({"tag":tag,"listen":"0.0.0.0","port":hop.port,"protocol":protocol,"settings":settings})
}

pub fn internal_endpoint(line: &Line, node: &Node) -> (String, u16) {
    (
        if !line.access.host.is_empty() {
            line.access.host.clone()
        } else if matches!(line.access.tls.mode.as_str(), "auto" | "manual")
            && !line.access.tls.domain.is_empty()
        {
            line.access.tls.domain.clone()
        } else {
            node.host.clone()
        },
        line.hops[0].port,
    )
}

pub fn public_endpoint(line: &Line, node: &Node) -> (String, u16) {
    let (host, port) = internal_endpoint(line, node);
    (if line.access.publish_host.is_empty() { host } else { line.access.publish_host.clone() },
        line.access.publish_port.unwrap_or(port))
}

pub use public_endpoint as endpoint;

pub(crate) fn append_ws_query(url: &mut Url, transport: &Transport) {
    let mut query = url.query_pairs_mut();
    query.append_pair("path", &transport.path);
    if !transport.host.is_empty() { query.append_pair("host", &transport.host); }
}

pub(crate) fn set_mihomo_ws(node: &mut Value, path: &str, host: &str) {
    node["network"] = json!("ws");
    node["ws-opts"] = json!({"path":path});
    if !host.is_empty() { node["ws-opts"]["headers"] = json!({"Host":host}); }
}

pub fn share(line: &Line, node: &Node, udp: bool) -> Result<String> {
    share_at(line, node, udp, public_endpoint(line, node))
}

pub(crate) fn share_at(line: &Line, node: &Node, udp: bool, (host, port): (String, u16)) -> Result<String> {
    let a = &line.access;
    let sni = a.server_name(node);
    if a.protocol == Protocol::Vmess {
        let mut node = json!({"name":line.name,"server":host,"port":port,"uuid":line.hops[0].uuid,"tls":matches!(a.tls.mode.as_str(),"auto"|"manual"),"servername":sni,"udp":udp});
        if a.transport.network == "ws" { set_mihomo_ws(&mut node, &a.transport.path, &a.transport.host); }
        return vmess_link(&node);
    }
    let scheme = match a.protocol {
        Protocol::Http if matches!(a.tls.mode.as_str(), "auto" | "manual") => "https",
        Protocol::Http => "http",
        Protocol::Socks => "socks5",
        Protocol::Shadowsocks => "ss",
        Protocol::Trojan => "trojan",
        Protocol::Hysteria2 => "hysteria2",
        Protocol::Tuic => "tuic",
        _ => bail!("VLESS 由 REALITY 导出器处理"),
    };
    let mut u = Url::parse(&format!("{scheme}://{}", address(&host, port)))?;
    match a.protocol {
        Protocol::Http | Protocol::Socks => {
            u.set_username(&a.username)
                .map_err(|_| anyhow::anyhow!("代理用户名无效"))?;
            u.set_password(Some(&a.password))
                .map_err(|_| anyhow::anyhow!("代理密码无效"))?;
            if scheme == "https" {
                u.query_pairs_mut().append_pair("sni", sni);
            }
        }
        Protocol::Trojan => {
            u.set_username(&a.password)
                .map_err(|_| anyhow::anyhow!("Trojan 密码无效"))?;
            u.query_pairs_mut().extend_pairs([
                ("security", "tls"),
                ("sni", sni),
                ("type", a.transport.network.as_str()),
            ]);
            if a.transport.network == "ws" { append_ws_query(&mut u, &a.transport); }
        }
        Protocol::Hysteria2 | Protocol::Tuic => {
            u.set_username(if a.protocol == Protocol::Tuic {
                &line.hops[0].uuid
            } else {
                &a.password
            })
            .map_err(|_| anyhow::anyhow!("认证参数无效"))?;
            if a.protocol == Protocol::Tuic {
                u.set_password(Some(&a.password))
                    .map_err(|_| anyhow::anyhow!("密码无效"))?;
                u.query_pairs_mut()
                    .append_pair("congestion_control", "bbr")
                    .append_pair("udp_relay_mode", "native");
            }
            u.query_pairs_mut()
                .append_pair("sni", sni)
                .append_pair("alpn", "h3")
                .append_pair("insecure", "0");
        }
        Protocol::Shadowsocks => {
            u.set_username(&URL_SAFE_NO_PAD.encode(format!("{}:{}", a.method, a.password)))
                .map_err(|_| anyhow::anyhow!("Shadowsocks 凭据无效"))?;
        }
        _ => {}
    }
    if !udp && a.protocol != Protocol::Http {
        u.query_pairs_mut().append_pair("udp", "false");
    }
    u.set_fragment(Some(&line.name));
    Ok(u.to_string())
}

pub fn vmess_link(node: &Value) -> Result<String> {
    let mut v = json!({"v":"2","ps":node["name"],"add":node["server"],"port":node["port"],"id":node["uuid"],"aid":node.get("alterId").cloned().unwrap_or(json!(0)),"scy":node["cipher"].as_str().unwrap_or("auto"),"net":node["network"].as_str().unwrap_or("tcp"),"type":"none","tls":if node["tls"] == true {"tls"} else {""},"sni":node["servername"].as_str().unwrap_or(""),"fp":node["client-fingerprint"].as_str().unwrap_or("chrome"),"alpn":node["alpn"].as_array().map(|v|v.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")).unwrap_or_default(),"tfo":node.get("tfo"),"udp":node.get("udp"),"allowInsecure":node.get("skip-cert-verify")});
    if v["net"] == "ws" {
        v["path"] = json!(node["ws-opts"]["path"].as_str().unwrap_or("/"));
        v["host"] = json!(node["ws-opts"]["headers"]["Host"].as_str().unwrap_or(""));
    }
    Ok(format!(
        "vmess://{}",
        STANDARD.encode(serde_json::to_vec(&v)?)
    ))
}

pub fn mihomo_node(line: &Line, doc: &Document) -> Result<Value> {
    let entry = line.hops.first().context("线路没有入口")?;
    let node = doc
        .nodes
        .iter()
        .find(|n| n.id == entry.node_id)
        .context("入口不存在")?;
    let (host, port) = public_endpoint(line, node);
    let a = &line.access;
    let sni = a.server_name(node);
    let mut v = json!({"name":line.name,"server":host,"port":port});
    match a.protocol {
        Protocol::Vless => {
            v["type"] = json!("vless");
            v["uuid"] = json!(line.hops[0].uuid);
            if a.transport.network == "tcp" {
                v["flow"] = json!("xtls-rprx-vision");
            }
            v["tls"] = json!(true);
            v["udp"] = json!(true);
            v["network"] = json!(a.transport.network);
            v["packet-encoding"] = json!("xudp");
            if a.transport.network == "xhttp" {
                v["xhttp-opts"] = json!({"path":a.transport.path,"host":a.transport.host,"mode":a.transport.mode});
            }
            v["client-fingerprint"] = json!("chrome");
            v["servername"] = json!(sni);
            if !matches!(a.tls.mode.as_str(), "auto" | "manual") {
                let (_, public_key, short_id) = a.reality_credentials(node);
                v["reality-opts"] = json!({
                    "public-key": public_key,
                    "short-id": short_id,
                    "support-x25519mlkem768": true,
                });
            }
        }
        Protocol::Http | Protocol::Socks => {
            v["type"] = json!(if a.protocol == Protocol::Http {
                "http"
            } else {
                "socks5"
            });
            v["username"] = json!(a.username);
            v["password"] = json!(a.password);
            if a.protocol == Protocol::Socks {
                v["udp"] = json!(true);
            }
            if matches!(a.tls.mode.as_str(), "auto" | "manual") {
                v["tls"] = json!(true);
                v["sni"] = json!(sni);
            }
        }
        Protocol::Shadowsocks => {
            v["type"] = json!("ss");
            v["cipher"] = json!(a.method);
            v["password"] = json!(a.password);
            v["udp"] = json!(true);
        }
        Protocol::Trojan => {
            v["type"] = json!("trojan");
            v["password"] = json!(a.password);
            v["sni"] = json!(sni);
            v["udp"] = json!(true);
        }
        Protocol::Vmess => {
            v["type"] = json!("vmess");
            v["uuid"] = json!(line.hops[0].uuid);
            v["alterId"] = json!(0);
            v["cipher"] = json!("auto");
            v["network"] = json!("tcp");
            v["udp"] = json!(true);
            v["tls"] = json!(matches!(a.tls.mode.as_str(), "auto" | "manual"));
            if v["tls"] == true {
                v["servername"] = json!(sni);
            }
        }
        Protocol::Hysteria2 | Protocol::Tuic => {
            v["type"] = json!(if a.protocol == Protocol::Tuic {
                "tuic"
            } else {
                "hysteria2"
            });
            v["password"] = json!(a.password);
            v["sni"] = json!(sni);
            v["alpn"] = json!(["h3"]);
            v["skip-cert-verify"] = json!(false);
            v["udp"] = json!(true);
            if a.protocol == Protocol::Tuic {
                v["uuid"] = json!(line.hops[0].uuid);
                v["congestion-controller"] = json!("bbr");
                v["udp-relay-mode"] = json!("native");
            }
        }
    }
    if a.transport.network == "ws" { set_mihomo_ws(&mut v, &a.transport.path, &a.transport.host); }
    if v.get("udp").is_some() {
        v["udp"] = json!(crate::compiler::udp_supported(line, doc)?);
    }
    Ok(v)
}
#[derive(Clone, Copy, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubscriptionFormat { #[default] Mihomo, Uri, Singbox }

impl SubscriptionFormat {
    pub fn for_ua(ua: &str) -> Self {
        Self::detect_ua(ua).unwrap_or_default()
    }

    pub fn detect_ua(ua: &str) -> Option<Self> {
        if ua.contains("mihomo") || ua.contains("clash") { return Some(Self::Mihomo); }
        if ["shadowrocket", "v2ray", "streisand", "nekobox", "loon"].iter().any(|s| ua.contains(s)) {
            return Some(Self::Uri);
        }
        if ua.contains("sing-box") || ua.split(|c: char| !c.is_ascii_alphanumeric()).any(|p| matches!(p, "sfi" | "sfa")) {
            return Some(Self::Singbox);
        }
        ["stash", "quantumult", "surge", "nekoray", "hiddify", "karing", "surfboard",
         "verge", "nyanpasu", "passwall", "nikki", "curl/", "wget/", "go-http-client"]
            .iter().any(|s| ua.contains(s)).then_some(Self::Mihomo)
    }

    pub fn render(self, lines: &[&Line], doc: &Document) -> Result<(&'static str, &'static str, String)> {
        self.render_mixed(lines, &[], doc)
    }

    pub fn render_mixed(self, lines: &[&Line], externals: &[External], doc: &Document) -> Result<(&'static str, &'static str, String)> {
        ensure!(!lines.is_empty() || !externals.is_empty(), "没有已应用且启用的代理线路或外部代理");
        let mut names: std::collections::BTreeSet<String> =
            ["代理选择", "自动选择", "DIRECT", "REJECT", "REJECT-DROP", "PASS", "PASS-RULE", "COMPATIBLE", "GLOBAL"].map(String::from).into();
        let mut unique_name = |name: &str, id: &str| {
            let mut name = name.to_owned();
            while !names.insert(name.clone()) { name = format!("{name} · {id}"); }
            name
        };
        if matches!(self, Self::Uri) {
            let mut links = Vec::with_capacity(lines.len() + externals.len());
            for line in lines {
                let name = unique_name(&line.name, &line.id);
                ensure!(line.access.protocol != Protocol::Socks || !matches!(line.access.tls.mode.as_str(), "auto" | "manual"),
                    "节点 {name} 的 SOCKS5 TLS 无法无损导出为标准分享链接，请使用 Mihomo 订阅");
                links.push(crate::external::subscription_uri(&crate::compiler::share(line, doc)?, &name)?);
            }
            for ext in externals {
                links.push(crate::external::subscription_uri(&ext.url, &unique_name(&ext.name, &ext.id))?);
            }
            return Ok(("text/plain; charset=utf-8", "attachment; filename=chain-panel.txt", STANDARD.encode(links.join("\n"))));
        }
        let mut proxies = Vec::with_capacity(lines.len() + externals.len());
        for line in lines {
            let mut node = mihomo_node(line, doc)?;
            node["name"] = json!(unique_name(&line.name, &line.id));
            proxies.push(node);
        }
        for ext in externals {
            proxies.push(crate::external::mihomo(&ext.url, &unique_name(&ext.name, &ext.id))?);
        }
        if matches!(self, Self::Singbox) {
            let outbounds = proxies.iter().map(singbox_node).collect::<Result<Vec<_>>>()?;
            return Ok(("application/json", "attachment; filename=chain-panel.json", serde_json::to_string(&json!({"outbounds":outbounds}))?));
        }
        Ok(("application/yaml; charset=utf-8", "attachment; filename=chain-panel.yaml", mihomo_profile(proxies)?))
    }
}

fn singbox_node(node: &Value) -> Result<Value> {
    let unsupported = || format!("Sing-box 订阅暂不支持节点 {} 的协议或传输参数，请使用 Mihomo 订阅", node["name"]);
    let kind = node["type"].as_str().unwrap_or("");
    let outbound_type = match kind {
        "ss" => "shadowsocks",
        "socks5" => "socks",
        "vless" | "vmess" | "trojan" | "http" | "tuic" | "hysteria2" => kind,
        _ => bail!("{}（协议 {kind}）", unsupported()),
    };
    let v2ray = matches!(kind, "vless" | "vmess");
    let ws = (v2ray || kind == "trojan") && node["network"] == "ws";
    if v2ray && node["network"] != "tcp" && !ws {
        bail!("{}（network: {}）", unsupported(), node["network"].to_string().to_uppercase());
    }
    let quic = matches!(kind, "tuic" | "hysteria2");
    let tls_enabled = node["tls"] == true || kind == "trojan" || quic;
    let mut out = json!({"tag":node["name"], "type":outbound_type, "server":node["server"], "server_port":node["port"]});
    if ws { out["transport"] = json!({"type":"ws","path":"/"}); }
    let mut tls = json!({"enabled":true});
    if kind == "tuic" {
        ensure!(node["uuid"].is_string() && node["password"].is_string(), "{}（需要 TUIC v5 凭据）", unsupported());
    }
    for (key, value) in node.as_object().context("Mihomo 节点必须是对象")? {
        match (kind, key.as_str()) {
            (_, "type" | "name" | "server" | "port") => {}
            (_, "udp") if value.is_boolean() && (kind != "http" || value == false) => {
                if value == false && kind != "http" { out["network"] = json!("tcp"); }
            }
            (_, "tfo") if value.is_boolean() => out["tcp_fast_open"] = value.clone(),
            (_, "network") if ws => {}
            (_, "ws-opts") if ws => {
                let opts = value.as_object().with_context(|| format!("{}（ws-opts）", unsupported()))?;
                for (field, v) in opts {
                    match field.as_str() {
                        "path" if v.is_string() => out["transport"]["path"] = v.clone(),
                        "headers" if v.as_object().is_some_and(|h| h.iter().all(|(k, v)| k == "Host" && v.is_string())) =>
                            out["transport"]["headers"] = v.clone(),
                        _ => bail!("{}（ws-opts.{field}）", unsupported()),
                    }
                }
            }
            ("vless" | "vmess", "network") => {}
            ("trojan", "network") if matches!(value.as_str(), Some("" | "tcp")) => {}
            ("http" | "vmess" | "vless", "tls") if value.is_boolean() => {}
            ("socks5", "tls") if value == false => {}
            ("trojan", "tls") if value == true => {}
            ("vless" | "vmess" | "tuic", "uuid") | ("http" | "socks5", "username")
                | ("http" | "socks5" | "ss" | "trojan" | "tuic" | "hysteria2", "password") if value.is_string() => out[key] = value.clone(),
            ("vless", "flow") if matches!(value.as_str(), Some("" | "xtls-rprx-vision")) => out[key] = value.clone(),
            ("vless", "encryption") if value == "none" => {}
            ("vless", "packet-encoding") if value == "" => out["packet_encoding"] = json!("xudp"),
            ("vmess", "packet-encoding") if value == "" => {}
            ("vless" | "vmess", "packet-encoding") if matches!(value.as_str(), Some("xudp" | "packetaddr")) =>
                out["packet_encoding"] = value.clone(),
            ("vmess", "alterId") if value.as_u64().is_some() => out["alter_id"] = value.clone(),
            ("vmess", "cipher") if matches!(value.as_str(), Some("auto" | "none" | "zero" | "aes-128-gcm" | "aes-128-ctr" | "chacha20-poly1305")) =>
                out["security"] = value.clone(),
            ("ss", "cipher") if value.as_str().is_some_and(|method| SS_METHODS.contains(&method) || matches!(method,
                "2022-blake3-chacha20-poly1305" | "none" | "aes-192-gcm" | "xchacha20-ietf-poly1305" |
                "aes-128-ctr" | "aes-192-ctr" | "aes-256-ctr" | "aes-128-cfb" | "aes-192-cfb" | "aes-256-cfb" |
                "rc4-md5" | "chacha20-ietf" | "xchacha20")) => out["method"] = value.clone(),
            (_, "servername") if tls_enabled && v2ray && value.is_string() => tls["server_name"] = value.clone(),
            (_, "sni") if tls_enabled && !v2ray && value.is_string() => tls["server_name"] = value.clone(),
            (_, "alpn") if tls_enabled && value.as_array().is_some_and(|a| a.iter().all(Value::is_string)) => tls["alpn"] = value.clone(),
            (_, "skip-cert-verify") if tls_enabled && value.is_boolean() => tls["insecure"] = value.clone(),
            (_, "client-fingerprint") if value == "" => {}
            (_, "client-fingerprint") if tls_enabled && !quic && matches!(value.as_str(),
                Some("chrome" | "firefox" | "edge" | "safari" | "360" | "qq" | "ios" | "android" | "random" | "randomized")) =>
                tls["utls"] = json!({"enabled":true,"fingerprint":value}),
            ("vless", "reality-opts") if tls_enabled => {
                let opts = value.as_object().filter(|r| r.get("public-key").is_some_and(Value::is_string))
                    .with_context(|| format!("{}（reality-opts.public-key）", unsupported()))?;
                let mut reality = json!({"enabled":true,"public_key":opts["public-key"]});
                for (field, v) in opts {
                    match field.as_str() {
                        "public-key" => {}
                        "short-id" if v.is_string() => reality["short_id"] = v.clone(),
                        "support-x25519mlkem768" if v.is_boolean() => {}
                        "spider-x" if v.is_string() => {}
                        "mldsa65-verify" if v == "" => {}
                        _ => bail!("{}（reality-opts.{field}）", unsupported()),
                    }
                }
                if node.get("client-fingerprint").is_none_or(|fp| fp == "") { tls["utls"] = json!({"enabled":true,"fingerprint":"chrome"}); }
                tls["reality"] = reality;
            }
            ("tuic", "congestion-controller") if matches!(value.as_str(), Some("bbr" | "cubic" | "new_reno")) =>
                out["congestion_control"] = value.clone(),
            ("tuic", "udp-relay-mode") if matches!(value.as_str(), Some("native" | "quic")) => out["udp_relay_mode"] = value.clone(),
            ("hysteria2", "obfs") if value == "salamander" && node["obfs-password"].as_str().is_some_and(|s| !s.is_empty()) =>
                out["obfs"] = json!({"type":value,"password":node["obfs-password"]}),
            ("hysteria2", "obfs-password") if node["obfs"] == "salamander" => {}
            _ => bail!("{}（字段 {key}）", unsupported()),
        }
    }
    if tls_enabled { out["tls"] = tls; }
    Ok(out)
}

pub fn mihomo(lines: &[Line], doc: &Document) -> Result<String> {
    let enabled = lines.iter().filter(|line| line.enabled).collect::<Vec<_>>();
    Ok(SubscriptionFormat::Mihomo.render(&enabled, doc)?.2)
}

fn mihomo_profile(proxies: Vec<Value>) -> Result<String> {
    let choices: Vec<_> = proxies.iter().map(|p| p["name"].clone()).collect();
    let mut groups = vec![json!({"name":"代理选择","type":"select","proxies":choices})];
    if choices.len() > 1 {
        groups[0]["proxies"].as_array_mut().unwrap().push(json!("自动选择"));
        groups.push(json!({"name":"自动选择","type":"url-test","proxies":choices,
            "url":"https://www.gstatic.com/generate_204","interval":300}));
    }
    let rules = vec![
        "DOMAIN-SUFFIX,localhost,DIRECT",
        "DOMAIN-SUFFIX,local,DIRECT",
        "DOMAIN-SUFFIX,lan,DIRECT",
        "IP-CIDR,127.0.0.0/8,DIRECT,no-resolve",
        "IP-CIDR,10.0.0.0/8,DIRECT,no-resolve",
        "IP-CIDR,100.64.0.0/10,DIRECT,no-resolve",
        "IP-CIDR,169.254.0.0/16,DIRECT,no-resolve",
        "IP-CIDR,172.16.0.0/12,DIRECT,no-resolve",
        "IP-CIDR,192.168.0.0/16,DIRECT,no-resolve",
        "IP-CIDR6,::1/128,DIRECT,no-resolve",
        "IP-CIDR6,fc00::/7,DIRECT,no-resolve",
        "IP-CIDR6,fe80::/10,DIRECT,no-resolve",
        "MATCH,代理选择",
    ];
    Ok(serde_yaml_ng::to_string(&json!({
        "mixed-port": 7890,
        "allow-lan": false,
        "mode": "rule",
        "log-level": "info",
        "unified-delay": true,
        "tcp-concurrent": true,
        "keep-alive-interval": 30,
        "proxies": proxies,
        "proxy-groups": groups,
        "rules": rules
    }))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn singbox_rejects_unmapped_fields_and_preserves_supported_options() -> Result<()> {
        let fixtures: Vec<Value> = serde_json::from_str(include_str!("external/fixtures.json"))?;
        for node in fixtures {
            if node["network"] == "ws" {
                let transport = singbox_node(&node)?["transport"].clone();
                assert_eq!(transport, json!({"type":"ws","path":node["ws-opts"]["path"],"headers":node["ws-opts"]["headers"]}));
                for key in ["early-data", "max-early-data", "early-data-header-name"] {
                    let mut other = node.clone();
                    other["ws-opts"][key] = json!(512);
                    assert!(singbox_node(&other).unwrap_err().to_string().contains(key));
                }
                let mut other = node.clone();
                other["ws-opts"]["headers"]["X-Other"] = json!("test");
                assert!(singbox_node(&other).unwrap_err().to_string().contains("headers"));
                continue;
            }
            let err = singbox_node(&node).unwrap_err().to_string();
            assert!(err.contains(node["name"].as_str().unwrap()) && err.contains("请使用 Mihomo 订阅"));
        }

        let hy2 = json!({"type":"hysteria2","name":"hy2","server":"proxy.example","port":443,"password":"secret",
            "sni":"cover.example","skip-cert-verify":true,"udp":false,"alpn":["h3"],"obfs":"salamander","obfs-password":"obfs-secret"});
        assert_eq!(singbox_node(&hy2)?, json!({"type":"hysteria2","tag":"hy2","server":"proxy.example","server_port":443,
            "password":"secret","network":"tcp","tls":{"enabled":true,"server_name":"cover.example","insecure":true,"alpn":["h3"]},
            "obfs":{"type":"salamander","password":"obfs-secret"}}));
        for (field, value) in [("ports", json!("443,8443")), ("obfs", json!("other")), ("obfs-password", json!(""))] {
            let mut unsupported = hy2.clone();
            unsupported[field] = value;
            assert!(singbox_node(&unsupported).is_err(), "{field}");
        }
        let mut tcp = json!({"type":"vless","name":"tcp","server":"proxy.example","port":443,"uuid":id(),
            "network":"tcp","tls":true,"tfo":true,"client-fingerprint":"firefox","reality-opts":{"public-key":"public","short-id":"01"}});
        let converted = singbox_node(&tcp)?;
        assert_eq!(converted["tcp_fast_open"], true);
        assert_eq!(converted["tls"]["utls"]["fingerprint"], "firefox");
        assert_eq!(converted["tls"]["reality"]["short_id"], "01");
        for field in ["ws-opts","grpc-opts","h2-opts","http-opts","xhttp-opts","plugin","other"] {
            let mut unsupported = tcp.clone();
            unsupported[field] = json!({});
            assert!(singbox_node(&unsupported).unwrap_err().to_string().contains(field));
        }
        tcp["reality-opts"]["spider-x"] = json!("/path");
        tcp["reality-opts"]["support-x25519mlkem768"] = json!(false);
        assert!(singbox_node(&tcp).is_ok());
        tcp["reality-opts"]["mldsa65-verify"] = json!("pqv-key");
        assert!(singbox_node(&tcp).unwrap_err().to_string().contains("reality-opts.mldsa65-verify"));
        Ok(())
    }

    #[test]
    fn shadowsocks_custom_credentials_round_trip_and_validate() {
        let node = Node { id: "node".into(), name: "node".into(), host: "proxy.example".into(),
            reality: Reality::new("example.com:443".into(), "example.com".into()),
            token_hash: String::new(), seen: 0, report: Report::default(), desired: None };
        for method in SS_METHODS {
            let password = match *method {
                "2022-blake3-aes-128-gcm" => STANDARD.encode([1u8; 16]),
                "2022-blake3-aes-256-gcm" => STANDARD.encode([2u8; 32]),
                _ => " original :密码@/?# ".into(),
            };
            let mut line: Line = serde_json::from_value(json!({"id":"line", "name":"SS", "kind":"vless",
                "hops":[{"node_id":"node", "port":8388, "uuid":id()}],
                "access":{"protocol":"shadowsocks", "method":method, "password":password}})).unwrap();
            fill_credentials(&mut line.access);
            validate_line(&line).unwrap();
            assert_eq!(line.access.password, password);
            assert_eq!(line.access.method, *method);
            let inbound = inbound(&line, &line.hops[0], "test");
            assert_eq!(inbound["settings"]["password"], password);
            assert_eq!(inbound["settings"]["method"], *method);
            let outbound = external(&share(&line, &node, true).unwrap(), "test").unwrap();
            assert_eq!(outbound["settings"]["servers"][0]["password"], password);
            assert_eq!(outbound["settings"]["servers"][0]["method"], *method);
            line.access.password.clear();
            assert!(validate_line(&line).is_err());
            fill_credentials(&mut line.access);
            validate_line(&line).unwrap();
            if method.starts_with("2022-") {
                for invalid in ["not-base64".into(), STANDARD.encode([3u8; 24])] {
                    line.access.password = invalid;
                    assert!(validate_line(&line).is_err());
                }
            }
            line.access.method = "unknown".into();
            assert!(validate_line(&line).is_err());
        }
        let mut access = Access { protocol: Protocol::Shadowsocks, ..Default::default() };
        fill_credentials(&mut access);
        assert_eq!(access.method, "2022-blake3-aes-128-gcm");
        assert_eq!(STANDARD.decode(access.password).unwrap().len(), 16);
    }

    #[test]
    fn vmess_and_quic_validate_credentials_and_transport() {
        let uuid = id();
        let node = json!({"name":"test","server":"proxy.example","port":443,"uuid":uuid,"tls":true,"servername":"origin.example"});
        let link = vmess_link(&node).unwrap();
        let out = external(&link, "test").unwrap();
        assert_eq!(out["protocol"], "vmess");
        assert_eq!(out["streamSettings"]["security"], "tls");
        for (key, value) in [
            ("aid", json!(1)),
            ("net", json!("kcp")),
            ("tls", json!(true)),
            ("allowInsecure", json!(1)),
            ("allowInsecure", json!(true)),
            ("port", json!(65536)),
        ] {
            let mut data: Value =
                serde_json::from_str(&b64(link.strip_prefix("vmess://").unwrap()).unwrap())
                    .unwrap();
            data[key] = value;
            assert!(
                external(
                    &format!("vmess://{}", STANDARD.encode(data.to_string())),
                    "test"
                )
                .is_err(),
                "{key}"
            );
        }
        for scheme in ["hy2", "hysteria2", "tuic"] {
            let auth = if scheme == "tuic" {
                format!("{uuid}:password")
            } else {
                "password".into()
            };
            let link = format!("{scheme}://{auth}@proxy.example:443?sni=origin.example");
            assert!(external(&link, "test").is_ok());
            assert_eq!(crate::external::mihomo(&format!("{link}&insecure=1"), "test").unwrap()["skip-cert-verify"], true);
            assert!(external(&format!("{link}&insecure=invalid"), "test").is_err());
            assert!(external(&format!("{link}&obfs=unknown"), "test").is_err());
        }
    }
    #[test]
    fn supported_external_protocols_parse_and_plugins_are_rejected() {
        assert_eq!(
            external("socks5://user:pass@proxy.example.com:1080", "a").unwrap()["protocol"],
            "socks"
        );
        assert_eq!(
            external("https://user:pass@proxy.example.com:443", "a").unwrap()["streamSettings"]["security"],
            "tls"
        );
        assert_eq!(
            external(
                "trojan://secret@proxy.example.com:443?sni=origin.example.com",
                "a"
            )
            .unwrap()["protocol"],
            "trojan"
        );
        let auth = URL_SAFE_NO_PAD.encode("aes-128-gcm:secret");
        assert!(external(&format!("ss://{auth}@proxy.example.com:8388"), "a").is_ok());
        assert!(external(&format!("ss://{auth}@proxy.example.com:8388?type=tcp"), "a").is_ok());
        assert!(external(&format!("ss://{auth}@proxy.example.com:8388?plugin=x"), "a").is_err());
    }

    #[test]
    fn ss_2022_multi_user_credentials_with_tcp_type_parse() {
        let credentials = format!("2022-blake3-aes-256-gcm:{}:{}", STANDARD.encode([1u8; 32]), STANDARD.encode([2u8; 32]));
        let link = format!("ss://{}@proxy.example:33688?type=tcp#HK", STANDARD.encode(&credentials));
        let out = external(&link, "test").unwrap();
        assert_eq!(out["protocol"], "shadowsocks");
        assert_eq!(out["settings"]["servers"][0]["address"], "proxy.example");
        assert_eq!(out["settings"]["servers"][0]["port"], 33688);
    }
}
