use super::{
    nginx, platform,
    upgrade::{Manager, atomic, command, ordinary, output},
};
use anyhow::{Context, Result, ensure};
use std::{fs, time::Duration};
pub const OWNER: &str = "# chain-panel HTTPS managed site v1";
pub async fn packages(names: &[&str]) -> Result<()> {
    let missing = names
        .iter()
        .copied()
        .filter(|s| platform::executable(s).is_none())
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(());
    }
    if cfg!(target_os = "macos") {
        let user = std::env::var("SUDO_USER").context("macOS 请从普通管理员账户 sudo 安装")?;
        ensure!(user != "root", "Homebrew 需要普通管理员账户");
        let brew = platform::executable("brew").context("请先安装 Homebrew")?;
        let mut args = vec!["-H", "-u", &user, brew.to_str().unwrap(), "install"];
        args.extend(missing);
        command("sudo", &args, 300).await?;
    } else if platform::executable("apt-get").is_some() {
        command(
            "env",
            &["DEBIAN_FRONTEND=noninteractive", "apt-get", "update"],
            180,
        )
        .await?;
        let mut args = vec![
            "DEBIAN_FRONTEND=noninteractive",
            "apt-get",
            "install",
            "-y",
        ];
        args.extend(missing);
        command("env", &args, 300).await?;
    } else {
        let (program, mut args) = if platform::executable("apk").is_some() {
            ("apk", vec!["add", "--no-cache"])
        } else if platform::executable("dnf").is_some() {
            ("dnf", vec!["install", "-y"])
        } else if platform::executable("yum").is_some() {
            ("yum", vec!["install", "-y"])
        } else if platform::executable("pacman").is_some() {
            ("pacman", vec!["-S", "--needed", "--noconfirm"])
        } else if platform::executable("zypper").is_some() {
            ("zypper", vec!["--non-interactive", "install"])
        } else {
            anyhow::bail!("请先安装所需组件：{}", missing.join(", "))
        };
        args.extend(missing);
        command(program, &args, 300).await?;
    }
    Ok(())
}
pub async fn public_ipv4() -> Result<String> {
    if cfg!(target_os = "linux") {
        let out = output(
            "ip",
            &["-j", "-4", "address", "show", "scope", "global"],
            10,
        )
        .await?;
        ensure!(out.status.success(), "无法读取本机地址");
        let links: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        for link in links.as_array().context("接口结果无效")? {
            if let Some(addrs) = link["addr_info"].as_array() {
                for addr in addrs {
                    if let Some(ip) = addr["local"].as_str() {
                        if ip.parse().is_ok_and(crate::rules::public_ip) {
                            return Ok(ip.into());
                        }
                    }
                }
            }
        }
    } else {
        let out = output("ifconfig", &[], 10).await?;
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let words = line.split_whitespace().collect::<Vec<_>>();
            if words.first() == Some(&"inet") {
                if let Some(ip) = words.get(1) {
                    if ip.parse().is_ok_and(crate::rules::public_ip) {
                        return Ok((*ip).into());
                    }
                }
            }
        }
    }
    anyhow::bail!("未找到网卡公网 IPv4，请明确填写 --local-host")
}
pub fn proxy_acme_config(manager: &Manager) -> String {
    format!(
        "{OWNER}\nserver {{\n listen 80;\n server_name ~^.+$;\n location ^~ /.well-known/acme-challenge/ {{ root {}; default_type text/plain; try_files /agent$uri /panel$uri =404; }}\n location / {{ return 404; }}\n}}\n",
        nginx::quote(manager.path("/var/lib/chain-acme").to_str().unwrap())
    )
}
pub async fn proxy_acme(manager: &Manager) -> Result<()> {
    if !manager.live() {
        return Ok(());
    }
    packages(&["nginx"]).await?;
    let main = nginx::main_path(manager);
    let directory = nginx::site_directory(&main)?;
    let path = directory.join("chain-proxy-acme.conf");
    ordinary(&path)?;
    let old = fs::read_to_string(&path).ok();
    nginx::replace_owned(&path, old.as_deref(), &proxy_acme_config(manager), OWNER)?;
    if let Err(e) = nginx::reload(manager).await {
        if let Some(old) = old {
            nginx::replace_owned(&path, None, &old, OWNER)?;
        } else {
            fs::remove_file(&path)?;
        }
        return Err(e);
    }
    Ok(())
}
pub fn site(manager: &Manager, domain: &str, port: u16, tls: bool) -> String {
    let cert = crate::acme::paths(
        &manager.path("/etc/letsencrypt"),
        &format!("chain-panel-{domain}"),
    );
    let root = manager.path("/var/lib/chain-acme");
    let mut text = format!(
        "{OWNER}\nserver {{\n listen 80;\n server_name {domain};\n location ^~ /.well-known/acme-challenge/ {{ root {}; default_type text/plain; try_files $uri /agent$uri /panel$uri =404; }}\n location / {{ {} }}\n}}\n",
        nginx::quote(root.to_str().unwrap()),
        if tls {
            format!("return 301 https://{domain}$request_uri;")
        } else {
            "return 404;".into()
        }
    );
    if tls {
        text.push_str(&format!("server {{\n listen 443 ssl;\n server_name {domain};\n ssl_certificate {};\n ssl_certificate_key {};\n ssl_protocols TLSv1.2 TLSv1.3;\n client_max_body_size 2m;\n location / {{ proxy_pass http://127.0.0.1:{port}; proxy_http_version 1.1; proxy_set_header Host $http_host; proxy_set_header X-Real-IP $remote_addr; proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for; proxy_set_header X-Forwarded-Proto https; proxy_read_timeout 120s; }}\n}}\n",nginx::quote(cert.join("fullchain.pem").to_str().unwrap()),nginx::quote(cert.join("privkey.pem").to_str().unwrap())));
    }
    text
}
fn existing_certificate(manager: &Manager, domain: &str) -> bool {
    crate::acme::remaining(
        &manager.path("/etc/letsencrypt"),
        &format!("chain-panel-{domain}"),
        domain,
    )
    .ok()
    .flatten()
    .is_some_and(|seconds| seconds > 0)
}
pub(crate) async fn check_http_challenge(
    url: &str,
    domain: &str,
    marker: &str,
    budget: Duration,
) -> Result<()> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve(domain, ([127, 0, 0, 1], 0).into())
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(0)
        .timeout(budget)
        .build()?;
    let mut last_error = anyhow::anyhow!("HTTP-01 请求未完成：{url}");
    // Reload only sends a signal; old workers can still answer the first request.
    let ready = tokio::time::timeout(budget, async {
        loop {
            let checked: Result<()> = async {
                let body = client.get(url).send().await?.error_for_status()?.text().await?;
                ensure!(body == marker, "ACME HTTP 路径返回内容不匹配：{url}");
                Ok(())
            }
            .await;
            match checked {
                Ok(()) => return,
                Err(error) => last_error = error,
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await;
    if ready.is_err() {
        return Err(last_error.context(format!("等待 Nginx HTTP-01 路径生效超时：{url}")));
    }
    Ok(())
}
pub const CLOUDFLARE_FILE: &str = "/etc/chain-panel/cloudflare.ini";

fn panel_credentials(manager: &Manager, supplied: Option<&std::path::Path>) -> Result<Option<std::path::PathBuf>> {
    if let Some(path) = supplied { return Ok(Some(path.to_owned())); }
    let path = manager.path(CLOUDFLARE_FILE);
    ordinary(&path)?;
    Ok(path.try_exists()?.then_some(path))
}

async fn obtain_panel(manager: &Manager, domain: &str, credentials: Option<&std::path::Path>) -> Result<bool> {
    let config = manager.path("/etc/letsencrypt");
    let name = format!("chain-panel-{domain}");
    match credentials {
        Some(path) => crate::acme::obtain_dns(&config, &name, domain, path).await,
        None => crate::acme::obtain(&config, &name, domain, &manager.path("/var/lib/chain-acme")).await,
    }
}

pub async fn activate(
    manager: &Manager,
    name: &str,
    port: u16,
    supplied: Option<&std::path::Path>,
) -> Result<Option<String>> {
    let domain = nginx::domain(name)?;
    ensure!(manager.live(), "离线安装树不申请证书或操作 Nginx");
    packages(&["nginx"]).await?;
    let main = nginx::main_path(manager);
    let files = nginx::files(&main)?;
    let directory = nginx::site_directory(&main)?;
    let path = directory.join("chain-panel.conf");
    ordinary(&path)?;
    let expected_proxy_acme = proxy_acme_config(manager);
    for (file, text) in &files {
        if file == &path
            || (file == &directory.join("chain-proxy-acme.conf") && text == &expected_proxy_acme)
        {
            continue;
        }
        let existing_names = super::ingress::server_names_on_ports(text, &["80", "443"], false)?;
        ensure!(
            !existing_names.iter().any(|n| {
                matches!(n.as_str(), "~^.+$" | "~^.+?" | "~.*" | "~^.*$")
                    || super::ingress::domain_matches(&domain, n)
            }),
            "域名与已有站点冲突：{}",
            file.display()
        );
    }
    let previous = if path.exists() {
        let text = fs::read_to_string(&path)?;
        ensure!(text.starts_with(OWNER), "面板站点不归本项目管理");
        Some(text)
    } else {
        None
    };
    let webroot = manager.path("/var/lib/chain-acme");
    let credentials = panel_credentials(manager, supplied)?;
    let reusable = existing_certificate(manager, &domain);
    if !reusable && credentials.is_some() {
        obtain_panel(manager, &domain, credentials.as_deref()).await?;
    }
    let result: Result<()> = async {
        if !reusable && credentials.is_none() {
            crate::acme::challenge_directory(&webroot.join(".well-known/acme-challenge"))?;
            nginx::replace_owned(
                &path,
                previous.as_deref(),
                &site(manager, &domain, port, false),
                OWNER,
            )?;
            nginx::reload(manager).await?;
            let marker = uuid::Uuid::new_v4().to_string();
            let challenge = webroot.join(".well-known/acme-challenge").join(&marker);
            atomic(&challenge, marker.as_bytes(), 0o644)?;
            let checked = check_http_challenge(
                &format!("http://{domain}/.well-known/acme-challenge/{marker}"),
                &domain,
                &marker,
                Duration::from_secs(15),
            )
            .await;
            fs::remove_file(challenge)?;
            checked?;
            obtain_panel(manager, &domain, None).await?;
        }
        let original_site = site(manager, &domain, port, true);
        let mut final_site = original_site.clone();
        let ingress = manager.path("/var/lib/chain-ingress/state.json");
        if ingress.exists() {
            let state: serde_json::Value = serde_json::from_slice(&fs::read(ingress)?)?;
            final_site = super::ingress::migrate(
                &final_site,
                state["port"].as_u64().context("统一入口端口无效")? as u16,
            )?;
        }
        nginx::replace_owned(&path, None, &final_site, OWNER)?;
        nginx::reload(manager).await?;
        super::ingress::refresh_panel_site(manager, &path, &original_site, &final_site)?;
        Ok(())
    }
    .await;
    if let Err(e) = result {
        if let Some(body) = previous {
            nginx::replace_owned(&path, None, &body, OWNER)?;
        } else if path.exists() {
            fs::remove_file(&path)?;
        }
        let restored = nginx::reload(manager).await;
        return Err(e.context(format!(
            "HTTPS 未完成，站点文件已恢复；Nginx 恢复结果：{restored:?}"
        )));
    }
    Ok(previous)
}
pub async fn renewal(manager: &Manager, domain: &str) -> Result<()> {
    let hook = manager.path("/etc/letsencrypt/renewal-hooks/deploy/chain-panel-nginx");
    ordinary(&hook)?;
    if hook.exists() {
        ensure!(
            fs::read_to_string(&hook)?.contains(OWNER),
            "续期 hook 归属不匹配"
        );
    }
    if hook.exists() {
        fs::remove_file(&hook)?;
    }
    let ctl = manager.path("/usr/local/bin/chainctl");
    if manager.kind() == "systemd" {
        let service = manager.path("/etc/systemd/system/chain-panel-cert-renew.service");
        let timer = manager.path("/etc/systemd/system/chain-panel-cert-renew.timer");
        for p in [&service, &timer] {
            ordinary(p)?;
            if p.exists() {
                ensure!(fs::read_to_string(p)?.contains(OWNER), "续期服务归属不匹配");
            }
        }
        let executable = platform::shell(ctl.to_str().context("管理器路径无效")?)
            .replace('%', "%%")
            .replace('$', "$$");
        atomic(&service,format!("{OWNER}\n[Unit]\nDescription=Chain certificate renewal\n[Service]\nType=oneshot\nExecStart={executable} internal-cert-renew --domain {domain}\n").as_bytes(),0o644)?;
        atomic(&timer,format!("{OWNER}\n[Unit]\nDescription=Chain certificate renewal timer\n[Timer]\nOnCalendar=*-*-* 03,15:00:00\nRandomizedDelaySec=3600\nPersistent=true\n[Install]\nWantedBy=timers.target\n").as_bytes(),0o644)?;
        command("systemctl", &["daemon-reload"], 30).await?;
        command(
            "systemctl",
            &["enable", "--now", "chain-panel-cert-renew.timer"],
            30,
        )
        .await?;
    } else {
        let path = if manager.kind() == "openrc" {
            manager.path("/etc/init.d/chain-panel-cert-renew")
        } else {
            manager.path("/Library/LaunchDaemons/org.vless-chain.chain-panel-cert-renew.plist")
        };
        ordinary(&path)?;
        if path.exists() {
            let text = fs::read_to_string(&path)?;
            ensure!(
                text.contains(OWNER) || text.contains(super::upgrade::OWNER),
                "续期服务归属不匹配"
            );
        }
        let text = platform::definition(
            manager,
            "chain-panel-cert-renew",
            &[
                ctl.to_string_lossy().into(),
                "internal-cert-renew".into(),
                "--domain".into(),
                domain.into(),
            ],
            None,
            &Default::default(),
        )?;
        atomic(
            &path,
            text.as_bytes(),
            if manager.kind() == "openrc" {
                0o755
            } else {
                0o644
            },
        )?;
        platform::enable(manager, "chain-panel-cert-renew").await?;
        platform::related(manager, "restart", "chain-panel-cert-renew").await?;
    }
    Ok(())
}

fn served_leaf<S: std::io::Read + std::io::Write + std::fmt::Debug>(domain: &str, socket: S) -> Result<Vec<u8>> {
    use openssl::ssl::{Ssl, SslContext, SslMethod};
    // Compare the exact SNI-selected leaf DER without sending an HTTP request.
    let context = SslContext::builder(SslMethod::tls_client())?.build();
    let mut ssl = Ssl::new(&context)?;
    ssl.set_hostname(domain)?;
    let stream = ssl.connect(socket).map_err(|e| anyhow::anyhow!("本机 Nginx TLS 握手失败（{domain}）: {e}"))?;
    Ok(stream.ssl().peer_certificate().context("本机 Nginx 未提供叶证书")?.to_der()?)
}

async fn nginx_leaf(domain: &str) -> Result<Vec<u8>> {
    let domain = domain.to_owned();
    tokio::task::spawn_blocking(move || -> Result<_> {
        let timeout = Duration::from_secs(2);
        let socket = std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], 443).into(), timeout)?;
        socket.set_read_timeout(Some(timeout))?;
        socket.set_write_timeout(Some(timeout))?;
        served_leaf(&domain, socket)
    }).await?
}

pub(super) async fn await_served_leaf(domain: &str, expected: &[u8]) -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let result = nginx_leaf(domain).await.and_then(|leaf| {
            ensure!(leaf == expected, "本机 Nginx 仍在提供旧证书");
            Ok(())
        });
        if result.is_ok() { break; }
        if tokio::time::Instant::now() >= deadline {
            return result.context("Nginx 重载后证书未生效，磁盘证书已保留");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Ok(())
}

pub async fn renew_once(manager: &Manager, domain: &str) -> Result<()> {
    let domain = nginx::domain(domain)?;
    let config = manager.path("/etc/letsencrypt");
    let name = format!("chain-panel-{domain}");
    let credentials = panel_credentials(manager, None)?;
    let changed = obtain_panel(manager, &domain, credentials.as_deref()).await?;
    let path = nginx::site_directory(&nginx::main_path(manager))?.join("chain-panel.conf");
    let before = fs::read_to_string(&path)?;
    ensure!(before.starts_with(OWNER), "续期站点归属不匹配");
    let old = config.join("live").join(&name);
    let new = crate::acme::paths(&config, &name);
    let replace = |text: &str| {
        let mut text = text.to_string();
        for file in ["fullchain.pem", "privkey.pem"] {
            text = text.replace(
                &nginx::quote(old.join(file).to_str().unwrap()),
                &nginx::quote(new.join(file).to_str().unwrap()),
            );
        }
        text
    };
    let after = replace(&before);
    let expected = if manager.live() {
        Some(openssl::x509::X509::from_pem(&fs::read(new.join("fullchain.pem"))?)?.to_der()?)
    } else { None };
    let reload = changed || after != before || match &expected {
        Some(leaf) => nginx_leaf(&domain).await.map_or(true, |served| served != *leaf),
        None => false,
    };
    if after != before {
        nginx::replace_owned(&path, Some(&before), &after, OWNER)?;
    }
    if reload {
        if let Err(error) = nginx::reload(manager).await {
            if after != before {
                nginx::replace_owned(&path, Some(&after), &before, OWNER)?;
            }
            return Err(error.context("证书已保留，Nginx 重载失败，原站点配置已保留"));
        }
        if let Some(expected) = expected {
            await_served_leaf(&domain, &expected).await?;
        }
    }
    let ingress = manager.path("/var/lib/chain-ingress/state.json");
    if ingress.exists() {
        let state: serde_json::Value = serde_json::from_slice(&fs::read(ingress)?)?;
        let key = path.canonicalize()?.to_string_lossy().into_owned();
        let original = state["files"][&key]["before"]
            .as_str()
            .context("统一入口站点快照缺失")?;
        super::ingress::refresh_panel_site(manager, &path, &replace(original), &after)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn http_challenge_waits_for_reload_but_rejects_real_failures() {
        use axum::{Router, http::{HeaderMap, StatusCode}, routing::get};
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        let domain = "panel.invalid";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let expected_host = format!("{domain}:{}", address.port());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let app = Router::new()
            .route("/ready", get(move |headers: HeaderMap| {
                let count = count.clone();
                let expected_host = expected_host.clone();
                async move {
                    assert_eq!(headers["host"], expected_host);
                    if count.fetch_add(1, Ordering::SeqCst) < 2 {
                        (StatusCode::NOT_FOUND, "old worker")
                    } else {
                        (StatusCode::OK, "owned-marker")
                    }
                }
            }))
            .route("/missing", get(|| async { (StatusCode::NOT_FOUND, "missing") }))
            .route("/wrong", get(|| async { "wrong marker" }))
            .route("/slow", get(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                "owned-marker"
            }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        check_http_challenge(&format!("http://{domain}:{}/ready", address.port()), domain, "owned-marker", Duration::from_secs(3))
            .await.unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 3);
        for (path, detail) in [("missing", "404"), ("wrong", "内容不匹配"), ("slow", "超时")] {
            let url = format!("http://{domain}:{}/{path}", address.port());
            let start = std::time::Instant::now();
            let error = check_http_challenge(&url, domain, "owned-marker", Duration::from_millis(300))
                .await.unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains(&url) && error.contains(detail), "{error}");
            assert!(start.elapsed() < Duration::from_secs(2));
        }
        server.abort();
        let _ = server.await;
    }
    #[test]
    fn generated_site_is_parseable_and_keeps_acme() {
        let r = tempfile::tempdir().unwrap();
        let m = Manager {
            root: r.path().into(),
            base: r.path().join("opt/chain"),
        };
        let s = site(&m, "panel.example", 12345, true);
        assert!(nginx::parse(&s).is_ok());
        assert!(s.contains("try_files $uri /agent$uri /panel$uri =404"));
        assert!(s.contains("proxy_pass http://127.0.0.1:12345"));
    }

    #[tokio::test]
    async fn native_certificate_reuse_restores_old_site_when_reload_fails() -> Result<()> {
        use openssl::{
            asn1::Asn1Time,
            ec::{EcGroup, EcKey},
            hash::MessageDigest,
            nid::Nid,
            pkey::PKey,
            x509::{X509, X509NameBuilder, extension::SubjectAlternativeName},
        };
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir()?;
        let manager = Manager {
            root: root.path().into(),
            base: root.path().join("opt/chain"),
        };
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
        let key = PKey::from_ec_key(EcKey::generate(&group)?)?;
        let mut name = X509NameBuilder::new()?;
        name.append_entry_by_nid(Nid::COMMONNAME, "panel.test")?;
        let name = name.build();
        let mut cert = X509::builder()?;
        cert.set_version(2)?;
        cert.set_subject_name(&name)?;
        cert.set_issuer_name(&name)?;
        cert.set_pubkey(&key)?;
        cert.set_not_before(Asn1Time::days_from_now(0)?.as_ref())?;
        cert.set_not_after(Asn1Time::days_from_now(90)?.as_ref())?;
        let san = SubjectAlternativeName::new()
            .dns("panel.test")
            .build(&cert.x509v3_context(None, None))?;
        cert.append_extension(san)?;
        cert.sign(&key, MessageDigest::sha256())?;
        let certificates = manager.path("/etc/letsencrypt/rust/live/chain-panel-panel.test");
        fs::create_dir_all(&certificates)?;
        let certificate = certificates.join("fullchain.pem");
        let leaf = cert.build();
        atomic(&certificate, &leaf.to_pem()?, 0o600)?;
        atomic(
            &certificates.join("privkey.pem"),
            &key.private_key_to_pem_pkcs8()?,
            0o600,
        )?;
        let metadata = fs::metadata(&certificate)?;
        let main = nginx::main_path(&manager);
        let sites = main.parent().unwrap().join("conf.d");
        fs::create_dir_all(&sites)?;
        fs::write(&main, "events {} http { include conf.d/*.conf; }\n")?;
        let site = sites.join("chain-panel.conf");
        let current = super::site(&manager, "panel.test", 8088, true);
        let old = current.replace("/rust/live/", "/live/");
        atomic(&site, old.as_bytes(), 0o644)?;
        let error = renew_once(&manager, "panel.test").await.unwrap_err();
        assert!(format!("{error:#}").contains("离线安装"));
        assert_eq!(fs::read_to_string(&site)?, old);
        let after = fs::metadata(&certificate)?;
        assert_eq!(
            (
                after.ino(),
                after.uid(),
                after.gid(),
                after.mode(),
                after.ctime(),
                after.ctime_nsec()
            ),
            (
                metadata.ino(),
                metadata.uid(),
                metadata.gid(),
                metadata.mode(),
                metadata.ctime(),
                metadata.ctime_nsec()
            )
        );
        atomic(&site, current.as_bytes(), 0o644)?;
        renew_once(&manager, "panel.test").await?;
        assert_eq!(fs::read_to_string(&site)?, current);
        assert!(!manager.path("/etc/letsencrypt/rust/account.json").exists());
        // Exercise the live SNI/leaf exchange against a TLS server entirely in memory.
        #[derive(Debug)]
        struct TlsPeer(rustls::ServerConnection);
        impl std::io::Read for TlsPeer {
            fn read(&mut self, mut buf: &mut [u8]) -> std::io::Result<usize> {
                self.0.write_tls(&mut buf)
            }
        }
        impl std::io::Write for TlsPeer {
            fn write(&mut self, mut buf: &[u8]) -> std::io::Result<usize> {
                let n = self.0.read_tls(&mut buf)?;
                self.0.process_new_packets().map_err(std::io::Error::other)?;
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let tls = crate::website::tls_config(&fs::read_to_string(&certificate)?,
            &fs::read_to_string(certificates.join("privkey.pem"))?)?;
        let mut peer = TlsPeer(rustls::ServerConnection::new(tls)?);
        assert_eq!(served_leaf("panel.test", &mut peer)?, leaf.to_der()?);
        assert_eq!(peer.0.server_name(), Some("panel.test"));
        Ok(())
    }
}
