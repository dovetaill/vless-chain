//! TLS certificate lifecycle, ACME HTTP-01 challenges, and VLESS fallback HTTP handlers.
use crate::{
    gateway::{Lane, Spec},
    model::{Protocol, Tls},
    runtime::atomic_write,
};
use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
    service::TowerToHyperService,
};
use std::{
    collections::BTreeMap,
    io::BufReader,
    path::{Path, PathBuf},
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    task::{JoinHandle, JoinSet},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

fn certified(cert: &str, key: &str) -> Result<rustls::sign::CertifiedKey> {
    let certs = rustls_pemfile::certs(&mut BufReader::new(cert.as_bytes()))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    ensure!(!certs.is_empty(), "证书 PEM 无有效证书");
    let key = rustls_pemfile::private_key(&mut BufReader::new(key.as_bytes()))?
        .context("私钥 PEM 无效")?;
    let signer = rustls::crypto::ring::sign::any_supported_type(&key)?;
    let result = rustls::sign::CertifiedKey::new(certs, signer);
    result.keys_match().context("证书和私钥不匹配")?;
    Ok(result)
}

pub fn tls_config(cert: &str, key: &str) -> Result<Arc<rustls::ServerConfig>> {
    let cert = certified(cert, key)?;
    let mut cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(cert)));
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

pub fn tls_cert_domain(tls: &Tls) -> &str {
    if tls.cert_domain.is_empty() {
        &tls.domain
    } else {
        &tls.cert_domain
    }
}

pub fn acme_storage_name(cert_domain: &str) -> String {
    if let Some(bare) = cert_domain.strip_prefix("*.") {
        format!("wildcard.{bare}")
    } else {
        cert_domain.to_owned()
    }
}

fn certificate(tls: &Tls, dir: &Path) -> Result<(String, String)> {
    if tls.mode == "auto" {
        let storage = acme_storage_name(tls_cert_domain(tls));
        let live = crate::acme::paths(&dir.join("acme/config"), &storage);
        Ok((
            std::fs::read_to_string(live.join("fullchain.pem"))?,
            std::fs::read_to_string(live.join("privkey.pem"))?,
        ))
    } else {
        Ok((tls.cert.clone(), tls.key.clone()))
    }
}

pub fn load_tls(tls: &Tls, dir: &Path) -> Result<Arc<rustls::ServerConfig>> {
    let (cert, key) = certificate(tls, dir)?;
    let mut config = tls_config(&cert, &key)?;
    // The gateway forwards decrypted proxy bytes straight to the core.
    Arc::make_mut(&mut config).alpn_protocols.retain(|p| p == b"http/1.1");
    Ok(config)
}

pub fn certificate_expiry(specs: &[Spec], dir: &Path) -> serde_json::Value {
    let mut result = BTreeMap::new();
    for spec in specs.iter().filter(|s| matches!(s.tls.mode.as_str(), "auto" | "manual")) {
        let cert_dom = tls_cert_domain(&spec.tls);
        let key = if cert_dom.is_empty() {
            format!("line:{}", spec.id)
        } else {
            cert_dom.to_owned()
        };
        if result.contains_key(&key) {
            continue;
        }
        let expiry = (|| -> Result<u64> {
            let pem = if spec.tls.mode == "auto" {
                let storage = acme_storage_name(cert_dom);
                std::fs::read(crate::acme::paths(&dir.join("acme/config"), &storage).join("fullchain.pem"))?
            } else {
                spec.tls.cert.as_bytes().to_vec()
            };
            crate::acme::pem_not_after_unix(&pem)
        })();
        match expiry {
            Ok(expires_at) => {
                result.insert(key.clone(), serde_json::json!({"name":key,"expires_at":expires_at}));
            }
            Err(e) => {
                eprintln!("读取证书 {} 到期时间失败: {e:#}", key);
                result.insert(
                    key.clone(),
                    serde_json::json!({"name":key,"expires_at":0,"error":format!("{e:#}")}),
                );
            }
        }
    }
    serde_json::json!(result.into_values().collect::<Vec<_>>())
}

async fn challenge(path: &str, dir: &Path) -> Option<Response> {
    let token = path.strip_prefix("/.well-known/acme-challenge/")?;
    if token.is_empty()
        || token.len() > 256
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Some(StatusCode::NOT_FOUND.into_response());
    }
    let p = dir.join("acme/web/.well-known/acme-challenge").join(token);
    Some(match tokio::fs::read(p).await {
        Ok(v) => ([("content-type", "text/plain")], v).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    })
}

/// Obtain certificates before switching the running configuration. Never kill a port owner.
pub async fn prepare(specs: &[Spec], dir: &Path, core_cert_updated: &AtomicBool) -> Result<()> {
    for (tls, core) in auto_certificates(specs).into_values() {
        if ensure_certificate(&tls, dir, false, core)
            .await
            .with_context(|| format!("域名 {} 的证书准备失败", tls.domain))? {
            core_cert_updated.store(true, Ordering::Release);
        }
    }
    Ok(())
}

fn core_certificate(spec: &Spec) -> bool {
    matches!(
        spec.protocol,
        Protocol::Vless | Protocol::Hysteria2 | Protocol::Tuic
    )
}

fn auto_certificates(specs: &[Spec]) -> BTreeMap<String, (Tls, bool)> {
    let mut domains = BTreeMap::new();
    for spec in specs.iter().filter(|s| s.tls.mode == "auto") {
        let cert_dom = tls_cert_domain(&spec.tls).to_owned();
        let (existing_tls, core) = domains
            .entry(cert_dom)
            .or_insert_with(|| (spec.tls.clone(), false));
        if spec.tls.challenge == "dns-cloudflare" {
            existing_tls.challenge = "dns-cloudflare".into();
        }
        *core |= core_certificate(spec);
    }
    domains
}

pub fn dns_cloudflare_credentials(dir: &Path) -> Option<PathBuf> {
    let env_path = std::env::var_os("CHAIN_CLOUDFLARE_CREDENTIALS").map(PathBuf::from);
    for candidate in env_path.into_iter().chain([
        dir.join("cloudflare.ini"),
        PathBuf::from("/etc/chain-agent/cloudflare.ini"),
        PathBuf::from("/etc/chain-panel/cloudflare.ini"),
    ]) {
        if crate::acme::cloudflare_token(&candidate).is_ok() {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn core_cert_dir(dir: &Path, name: &str) -> PathBuf {
    dir.join("tls-live").join(acme_storage_name(name))
}

pub(crate) fn relative_cert_link(dir: &Path, domain: &std::ffi::OsStr, target: &Path) -> Result<PathBuf> {
    let relative = target.strip_prefix(dir).or_else(|_| target.strip_prefix(".."))
        .context("证书运行链接指向其他目录")?;
    ensure!(
        ["acme/config/live", "acme/config/rust/live"].iter()
            .any(|base| Path::new(base).join(domain) == relative),
        "证书运行链接指向其他目录"
    );
    Ok(Path::new("..").join(relative))
}

fn use_certificate(tls: &Tls, dir: &Path, core: bool) -> Result<bool> {
    load_tls(tls, dir)?;
    if core {
        // Both native renewals and imported Certbot certificates can switch generations.
        let dir = dir.canonicalize()?;
        let cert_dom = tls_cert_domain(tls);
        let storage_str = acme_storage_name(cert_dom);
        let domain = std::ffi::OsStr::new(&storage_str);
        let source = crate::acme::paths(&dir.join("acme/config"), &storage_str);
        let target = Path::new("..").join(source.strip_prefix(&dir)?);
        let link = core_cert_dir(&dir, cert_dom);
        let parent = link.parent().unwrap();
        std::fs::create_dir_all(parent)?;
        ensure!(
            !std::fs::symlink_metadata(parent)?.file_type().is_symlink(),
            "证书运行目录包含链接"
        );
        match std::fs::symlink_metadata(&link) {
            Ok(meta) => {
                ensure!(meta.is_symlink(), "证书运行路径已有其他文件");
                let previous = std::fs::read_link(&link)?;
                if previous == target {
                    return Ok(false);
                }
                relative_cert_link(&dir, domain, &previous)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let temp = tempfile::tempdir_in(parent)?;
        let next = temp.path().join("next");
        std::os::unix::fs::symlink(target, &next)?;
        std::fs::rename(next, link)?;
    }
    Ok(core)
}

async fn ensure_certificate(tls: &Tls, dir: &Path, renew: bool, core: bool) -> Result<bool> {
    let config = dir.join("acme/config");
    let cert_dom = tls_cert_domain(tls);
    let storage = acme_storage_name(cert_dom);
    let usable = || -> bool {
        match crate::acme::remaining(&config, &storage, cert_dom) {
            Ok(Some(seconds)) => seconds > if renew { 30 * 86400 } else { 0 },
            Ok(None) => false,
            Err(e) => {
                eprintln!("证书 {} 校验异常，将重新签发: {e:#}", cert_dom);
                false
            }
        }
    };
    if usable() {
        return use_certificate(tls, dir, core);
    }
    // Renewal and a concurrent publish may need the same HTTP challenge port and certificate.
    static ISSUING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = ISSUING.lock().await;
    let issued = if !usable() {
        if tls.challenge == "dns-cloudflare" {
            let creds = dns_cloudflare_credentials(dir).context(
                "未检测到可读的 Cloudflare DNS-01 凭据（请配置 /etc/chain-agent/cloudflare.ini 或使用 chainctl --dns-cloudflare）",
            )?;
            crate::acme::obtain_dns(&config, &storage, cert_dom, &creds).await?
        } else {
            let shared = std::env::var_os("CHAIN_ACME_WEBROOT").map(PathBuf::from);
            let webroot = shared.clone().unwrap_or_else(|| dir.join("acme/web"));
            std::fs::create_dir_all(&webroot)?;
            let issue = crate::acme::obtain(&config, &storage, cert_dom, &webroot);
            if shared.is_some() {
                issue.await?
            } else {
                let listener = TcpListener::bind("0.0.0.0:80")
                    .await
                    .context("无法监听证书验证端口 TCP 80")?;
                let app = Router::new()
                    .fallback(any(|State(dir): State<PathBuf>, req: Request| async move {
                        challenge(req.uri().path(), &dir)
                            .await
                            .unwrap_or_else(|| StatusCode::NOT_FOUND.into_response())
                    }))
                    .with_state(dir.to_path_buf());
                tokio::select! {
                    result = issue => result?,
                    result = axum::serve(listener, app).into_future() => {
                        result?;
                        anyhow::bail!("证书验证监听提前退出");
                    }
                }
            }
        }
    } else { false };
    let switched = use_certificate(tls, dir, core)?;
    Ok(core && (issued || switched))
}

#[derive(Clone)]
struct FallbackSite {
    upgrades: TaskTracker,
    websocket_slots: Arc<tokio::sync::Semaphore>,
    spec: Spec,
    lane: Arc<Lane>,
    dir: PathBuf,
    client: reqwest::Client,
    cancel: CancellationToken,
}

fn clean_headers(headers: &mut axum::http::HeaderMap, upgrade: bool) {
    if let Some(connection) = headers
        .get("connection")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
    {
        for name in connection.split(',').map(str::trim) {
            if !upgrade || !name.eq_ignore_ascii_case("upgrade") {
                headers.remove(name);
            }
        }
    }
    for name in [
        "proxy-authenticate",
        "proxy-authorization",
        "keep-alive",
        "te",
        "trailer",
        "transfer-encoding",
    ] {
        headers.remove(name);
    }
    if !upgrade {
        headers.remove("connection");
        headers.remove("upgrade");
    }
}

fn parent_segment(path: &str) -> bool {
    let decoded = percent_encoding::percent_decode_str(path).collect::<Vec<_>>();
    decoded.split(|c| matches!(c, b'/' | b'\\')).any(|segment| segment == b"..")
}

async fn fallback_proxy(State(state): State<FallbackSite>, mut req: Request) -> Response {
    if parent_segment(req.uri().path()) {
        return (StatusCode::BAD_REQUEST, "回落路径不能包含上级目录").into_response();
    }
    if let Some(r) = challenge(req.uri().path(), &state.dir).await {
        return r;
    }
    let hostname = req
        .headers()
        .get("host")
        .and_then(|v| v.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()))
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if !state.spec.tls.domain.is_empty() && hostname != state.spec.tls.domain.to_ascii_lowercase() {
        return (StatusCode::NOT_FOUND, "未配置此网站域名").into_response();
    }
    if !state.lane.available() {
        return (StatusCode::TOO_MANY_REQUESTS, "本站本月流量额度已用尽").into_response();
    }
    if state.spec.fallback_target == "builtin" {
        return axum::response::Html("<!doctype html><html lang=\"zh-CN\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>欢迎访问</title><style>body{max-width:46rem;margin:12vh auto;padding:24px;font:18px/1.8 system-ui;color:#334155;background:#f8fafc}h1{color:#0f172a}</style><h1>欢迎访问</h1><p>网站已上线，更多内容正在准备中。</p></html>").into_response();
    }
    let websocket = req.headers().get("upgrade")
        .is_some_and(|h| h.as_bytes().eq_ignore_ascii_case(b"websocket"));
    let upgrade = if websocket {
        let Ok(slot) = state.websocket_slots.clone().try_acquire_owned() else {
            return (StatusCode::TOO_MANY_REQUESTS, "回落 WebSocket 并发已满").into_response();
        };
        Some((hyper::upgrade::on(&mut req), slot))
    } else { None };
    let result = async {
        let mut upstream = url::Url::parse(&state.spec.fallback_target)?;
        let path = format!(
            "{}{}",
            upstream.path().trim_end_matches('/'),
            req.uri().path()
        );
        upstream.set_path(&path);
        upstream.set_query(req.uri().query());
        let method = req.method().clone();
        let mut headers = req.headers().clone();
        clean_headers(&mut headers, websocket);
        headers.remove("host");
        headers.remove("forwarded");
        headers.remove("x-forwarded-for");
        headers.remove("x-real-ip");
        if !hostname.is_empty() {
            headers.insert("x-forwarded-host", HeaderValue::from_str(&hostname)?);
        }
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let response = tokio::time::timeout(Duration::from_secs(30), state
            .client
            .request(method, upstream)
            .headers(headers)
            .body(reqwest::Body::wrap_stream(req.into_body().into_data_stream()))
            .send()).await.context("回落后端响应头超时")??;
        let status = response.status();
        let mut headers = response.headers().clone();
        clean_headers(&mut headers, status == StatusCode::SWITCHING_PROTOCOLS);
        let body = if status == StatusCode::SWITCHING_PROTOCOLS {
            let (incoming, slot) = upgrade.context("后端返回了未请求的协议升级")?;
            let cancel = state.cancel.clone();
            state.upgrades.spawn(async move {
                let _slot = slot;
                let transfer = async {
                    let (a, b) = tokio::time::timeout(Duration::from_secs(30), async { tokio::try_join!(
                        async { Ok::<_, anyhow::Error>(incoming.await?) },
                        async { Ok::<_, anyhow::Error>(response.upgrade().await?) }
                    ) }).await.context("回落 WebSocket 升级超时")??;
                    crate::gateway::copy_tcp(TokioIo::new(a), b).await?;
                    Ok::<(), anyhow::Error>(())
                };
                tokio::select! { _ = cancel.cancelled() => {}, result = transfer => {
                    if let Err(e) = result { eprintln!("回落 WebSocket 已关闭: {e:#}"); }
                } }
            });
            Body::empty()
        } else {
            Body::from_stream(response.bytes_stream())
        };
        let mut response = Response::new(body);
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        Ok::<_, anyhow::Error>(response)
    }
    .await;
    result.unwrap_or_else(|e| {
        eprintln!("回落站点请求失败 ({hostname}): {e:#}");
        (StatusCode::BAD_GATEWAY, "回落后端连接失败").into_response()
    })
}

pub async fn serve(
    specs: &[Spec],
    lanes: &BTreeMap<String, Arc<Lane>>,
    dir: &Path,
    cancel: CancellationToken,
    core_cert_updated: Arc<AtomicBool>,
) -> Result<Vec<JoinHandle<()>>> {
    // Bind all fallback listeners before spawning so a conflict never leaves a half-created server.
    let mut listeners = vec![];
    for s in specs {
        if let Some(port) = s.fallback_port {
            listeners.push((
                TcpListener::bind(("127.0.0.1", port))
                    .await
                    .with_context(|| format!("回落端口 {port} 已占用"))?,
                s.clone(),
            ));
        }
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .build()?;
    let needs_challenge = specs.iter().any(|s| s.tls.mode == "auto");
    let has_fallbacks = !listeners.is_empty();
    let mut tasks = vec![];
    let upgrades = TaskTracker::new();
    for (listener, spec) in listeners {
        let address = listener.local_addr()?;
        let lane = lanes[&spec.id].clone();
        let mut listener = crate::gateway::Listener::new(
            listener,
            address,
            lane.book.clone(),
            format!("HTTP {address}"),
        );
        let state = FallbackSite {
            upgrades: upgrades.clone(),
            websocket_slots: Arc::new(tokio::sync::Semaphore::new(1024)),
            spec,
            lane,
            dir: dir.into(),
            client: client.clone(),
            cancel: cancel.clone(),
        };
        let app = Router::new().fallback(any(fallback_proxy)).with_state(state);
        let cancel = cancel.clone();
        tasks.push(tokio::spawn(async move {
            let mut children = JoinSet::new();
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    Some(_) = children.join_next(), if !children.is_empty() => {},
                    (stream, _) = listener.accept() => {
                        if children.len() >= 1024 { continue; }
                        let app = app.clone();
                        children.spawn(async move {
                            let builder = Builder::new(TokioExecutor::new());
                            let service = TowerToHyperService::new(app);
                            let _ = builder.serve_connection_with_upgrades(TokioIo::new(stream), service).await;
                        });
                    }
                }
            }
            children.abort_all();
            while children.join_next().await.is_some() {}
        }));
    }
    if has_fallbacks {
        let stop = cancel.clone();
        tasks.push(tokio::spawn(async move {
            stop.cancelled().await;
            upgrades.close();
            upgrades.wait().await;
        }));
    }
    if needs_challenge {
        let domains = auto_certificates(specs);
        let dir = dir.to_path_buf();
        tasks.push(tokio::spawn(async move {
            loop {
                let mut errors = Vec::new();
                for (domain, (tls, core)) in &domains {
                    tokio::select! {
                        _ = cancel.cancelled() => return,
                        result = ensure_certificate(tls, &dir, true, *core) => {
                            match result {
                                Ok(true) => core_cert_updated.store(true, Ordering::Release),
                                Ok(false) => {},
                                Err(e) => errors.push(format!("{domain}: {e:#}")),
                            }
                        }
                    }
                }
                let retry = !errors.is_empty();
                let status = serde_json::json!({"at":crate::model::now(),"ok":!retry,"error":retry.then(|| errors.join("\n"))});
                if let Err(e) = atomic_write(&dir.join("certificate-status.json"), &serde_json::to_vec(&status).unwrap()) {
                    eprintln!("证书续期状态写入失败: {e}");
                }
                let delay = Duration::from_secs(if retry { 3600 } else { 43200 });
                tokio::select! { _ = cancel.cancelled() => return, _ = tokio::time::sleep(delay) => {} }
            }
        }));
    }
    Ok(tasks)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use openssl::{
        asn1::{Asn1Integer, Asn1Time},
        bn::BigNum,
        hash::MessageDigest,
        pkey::PKey,
        rsa::Rsa,
        x509::{X509, X509NameBuilder, extension::SubjectAlternativeName},
    };

    pub(crate) fn install_pair(dir: &Path, domain: &str, days: u32) -> Vec<u8> {
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let mut dn = X509NameBuilder::new().unwrap();
        dn.append_entry_by_text("CN", domain).unwrap();
        let dn = dn.build();
        let mut cert = X509::builder().unwrap();
        cert.set_version(2).unwrap();
        cert.set_serial_number(&Asn1Integer::from_bn(&BigNum::from_u32(days).unwrap()).unwrap())
            .unwrap();
        cert.set_subject_name(&dn).unwrap();
        cert.set_issuer_name(&dn).unwrap();
        cert.set_pubkey(&key).unwrap();
        cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        cert.set_not_after(&Asn1Time::days_from_now(days).unwrap())
            .unwrap();
        let san = SubjectAlternativeName::new()
            .dns(domain)
            .build(&cert.x509v3_context(None, None))
            .unwrap();
        cert.append_extension(san).unwrap();
        cert.sign(&key, MessageDigest::sha256()).unwrap();
        let pem = cert.build().to_pem().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("fullchain.pem"), &pem).unwrap();
        std::fs::write(
            dir.join("privkey.pem"),
            key.private_key_to_pem_pkcs8().unwrap(),
        )
        .unwrap();
        pem
    }

    #[tokio::test]
    async fn valid_imported_certificate_starts_offline_and_core_path_follows_renewal() {
        let dir = tempfile::tempdir().unwrap();
        let domain = "renewal.test";
        let tls = Tls {
            mode: "auto".into(),
            domain: domain.into(),
            ..Default::default()
        };
        let legacy = dir.path().join("acme/config/live").join(domain);
        let native = dir.path().join("acme/config/rust/live").join(domain);
        let cert = core_cert_dir(dir.path(), domain).join("fullchain.pem");
        let old = install_pair(&legacy, domain, 15);
        assert!(ensure_certificate(&tls, dir.path(), false, true).await.unwrap());
        assert!(!ensure_certificate(&tls, dir.path(), false, true).await.unwrap());
        assert_eq!(std::fs::read(&cert).unwrap(), old);
        let link = core_cert_dir(dir.path(), domain);
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("../acme/config/live").join(domain));
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&legacy, &link).unwrap();
        use_certificate(&tls, dir.path(), true).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("../acme/config/live").join(domain));
        let renewed = install_pair(&native, domain, 90);
        assert!(ensure_certificate(&tls, dir.path(), true, true).await.unwrap());
        assert!(!ensure_certificate(&tls, dir.path(), true, true).await.unwrap());
        assert_eq!(std::fs::read(&cert).unwrap(), renewed);
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("../acme/config/rust/live").join(domain));
        assert_eq!(std::fs::read(legacy.join("fullchain.pem")).unwrap(), old);
    }

    #[test]
    fn fallback_paths_reject_parent_segments_before_url_normalization() {
        for path in ["/../private", "/a/.%2E/file", "/a%2f%2e%2e%5cprivate"] {
            assert!(parent_segment(path));
        }
        assert!(!parent_segment("/a/file..txt"));
    }
}
