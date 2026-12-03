use crate::{compiler, model::*};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
    process::{Child, Command},
};

pub fn private_dir(path: &Path, owner: &str) -> Result<()> {
    std::fs::create_dir_all(path)?;
    let marker = path.join(".chain-owner");
    if marker.exists() {
        ensure!(
            std::fs::read_to_string(&marker)?.trim() == owner.trim(),
            "数据目录属于其他组件"
        );
    } else {
        let benign = ["lost+found", "service.log", ".core-upgrade-blocked", "process.lock"];
        for entry in std::fs::read_dir(path)? {
            let name = entry?.file_name();
            ensure!(
                name.to_str().is_some_and(|n| benign.contains(&n)),
                "拒绝使用非空且不属于本程序的数据目录: {}",
                path.display()
            );
        }
        atomic_write(&marker, owner.as_bytes())?;
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}
pub fn atomic_write(path: &Path, contents: &[u8]) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().context("缺少父目录")?)?;
    temp.write_all(contents)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}
pub fn lock_dir(path: &Path) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path.join("process.lock"))?;
    // The lock is tied to this file descriptor and released on process exit.
    ensure!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "该数据目录已有程序运行"
    );
    Ok(file)
}
pub async fn validate(binary: &Path, config: &Path) -> Result<()> {
    validate_legacy(binary, config, "").await
}
pub async fn validate_legacy(binary: &Path, config: &Path, asset_dir: &str) -> Result<()> {
    let mut cmd = Command::new(binary);
    if !asset_dir.is_empty() {
        cmd.env("XRAY_LOCATION_ASSET", asset_dir);
    }
    cmd.args(["run", "-test", "-config"])
        .arg(config)
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .context("Xray 配置校验超时")??;
    ensure!(
        output.status.success(),
        "Xray 配置校验失败: {}",
        String::from_utf8_lossy(if output.stderr.is_empty() {
            &output.stdout
        } else {
            &output.stderr
        })
        .chars()
        .take(1200)
        .collect::<String>()
    );
    Ok(())
}
pub async fn check_reality(input: &RealityTarget) -> Result<Value> {
    let (host, port) = compiler::target(&input.target)?;
    ensure!(compiler::host_valid(&input.server_name), "SNI 域名无效");
    let addresses: Vec<_> = match tokio::net::lookup_host((host.as_str(), port)).await {
        Ok(addrs) => addrs.collect(),
        Err(_) => {
            return Ok(json!({"ok":false,"sni_mismatch":false,"tls13":false,"certificate_valid":false,"h2":false,
                "latency_ms":0,"target":input.target,"server_name":input.server_name,"detail":"REALITY 目标域名解析失败"}));
        }
    };
    if addresses.is_empty() || !addresses.iter().all(|a| crate::rules::public_ip(a.ip())) {
        return Ok(json!({"ok":false,"sni_mismatch":false,"tls13":false,"certificate_valid":false,"h2":false,
            "latency_ms":0,"target":input.target,"server_name":input.server_name,"detail":"REALITY 目标必须为公网地址"}));
    }
    let connect_addr = addresses[0].to_string();
    let start = std::time::Instant::now();
    let mut command = Command::new("openssl");
    command
        .args([
            "s_client",
            "-connect",
            &connect_addr,
            "-servername",
            &input.server_name,
            "-verify_hostname",
            &input.server_name,
            "-verify_return_error",
            "-tls1_3",
            "-alpn",
            "h2",
        ])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(12), command.output())
        .await
        .context("REALITY 目标检测超时")??;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let valid = output.status.success() && stdout.contains("Verify return code: 0 (ok)");
    let h2 = stdout.contains("ALPN protocol: h2");
    let mismatch = String::from_utf8_lossy(&output.stderr).contains("hostname mismatch");
    Ok(
        json!({"ok":valid && h2,"sni_mismatch":mismatch,"tls13":valid,"certificate_valid":valid,"h2":h2,
        "latency_ms":start.elapsed().as_millis(),"target":input.target,"server_name":input.server_name,
        "detail":if !valid {"TLS 1.3 握手或证书/SNI 验证失败"} else if !h2 {"证书与 SNI 匹配，但目标未协商 H2"} else {"TLS 1.3、证书/SNI 与 H2 检查通过"}}),
    )
}
pub fn spawn_xray(binary: &Path, config: &Path, log: &Path, value: &Value) -> Result<Child> {
    let mut cmd = Command::new(binary);
    cmd.args(["run", "-config"]).arg(config);
    spawn_core(cmd, log, value)
}
static LOG_TASKS: std::sync::Mutex<std::collections::BTreeMap<u32, Vec<tokio::task::JoinHandle<()>>>> = std::sync::Mutex::new(std::collections::BTreeMap::new());
fn spawn_core(mut cmd: Command, log: &Path, config: &Value) -> Result<Child> {
    let secrets = crate::diagnostics::secrets(config);
    if let Err(error) = crate::diagnostics::append(log, "代理组件启动；此前日志保留") {
        eprintln!("代理诊断日志写入失败: {error}");
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = spawn_owned(cmd)?;
    let tasks = vec![crate::diagnostics::capture(child.stdout.take().unwrap(), log.to_path_buf(), secrets.clone()),
        crate::diagnostics::capture(child.stderr.take().unwrap(), log.to_path_buf(), secrets)];
    let mut logs = LOG_TASKS.lock().unwrap();
    logs.retain(|_,tasks| !tasks.iter().all(|task| task.is_finished()));
    logs.insert(child.id().unwrap(),tasks);
    Ok(child)
}

pub fn spawn_owned(mut cmd: Command) -> Result<Child> {
    #[cfg(target_os = "linux")]
    let parent = unsafe { libc::getpid() };
    // Managed cores must exit even when their owning Agent is killed.
    #[cfg(target_os = "linux")]
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(std::io::Error::other("Agent 已退出"));
            }
            Ok(())
        });
    }
    let child = cmd.spawn().context("无法启动代理组件")?;
    #[cfg(target_os = "macos")]
    let mut child = child;
    #[cfg(target_os = "macos")]
    {
        let watcher = Command::new(std::env::current_exe()?)
            .args([
                "--chain-watch",
                &std::process::id().to_string(),
                &child.id().unwrap().to_string(),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn();
        match watcher {
            Ok(mut watcher) => {
                use std::os::fd::AsRawFd;
                let pipe = watcher.stdout.take().unwrap();
                let mut poll = libc::pollfd {
                    fd: pipe.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let mut ready = 0u8;
                let registered = unsafe {
                    libc::poll(&mut poll, 1, 5000) > 0
                        && libc::read(pipe.as_raw_fd(), (&mut ready as *mut u8).cast(), 1) == 1
                        && ready == b'R'
                };
                if !registered {
                    let _ = watcher.start_kill();
                    let _ = child.start_kill();
                    tokio::spawn(async move {
                        let _ = watcher.wait().await;
                    });
                    bail!("无法注册代理组件的退出监控");
                }
                tokio::spawn(async move {
                    let _ = watcher.wait().await;
                });
            }
            Err(error) => {
                let _ = child.start_kill();
                return Err(error.into());
            }
        }
    }
    Ok(child)
}

#[cfg(target_os = "macos")]
pub fn watch_parent() -> Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let args: Vec<_> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("--chain-watch") {
        return Ok(());
    }
    ensure!(args.len() == 4, "无效的进程监控参数");
    let parent: i32 = args[2].parse()?;
    let child: i32 = args[3].parse()?;
    ensure!(parent > 1 && child > 1, "无效的进程 ID");
    // kqueue retains process identity, so PID reuse cannot turn an exit into a new owner.
    unsafe {
        let fd = libc::kqueue();
        ensure!(fd >= 0, "无法创建进程监控队列");
        let queue = OwnedFd::from_raw_fd(fd);
        for pid in [child, parent] {
            let event = libc::kevent {
                ident: pid as _,
                filter: libc::EVFILT_PROC,
                flags: libc::EV_ADD | libc::EV_ONESHOT,
                fflags: libc::NOTE_EXIT,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            if libc::kevent(
                queue.as_raw_fd(),
                &event,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            ) < 0
            {
                if pid == child {
                    std::process::exit(0);
                }
                libc::kill(child, libc::SIGTERM);
                break;
            }
        }
        let mut stopping = libc::getppid() != parent;
        if stopping {
            libc::kill(child, libc::SIGTERM);
        }
        std::io::stdout().write_all(b"R")?;
        std::io::stdout().flush()?;
        loop {
            let mut event: libc::kevent = std::mem::zeroed();
            let timeout = libc::timespec {
                tv_sec: 3,
                tv_nsec: 0,
            };
            let count = libc::kevent(
                queue.as_raw_fd(),
                std::ptr::null(),
                0,
                &mut event,
                1,
                if stopping { &timeout } else { std::ptr::null() },
            );
            if count == 0 {
                libc::kill(child, libc::SIGKILL);
                break;
            }
            if count < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                libc::kill(child, libc::SIGTERM);
                break;
            }
            if event.ident == child as usize {
                break;
            }
            libc::kill(child, libc::SIGTERM);
            stopping = true;
        }
    }
    std::process::exit(0);
}

fn mihomo_command(xray: &Path, config: &Path, dir: &Path) -> Command {
    let binary = std::env::var_os("CHAIN_MIHOMO_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| xray.with_file_name("mihomo"));
    let mut cmd = Command::new(binary);
    cmd.arg("-f")
        .arg(config)
        .arg("-d")
        .arg(dir)
        .env(
            "SAFE_PATHS",
            std::env::join_paths(["acme/config", "tls-live"].map(|sub| dir.parent().unwrap_or(dir).join(sub)))
                .unwrap_or_else(|_| dir.parent().unwrap_or(dir).join("acme/config").into_os_string()),
        )
        .kill_on_drop(true);
    cmd
}
async fn validate_mihomo(xray: &Path, config: &Path, dir: &Path) -> Result<()> {
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        mihomo_command(xray, config, dir).arg("-t").output(),
    )
    .await
    .context("Mihomo 校验超时")??;
    ensure!(
        output.status.success(),
        "Mihomo 配置校验失败：{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
pub async fn stop(child: &mut Option<Child>) {
    if let Some(mut c) = child.take() {
        let log_pid = c.id();
        if let Some(pid) = c.id() {
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
        }
        if tokio::time::timeout(Duration::from_secs(3), c.wait())
            .await
            .is_err()
        {
            let _ = c.kill().await;
            let _ = c.wait().await;
        }
        let tasks = log_pid.and_then(|pid| LOG_TASKS.lock().unwrap().remove(&pid)).unwrap_or_default();
        for mut task in tasks {
            if tokio::time::timeout(Duration::from_secs(2), &mut task).await.is_err() { task.abort(); let _ = task.await; }
        }
    }
}

pub struct ManagedXray {
    pub binary: PathBuf,
    pub dir: PathBuf,
    pub child: Option<Child>,
    mihomo: Option<Child>,
    legacy: Vec<Option<Child>>,
    pub active: Option<Desired>,
    pub traffic: std::sync::Arc<crate::gateway::Book>,
    gateway: Option<crate::gateway::Gateway>,
}
impl ManagedXray {
    async fn apply_ingress(&self, config: &Value) -> Result<()> {
        let routes = config.get("_ingress").cloned().unwrap_or_else(|| json!([]));
        let status_path = std::env::var_os("CHAIN_INGRESS_STATUS")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/var/lib/chain-ingress/status.json"));
        let status: Value = std::fs::read(&status_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null);
        if status["ready"] != true && routes.as_array().is_some_and(Vec::is_empty) {
            return Ok(());
        }
        ensure!(
            status["ready"] == true,
            "统一 443 尚未准备，请在本机运行 chainctl ingress-enable"
        );
        let request_id = id();
        atomic_write(
            &self.dir.join("ingress-request.json"),
            &serde_json::to_vec(&json!({"id":request_id,"routes":routes}))?,
        )?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(bytes) = std::fs::read(&status_path) {
                if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                    if value["id"] == request_id {
                        ensure!(
                            value["applied"] == true,
                            "443 分流应用失败：{}",
                            value["error"].as_str().unwrap_or("未知错误")
                        );
                        return Ok(());
                    }
                }
            }
            ensure!(
                tokio::time::Instant::now() < deadline,
                "等待 443 分流服务超时，请检查 chain-ingress.service"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    pub fn new(binary: PathBuf, dir: PathBuf) -> Result<Self> {
        let dir = dir.canonicalize()?;
        let traffic = crate::gateway::Book::open(&dir)?;
        Ok(Self {
            binary,
            dir,
            child: None,
            mihomo: None,
            legacy: Vec::new(),
            active: None,
            traffic,
            gateway: None,
        })
    }
    pub fn saved_config(&self) -> Result<Option<Desired>> {
        let bytes = match std::fs::read(self.dir.join("active.json")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(Some(serde_json::from_slice(&bytes)?))
    }
    #[cfg(test)]
    async fn open(binary: PathBuf, dir: PathBuf) -> Result<Self> {
        let mut x = Self::new(binary, dir)?;
        if let Some(saved) = x.saved_config()? { x.apply(&saved).await?; }
        Ok(x)
    }
    pub fn primary_running(&mut self) -> bool {
        for child in &mut self.legacy {
            if !matches!(child.as_mut().map(|c| c.try_wait()), Some(Ok(None))) {
                return false;
            }
        }
        if self.gateway.as_ref().is_some_and(|g| !g.running()) {
            eprintln!("Runtime stopped: Gateway listener or policy task finished");
            return false;
        }
        let Some(child) = &mut self.child else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                eprintln!("Runtime stopped: Xray exited with {status}");
                false
            }
            Err(error) => {
                eprintln!(
                    "Runtime stopped: Xray status error={error} errno={:?}",
                    error.raw_os_error()
                );
                false
            }
        }
    }
    fn cores_running(&mut self, needs_mihomo: bool) -> bool {
        self.primary_running() && match &mut self.mihomo {
            None => !needs_mihomo,
            Some(child) => match child.try_wait() {
                Ok(None) => true,
                result => { eprintln!("Mihomo 已退出或无法读取进程状态: {result:?}"); false }
            }
        }
    }
    pub fn running(&mut self) -> bool {
        self.cores_running(self.active.as_ref().is_some_and(|d| d.config.get("_mihomo").is_some()))
    }
    fn xray_config(&self, config: &Value, specs: &[crate::gateway::Spec]) -> Result<Value> {
        let mut value = crate::gateway::xray_config(config);
        for spec in specs {
            if spec.protocol == Protocol::Vless && spec.tls.mode == "auto" {
                let live = crate::website::core_cert_dir(&self.dir, crate::website::tls_cert_domain(&spec.tls));
                let main = format!("line-{}-in", spec.id);
                let probe = format!("line-{}-probe-in", spec.id);
                let mut found = false;
                for inbound in value["inbounds"].as_array_mut().context("缺少入站配置")?.iter_mut()
                    .filter(|i| i["tag"] == main || i["tag"] == probe) {
                    found |= inbound["tag"] == main;
                    inbound["streamSettings"]["tlsSettings"]["certificates"] = json!([{
                        "certificateFile":live.join("fullchain.pem"),
                        "keyFile":live.join("privkey.pem"),
                        "ocspStapling":3600
                    }]);
                }
                ensure!(found, "TLS 入口配置不存在");
            }
        }
        Ok(value)
    }
    fn mihomo_config(&self, config: &Value, specs: &[crate::gateway::Spec]) -> Result<Option<Value>> {
        let Some(mut value) = config.get("_mihomo").cloned() else {
            return Ok(None);
        };
        for spec in specs.iter().filter(|s| {
            matches!(s.protocol, Protocol::Tuic | Protocol::Hysteria2) && s.tls.mode == "auto"
        }) {
            let live = crate::website::core_cert_dir(&self.dir, crate::website::tls_cert_domain(&spec.tls));
            let main = format!("line-{}-in", spec.id);
            let probe = format!("line-{}-probe-in", spec.id);
            let mut found = false;
            for listener in value["listeners"].as_array_mut().context("缺少 QUIC 入口")?.iter_mut()
                .filter(|l| l["name"] == main || l["name"] == probe) {
                found |= listener["name"] == main;
                listener["certificate"] = json!(live.join("fullchain.pem"));
                listener["private-key"] = json!(live.join("privkey.pem"));
            }
            ensure!(found, "缺少 QUIC 入口");
        }
        Ok(Some(value))
    }
    pub async fn reload_core_certificate(&mut self) -> Result<()> {
        use std::sync::atomic::Ordering;
        if !self.traffic.core_cert_updated.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        let result = async {
            let Some(active) = &self.active else { return Ok(()) };
            if active.config.get("_mihomo").is_none() { return Ok(()); }
            let specs = crate::gateway::specs(&active.config)?;
            let value = self.mihomo_config(&active.config, &specs)?.context("活动配置缺少 Mihomo")?;
            let dir = self.dir.join("mihomo");
            let candidate = tempfile::NamedTempFile::new_in(&dir)?;
            std::fs::write(candidate.path(), serde_json::to_vec_pretty(&value)?)?;
            validate_mihomo(&self.binary, candidate.path(), &dir).await?;
            let path = dir.join("config.json");
            candidate.as_file().sync_all()?;
            candidate.persist(&path)?;
            stop(&mut self.mihomo).await;
            let child = self.mihomo.insert(spawn_core(
                mihomo_command(&self.binary, &path, &dir), &dir.join("mihomo.log"), &value)?);
            Self::wait_mihomo(child, &active.config).await
        }.await;
        if result.is_err() { self.traffic.core_cert_updated.store(true, Ordering::Release); }
        result
    }
    async fn start_config(&mut self, config: &Value, specs: Vec<crate::gateway::Spec>) -> Result<()> {
        let path = self.dir.join("xray.json");
        let xray_cfg = self.xray_config(config, &specs)?;
        atomic_write(&path, &serde_json::to_vec_pretty(&xray_cfg)?)?;
        self.child = Some(spawn_xray(&self.binary, &path, &self.dir.join("xray.log"), &xray_cfg)?);
        let profiles = crate::legacy_config::profiles(config)?;
        for profile in &profiles {
            let dir = self.dir.join(format!("legacy-{}", profile.id));
            private_dir(&dir, "chain-legacy-config")?;
            let path = dir.join("config.json");
            let legacy_cfg = crate::legacy_config::runtime_config(profile);
            atomic_write(&path, &serde_json::to_vec_pretty(&legacy_cfg)?)?;
            let mut command = Command::new(&self.binary);
            command.args(["run", "-config"]).arg(&path);
            if !profile.asset_dir.is_empty() {
                command.env("XRAY_LOCATION_ASSET", &profile.asset_dir);
            }
            self.legacy
                .push(Some(spawn_core(command, &dir.join("xray.log"), &legacy_cfg)?));
        }
        self.traffic.core_cert_updated.store(false, std::sync::atomic::Ordering::Release);
        if let Some(value) = self.mihomo_config(config, &specs)? {
            let dir = self.dir.join("mihomo");
            std::fs::create_dir_all(&dir)?;
            let path = dir.join("config.json");
            atomic_write(&path, &serde_json::to_vec_pretty(&value)?)?;
            self.mihomo = Some(spawn_core(
                mihomo_command(&self.binary, &path, &dir),
                &dir.join("mihomo.log"),
                &value,
            )?);
        }
        let inbounds = std::iter::once(&xray_cfg).chain(profiles.iter().map(|p| &p.config))
            .flat_map(|cfg| cfg["inbounds"].as_array().into_iter().flatten());
        let reality = inbounds.clone().any(|i| i["streamSettings"]["security"] == "reality");
        let loopback = inbounds.filter_map(|i| {
            let ip: std::net::IpAddr = i["listen"].as_str()?.parse().ok()?;
            let port = u16::try_from(i["port"].as_u64()?).ok()?;
            ip.is_loopback().then_some(std::net::SocketAddr::new(ip, port))
        }).next();
        // REALITY may spend five seconds sampling its target before exiting with an error.
        let deadline = tokio::time::Instant::now() + if reality {
            Duration::from_secs(6)
        } else {
            Duration::from_millis(450)
        };
        let alive = loop {
            if !self.cores_running(config.get("_mihomo").is_some()) {
                break false;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break true;
            }
            let next = deadline.min(now + Duration::from_millis(150));
            if !reality && let Some(addr) = loopback
                && matches!(tokio::time::timeout_at(next, TcpStream::connect(addr)).await, Ok(Ok(_)))
            {
                break self.cores_running(config.get("_mihomo").is_some());
            }
            tokio::time::sleep_until(next).await;
        };
        if !alive {
            let mut names = vec!["xray.log".to_owned()];
            if self.mihomo.is_some() {
                names.push("mihomo/mihomo.log".into());
            }
            names.extend(profiles.iter().map(|p| format!("legacy-{}/xray.log", p.id)));
            let logs: Vec<_> = names
                .iter()
                .map(|name| {
                    let log = match std::fs::read_to_string(self.dir.join(name)) {
                        Ok(log) => log,
                        Err(e) => return format!("{name}: 读取失败：{e}"),
                    };
                    let tail: String = log
                        .chars()
                        .rev()
                        .take(1800)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    format!("{name}: {tail}")
                })
                .collect();
            bail!("代理内核启动失败：{}", logs.join("\n"));
        }
        if let Some(child) = self.mihomo.as_mut() {
            Self::wait_mihomo(child, config).await?;
        }
        self.gateway = Some(
            crate::gateway::Gateway::start(
                specs,
                self.traffic.clone(),
                self.dir.clone(),
            )
            .await?,
        );
        self.apply_ingress(config).await?;
        Ok(())
    }
    async fn wait_mihomo(child: &mut Child, config: &Value) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            ensure!(child.try_wait()?.is_none(), "Mihomo 在监听就绪前退出");
            match Self::mihomo_listeners(child, config).await {
                Ok(()) => return Ok(()),
                Err(error) if tokio::time::Instant::now() >= deadline => return Err(error),
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }
    async fn mihomo_listeners(child: &Child, config: &Value) -> Result<()> {
        let listeners = config["_mihomo"]["listeners"]
            .as_array()
            .context("缺少 Mihomo 监听配置")?;
        if listeners.is_empty() {
            return Ok(());
        }
        let mut expected = Vec::new();
        for listener in listeners {
            let tables: &[&str] = if matches!(listener["type"].as_str(), Some("tuic" | "hysteria2"))
            {
                &["udp"]
            } else if listener["udp"] == true {
                &["tcp", "udp"]
            } else {
                &["tcp"]
            };
            let port = listener["port"]
                .as_u64()
                .and_then(|p| u16::try_from(p).ok())
                .context("Mihomo 监听端口无效")?;
            expected.extend(tables.iter().map(|&table| (&listener["name"], table, port)));
        }
        let pid = child.id().context("Mihomo 已退出")?;
        #[cfg(target_os = "linux")]
        let bound = {
            let sockets: std::collections::BTreeSet<_> =
                std::fs::read_dir(format!("/proc/{pid}/fd"))?
                    .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
                    .collect();
            let mut bound = std::collections::BTreeSet::new();
            for table in expected
                .iter()
                .map(|(_, table, _)| *table)
                .collect::<std::collections::BTreeSet<_>>()
            {
                for line in std::fs::read_to_string(format!("/proc/{pid}/net/{table}"))?
                    .lines()
                    .skip(1)
                {
                    let fields: Vec<_> = line.split_whitespace().collect();
                    let Some(port) = fields
                        .get(1)
                        .and_then(|address| address.strip_prefix("0100007F:"))
                        .and_then(|hex| u16::from_str_radix(hex, 16).ok())
                    else {
                        continue;
                    };
                    if fields.get(2) == Some(&"00000000:0000")
                        && fields.get(3) == Some(&if table == "udp" { "07" } else { "0A" })
                        && fields.get(9).is_some_and(|i| {
                            sockets.contains(&PathBuf::from(format!("socket:[{i}]")))
                        })
                    {
                        bound.insert((table, port));
                    }
                }
            }
            bound
        };
        #[cfg(target_os = "macos")]
        let listing = {
            let mut command = Command::new("/usr/sbin/lsof");
            command
                .args(["-nP", "-a", "-p", &pid.to_string(), "-i", "-FfpnPT"])
                .kill_on_drop(true);
            let result = tokio::time::timeout(Duration::from_secs(5), command.output()).await??;
            ensure!(result.status.success(), "无法检测 Mihomo 监听端口归属");
            String::from_utf8_lossy(&result.stdout).into_owned()
        };
        for (name, table, port) in expected {
            #[cfg(target_os = "linux")]
            let ready = bound.contains(&(table, port));
            #[cfg(target_os = "macos")]
            let ready = lsof_listener(&listing, table, port);
            ensure!(ready, "Mihomo 监听未就绪：{name} {table}/{port}");
        }
        Ok(())
    }
    pub async fn apply(&mut self, desired: &Desired) -> Result<()> {
        let specs = crate::gateway::specs(&desired.config)?;
        if self.active.as_ref().is_some_and(|old| {
            crate::gateway::same_core_config(&old.config, &desired.config)
        }) && self.running()
            && self.gateway.as_ref().is_some_and(|g| g.limits_only(&specs))
        {
            atomic_write(&self.dir.join("active.json"), &serde_json::to_vec(desired)?)?;
            self.gateway.as_mut().unwrap().update_limits(&specs);
            self.active = Some(desired.clone());
            return Ok(());
        }
        for profile in crate::legacy_config::profiles(&desired.config)? {
            let directory = tempfile::tempdir_in(&self.dir)?;
            let candidate = directory.path().join("config.json");
            atomic_write(
                &candidate,
                &serde_json::to_vec(&crate::legacy_config::runtime_config(&profile))?,
            )?;
            validate_legacy(&self.binary, &candidate, &profile.asset_dir)
                .await
                .with_context(|| format!("旧配置 {} 预检失败", profile.name))?;
        }
        // Native TLS/QUIC listeners need certificates before core validation.
        let native_tls = specs.iter().any(|s| {
            matches!(
                s.protocol,
                Protocol::Vless | Protocol::Hysteria2 | Protocol::Tuic
            ) && s.tls.mode == "auto"
        });
        if native_tls {
            crate::website::prepare(&specs, &self.dir, &self.traffic.core_cert_updated).await?;
        }
        let candidate = self.dir.join("candidate.json");
        atomic_write(
            &candidate,
            &serde_json::to_vec_pretty(&self.xray_config(&desired.config, &specs)?)?,
        )?;
        let result = validate(&self.binary, &candidate).await;
        let _ = std::fs::remove_file(&candidate);
        result?;
        if let Some(value) = self.mihomo_config(&desired.config, &specs)? {
            let dir = self.dir.join("mihomo");
            std::fs::create_dir_all(&dir)?;
            let candidate = dir.join("candidate.json");
            atomic_write(&candidate, &serde_json::to_vec(&value)?)?;
            let result = validate_mihomo(&self.binary, &candidate, &dir).await;
            let _ = std::fs::remove_file(&candidate);
            result?;
        }
        if !native_tls {
            crate::website::prepare(&specs, &self.dir, &self.traffic.core_cert_updated).await?;
        }
        let old = self.active.clone();
        let old_specs = old
            .as_ref()
            .and_then(|d| crate::gateway::specs(&d.config).ok())
            .unwrap_or_default();
        self.stop_all().await;
        if let Err(error) = self.start_config(&desired.config, specs).await {
            self.stop_all().await;
            if let Some(old) = old {
                if let Err(restore) = self.start_config(&old.config, old_specs).await {
                    bail!("应用失败: {error}; 恢复失败: {restore}");
                }
            }
            return Err(error);
        }
        if let Err(error) =
            atomic_write(&self.dir.join("active.json"), &serde_json::to_vec(desired)?)
        {
            self.stop_all().await;
            if let Some(old) = old {
                self.start_config(&old.config, old_specs)
                    .await
                    .context("写入版本失败，恢复旧配置也失败")?;
            }
            return Err(error);
        }
        self.active = Some(desired.clone());
        Ok(())
    }
    pub async fn close(&mut self) -> Result<()> {
        self.stop_all().await;
        self.traffic.finish()
    }
    async fn stop_all(&mut self) {
        if let Some(mut gateway) = self.gateway.take() {
            gateway.close().await;
        }
        stop(&mut self.child).await;
        stop(&mut self.mihomo).await;
        for child in &mut self.legacy {
            stop(child).await;
        }
        self.legacy.clear();
    }
}

#[cfg(any(target_os = "macos", test))]
fn lsof_listener(text: &str, protocol: &str, port: u16) -> bool {
    text.split("\nf").skip(1).any(|record| {
        let lines: Vec<_> = record.lines().collect();
        lines.contains(&format!("P{}", protocol.to_uppercase()).as_str())
            && lines.contains(&format!("n127.0.0.1:{port}").as_str())
            && (protocol == "udp" || lines.contains(&"TST=LISTEN"))
    })
}

#[derive(serde::Deserialize)]
pub struct ProbeRequest {
    pub mode: String,
    #[serde(default)]
    pub url: String,
}

fn probe_share(line: &Line, doc: &Document, local: bool) -> Result<String> {
    if !local {
        return compiler::share(line, doc);
    }
    // A NAT host may not be able to reach its own public address.
    let mut line = line.clone();
    line.access.host = "127.0.0.1".into();
    line.access.publish_host.clear();
    line.access.publish_port = None;
    compiler::share_internal(&line, doc)
}

fn probe_tcp_endpoint(line: &Line, node: &Node, local: bool) -> String {
    let (host, port) = if local { ("127.0.0.1".into(), line.hops[0].port) }
        else { crate::access::public_endpoint(line, node) };
    compiler::address(&host, port)
}

fn validate_probe_url(raw: &str) -> Result<url::Url> {
    let url = url::Url::parse(raw).context("请输入 HTTP/HTTPS 探测地址")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none(),
        "探测地址必须为 HTTP/HTTPS 且不含凭据"
    );
    Ok(url)
}

async fn wait_local_socks(child: &mut Child, port: u16, label: &str) -> Result<reqwest::Client> {
    let mut ready = false;
    for _ in 0..40 {
        if child.try_wait()?.is_some() {
            bail!("{label}提前退出");
        }
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ensure!(ready, "{label}本地 SOCKS 监听未在 2 秒内就绪");
    Ok(reqwest::Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::all(format!("socks5h://127.0.0.1:{port}"))?)
        .timeout(Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()?)
}

pub async fn probe(
    binary: &Path,
    line: &Line,
    doc: &Document,
    request: &ProbeRequest,
    local_node: Option<&str>,
) -> Result<Value> {
    let label = probe_label(line, doc, request, local_node)?;
    let mut result = probe_inner(binary, line, doc, request, local_node, None)
        .await
        .map_err(|e| anyhow::anyhow!("{label}\n{}", crate::diagnostics::redact(&format!("{e:#}"))))?;
    result["detail"] = json!(format!("{label}\n{}", result["detail"].as_str().unwrap_or("")));
    Ok(result)
}

/// Exercise the published address, including its public port and SNI, even on the local panel.
pub async fn probe_core_link(binary: &Path, line: &Line, doc: &Document, url: &str, udp: bool) -> Result<Value> {
    let request = ProbeRequest { mode: "http".into(), url: url.into() };
    probe_inner(binary, line, doc, &request, None, Some(udp)).await
        .map_err(|e| anyhow::anyhow!("{}：{}", line.name, crate::diagnostics::redact(&format!("{e:#}"))))
}

async fn received_http(response: &mut reqwest::Response) -> Result<()> {
    if response.status() != reqwest::StatusCode::NO_CONTENT && response.content_length() != Some(0) {
        let first = response.chunk().await?;
        ensure!(first.is_some_and(|bytes| !bytes.is_empty()), "HTTP 探测响应缺少内容");
    }
    Ok(())
}

async fn probe_udp_dns(port: u16, resolver: std::net::SocketAddrV4) -> Result<()> {
    let mut control = TcpStream::connect(("127.0.0.1", port)).await?;
    control.write_all(&[5, 1, 0]).await?;
    let mut auth = [0; 2];
    control.read_exact(&mut auth).await?;
    ensure!(auth == [5, 0], "SOCKS5 握手失败");
    control.write_all(&[5, 3, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    let mut relay = [0; 10];
    control.read_exact(&mut relay).await?;
    ensure!(relay[..4] == [5, 0, 0, 1], "SOCKS5 UDP 关联失败");
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    socket.connect(("127.0.0.1", u16::from_be_bytes([relay[8], relay[9]]))).await?;
    let mut packet = vec![0, 0, 0, 1];
    packet.extend(resolver.ip().octets());
    packet.extend(resolver.port().to_be_bytes());
    let tx: [u8; 2] = rand::random();
    packet.extend(tx);
    // One recursive DNS question for the root NS records.
    packet.extend([1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 1]);
    socket.send(&packet).await?;
    let mut reply = [0; 2048];
    let n = socket.recv(&mut reply).await?;
    ensure!(n > packet.len() && reply[..12] == packet[..12] && reply[12] & 0xfa == 0x80
        && reply[13] & 15 == 0 && reply[14..16] == [0, 1] && reply[16..18] != [0, 0]
        && reply[22..27] == packet[22..], "未收到匹配的 UDP DNS 应答");
    Ok(())
}

fn probe_label(line: &Line, doc: &Document, request: &ProbeRequest, local_node: Option<&str>) -> Result<String> {
    let entry = line.hops.first().context("无入口")?;
    let node = doc.nodes.iter().find(|n| n.id == entry.node_id).context("入口节点不存在")?;
    let local = local_node == Some(node.id.as_str());
    let (endpoint, sni) = if request.mode == "http" {
        let proxy = crate::external::mihomo(&probe_share(line, doc, local)?, "probe")?;
        (compiler::address(proxy["server"].as_str().context("入口地址为空")?, proxy["port"].as_u64().context("入口端口为空")? as u16),
         proxy["servername"].as_str().or_else(|| proxy["sni"].as_str()).unwrap_or("").to_string())
    } else {
        (probe_tcp_endpoint(line, node, local), String::new())
    };
    Ok(format!("{}：{} {endpoint}{}{}", line.name,
        if local { "本机入口" } else { "公网入口" },
        if sni.is_empty() { String::new() } else { format!(" · SNI {sni}") },
        if request.url.is_empty() { String::new() } else { format!(" → {}", request.url) }))
}

async fn probe_inner(
    binary: &Path,
    line: &Line,
    doc: &Document,
    request: &ProbeRequest,
    local_node: Option<&str>,
    core_check: Option<bool>,
) -> Result<Value> {
    let verify_udp = core_check == Some(true);
    let start = std::time::Instant::now();
    ensure!(line.enabled, "线路已停用");
    let entry = line.hops.first().context("无入口")?;
    let node = doc
        .nodes
        .iter()
        .find(|n| n.id == entry.node_id)
        .context("入口节点不存在")?;
    let local = local_node == Some(node.id.as_str());
    let detail = match request.mode.as_str() {
        "tcp" => {
            tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(probe_tcp_endpoint(line, node, local))).await??;
            "入口 TCP 可以建立连接；未验证代理认证或业务响应".into()
        }
        "http" => {
            let url = validate_probe_url(&request.url)?;
            let temp = tempfile::tempdir()?;
            // Reserve a random local port, then start the short-lived SOCKS probe process.
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let port = listener.local_addr()?.port();
            drop(listener);
            let share = probe_share(line, doc, local)?;
            let outbound = compiler::external_outbound(&share, "probe")?;
            let sidecar = compiler::needs_mihomo(&outbound);
            let mut config = if sidecar {
                let proxy = crate::external::mihomo(&share, "probe")?;
                json!({"listeners":[{"name":"probe-in","type":"socks","listen":"127.0.0.1","port":port,"proxy":"probe"}],"proxies":[proxy],"mode":"rule","rules":["MATCH,REJECT"],"log-level":"warning"})
            } else {
                json!({"log":{"loglevel":"debug"},"inbounds":[{"listen":"127.0.0.1","port":port,"protocol":"socks","settings":{"auth":"noauth","udp":verify_udp}}],"outbounds":[outbound]})
            };
            if sidecar && verify_udp { config["listeners"][0]["udp"] = json!(true); }
            let file = temp.path().join("probe.json");
            atomic_write(&file, &serde_json::to_vec(&config)?)?;
            let mut child = Some(if sidecar {
                validate_mihomo(binary, &file, temp.path()).await?;
                spawn_core(
                    mihomo_command(binary, &file, temp.path()),
                    &temp.path().join("probe.log"),
                    &config,
                )?
            } else {
                validate(binary, &file).await?;
                spawn_xray(binary, &file, &temp.path().join("probe.log"), &config)?
            });
            let result = async {
                let client = wait_local_socks(child.as_mut().unwrap(), port, "探测内核").await?;
                let mut response = match client.get(url).send().await {
                    Ok(response) => response,
                    Err(error) if core_check.is_some() => {
                        return Ok((format!("原链接 HTTP 传输失败：{error}"), Some("http")));
                    }
                    Err(error) => return Err(error.into()),
                };
                if core_check.is_some() && !response.status().is_success() {
                    return Ok((format!("探测目标返回 HTTP {}", response.status()), Some("target")));
                }
                ensure!(
                    response.status().is_success(),
                    "已收到响应，但 HTTP 状态为 {}",
                    response.status()
                );
                if core_check.is_some() {
                    if let Err(error) = received_http(&mut response).await {
                        return Ok((format!("原链接 HTTP 响应未完成：{error:#}"), Some("http")));
                    }
                }
                if verify_udp {
                    let dns = std::net::SocketAddrV4::new(std::net::Ipv4Addr::new(1, 1, 1, 1), 53);
                    let udp = tokio::time::timeout(Duration::from_secs(6), probe_udp_dns(port, dns)).await;
                    let error = match udp {
                        Ok(Ok(())) => None,
                        Ok(Err(e)) => Some(format!("UDP DNS 探测失败：{e:#}")),
                        Err(_) => Some("UDP DNS 探测超时".to_owned()),
                    };
                    if let Some(error) = error {
                        return Ok((format!("HTTP {}，{error}（{dns}）", response.status()), Some("udp")));
                    }
                    return Ok((format!("HTTP {}，UDP DNS {dns} 应答通过", response.status()), None));
                }
                Ok::<_, anyhow::Error>((format!(
                    "{} → 完整线路 → 探测目标，HTTP {}（不代表 UDP 已验证）",
                    if local {
                        "本机入口"
                    } else {
                        "实际入口"
                    },
                    response.status().as_u16()
                ), None))
            }
            .await;
            stop(&mut child).await;
            let (detail, incomplete) = result.map_err(|e| {
                let log =
                    std::fs::read_to_string(temp.path().join("probe.log")).unwrap_or_default();
                anyhow::anyhow!(
                    "{e:#}; Xray: {}",
                    log.chars()
                        .rev()
                        .take(1800)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect::<String>()
                )
            })?;
            if let Some(stage) = incomplete {
                return Ok(json!({"ok":false,"stage":stage,"detail":crate::diagnostics::redact(&detail)}));
            }
            detail
        }
        _ => bail!("未知探测模式"),
    };
    Ok(
        json!({"ok":true,"latency_ms":start.elapsed().as_millis(),"detail":detail,"checked_at":now()}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn certificate_reload_retries_the_sidecar_and_preserves_the_primary_pid() -> Result<()> {
        use std::sync::atomic::Ordering;
        if std::env::var_os("CHAIN_MIHOMO_BIN").is_some() {
            let status = Command::new(std::env::current_exe()?)
                .args(["--exact", "runtime::tests::certificate_reload_retries_the_sidecar_and_preserves_the_primary_pid"])
                .env_remove("CHAIN_MIHOMO_BIN").status().await?;
            ensure!(status.success(), "隔离的证书重载用例失败");
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let bin = root.path().join("bin");
        let dir = root.path().join("mihomo");
        std::fs::create_dir(&bin)?;
        std::fs::create_dir(&dir)?;
        let stub = bin.join("mihomo");
        std::fs::write(&stub, "#!/bin/sh\nif [ \"$5\" = -t ]; then test ! -e \"$4/fail-check\"; exit $?; fi\nexec sleep 60\n")?;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700))?;
        let mut managed = ManagedXray::new(bin.join("xray"), root.path().into())?;
        let sleeper = || {
            let mut cmd = Command::new("sleep");
            cmd.arg("60").kill_on_drop(true);
            spawn_owned(cmd)
        };
        managed.child = Some(sleeper()?);
        managed.mihomo = Some(sleeper()?);
        managed.active = Some(Desired { revision: "live".into(), config: json!({"_mihomo":{"listeners":[]}}) });
        let main = managed.child.as_ref().unwrap().id();
        let old = managed.mihomo.as_ref().unwrap().id();
        let result = async {
            managed.reload_core_certificate().await?;
            ensure!(managed.mihomo.as_ref().unwrap().id() == old, "无续期时不应重启");
            managed.traffic.core_cert_updated.store(true, Ordering::Release);
            std::fs::write(dir.join("fail-check"), b"")?;
            ensure!(managed.reload_core_certificate().await.is_err() && managed.running(), "预检失败须保留旧进程");
            ensure!(managed.mihomo.as_ref().unwrap().id() == old, "预检期间侧车发生替换");
            std::fs::remove_file(dir.join("fail-check"))?;
            managed.reload_core_certificate().await?;
            ensure!(managed.mihomo.as_ref().unwrap().id() != old && managed.running(), "重试未接管侧车");
            ensure!(managed.child.as_ref().unwrap().id() == main, "证书续期中断了 Xray");
            Ok::<_, anyhow::Error>(())
        }.await;
        managed.close().await?;
        result
    }

    #[tokio::test]
    async fn reality_startup_reports_a_crashed_child_before_the_sampling_window() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let binary = dir.path().join("fixture-xray");
        std::fs::write(&binary, "#!/bin/sh\necho 'sample target failed' >&2\nexit 1\n")?;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700))?;
        let mut managed = ManagedXray::new(binary, dir.path().into())?;
        let config = json!({"inbounds":[{"streamSettings":{"security":"reality"}}]});
        let result = tokio::time::timeout(Duration::from_secs(3), managed.start_config(&config, vec![])).await;
        managed.close().await?;
        let error = result?.unwrap_err();
        assert!(format!("{error:#}").contains("sample target failed"), "{error:#}");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires CHAIN_TEST_XRAY and isolated loopback ports"]
    async fn core_verification_uses_real_socks_udp_and_rejects_wrong_dns_answers() -> Result<()> {
        let binary = PathBuf::from(std::env::var("CHAIN_TEST_XRAY")?);
        let dir = tempfile::tempdir()?;
        let port = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let config = dir.path().join("socks.json");
        let socks_cfg = json!({"inbounds":[{"listen":"127.0.0.1","port":port,"protocol":"socks",
            "settings":{"auth":"noauth","udp":true}}],"outbounds":[{"protocol":"freedom"}]});
        atomic_write(&config, &serde_json::to_vec(&socks_cfg)?)?;
        let dns = UdpSocket::bind("127.0.0.1:0").await?;
        let std::net::SocketAddr::V4(address) = dns.local_addr()? else { unreachable!() };
        let mut child = Some(spawn_xray(&binary,&config,&dir.path().join("core.log"),&socks_cfg)?);
        let server = tokio::spawn(async move {
            for valid in [true, false] {
                let mut buf = [0u8;512];
                let (n, client) = dns.recv_from(&mut buf).await?;
                ensure!(n == 17 && buf[12..n] == [0,0,2,0,1],"unexpected DNS question");
                let mut reply = buf[..n].to_vec();
                reply[2..4].copy_from_slice(&[0x81,0x80]);
                reply[7]=1;
                reply.extend([0xc0,0x0c,0,2,0,1,0,0,0,5,0,1,0]);
                if !valid {reply[0] ^= 1;}
                dns.send_to(&reply,client).await?;
            }
            Ok::<_,anyhow::Error>(())
        });
        let result = tokio::time::timeout(Duration::from_secs(12),async {
            while TcpStream::connect(("127.0.0.1",port)).await.is_err() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            probe_udp_dns(port,address).await?;
            ensure!(probe_udp_dns(port,address).await.is_err(),"错误 DNS 事务不能通过验收");
            Ok::<_,anyhow::Error>(())
        }).await;
        server.abort(); let _ = server.await;
        stop(&mut child).await;
        result?
    }

    #[tokio::test]
    #[ignore = "requires CHAIN_TEST_XRAY, CHAIN_MIHOMO_BIN and isolated loopback ports"]
    async fn mihomo_readiness_uses_current_tcp_and_udp_ownership_with_or_without_logs() -> Result<()>
    {
        let binary = PathBuf::from(std::env::var("CHAIN_TEST_XRAY")?);
        let dir = tempfile::tempdir()?;
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        let address = udp.local_addr()?;
        let config = Desired {
            revision: id(),
            config: json!({
                "inbounds":[], "outbounds":[{"protocol":"freedom"}],
                "_mihomo":{"mode":"rule","log-level":"warning","rules":["MATCH,DIRECT"],
                    "listeners":[{"name":"owned","listen":"127.0.0.1","port":address.port(),"type":"socks","udp":true,"proxy":"DIRECT"}]}
            }),
        };
        std::fs::write(dir.path().join("logging-disabled"), b"disabled")?;
        let mut runtime = ManagedXray::new(binary.clone(), dir.path().into())?;
        let error = runtime
            .apply(&config)
            .await
            .expect_err("a different process owns the UDP port");
        assert!(error.to_string().contains("Mihomo"), "{error:#}");
        assert!(!runtime.running() && runtime.active.is_none());
        assert!(!dir.path().join("mihomo/mihomo.log").exists());
        drop(udp);
        runtime.apply(&config).await?;
        async fn greeting(address: std::net::SocketAddr) -> Result<()> {
            let mut client = tokio::net::TcpStream::connect(address).await?;
            client.write_all(&[5, 1, 0]).await?;
            let mut reply = [0; 2];
            client.read_exact(&mut reply).await?;
            ensure!(reply == [5, 0], "SOCKS 握手失败");
            Ok(())
        }
        greeting(address).await?;
        runtime.close().await?;
        drop(runtime);
        std::fs::remove_file(dir.path().join("logging-disabled"))?;
        std::fs::write(
            dir.path().join("mihomo/mihomo.log"),
            b"previous process: listen err:\n",
        )?;
        let mut restored = ManagedXray::open(binary, dir.path().into()).await?;
        greeting(address).await?;
        restored.close().await?;
        Ok(())
    }
    #[tokio::test]
    #[ignore = "requires CHAIN_TEST_XRAY and isolated loopback ports"]
    async fn http_probe_follows_redirects_but_rejects_loops_and_http_errors() -> Result<()> {
        let binary = PathBuf::from(std::env::var("CHAIN_TEST_XRAY")?);
        let dir = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0u8; 4096];
                let n = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..n]);
                let response = if request.starts_with("GET /start ") {
                    "HTTP/1.1 301 Moved Permanently\r\nLocation: /finish\r\n"
                } else if request.starts_with("GET /loop ") {
                    "HTTP/1.1 302 Found\r\nLocation: /loop\r\n"
                } else if request.starts_with("GET /error ") {
                    "HTTP/1.1 503 Service Unavailable\r\n"
                } else { "HTTP/1.1 200 OK\r\n" };
                let _ = stream.write_all(format!("{response}Content-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await;
            }
        });
        let proxy_port = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let proxy_cfg = json!({"inbounds":[{"listen":"127.0.0.1","port":proxy_port,"protocol":"socks","settings":{"auth":"password","accounts":[{"user":"u","pass":"p"}]}}],"outbounds":[{"protocol":"freedom"}]});
        let proxy_file = dir.path().join("entry.json");
        atomic_write(&proxy_file, &serde_json::to_vec(&proxy_cfg)?)?;
        let mut entry_child = Some(spawn_xray(&binary, &proxy_file, &dir.path().join("entry.log"), &proxy_cfg)?);
        let node: Node = serde_json::from_value(json!({"id":"node","name":"fixture","host":"127.0.0.1",
            "token_hash":"test","reality":Reality::new("example.com:443".into(), "example.com".into())}))?;
        let line: Line = serde_json::from_value(json!({"id":id(),"name":"redirect fixture","kind":"vless",
            "hops":[{"node_id":"node","port":proxy_port,"uuid":id()}],
            "access":{"protocol":"socks","username":"u","password":"p"}}))?;
        let doc = Document { nodes:vec![node], lines:vec![line.clone()], ..Default::default() };
        let result = async {
            wait_local_socks(entry_child.as_mut().unwrap(), proxy_port, "测试入口").await?;
            let request = |path| ProbeRequest { mode:"http".into(), url:format!("http://{address}/{path}") };
            let passed = probe(&binary, &line, &doc, &request("start"), None).await?;
            ensure!(passed["ok"] == true && passed["detail"].as_str().unwrap().contains("HTTP 200"), "redirect must reach its final response");
            let loop_error = probe(&binary, &line, &doc, &request("loop"), None).await.unwrap_err();
            ensure!(format!("{loop_error:#}").contains("redirect"), "redirect loops must remain failures");
            let http_error = probe(&binary, &line, &doc, &request("error"), None).await.unwrap_err();
            ensure!(format!("{http_error:#}").contains("503"), "HTTP errors must remain failures");
            atomic_write(&dir.path().join("xray.json"), &serde_json::to_vec(&json!({"outbounds":[{"tag":format!("line-{}-out",line.id),"protocol":"freedom"}]}))?)?;
            let outbound = diagnose_path(&binary, dir.path(), &line.id, &request("start").url).await?;
            ensure!(outbound["result"]["ok"] == true, "outbound diagnosis must follow redirects too");
            Ok::<_, anyhow::Error>(())
        }.await;
        stop(&mut entry_child).await;
        server.abort();
        let _ = server.await;
        let _released = std::net::TcpListener::bind(address)?;
        result
    }

    #[tokio::test]
    #[ignore = "requires CHAIN_TEST_XRAY and isolated loopback ports"]
    async fn legacy_real_core_keeps_two_users_and_recovers_after_rejection() -> Result<()> {
        let binary = PathBuf::from(std::env::var("CHAIN_TEST_XRAY")?);
        let dir = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let destination = listener.local_addr()?;
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut bytes = [0u8; 4096];
                let _ = stream.read(&mut bytes).await;
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nlegacy-ok").await;
            }
        });
        let port = {
            let socket = std::net::TcpListener::bind("127.0.0.1:0")?;
            socket.local_addr()?.port()
        };
        eprintln!(
            "legacy test directory={} proxy_port={} destination={}",
            dir.path().display(),
            port,
            destination
        );
        let profile = LegacyConfig {
            id: id(),
            node_id: "test".into(),
            name: "3x-ui fixture".into(),
            enabled: true,
            asset_dir: String::new(),
            source_inbounds: Vec::new(),
            config: json!({"log":{"loglevel":"warning"},"inbounds":[{"listen":"127.0.0.1","port":port,"protocol":"http",
                "settings":{"accounts":[{"user":"first","pass":"first-secret"},{"user":"second","pass":"second-secret"}]},
                "sniffing":{"enabled":true,"destOverride":["http","tls"]}}],
                "outbounds":[{"tag":"direct","protocol":"freedom"}],
                "routing":{"rules":[{"type":"field","ip":["127.0.0.0/8"],"outboundTag":"direct"}]},
                "transport":null,"reverse":null,"fakeDns":null}),
        };
        let mut config = compiler::empty_config();
        config["_legacy"] = json!([profile]);
        let desired = Desired {
            revision: id(),
            config,
        };
        let mut runtime = ManagedXray::open(binary.clone(), dir.path().into()).await?;
        let result = async {
            runtime.apply(&desired).await?;
            eprintln!(
                "legacy test core_pids={:?}",
                runtime
                    .legacy
                    .iter()
                    .filter_map(|c| c.as_ref().and_then(|c| c.id()))
                    .collect::<Vec<_>>()
            );
            for user in ["first", "second"] {
                let proxy = reqwest::Proxy::http(format!("http://127.0.0.1:{port}"))?
                    .basic_auth(user, &format!("{user}-secret"));
                let client = reqwest::Client::builder()
                    .proxy(proxy)
                    .timeout(Duration::from_secs(5))
                    .build()?;
                ensure!(
                    client
                        .get(format!("http://{destination}/test"))
                        .send()
                        .await?
                        .text()
                        .await?
                        == "legacy-ok",
                    "用户凭据未保留"
                );
            }
            let old_pid = runtime.legacy[0].as_ref().unwrap().id();
            let mut bad = desired.clone();
            bad.revision = id();
            bad.config["_legacy"][0]["config"]["inbounds"][0]["protocol"] =
                json!("unsupported-fixture");
            ensure!(runtime.apply(&bad).await.is_err(), "无效内核配置必须拒绝");
            ensure!(
                runtime.running() && runtime.legacy[0].as_ref().unwrap().id() == old_pid,
                "预检失败不应停止运行中的代理"
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
        runtime.close().await?;
        let reopened = if result.is_ok() {
            Some(ManagedXray::open(binary, dir.path().into()).await)
        } else {
            None
        };
        let restart_result = match reopened {
            Some(Ok(mut runtime)) => {
                let running = runtime.running();
                runtime.close().await?;
                ensure!(running, "重启未恢复迁移配置");
                Ok(())
            }
            Some(Err(error)) => Err(error),
            None => Ok(()),
        };
        server.abort();
        let _ = server.await;
        let _released_proxy = std::net::TcpListener::bind(("127.0.0.1", port))?;
        let _released_destination = std::net::TcpListener::bind(destination)?;
        result?;
        restart_result
    }

    #[test]
    fn local_probe_preserves_credentials_and_sni_without_changing_public_links() {
        let node: Node = serde_json::from_value(json!({
            "id":"local", "name":"local", "host":"198.51.100.1", "token_hash":"",
            "reality":Reality::new("example.com:443".into(), "example.com".into())
        }))
        .unwrap();
        let doc = Document {
            nodes: vec![node],
            ..Default::default()
        };
        let mut line: Line = serde_json::from_value(json!({
            "id":"line", "name":"line", "kind":"vless",
            "hops":[{"node_id":"local", "port":443, "uuid":id()}],
            "access":{"host":"origin.example.com", "publish_host":"public.example.com",
                "publish_port":8443, "password":"test-password"}
        }))
        .unwrap();
        for (protocol, network) in [
            (Protocol::Vless, "tcp"), (Protocol::Vmess, "tcp"), (Protocol::Hysteria2, "tcp"),
            (Protocol::Vless, "ws"), (Protocol::Trojan, "ws"), (Protocol::Vmess, "ws"),
        ] {
            line.access.protocol = protocol.clone();
            line.access.transport.network = network.into();
            if network == "ws" {
                line.access.transport.path = "/probe/ws".into();
                line.access.transport.host = "ws.example.com".into();
            }
            if protocol != Protocol::Vless || network == "ws" {
                line.access.tls.mode = "manual".into();
                line.access.tls.domain = "example.com".into();
            }
            let public = compiler::share(&line, &doc).unwrap();
            assert_eq!(probe_share(&line, &doc, false).unwrap(), public);
            let mut expected = crate::external::mihomo(&public, "probe").unwrap();
            expected["server"] = json!("127.0.0.1");
            expected["port"] = json!(443);
            let local = probe_share(&line, &doc, true).unwrap();
            assert_eq!(crate::external::mihomo(&local, "probe").unwrap(), expected);
            if network == "ws" {
                let out = compiler::external_outbound(&local, "probe").unwrap();
                assert_eq!(out["streamSettings"]["wsSettings"], json!({"path":"/probe/ws","host":"ws.example.com"}));
                assert_eq!(out["streamSettings"]["tlsSettings"]["serverName"], "example.com");
            }
            assert_eq!(compiler::share(&line, &doc).unwrap(), public);
            let request = ProbeRequest { mode: "http".into(), url: "https://check.example/".into() };
            let label = probe_label(&line, &doc, &request, Some("local")).unwrap();
            assert!(label.contains("本机入口 127.0.0.1:443"), "{label}");
            assert!(label.contains("SNI example.com"), "{label}");
            assert!(label.contains("https://check.example/"));
            assert!(!label.contains(&line.hops[0].uuid));
            assert!(!label.contains("test-password"));
            assert!(!label.contains(&doc.nodes[0].reality.short_id));
            assert!(probe_label(&line, &doc, &request, None).unwrap().contains("公网入口 public.example.com:8443"));
            let tcp = ProbeRequest { mode: "tcp".into(), url: String::new() };
            assert!(probe_label(&line, &doc, &tcp, Some("local")).unwrap().contains("本机入口 127.0.0.1:443"));
            assert!(probe_label(&line, &doc, &tcp, None).unwrap().contains("公网入口 public.example.com:8443"));
        }
    }

    #[test]
    fn macos_listener_requires_matching_socket_and_state() {
        let sockets = "p42\nf5\nPTCP\nn127.0.0.1:54321\nTST=LISTEN\nf6\nPUDP\nn127.0.0.1:54322\n";
        assert!(lsof_listener(sockets, "tcp", 54321));
        assert!(lsof_listener(sockets, "udp", 54322));
        assert!(!lsof_listener(sockets, "tcp", 54322));
        assert!(!lsof_listener(&sockets.replace("LISTEN", "ESTABLISHED"), "tcp", 54321));
        assert!(!lsof_listener(&sockets.replace("127.0.0.1", "*"), "tcp", 54321));
    }

    #[test]
    fn automatic_certificates_follow_the_core_terminating_tls() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = ManagedXray {
            binary: "xray".into(),
            dir: dir.path().into(),
            child: None,
            mihomo: None,
            legacy: Vec::new(),
            active: None,
            traffic: crate::gateway::Book::open(dir.path()).unwrap(),
            gateway: None,
        };
        let mut config = json!({
            "inbounds":[{"tag":"line-test-in","protocol":"socks"}],
            "_chain":[{"id":"test","port":20000,"backend":50000,"meter":{"port":20001,"backend":50001,"password":"test-secret"},"kind":"vless","protocol":"hysteria2","network":"udp","limits":{},"tls":{"mode":"auto","domain":"cert.example.com"}}],
            "_mihomo":{"listeners":[{"name":"line-test-in","type":"hysteria2"},
                {"name":"line-test-probe-in","type":"hysteria2"}],"proxies":[]}
        });
        let cert = dir
            .path()
            .join("tls-live/cert.example.com/fullchain.pem");
        let specs = crate::gateway::specs(&config).unwrap();
        let current = runtime.xray_config(&config, &specs).unwrap();
        assert!(current["inbounds"][0].get("streamSettings").is_none());
        assert_eq!(
            runtime.mihomo_config(&config, &specs).unwrap().unwrap()["listeners"][0]["certificate"],
            json!(cert)
        );
        assert_eq!(
            runtime.mihomo_config(&config, &specs).unwrap().unwrap()["listeners"][1]["certificate"],
            json!(cert)
        );
        config["_chain"][0]["protocol"] = json!("vless");
        config["inbounds"] = json!([{"tag":"line-test-in"},{"tag":"line-test-probe-in"}]);
        let specs = crate::gateway::specs(&config).unwrap();
        let native = runtime.xray_config(&config, &specs).unwrap();
        for inbound in native["inbounds"].as_array().unwrap() {
            let pair = &inbound["streamSettings"]["tlsSettings"]["certificates"][0];
            assert_eq!(pair["certificateFile"], json!(cert));
            assert_eq!(pair["ocspStapling"], 3600);
        }
    }
}

/// Probe only the applied outbound route, keeping the live listener and accounting bridge intact.
pub async fn diagnose_path(binary: &Path, dir: &Path, line: &str, target: &str) -> Result<Value> {
    uuid::Uuid::parse_str(line)?;
    let url = validate_probe_url(target)?;
    let config: Value = serde_json::from_slice(&std::fs::read(dir.join("xray.json"))?)?;
    let tag = format!("line-{line}-out");
    ensure!(config["outbounds"].as_array().is_some_and(|o| o.iter().any(|o| o["tag"] == tag)), "该节点没有此代理的已应用出口");
    let temporary = tempfile::tempdir()?;
    let port = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let mut isolated = json!({"log":{"loglevel":"debug"},"inbounds":[{"tag":"diagnostic","listen":"127.0.0.1","port":port,"protocol":"socks","settings":{"auth":"noauth"}}],"outbounds":config["outbounds"],"routing":{"rules":[{"type":"field","inboundTag":["diagnostic"],"outboundTag":tag}]}});
    if config["dns"].is_object() { isolated["dns"] = config["dns"].clone(); }
    let path = temporary.path().join("probe.json"); atomic_write(&path, &serde_json::to_vec(&isolated)?)?;
    validate(binary, &path).await?;
    let log = temporary.path().join("probe.log");
    let mut child = Some(spawn_xray(binary, &path, &log, &isolated)?);
    let result = async {
        let client = wait_local_socks(child.as_mut().unwrap(), port, "诊断内核").await?;
        let response = client.get(url).send().await?;
        ensure!(response.status().is_success(), "目标返回 HTTP {}",response.status());
        Ok::<_,anyhow::Error>(format!("出口实际收到 HTTP {}；没有验证公网入口或本机计量转发桥",response.status()))
    }.await;
    stop(&mut child).await;
    tokio::task::yield_now().await;
    let detail = match result {Ok(v)=>json!({"ok":true,"detail":v}), Err(e)=>json!({"ok":false,"detail":crate::diagnostics::redact(&format!("{e:#}\n{}",std::fs::read_to_string(&log).unwrap_or_default()))})};
    Ok(json!({"stage":"本机出口 → 后续代理 → 检查网站","result":detail,"checked_at":now(),"note":"独立诊断进程使用 debug 日志，完成即退出；未重启运行中的代理。出口成功而整链失败时，继续检查入口与本机转发。"}))
}
