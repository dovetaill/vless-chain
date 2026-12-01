use super::package;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    time::Duration,
};

pub const OWNER: &str = "chain-panel-installer-v1";
const STAGE_OWNER: &str = "chain-private-release-stage-v1";

pub fn atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let mut temporary = tempfile::NamedTempFile::new_in(path.parent().context("缺少父目录")?)?;
    temporary.write_all(bytes)?;
    match fs::symlink_metadata(path) {
        Ok(old) => {
            ensure!(old.is_file(), "拒绝替换链接或特殊文件：{}", path.display());
            let created = temporary.as_file().metadata()?;
            if (old.uid(), old.gid()) != (created.uid(), created.gid()) {
                ensure!(
                    unsafe { libc::fchown(temporary.as_file().as_raw_fd(), old.uid(), old.gid()) }
                        == 0,
                    "无法保留文件属主和属组"
                );
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

pub(super) fn ordinary(path: &Path) -> Result<()> {
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(info) => ensure!(
                !info.file_type().is_symlink(),
                "路径包含符号链接：{}",
                ancestor.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

pub fn release_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c)),
        "发行目录名称无效"
    );
    Ok(())
}

pub struct Manager {
    pub root: PathBuf,
    pub base: PathBuf,
}

enum UpdateSource<'a> {
    Directory(&'a Path),
    Archive {
        path: &'a Path,
        version: Option<&'a str>,
        latest_xray_work: Option<&'a Path>,
    },
}

impl Manager {
    pub fn open(root: &Path) -> Result<Self> {
        let root = root.canonicalize()?;
        ensure!(
            root != Path::new("/") || unsafe { libc::geteuid() } == 0,
            "运维需要 root 或 sudo"
        );
        let base = root.join("opt/chain");
        ordinary(&base)?;
        let manager = Self { root, base };
        manager.state()?;
        Ok(manager)
    }
    pub fn path(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }
    pub fn live(&self) -> bool {
        self.root == Path::new("/")
    }
    pub fn state(&self) -> Result<Value> {
        let path = self.base.join(".chain-install.json");
        ordinary(&path)?;
        ensure!(fs::metadata(&path)?.len() <= 1024 * 1024, "安装状态过大");
        let state: Value = serde_json::from_reader(File::open(path)?)?;
        ensure!(state["owner"] == OWNER, "安装目录归属不匹配");
        let roles = state["roles"].as_object().context("安装状态缺少组件")?;
        for (role, item) in roles {
            ensure!(
                matches!(role.as_str(), "panel" | "agent"),
                "安装状态包含未知组件"
            );
            release_name(item["current"].as_str().context("当前版本缺失")?)?;
            package::version(item["version"].as_str().context("组件版本缺失")?)?;
        }
        Ok(state)
    }
    pub fn lock(&self) -> Result<File> {
        let path = self.base.join(".install.lock");
        ordinary(&path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        ensure!(file.metadata()?.is_file(), "安装锁不是普通文件");
        ensure!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
            "已有安装或运维任务运行"
        );
        Ok(file)
    }
    pub(super) fn link(&self, role: &str, release: &str) -> Result<()> {
        release_name(release)?;
        let temporary = tempfile::Builder::new()
            .prefix(".link-")
            .tempdir_in(&self.base)?;
        let link = temporary.path().join("current");
        symlink(format!("releases/{release}"), &link)?;
        fs::rename(link, self.base.join(format!("current-{role}")))?;
        File::open(&self.base)?.sync_all()?;
        Ok(())
    }
    pub fn roles(&self, state: &Value, component: Option<&str>) -> Result<Vec<String>> {
        let roles = state["roles"].as_object().context("安装状态无效")?;
        ensure!(!roles.is_empty(), "尚未安装组件");
        if let Some(role) = component {
            ensure!(
                matches!(role, "panel" | "agent") && roles.contains_key(role),
                "尚未安装指定组件"
            );
        }
        Ok(["panel", "agent"]
            .into_iter()
            .filter(|role| {
                roles.contains_key(*role) && component.is_none_or(|c| c == *role)
            })
            .map(str::to_owned)
            .collect())
    }
    pub async fn update(&self, source: &Path, component: Option<&str>) -> Result<()> {
        self.update_checked(UpdateSource::Directory(source), component, |role| self.healthy(role))
            .await
    }
    pub async fn update_archive(
        &self,
        path: &Path,
        version: Option<&str>,
        latest_xray_work: Option<&Path>,
        component: Option<&str>,
    ) -> Result<()> {
        let source = UpdateSource::Archive { path, version, latest_xray_work };
        self.update_checked(source, component, |role| self.healthy(role)).await
    }
    pub(super) fn release_stage(&self) -> Result<tempfile::TempDir> {
        let releases = self.base.join("releases");
        ordinary(&releases)?;
        let stage = tempfile::Builder::new().prefix(".install-").tempdir_in(releases)?;
        fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o700))?;
        fs::write(stage.path().join(".chain-owner"), STAGE_OWNER)?;
        Ok(stage)
    }
    pub(super) fn publish_stage(
        &self,
        source: &Path,
        manifest: &package::Manifest,
    ) -> Result<(String, PathBuf)> {
        let digest = package::digest(&source.join("release.json"))?;
        let id = format!("{}-{}-{}-{}", manifest.version, manifest.os, manifest.arch, &digest[..12]);
        let releases = self.base.join("releases");
        let destination = releases.join(&id);
        ordinary(&destination)?;
        if destination.exists() {
            package::verify(&destination, true)?;
            ensure!(
                fs::read(destination.join("release.json"))? == fs::read(source.join("release.json"))?,
                "同名发行目录内容冲突"
            );
        } else {
            fs::rename(source, &destination)?;
            File::open(&releases)?.sync_all()?;
        }
        Ok((id, destination))
    }

    pub fn install_archive(&self, archive: &Path) -> Result<(PathBuf, File)> {
        let _lock = self.lock()?;
        super::install::shared_dir(&self.base.join("releases"))?;
        let temporary = self.release_stage()?;
        let stage = temporary.path().join("release");
        let manifest = package::extract(archive, &stage)?;
        package::compatible(&manifest)?;
        package::install_modes(&stage, &manifest)?;
        super::cores::preserve(self, &stage, false)?;
        let manifest: package::Manifest =
            serde_json::from_slice(&fs::read(stage.join("release.json"))?)?;
        let (_, path) = self.publish_stage(&stage, &manifest)?;
        // Both component installs use this tree; keep it in use across the two role locks.
        let lease = File::open(&path)?;
        Ok((path, lease))
    }
    pub async fn adopt(&self) -> Result<()> {
        let state = self.state()?;
        let roles = self.roles(&state, None)?;
        let services = super::lifecycle::ServiceMigration::prepare(self, &roles)?;
        if services.needed(self, &roles).await? {
            self.update(
                &self
                    .base
                    .join(format!("current-{}", roles[0]))
                    .canonicalize()?,
                None,
            )
            .await?;
        }
        Ok(())
    }
    async fn recover_pending_update(&self) -> Result<()> {
        let journal = self.base.join(".update-pending.json");
        match fs::symlink_metadata(&journal) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            res => {
                res?;
            }
        }
        ordinary(&journal)?;
        let pending: Value = serde_json::from_slice(&fs::read(&journal)?)
            .context("上次升级中断且 .update-pending.json 损坏，请先人工核对；未继续覆盖")?;
        let before = pending
            .get("before")
            .filter(|v| v["owner"] == OWNER && v["roles"].is_object())
            .context("上次升级中断且 .update-pending.json 缺少原状态，请先人工核对；未继续覆盖")?;
        let roles: Vec<String> = serde_json::from_value(pending["roles"].clone())
            .context("中断升级日志缺少角色列表")?;
        let target = pending["target"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("中断升级日志缺少目标版本目录")?;
        let current_state = self.state()?;
        let committed = roles.iter().all(|role| {
            current_state["roles"][role]["current"].as_str() == Some(target)
                && fs::read_link(self.base.join(format!("current-{role}")))
                    .is_ok_and(|p| p == Path::new("releases").join(target))
        });
        if committed && roles.iter().any(|role| before["roles"][role]["current"] != target) {
            fs::remove_file(&journal)?;
            return Ok(());
        }
        let running = if self.live() {
            let running: Vec<bool> = serde_json::from_value(pending["running"].clone())
                .context("中断升级日志缺少原服务运行状态")?;
            ensure!(running.len() == roles.len(), "中断日志的运行状态与角色数不符");
            Some(running)
        } else {
            None
        };
        let mut reloaded = false;
        for item in pending["services"].as_array().into_iter().flatten() {
            let path = Path::new(item["path"].as_str().context("中断服务路径无效")?);
            let before_text = item["before"].as_str().context("中断服务原内容缺失")?;
            let after_text = item["after"].as_str().context("中断服务目标内容缺失")?;
            if before_text != after_text {
                if fs::read_to_string(path)? != before_text {
                    super::ingress::write_existing(path, after_text, before_text)?;
                }
                reloaded = true;
            }
        }
        if reloaded && self.live() && self.kind() == "systemd" {
            command("systemctl", &["daemon-reload"], 30).await?;
        }
        for role in &roles {
            let prev = before["roles"][role]["current"]
                .as_str()
                .context("中断日志缺少原发行目录")?;
            ensure!(
                self.base.join("releases").join(prev).is_dir(),
                "原发行目录不存在，无法自动恢复中断升级"
            );
            self.link(role, prev)?;
        }
        let mut restored = before.clone();
        if !current_state["core_blocked"].is_null() {
            restored["core_blocked"] = current_state["core_blocked"].clone();
        }
        let state_path = self.base.join(".chain-install.json");
        let mode = fs::metadata(&state_path)?.mode() & 0o777;
        atomic(&state_path, &serde_json::to_vec_pretty(&restored)?, mode)?;
        if let Some(running) = running {
            let mut failures = Vec::new();
            for (role, was_running) in roles.iter().zip(running) {
                let restore: Result<()> = async {
                    let services = super::lifecycle::ServiceMigration::prepare(self, std::slice::from_ref(role))?;
                    self.service("stop", role).await?;
                    if role == "agent" {
                        services.ingress(self, "stop").await?;
                    }
                    if !was_running {
                        return Ok(());
                    }
                    let mut baseline = None;
                    if role == "agent" {
                        if restored["core_blocked"].is_null() {
                            baseline = services.request(self)?;
                            services.ingress(self, "start").await?;
                        } else {
                            self.require_proxy_block()?;
                        }
                    }
                    self.service("start", role).await?;
                    self.healthy(role.clone()).await?;
                    services.applied(self, baseline).await
                }.await;
                if let Err(e) = restore {
                    failures.push(format!("{role}：{e:#}"));
                }
            }
            ensure!(failures.is_empty(), "中断升级恢复未完成，保留升级日志：{}", failures.join("；"));
        }
        fs::remove_file(&journal)?;
        Ok(())
    }
    async fn update_checked<F, Fut>(
        &self,
        input: UpdateSource<'_>,
        component: Option<&str>,
        check: F,
    ) -> Result<()>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let _lock = self.lock()?;
        self.recover_pending_update().await?;
        let journal = self.base.join(".update-pending.json");
        let old = self.state()?;
        let core_pending_path = self.base.join(".core-pending.json");
        ordinary(&core_pending_path)?;
        let core_pending_old = if core_pending_path.try_exists()? {
            Some(fs::read(&core_pending_path)?)
        } else {
            None
        };
        let skip_xray = matches!(
            input,
            UpdateSource::Archive {
                latest_xray_work: Some(_),
                ..
            }
        );
        let roles = self.roles(&old, component)?;
        let updates_agent = roles.iter().any(|role| role == "agent");
        let mut core_pending = if skip_xray || updates_agent {
            core_pending_old.as_deref().map(serde_json::from_slice::<Value>)
                .transpose().context("读取待验收内核升级记录失败")?
        } else {
            None
        };
        if skip_xray && core_pending.as_ref().is_some_and(|p| p["core"] == "xray") {
            bail!("请先确认或拒绝待验证的 Xray 内核升级，或执行普通程序升级以保留待验证内核");
        }
        let temporary = self.release_stage()?;
        let stage = temporary.path().join("release");
        let manifest = match input {
            UpdateSource::Directory(source) => {
                let manifest = package::verify(source, true)?;
                package::copy(source, &stage, &manifest)?;
                manifest
            }
            UpdateSource::Archive { path, version, latest_xray_work } => {
                let manifest = package::extract(path, &stage)?;
                ensure!(version.is_none_or(|v| v == manifest.version), "目标版本与安装包不一致");
                package::install_modes(&stage, &manifest)?;
                if let Some(work) = latest_xray_work {
                    package::latest_xray(&stage, work).await?;
                }
                manifest
            }
        };
        package::compatible(&manifest)?;
        let mut running = Vec::new();
        for role in &roles {
            ensure!(
                package::version(&manifest.version)?
                    >= package::version(old["roles"][role]["version"].as_str().unwrap())?,
                "拒绝自动降级组件或数据库"
            );
            let old_release = old["roles"][role]["current"].as_str().unwrap();
            let link = self.base.join(format!("current-{role}"));
            ensure!(
                fs::symlink_metadata(&link)?.file_type().is_symlink()
                    && link.canonicalize()?
                        == self
                            .base
                            .join("releases")
                            .join(old_release)
                            .canonicalize()?,
                "当前程序链接与安装状态不一致"
            );
            let unit = self.unit_path(role);
            ordinary(&unit)?;
            ensure!(
                fs::read_to_string(&unit)?.contains(OWNER),
                "服务文件归属不匹配：{}",
                unit.display()
            );
            // Configuration and directory metadata are not rewritten during a binary update.
            self.environment(role)?;
            running.push(self.active(role).await?);
        }
        let services = super::lifecycle::ServiceMigration::prepare(self, &roles)?;
        if updates_agent {
            super::cores::preserve(self, &stage, skip_xray)?;
        }
        let source = stage.as_path();
        let manifest: package::Manifest =
            serde_json::from_slice(&fs::read(source.join("release.json"))?)?;
        let (id, _) = self.publish_stage(source, &manifest)?;
        let state_path = self.base.join(".chain-install.json");
        let old_bytes = fs::read(&state_path)?;
        let metadata = fs::metadata(&state_path)?;
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() },
            "安装状态属主与执行身份不匹配，拒绝替换"
        );
        atomic(
            &journal,
            &serde_json::to_vec(
                &json!({"before":old,"target":id,"roles":roles,"running":running,"services":services.journal()}),
            )?,
            0o600,
        )?;
        let mut attempted = 0;
        let result: Result<()> = async {
            for (role, was_running) in roles.iter().zip(&running) {
                attempted += 1;
                self.service("stop", role).await?;
                let baseline = if role == "agent" {
                    services.ingress(self, "stop").await?;
                    services.request(self)?
                } else {
                    None
                };
                self.link(role, &id)?;
                services.write(self, role, true).await?;
                if role == "agent" && !old["core_blocked"].is_null() {
                    if *was_running {
                        self.require_proxy_block()?;
                        self.service("start", role).await?;
                        check(role.clone()).await?;
                    }
                    continue;
                }
                if role == "agent" {
                    services.ingress(self, "start").await?;
                }
                self.service("start", role).await?;
                check(role.clone())
                    .await
                    .with_context(|| format!("{role} 启动检查失败"))?;
                if role == "agent" {
                    services.applied(self, baseline).await?;
                }
            }
            if updates_agent && let Some(pending) = &mut core_pending {
                let old_agent = &old["roles"]["agent"]["current"];
                if &pending["target"] == old_agent {
                    pending["target"] = json!(id);
                } else if &pending["before"]["current"] == old_agent {
                    pending["before"]["current"] = json!(id);
                    pending["before"]["version"] = json!(manifest.version);
                }
                atomic(&core_pending_path, &serde_json::to_vec(pending)?, 0o600)?;
            }
            let mut state = old.clone();
            for role in &roles {
                state["roles"][role]["current"] = json!(id);
                state["roles"][role]["version"] = json!(manifest.version);
            }
            atomic(
                &state_path,
                &serde_json::to_vec_pretty(&state)?,
                metadata.mode() & 0o777,
            )?;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            let mut failures = Vec::new();
            for (role, was_running) in roles.iter().zip(&running).take(attempted).rev() {
                let restore: Result<()> = async {
                    self.service("stop", role).await?;
                    if role == "agent" {
                        services.ingress(self, "stop").await?;
                    }
                    self.link(role, old["roles"][role]["current"].as_str().unwrap())?;
                    services.write(self, role, false).await?;
                    if role == "agent" && !old["core_blocked"].is_null() {
                        if *was_running {
                            self.require_proxy_block()?;
                            self.service("start", role).await?;
                        }
                        return Ok(());
                    }
                    if role == "agent" {
                        services.ingress(self, "start").await?;
                    }
                    if *was_running {
                        self.service("start", role).await?;
                    }
                    Ok(())
                }
                .await;
                if let Err(e) = restore {
                    failures.push(format!("{role}: {e:#}"));
                }
            }
            if failures.is_empty() {
                if let Some(raw) = &core_pending_old {
                    atomic(&core_pending_path, raw, 0o600)?;
                }
                atomic(&state_path, &old_bytes, metadata.mode() & 0o777)?;
                fs::remove_file(&journal)?;
                bail!("升级失败，已恢复原程序链接和服务运行状态，业务数据未回滚：{error:#}");
            }
            bail!(
                "升级失败：{error:#}；恢复未完成（{}），保留 {} 供核对",
                failures.join("；"),
                journal.display()
            );
        }
        fs::remove_file(journal)?;
        println!(
            "已升级至 {}；配置、节点身份和数据保持原样",
            manifest.version
        );
        Ok(())
    }
    pub fn kind(&self) -> &'static str {
        if cfg!(target_os = "macos") {
            "launchd"
        } else if self.path("/run/openrc").exists() && !self.path("/run/systemd/system").exists() {
            "openrc"
        } else {
            "systemd"
        }
    }
    pub fn unit_path(&self, role: &str) -> PathBuf {
        self.path(&match self.kind() {
            "launchd" => format!("/Library/LaunchDaemons/org.vless-chain.chain-{role}.plist"),
            "openrc" => format!("/etc/init.d/chain-{role}"),
            _ => format!("/etc/systemd/system/chain-{role}.service"),
        })
    }
    pub async fn service(&self, action: &str, role: &str) -> Result<()> {
        ensure!(
            matches!(action, "start" | "stop" | "restart") && matches!(role, "panel" | "agent"),
            "服务操作无效"
        );
        if !self.live() {
            return Ok(());
        }
        let name = format!("chain-{role}");
        match self.kind() {
            "systemd" => {
                command("systemctl", &[action, &format!("{name}.service")], 70).await?;
            }
            "openrc" => {
                if matches!(action, "stop" | "restart") {
                    command("rc-service", &[&name, "stop"], 70).await?;
                    super::platform::stop_openrc_residue(self, &name).await?;
                }
                if action != "stop" {
                    command("rc-service", &[&name, "start"], 70).await?;
                }
            }
            _ => {
                let target = format!("system/org.vless-chain.{name}");
                if matches!(action, "stop" | "restart") && self.active(role).await? {
                    command("launchctl", &["bootout", &target], 70).await?;
                }
                if matches!(action, "start" | "restart") {
                    command(
                        "launchctl",
                        &[
                            "bootstrap",
                            "system",
                            self.unit_path(role).to_str().context("服务路径无效")?,
                        ],
                        70,
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }
    fn require_proxy_block(&self) -> Result<()> {
        let env = self.environment("agent")?;
        let marker = Path::new(env.get("CHAIN_AGENT_DIR").context("缺少 CHAIN_AGENT_DIR")?).join(".core-upgrade-blocked");
        ordinary(&marker)?;
        let block: Value = serde_json::from_slice(&fs::read(marker)?)?;
        ensure!(block["owner"] == "chain-core-upgrade-v1" && block["task_id"] == self.state()?["core_blocked"]["task_id"], "代理隔离标记与安装状态不一致");
        Ok(())
    }
    pub async fn active(&self, role: &str) -> Result<bool> {
        self.service_active(&format!("chain-{role}")).await
    }
    pub(super) async fn service_active(&self, name: &str) -> Result<bool> {
        if !self.live() {
            return Ok(false);
        }
        let (program, args) = match self.kind() {
            "openrc" => ("rc-service", vec![name.to_owned(), "status".into()]),
            "launchd" => (
                "launchctl",
                vec!["print".into(), format!("system/org.vless-chain.{name}")],
            ),
            _ => (
                "systemctl",
                vec![
                    "is-active".into(),
                    "--quiet".into(),
                    format!("{name}.service"),
                ],
            ),
        };
        let output = output(
            program,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            15,
        )
        .await?;
        Ok(output.status.success()
            && (self.kind() != "launchd"
                || String::from_utf8_lossy(&output.stdout).contains("pid = ")))
    }
    pub fn environment(&self, role: &str) -> Result<std::collections::BTreeMap<String, String>> {
        let path = self.path(&format!("/etc/chain-{role}/{role}.env"));
        ordinary(&path)?;
        let mut result = std::collections::BTreeMap::new();
        for line in fs::read_to_string(path)?
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            let line = line.strip_prefix("export ").map(str::trim_start).unwrap_or(line);
            let (name, raw) = line.split_once('=').context("环境文件格式无效")?;
            let name = name.trim();
            let raw = raw.trim();
            ensure!(
                !name.is_empty()
                    && name.bytes().enumerate().all(|(i, c)| {
                        c == b'_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit())
                    }),
                "环境变量名无效"
            );
            let value = if raw.starts_with('"') {
                serde_json::from_str::<String>(raw)?
            } else if raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2 {
                raw[1..raw.len() - 1].to_owned()
            } else {
                raw.to_owned()
            };
            ensure!(
                !value.contains(['\r', '\n', '\0']) && result.insert(name.into(), value).is_none(),
                "环境变量重复或包含控制字符"
            );
        }
        Ok(result)
    }
    pub(super) async fn healthy(&self, role: String) -> Result<()> {
        if !self.live() {
            return Ok(());
        }
        let env = self.environment(&role)?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(1))
            .build()?;
        let url = if role == "panel" {
            let mut addr: std::net::SocketAddr = env
                .get("CHAIN_LISTEN")
                .context("缺少 CHAIN_LISTEN")?
                .parse()?;
            if addr.ip().is_unspecified() {
                addr.set_ip(if addr.is_ipv6() {
                    "::1".parse()?
                } else {
                    "127.0.0.1".parse()?
                });
            }
            format!("http://{addr}/")
        } else {
            String::new()
        };
        let mut process = None;
        let mut active_count = 0;
        let mut waiting_for_env = false;
        for _ in 0..60 {
            if self.active(&role).await? {
                if self.kind() != "launchd" {
                    let current = super::lifecycle::service_process(self, &role).await?;
                    if let Some(pid) = current {
                        if !super::lifecycle::process_ready(
                            pid,
                            &self.base.join(format!("current-{role}/bin/chain-{role}")),
                            process,
                        ).with_context(|| format!("chain-{role} 启动检查失败"))? {
                            // Type=simple can become active before the child executes the service binary.
                            active_count = 0;
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            continue;
                        }
                        if role == "agent" {
                            let variables = fs::read(format!("/proc/{pid}/environ"))?;
                            let expected = format!(
                                "CHAIN_AGENT_DIR={}",
                                env.get("CHAIN_AGENT_DIR").context("缺少 CHAIN_AGENT_DIR")?
                            );
                            waiting_for_env = !variables.split(|c| *c == 0).any(|v| v == expected.as_bytes());
                            if waiting_for_env {
                                active_count = 0;
                                tokio::time::sleep(Duration::from_millis(500)).await;
                                continue;
                            }
                        }
                        process = Some(pid);
                    } else {
                        active_count = 0;
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }
                }
                active_count += 1;
                if role == "agent" && active_count >= 6 {
                    return Ok(());
                }
                if role == "panel" {
                    if let Ok(mut response) = client.get(&url).send().await {
                        if response.status() == 200 {
                            let mut prefix = Vec::new();
                            while prefix.len() < 100 {
                                match response.chunk().await {
                                    Ok(Some(chunk)) => prefix.extend_from_slice(
                                        &chunk[..chunk.len().min(100 - prefix.len())],
                                    ),
                                    _ => break,
                                }
                            }
                            if String::from_utf8_lossy(&prefix)
                                .to_ascii_lowercase()
                                .contains("<!doctype html>")
                            {
                                return Ok(());
                            }
                        }
                    }
                }
            } else {
                active_count = 0;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        ensure!(!waiting_for_env, "Agent 启动检查超时：环境文件未生效（CHAIN_AGENT_DIR）");
        bail!(
            "chain-{role} 启动检查未通过，请查看该组件服务日志；Agent 存活检查不代表代理整链已通过"
        )
    }
    pub async fn prune(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.prune_locked().await
    }
    pub async fn prune_before_update(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.prune_if_idle_locked().await
    }
    pub(super) async fn prune_if_idle_locked(&self) -> Result<()> {
        if self.base.join(".update-pending.json").try_exists()? || self.base.join(".core-pending.json").try_exists()? {
            eprintln!("程序或内核升级待处理，延后历史目录清理");
            return Ok(());
        }
        self.prune_locked().await
    }
    pub(super) async fn prune_locked(&self) -> Result<()> {
        ensure!(
            !self.base.join(".update-pending.json").exists(),
            "升级尚未完成，未清理历史版本"
        );
        let state = self.state()?;
        let mut keep = BTreeSet::new();
        for item in state["roles"].as_object().unwrap().values() {
            keep.insert(item["current"].as_str().unwrap().to_string());
        }
        ensure!(
            !self.base.join(".core-pending.json").exists(),
            "内核升级尚未确认，未清理历史版本"
        );
        for role in ["panel", "agent"] {
            let link = self.base.join(format!("current-{role}"));
            if link.is_symlink() {
                keep.insert(
                    link.canonicalize()?
                        .file_name()
                        .context("当前发行目录无效")?
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        let releases = self.base.join("releases");
        ordinary(&releases)?;
        for entry in fs::read_dir(&releases)? {
            let entry = entry?;
            if keep.contains(&entry.file_name().to_string_lossy().into_owned()) {
                continue;
            }
            let directory = entry.path();
            let result: Result<()> = async {
                ordinary(&directory)?;
                let info = fs::symlink_metadata(&directory)?;
                ensure!(
                    info.is_dir() && info.uid() == fs::metadata(&self.base)?.uid(),
                    "目录属主或类型不匹配"
                );
                if entry.file_name().as_encoded_bytes().starts_with(b".install-") {
                    let marker = directory.join(".chain-owner");
                    let owner = fs::symlink_metadata(&marker)?;
                    ensure!(info.mode() & 0o777 == 0o700 && owner.is_file() && owner.uid() == info.uid()
                        && owner.len() == STAGE_OWNER.len() as u64 && fs::read(marker)? == STAGE_OWNER.as_bytes(),
                        "未确认临时目录归属");
                } else {
                    release_name(&entry.file_name().to_string_lossy())?;
                    let manifest = directory.join("release.json");
                    let meta = fs::symlink_metadata(&manifest)?;
                    ensure!(meta.is_file() && meta.len() <= 1024 * 1024, "非受管发行目录");
                }
                ensure!(
                    !in_use(&directory).await?,
                    "目录仍被进程使用，或不能确认占用情况"
                );
                println!(
                    "清理前：{} dev/inode={}/{} uid/gid={}/{} mode={:o} ctime={}.{}",
                    directory.display(),
                    info.dev(),
                    info.ino(),
                    info.uid(),
                    info.gid(),
                    info.mode() & 0o7777,
                    info.ctime(),
                    info.ctime_nsec()
                );
                fs::remove_dir_all(&directory)?;
                Ok(())
            }
            .await;
            if let Err(error) = result {
                eprintln!("保留 {}：{error:#}", directory.display());
            }
        }
        Ok(())
    }
}

// External service tools run in a task-owned process group, including timeout cleanup.
pub async fn output(program: &str, args: &[&str], seconds: u64) -> Result<std::process::Output> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let child = command.spawn()?;
    struct Group(u32, bool);
    impl Drop for Group {
        fn drop(&mut self) {
            if self.1 {
                unsafe {
                    libc::kill(-(self.0 as i32), libc::SIGKILL);
                }
            }
        }
    }
    let mut group = Group(child.id().context("未取得子进程 PID")?, true);
    let result = tokio::time::timeout(Duration::from_secs(seconds), child.wait_with_output())
        .await
        .context("系统命令超时，已终止任务进程组")?
        .map_err(anyhow::Error::from)?;
    // Service managers may leave an intentional supervisor in the invocation group.
    if matches!(program, "rc-service" | "launchctl") && result.status.success() {
        group.1 = false;
    }
    Ok(result)
}
pub async fn command(program: &str, args: &[&str], seconds: u64) -> Result<()> {
    let result = output(program, args, seconds).await?;
    ensure!(
        result.status.success(),
        "{program} 执行失败（{}）：{}",
        result.status,
        String::from_utf8_lossy(&result.stderr)
            .chars()
            .take(2000)
            .collect::<String>()
    );
    Ok(())
}

async fn in_use(directory: &Path) -> Result<bool> {
    let directory = directory.canonicalize()?;
    if cfg!(target_os = "macos") {
        let result = output(
            "lsof",
            &[
                "-nP",
                "-t",
                "+D",
                directory.to_str().context("发行路径无效")?,
            ],
            30,
        )
        .await?;
        ensure!(
            result.status.success() || result.status.code() == Some(1) && result.stderr.is_empty(),
            "无法检查发行目录占用"
        );
        return Ok(!result.stdout.is_empty());
    }
    for process in fs::read_dir("/proc")? {
        let process = process?;
        if !process
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let check = || -> Result<bool> {
            let process = process.path();
            let mut links = vec![process.join("exe"), process.join("cwd")];
            for fd in fs::read_dir(process.join("fd"))? {
                links.push(fd?.path());
            }
            for link in links {
                match fs::read_link(&link) {
                    Ok(path) if path.starts_with(&directory) => return Ok(true),
                    Ok(_) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
            }
            for line in fs::read_to_string(process.join("maps"))?.lines() {
                if let Some(start) = line.find('/') {
                    if Path::new(line[start..].trim_end_matches(" (deleted)"))
                        .starts_with(&directory)
                    {
                        return Ok(true);
                    }
                }
            }
            for arg in fs::read(process.join("cmdline"))?.split(|c| *c == 0) {
                use std::os::unix::ffi::OsStrExt;
                let path = Path::new(std::ffi::OsStr::from_bytes(arg));
                if path.is_absolute()
                    && (path.starts_with(&directory)
                        || path.canonicalize().is_ok_and(|p| p.starts_with(&directory)))
                {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        match check() {
            Ok(true) => return Ok(true),
            Ok(false) => (),
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                ()
            }
            Err(_) => return Ok(true),
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctl::package::tests::fixture;

    fn installed(root: &Path) -> Manager {
        let root = root.canonicalize().unwrap();
        let manager = Manager {
            base: root.join("opt/chain"),
            root,
        };
        let root = &manager.root;
        let base = &manager.base;
        fs::create_dir_all(base.join("releases/old")).unwrap();
        fixture(&base.join("releases/old"));
        let mut roles = serde_json::Map::new();
        for role in ["panel", "agent"] {
            symlink("releases/old", base.join(format!("current-{role}"))).unwrap();
            fs::create_dir_all(root.join(format!("etc/chain-{role}"))).unwrap();
            fs::write(
                root.join(format!("etc/chain-{role}/{role}.env")),
                "CHAIN_LISTEN=\"127.0.0.1:8088\"\n",
            )
            .unwrap();
            let unit = manager.unit_path(role);
            fs::create_dir_all(unit.parent().unwrap()).unwrap();
            fs::write(unit, format!("# {OWNER}\n[Service]\nEnvironmentFile=\"{}\"\nExecStart=\"{}/current-{role}/bin/chain-{role}\"\n", root.join(format!("etc/chain-{role}/{role}.env")).display(), base.display())).unwrap();
            roles.insert(role.into(), json!({"current":"old","version":"0.2.48","setup_complete":true,"panel_only":false,"custom":"preserve"}));
        }
        fs::write(
            base.join(".chain-install.json"),
            serde_json::to_vec(&json!({"owner":OWNER,"roles":roles})).unwrap(),
        )
        .unwrap();
        Manager::open(root).unwrap()
    }

    #[tokio::test]
    async fn update_preserves_configuration_and_role_metadata_without_backups() {
        let root = tempfile::tempdir().unwrap();
        let manager = installed(root.path());
        let source = root.path().join("source");
        fixture(&source);
        let env = root.path().join("etc/chain-agent/agent.env");
        let before = fs::metadata(&env).unwrap();
        let old = manager.base.join("releases/old");
        let mut selected: Value =
            serde_json::from_slice(&fs::read(old.join("release.json")).unwrap()).unwrap();
        for core in ["xray", "mihomo"] {
            selected[format!("{core}_selected")] = json!(true);
            selected[core] = json!("1.0.0");
        }
        fs::create_dir_all(old.join("share")).unwrap();
        fs::write(old.join("bin/mihomo"), "mihomo-selected").unwrap();
        selected["files"]["bin/mihomo"] = json!({"sha256":package::digest(&old.join("bin/mihomo")).unwrap(),"mode":493});
        for core in ["Xray", "Mihomo"] {
            let name = format!("share/{core}-LICENSE");
            fs::write(old.join(&name), "license").unwrap();
            selected["files"][&name] = json!({"sha256":package::digest(&old.join(&name)).unwrap(),"mode":420});
        }
        fs::write(old.join("release.json"), serde_json::to_vec(&selected).unwrap()).unwrap();
        manager.update(&source, None).await.unwrap();
        let updated: Value = serde_json::from_slice(
            &fs::read(manager.base.join("current-agent/release.json")).unwrap(),
        ).unwrap();
        for core in ["xray", "mihomo"] {
            assert_eq!(updated[core], "1.0.0");
            assert_eq!(updated[format!("{core}_selected")], true);
        }
        assert_eq!(
            fs::read(manager.base.join("current-agent/bin/xray")).unwrap(),
            fs::read(old.join("bin/xray")).unwrap()
        );
        let state = manager.state().unwrap();
        for role in ["panel", "agent"] {
            assert_eq!(state["roles"][role]["version"], "0.3.0");
            assert_eq!(state["roles"][role]["custom"], "preserve");
        }
        let after = fs::metadata(env).unwrap();
        assert_eq!(
            (
                before.ino(),
                before.uid(),
                before.gid(),
                before.mode(),
                before.ctime(),
                before.ctime_nsec()
            ),
            (
                after.ino(),
                after.uid(),
                after.gid(),
                after.mode(),
                after.ctime(),
                after.ctime_nsec()
            )
        );
        assert!(!root.path().join("var/backups").exists());
        assert!(!manager.base.join(".update-pending.json").exists());
        assert!(!manager.path("/var/lib/chain-ingress").exists());
    }

    #[tokio::test]
    async fn blocked_core_allows_program_repair_without_starting_agent() {
        for fail in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let manager = installed(root.path());
            let source = root.path().join("source");
            fixture(&source);
            let mut state = manager.state().unwrap();
            state["core_blocked"] = json!({"core":"xray","task_id":"blocked"});
            fs::write(manager.base.join(".chain-install.json"), serde_json::to_vec(&state).unwrap()).unwrap();
            let result = manager.update_checked(UpdateSource::Directory(&source), None, |role| async move {
                assert_eq!(role, "panel", "blocked Agent must not be started or health checked");
                ensure!(!fail, "panel failure");
                Ok(())
            }).await;
            assert_eq!(result.is_err(), fail);
            let after = manager.state().unwrap();
            assert_eq!(after["core_blocked"], state["core_blocked"]);
            for role in ["panel", "agent"] {
                assert_eq!(after["roles"][role]["version"], if fail { "0.2.48" } else { "0.3.0" });
            }
        }
    }

    #[tokio::test]
    async fn pending_core_verification_allows_program_repair_and_tracks_target() {
        let root = tempfile::tempdir().unwrap();
        let manager = installed(root.path());
        let source = root.path().join("source");
        fixture(&source);
        let pending_path = manager.base.join(".core-pending.json");
        fs::write(
            &pending_path,
            serde_json::to_vec(&json!({
                "task_id": "pending-1",
                "core": "xray",
                "before": {"current": "prev", "version": "0.2.48"},
                "target": "old",
                "rollback_allowed": false
            }))
            .unwrap(),
        )
        .unwrap();
        let err = manager.update_archive(&root.path().join("unused.tar.gz"), None, Some(root.path()), None)
            .await.unwrap_err();
        assert!(format!("{err:#}").contains("先确认或拒绝待验证的 Xray"), "{err:#}");
        manager
            .update_checked(UpdateSource::Directory(&source), Some("panel"), |role| async move {
                assert_eq!(role, "panel");
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(manager.state().unwrap()["roles"]["panel"]["version"], "0.3.0");
        assert_eq!(manager.state().unwrap()["roles"]["agent"]["version"], "0.2.48");
        manager
            .update_checked(UpdateSource::Directory(&source), Some("agent"), |role| async move {
                assert_eq!(role, "agent");
                Ok(())
            })
            .await
            .unwrap();
        let state = manager.state().unwrap();
        let pending: Value = serde_json::from_slice(&fs::read(&pending_path).unwrap()).unwrap();
        assert_eq!(pending["target"], state["roles"]["agent"]["current"]);
        assert_eq!(pending["before"]["current"], "prev");
        super::super::lifecycle::finish_update(&manager).await.unwrap();
        assert!(manager.base.join("releases/old").is_dir());
        assert!(pending_path.is_file());
        assert!(manager.prune().await.is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn update_migrates_ingress_and_rolls_back_exact_service_definitions() {
        for fail in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let manager = installed(root.path());
            let source = root.path().join("source");
            fixture(&source);
            let directory = manager.path("/var/lib/chain-ingress");
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("state.json"), "{}").unwrap();
            let unit = manager.unit_path("ingress");
            let agent_dir = root.path().join("agent data");
            fs::write(manager.path("/etc/chain-agent/agent.env"), format!("CHAIN_AGENT_DIR=\"{}\"\n", agent_dir.display())).unwrap();
            let before = format!(
                "# chain-ingress managed v1\n[Service]\nExecStart=\"/usr/bin/python3\" -B \"{}/current-agent/scripts/chain_ingress.py\" apply\nTimeoutStartSec=90\n",
                manager.base.display()
            );
            fs::write(&unit, &before).unwrap();
            let path_unit = manager.path("/etc/systemd/system/chain-ingress.path");
            let original_watch = format!("# chain-ingress managed v1\n[Path]\nPathChanged={}\nPathChanged=/custom\n",
                manager.path("/var/lib/chain-agent/ingress-request.json").display());
            fs::write(&path_unit, &original_watch).unwrap();
            let info = fs::metadata(&unit).unwrap();
            let agent = fs::read_to_string(manager.unit_path("agent")).unwrap();
            let result = manager
                .update_checked(UpdateSource::Directory(&source), None, |role| async move {
                    ensure!(!fail || role != "agent", "injected failure");
                    Ok(())
                })
                .await;
            let after = fs::metadata(&unit).unwrap();
            assert_eq!(
                (info.ino(), info.uid(), info.gid(), info.mode()),
                (after.ino(), after.uid(), after.gid(), after.mode())
            );
            if fail {
                assert!(result.is_err());
                assert_eq!(fs::read_to_string(&path_unit).unwrap(), original_watch);
                assert_eq!(fs::read_to_string(&unit).unwrap(), before);
                assert_eq!(
                    fs::read_to_string(manager.unit_path("agent")).unwrap(),
                    agent
                );
            } else {
                result.unwrap();
                assert!(fs::read_to_string(&path_unit).unwrap().ends_with(&format!(
                    "PathChanged={}\nPathChanged=/custom\n", agent_dir.join("ingress-request.json").display()
                )));
                let text = fs::read_to_string(&unit).unwrap();
                assert!(text.contains("/current-agent/bin/chainctl\" internal-ingress-apply"));
                assert!(text.ends_with("TimeoutStartSec=90\n"));
                assert!(
                    !fs::read_to_string(manager.unit_path("agent"))
                        .unwrap()
                        .contains("EnvironmentFile=\"")
                );
                let metadata = fs::metadata(&unit).unwrap();
                manager.adopt().await.unwrap();
                let unchanged = fs::metadata(&unit).unwrap();
                assert_eq!(
                    (metadata.ctime(), metadata.ctime_nsec()),
                    (unchanged.ctime(), unchanged.ctime_nsec())
                );
            }
            assert!(!manager.base.join(".update-pending.json").exists());
        }
    }

    #[tokio::test]
    async fn second_component_failure_restores_both_links_and_exact_state() {
        let root = tempfile::tempdir().unwrap();
        let manager = installed(root.path());
        let source = root.path().join("source");
        fixture(&source);
        let before = fs::read(manager.base.join(".chain-install.json")).unwrap();
        let result = manager
            .update_checked(UpdateSource::Directory(&source), None, |role| async move {
                ensure!(role != "agent", "injected agent failure");
                Ok(())
            })
            .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("injected agent failure")
        );
        assert_eq!(
            fs::read(manager.base.join(".chain-install.json")).unwrap(),
            before
        );
        for role in ["panel", "agent"] {
            assert_eq!(
                fs::read_link(manager.base.join(format!("current-{role}"))).unwrap(),
                Path::new("releases/old")
            );
        }
        assert!(!manager.base.join(".update-pending.json").exists());
    }

    #[tokio::test]
    async fn refuses_foreign_unit_busy_lock_and_interrupted_update() {
        let root = tempfile::tempdir().unwrap();
        let manager = installed(root.path());
        let source = root.path().join("source");
        fixture(&source);
        let guard = manager.lock().unwrap();
        assert!(manager.update(&source, None).await.is_err());
        drop(guard);
        let pending_before = manager.state().unwrap();
        std::os::unix::fs::symlink(
            "releases/interrupted-target",
            manager.base.join("current-panel.tmp"),
        )
        .unwrap();
        fs::rename(
            manager.base.join("current-panel.tmp"),
            manager.base.join("current-panel"),
        )
        .unwrap();
        fs::write(
            manager.base.join(".update-pending.json"),
            serde_json::to_vec(&json!({
                "before": pending_before,
                "target": "interrupted-target",
                "roles": ["panel", "agent"],
                "running": [false, false],
                "services": []
            }))
            .unwrap(),
        )
        .unwrap();
        manager.update(&source, None).await.unwrap();
        assert!(!manager.base.join(".update-pending.json").exists());
        assert_eq!(manager.state().unwrap()["roles"]["panel"]["version"], "0.3.0");
        fs::write(manager.base.join(".update-pending.json"), "{}").unwrap();
        assert!(
            manager
                .update(&source, None)
                .await
                .unwrap_err()
                .to_string()
                .contains("上次升级中断")
        );
        fs::remove_file(manager.base.join(".update-pending.json")).unwrap();
        let installed_link = fs::read_link(manager.base.join("current-panel")).unwrap();
        fs::write(manager.unit_path("panel"), "foreign").unwrap();
        assert!(
            manager
                .update(&source, None)
                .await
                .unwrap_err()
                .to_string()
                .contains("归属")
        );
        assert_eq!(
            fs::read_link(manager.base.join("current-panel")).unwrap(),
            installed_link
        );
    }
}
