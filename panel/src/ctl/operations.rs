use super::upgrade::{Manager, ordinary};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Write,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
    path::{Component, Path, PathBuf},
};

#[derive(Deserialize, Serialize)]
struct BackupManifest {
    created_at: u64,
    version: String,
    #[serde(default)]
    versions: BTreeMap<String, String>,
    roles: Vec<String>,
    all: bool,
}

fn role_paths(role: &str) -> [(PathBuf, &'static str); 2] {
    [(format!("etc/chain-{role}").into(), "config"), (format!("var/lib/chain-{role}").into(), "data")]
}

const CERTS: &str = "etc/letsencrypt";
const ACCOUNT: &str = "rust/account.json";
const CERT_TREES: [&str; 4] = ["archive", "live", "rust/archive", "rust/live"];

fn managed_name(name: &std::ffi::OsStr) -> bool {
    name.to_str().and_then(|s| s.strip_prefix("chain-panel-")).is_some_and(crate::compiler::domain_valid)
}

fn cert_root(path: &Path) -> Option<PathBuf> {
    let rel = path.strip_prefix(CERTS).ok()?;
    if rel == Path::new(ACCOUNT) {
        return Some(path.to_owned());
    }
    CERT_TREES.iter().find_map(|tree| {
        let name = rel.strip_prefix(tree).ok()?.iter().next()?;
        managed_name(name).then(|| Path::new(CERTS).join(tree).join(name))
    })
}

// Only the precise native generation and Certbot PEM links are portable.
fn certificate_link(path: &Path, target: &Path) -> Result<()> {
    let valid = if let Ok(name) = path.strip_prefix("rust/live") {
        name.components().count() == 1
            && target.parent() == Some(Path::new("../archive").join(name).as_path())
    } else if let Ok(pem) = path.strip_prefix("live") {
        pem.components().count() == 2
            && target.parent() == Some(Path::new("../../archive").join(pem.parent().unwrap()).as_path())
    } else {
        false
    };
    ensure!(
        valid && target.file_name().is_some(),
        "未知证书链接：{} -> {}",
        path.display(),
        target.display()
    );
    Ok(())
}

fn archive_link(root: &Path, path: &Path, target: &Path) -> Result<PathBuf> {
    if let Ok(rel) = path.strip_prefix("var/lib/chain-agent") {
        if rel.parent() == Some(Path::new("tls-live")) {
            return crate::website::relative_cert_link(
                &root.join("var/lib/chain-agent"),
                rel.file_name().unwrap(),
                target,
            );
        }
        certificate_link(rel.strip_prefix("acme/config").context("未知 Agent 链接")?, target)?;
    } else {
        certificate_link(path.strip_prefix(CERTS).context("未知外部符号链接")?, target)?;
    }
    Ok(target.into())
}

fn append_tree<W: Write>(bundle: &mut tar::Builder<W>, root: &Path, rel: &Path, name: &Path) -> Result<()> {
    let path = root.join(rel);
    let info = fs::symlink_metadata(&path)?;
    if info.is_symlink() {
        let target = archive_link(root, rel, &fs::read_link(&path)?)?;
        let resolved = path.canonicalize().with_context(|| format!("无效证书链接 {}", path.display()))?;
        ensure!(
            resolved.starts_with(root) && (resolved.is_file() || resolved.is_dir()),
            "无效证书链接 {}",
            path.display()
        );
        let mut header = tar::Header::new_gnu();
        header.set_metadata(&info);
        bundle.append_link(&mut header, name, target)?;
    } else if info.is_dir() {
        bundle.append_dir(name, &path)?;
        for entry in fs::read_dir(path)? {
            let child = entry?.file_name();
            append_tree(bundle, root, &rel.join(&child), &name.join(child))?;
        }
    } else {
        ensure!(info.is_file(), "备份含特殊文件：{}", path.display());
        if !matches!(
            rel.file_name().and_then(|n| n.to_str()),
            Some("xray.log" | "service.log" | "process.lock" | "candidate.json")
        ) {
            let mut file =
                File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path)?;
            bundle.append_file(name, &mut file)?;
        }
    }
    Ok(())
}

pub fn backup(manager: &Manager, role: &str) -> Result<PathBuf> {
    let all = role == "all";
    let state = manager.state()?;
    let roles = if all {
        manager.roles(&state, None)?
    } else {
        ensure!(matches!(role, "panel" | "agent"), "组件无效");
        vec![role.to_owned()]
    };
    let directory = manager.path("/var/backups/chain-panel");
    ordinary(&directory)?;
    if !directory.exists() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&directory)?;
    }
    let info = fs::metadata(&directory)?;
    ensure!(
        info.is_dir() && info.uid() == unsafe { libc::geteuid() },
        "备份目录属主或类型不符合私有备份要求"
    );
    if info.mode() & 0o077 != 0 {
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    }
    let name = format!(
        "{role}-{}-{}.tar.gz",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ"),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let mut temporary = tempfile::NamedTempFile::new_in(&directory)?;
    let encoder = flate2::write::GzEncoder::new(temporary.as_file_mut(), flate2::Compression::default());
    let mut bundle = tar::Builder::new(encoder);
    bundle.follow_symlinks(false);
    let versions = roles
        .iter()
        .filter_map(|role| state["roles"][role]["version"].as_str().map(|v| (role.clone(), v.to_owned())))
        .collect();
    let manifest = BackupManifest {
        versions,
        created_at: crate::model::now(),
        version: env!("CARGO_PKG_VERSION").into(),
        roles: roles.clone(),
        all,
    };
    let bytes = serde_json::to_vec(&manifest)?;
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o600);
    header.set_size(bytes.len() as u64);
    bundle.append_data(&mut header, "manifest.json", bytes.as_slice())?;
    for role in &roles {
        for (path, flat) in role_paths(role) {
            ordinary(&manager.root.join(&path))?;
            if manager.root.join(&path).try_exists()? {
                append_tree(&mut bundle, &manager.root, &path, if all { &path } else { Path::new(flat) })?;
            } else {
                ensure!(!all, "已安装组件缺少目录 {}", path.display());
            }
        }
    }
    if all {
        for (rel, _) in role_paths("ingress") {
            ordinary(&manager.root.join(&rel))?;
            if manager.root.join(&rel).try_exists()? {
                append_tree(&mut bundle, &manager.root, &rel, &rel)?;
            }
        }
        if roles.iter().any(|r| r == "panel") {
            let certs = manager.path(CERTS);
            ordinary(&certs.join(ACCOUNT))?;
            if certs.join(ACCOUNT).try_exists()? {
                let rel = Path::new(CERTS).join(ACCOUNT);
                append_tree(&mut bundle, &manager.root, &rel, &rel)?;
            }
            for tree in CERT_TREES {
                let parent = certs.join(tree);
                ordinary(&parent)?;
                if !parent.try_exists()? {
                    continue;
                }
                for entry in fs::read_dir(parent)? {
                    let name = entry?.file_name();
                    if managed_name(&name) {
                        let rel = Path::new(CERTS).join(tree).join(name);
                        append_tree(&mut bundle, &manager.root, &rel, &rel)?;
                    }
                }
            }
        }
    }
    bundle.into_inner()?.finish()?.sync_all()?;
    let path = directory.join(name);
    temporary.persist_noclobber(&path)?;
    File::open(&directory)?.sync_all()?;
    println!("私有备份：{}（权限 600，含连接凭据，请私下保存）", path.display());
    Ok(path)
}

// Stop activation units before their writers. Resume in reverse order even on partial stop or backup failure.
async fn active_units(manager: &Manager, roles: &[String], all: bool) -> Result<Vec<String>> {
    if !manager.live() {
        return Ok(vec![]);
    }
    let mut candidates = vec![];
    let panel = roles.iter().any(|r| r == "panel");
    for (name, trigger, relevant) in [("ingress", "path", all), ("panel-cert-renew", "timer", all && panel)] {
        if !relevant {
            continue;
        }
        if manager.kind() == "systemd" {
            let unit = format!("chain-{name}.{trigger}");
            if manager.path("/etc/systemd/system").join(&unit).try_exists()? {
                candidates.push(unit);
            }
        }
        if manager.unit_path(name).try_exists()? {
            candidates.push(name.to_owned());
        }
    }
    candidates.extend(roles.iter().rev().cloned());
    let mut units = vec![];
    for name in candidates {
        let active = match manager.kind() {
            "systemd" => {
                let unit = if name.contains('.') { name.clone() } else { format!("chain-{name}.service") };
                let out =
                    super::upgrade::output("systemctl", &["show", "-p", "ActiveState", "--value", &unit], 15)
                        .await?;
                ensure!(
                    out.status.success(),
                    "无法读取 {unit} 状态：{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                match std::str::from_utf8(&out.stdout)?.trim() {
                    "active" | "activating" | "reloading" => true,
                    "inactive" | "failed" => false,
                    state => bail!("{unit} 状态为 {state}，请在服务切换结束后重试"),
                }
            }
            "openrc" => {
                let out =
                    super::upgrade::output("rc-service", &[&format!("chain-{name}"), "status"], 15).await?;
                ensure!(
                    out.status.success() || out.status.code() == Some(3),
                    "无法确认 chain-{name} 状态：{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                out.status.success()
            }
            _ => manager.active(&name).await?,
        };
        if active {
            units.push(name);
        }
    }
    Ok(units)
}

async fn change_unit(manager: &Manager, unit: &str, action: &str) -> Result<()> {
    if unit.contains('.') {
        super::upgrade::command("systemctl", &[action, unit], 70).await
    } else if matches!(unit, "panel" | "agent") {
        manager.service(action, unit).await
    } else {
        super::platform::related(manager, action, &format!("chain-{unit}")).await
    }
}

const SERVICE_JOURNAL: &str = ".backup-restore-pending.json";

#[derive(Serialize, Deserialize)]
struct ServiceJournal {
    operation: String,
    running: Vec<String>,
    applied: bool,
    // Private staging directories alongside each destination retain the original until verification.
    copies: BTreeMap<PathBuf, PathBuf>,
}

async fn quiesce(
    manager: &Manager,
    roles: &[String],
    all: bool,
    operation: &str,
    copies: BTreeMap<PathBuf, PathBuf>,
    work: impl FnOnce(&mut BTreeSet<String>) -> Result<()>,
    verify: impl Future<Output = Result<()>>,
) -> Result<()> {
    let active = active_units(manager, roles, all).await?;
    let path = manager.base.join(SERVICE_JOURNAL);
    ordinary(&path)?;
    let mut prior = if path.try_exists()? {
        let journal: ServiceJournal = serde_json::from_reader(File::open(&path)?)?;
        ensure!(
            journal.operation == operation,
            "请先继续中断的操作 {}，记录位于 {}",
            journal.operation,
            path.display()
        );
        journal
    } else {
        ServiceJournal {
            operation: operation.into(),
            running: active.clone(),
            applied: false,
            copies: BTreeMap::new(),
        }
    };
    let old_copies = std::mem::replace(&mut prior.copies, copies);
    for (tmp, dest) in &old_copies {
        ensure!(
            tmp.parent() == dest.parent()
                && tmp.file_name().is_some_and(|n| n.as_encoded_bytes().starts_with(b".chain-restore-")),
            "恢复现场路径无效：{}",
            tmp.display()
        );
    }
    prior.copies.extend(old_copies.clone());
    for unit in &active {
        if !prior.running.contains(unit) {
            prior.running.push(unit.clone());
        }
    }
    super::upgrade::atomic(&path, &serde_json::to_vec(&prior)?, 0o600)?;
    let mut resume: BTreeSet<_> =
        prior.running.iter().filter(|unit| !active.contains(unit)).cloned().collect();
    let mut damaged = BTreeSet::new();
    let result = async {
        if prior.applied {
            return Ok(());
        }
        for unit in &active {
            resume.insert(unit.clone());
            change_unit(manager, unit, "stop").await.with_context(|| format!("停止 {unit}"))?;
        }
        work(&mut damaged)?;
        prior.applied = true;
        super::upgrade::atomic(&path, &serde_json::to_vec(&prior)?, 0o600)
    }
    .await;
    let mut failures = vec![];
    for unit in prior.running.iter().rev().filter(|u| resume.contains(*u) && !damaged.contains(*u)) {
        if let Err(e) = change_unit(manager, unit, "start").await {
            failures.push(format!("{unit}: {e:#}"));
        }
    }
    for role in roles.iter().filter(|r| prior.running.contains(*r) && !damaged.contains(*r)) {
        if let Err(e) = manager.healthy(role.clone()).await {
            failures.push(format!("{role}: {e:#}"));
        }
    }
    if result.is_ok()
        && let Err(e) = verify.await
    {
        failures.push(format!("{e:#}"));
    }
    if !failures.is_empty() || !damaged.is_empty() {
        let message = format!(
            "请重试 {operation} 以恢复原服务状态，记录位于 {}。{} {}",
            path.display(),
            failures.join("；"),
            damaged.into_iter().collect::<Vec<_>>().join("、")
        );
        return match result {
            Err(e) => Err(e.context(message)),
            Ok(_) => Err(anyhow::anyhow!(message)),
        };
    }
    // Only a verified replay supersedes the copies left by an interrupted switch.
    if result.is_ok() {
        for tmp in old_copies.keys() {
            if tmp.try_exists()? {
                ordinary(tmp)?;
                fs::remove_dir_all(tmp)?;
            }
        }
    } else if !old_copies.is_empty() {
        return result.context(format!("中断前的数据副本位置保存在 {}", path.display()));
    }
    fs::remove_file(path)?;
    File::open(&manager.base)?.sync_all()?;
    result
}

pub async fn backup_stopped(manager: &Manager, role: &str) -> Result<()> {
    let _guard = manager.lock()?;
    let all = role == "all";
    let roles = manager.roles(&manager.state()?, (!all).then_some(role))?;
    quiesce(
        manager,
        &roles,
        all,
        &format!("backup {role}"),
        BTreeMap::new(),
        |_| backup(manager, role).map(drop),
        std::future::ready(Ok(())),
    )
    .await?;
    Ok(())
}

fn restore_manifest(stage: &Path, archive: &Path) -> Result<BackupManifest> {
    let path = stage.join("manifest.json");
    if path.try_exists()? {
        let manifest: BackupManifest = serde_json::from_reader(File::open(path)?)?;
        ensure!(
            !manifest.roles.is_empty()
                && (manifest.all || manifest.roles.len() == 1)
                && manifest.roles.iter().collect::<BTreeSet<_>>().len() == manifest.roles.len(),
            "归档组件列表无效"
        );
        return Ok(manifest);
    }
    // Original single-role archives contain config/ and data/ and carry the role in their filename.
    let role = archive
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.split_once('-'))
        .map(|(role, _)| role)
        .filter(|r| matches!(*r, "panel" | "agent"))
        .context("旧版单组件备份须保留 panel-/agent- 文件名前缀")?;
    Ok(BackupManifest {
        versions: BTreeMap::new(),
        created_at: 0,
        version: String::new(),
        roles: vec![role.into()],
        all: false,
    })
}

fn read_backup(
    manager: &Manager,
    archive: &Path,
    stage: &Path,
) -> Result<(BackupManifest, BTreeSet<PathBuf>)> {
    let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(archive)?;
    ensure!(file.metadata()?.is_file(), "备份归档必须是普通文件");
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut names = BTreeSet::new();
    let mut links = vec![];
    for entry in tar.entries()? {
        let mut entry = entry?;
        let name = entry.path()?.into_owned();
        ensure!(
            !name.as_os_str().is_empty()
                && name.components().all(|p| matches!(p, Component::Normal(_)))
                && names.insert(name.clone()),
            "归档路径无效或重复：{}",
            name.display()
        );
        let path = stage.join(&name);
        let kind = entry.header().entry_type();
        ensure!(name != Path::new("manifest.json") || kind.is_file(), "manifest.json 必须是文件");
        fs::create_dir_all(path.parent().unwrap())?;
        if kind.is_dir() {
            fs::create_dir_all(&path)?;
        } else if kind.is_file() {
            let mut file = File::options().create_new(true).write(true).mode(0o600).open(path)?;
            std::io::copy(&mut entry, &mut file)?;
        } else if kind.is_symlink() {
            let target = entry.link_name()?.context("归档链接缺少目标")?.into_owned();
            ensure!(target.is_relative(), "拒绝绝对链接：{}", name.display());
            links.push((name, target));
        } else {
            bail!("拒绝归档特殊文件：{}", name.display());
        }
    }
    std::io::copy(&mut tar.into_inner(), &mut std::io::sink())?;
    let manifest = restore_manifest(stage, archive)?;
    let state = manager.state()?;
    for role in &manifest.roles {
        manager.roles(&state, Some(role))?;
    }
    let mut directories: Vec<_> = manifest.roles.iter().flat_map(|r| role_paths(r)).collect();
    if manifest.all {
        directories.extend(role_paths("ingress"));
    }
    let os_path = |name: &Path| -> Result<PathBuf> {
        for (root, flat) in &directories {
            if let Ok(rel) = name.strip_prefix(if manifest.all { root.as_path() } else { Path::new(flat) }) {
                return Ok(root.join(rel));
            }
        }
        if manifest.all && manifest.roles.iter().any(|r| r == "panel") && cert_root(name).is_some() {
            return Ok(name.into());
        }
        bail!("归档包含未授权路径：{}", name.display())
    };
    let mut roots = BTreeSet::new();
    for name in names.iter().filter(|n| n.as_path() != Path::new("manifest.json")) {
        let path = os_path(name)?;
        let root = directories
            .iter()
            .find(|(dir, _)| path.starts_with(dir))
            .map(|(dir, _)| dir.clone())
            .or_else(|| cert_root(&path))
            .context("无法识别归档目录")?;
        roots.insert(root);
    }
    if !manifest.all {
        for (root, flat) in &directories {
            let src = stage.join(flat);
            if src.try_exists()? {
                let dest = stage.join(root);
                fs::create_dir_all(dest.parent().unwrap())?;
                fs::rename(src, dest)?;
            }
        }
    }
    for (name, target) in &links {
        let rel = os_path(name)?;
        let target = archive_link(stage, &rel, target)?;
        symlink(target, stage.join(rel))?;
    }
    for (name, _) in links {
        let rel = os_path(&name)?;
        let path = stage.join(&rel);
        let resolved =
            path.canonicalize().with_context(|| format!("备份中的证书链接无效：{}", rel.display()))?;
        ensure!(
            resolved.starts_with(stage)
                && if rel.starts_with("var/lib/chain-agent/tls-live")
                    || rel.parent().is_some_and(|p| p.ends_with("rust/live"))
                {
                    resolved.is_dir()
                } else {
                    resolved.is_file()
                },
            "证书链接目标类型或位置无效：{}",
            rel.display()
        );
    }
    for role in &manifest.roles {
        for (root, _) in role_paths(role) {
            ensure!(stage.join(&root).is_dir(), "归档缺少组件目录 {}", root.display());
        }
    }
    Ok((manifest, roots))
}

fn prepare_tree(source: &Path, dest: &Path, owner: (u32, u32), rel: &Path) -> Result<()> {
    let info = fs::symlink_metadata(source)?;
    if info.is_symlink() {
        symlink(fs::read_link(source)?, dest)?;
        std::os::unix::fs::lchown(dest, Some(owner.0), Some(owner.1))?;
        return Ok(());
    }
    let mode = if info.is_dir() {
        fs::create_dir(dest)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            prepare_tree(&entry.path(), &dest.join(entry.file_name()), owner, &rel.join(entry.file_name()))?;
        }
        // The unprivileged Agent reads only the public ingress status.
        if rel == Path::new("var/lib/chain-ingress") { 0o711 } else { 0o700 }
    } else {
        fs::copy(source, dest)?;
        if rel == Path::new("var/lib/chain-ingress/status.json") { 0o644 } else { 0o600 }
    };
    let file = File::open(dest)?;
    std::os::unix::fs::fchown(&file, Some(owner.0), Some(owner.1))?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.sync_all()?;
    Ok(())
}

struct Replacement {
    destination: PathBuf,
    staging: tempfile::TempDir,
    moved_old: bool,
    installed: bool,
}

fn switch_trees(items: &mut [Replacement]) -> Result<()> {
    for item in items {
        let old = item.staging.path().join("previous");
        match fs::rename(&item.destination, &old) {
            Ok(()) => item.moved_old = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        fs::rename(item.staging.path().join("incoming"), &item.destination)?;
        item.installed = true;
        File::open(item.destination.parent().unwrap())?.sync_all()?;
    }
    Ok(())
}

pub async fn restore(manager: &Manager, archive: &Path, non_interactive: bool) -> Result<()> {
    let _guard = manager.lock()?;
    let staging = tempfile::Builder::new()
        .prefix(".restore-read-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&manager.base)?;
    let (manifest, roots) = read_backup(manager, archive, staging.path())?;
    if !non_interactive {
        let message = format!("将恢复 {} 的配置与数据，输入 RESTORE 确认", manifest.roles.join("、"));
        ensure!(super::lifecycle::prompt(&message, "")? == "RESTORE", "已取消恢复");
    }
    let system_owner = (unsafe { libc::geteuid() }, unsafe { libc::getegid() });
    let mut owners = BTreeMap::new();
    for role in &manifest.roles {
        let owner = if manager.live() {
            super::platform::system_account(&format!("chain-{role}"))?.context("本机缺少对应的服务账户")?
        } else {
            system_owner
        };
        for (root, _) in role_paths(role) {
            owners.insert(root, owner);
        }
    }
    if manifest.roles.iter().any(|r| r == "agent") {
        let marker = staging.path().join("var/lib/chain-agent/.core-upgrade-blocked");
        let state = manager.state()?;
        if marker.try_exists()? || !state["core_blocked"].is_null() {
            let block: Value =
                serde_json::from_reader(File::open(&marker).context("归档与本机内核停用状态不一致")?)?;
            ensure!(
                block["owner"] == "chain-core-upgrade-v1"
                    && block["task_id"].is_string()
                    && block["task_id"] == state["core_blocked"]["task_id"],
                "归档与本机内核停用状态不一致"
            );
        }
    }
    let archive_path = archive.canonicalize()?;
    let reload_nginx = manager.live()
        && roots.iter().any(|p| {
            p == Path::new("etc/chain-ingress")
                || p.starts_with("etc/letsencrypt/live")
                || p.starts_with("etc/letsencrypt/rust/live")
        })
        && manager.service_active("nginx").await?;
    let mut items = vec![];
    for rel in roots {
        let dest = manager.root.join(&rel);
        ensure!(
            !archive_path.starts_with(&dest),
            "归档位于将被替换的目录 {} 内，请将其移出后恢复",
            dest.display()
        );
        let parent = dest.parent().unwrap();
        ordinary(parent)?;
        match fs::symlink_metadata(&dest) {
            Ok(meta) if meta.is_symlink() => {
                archive_link(&manager.root, &rel, &fs::read_link(&dest)?)?;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
        let tmp = tempfile::Builder::new()
            .prefix(".chain-restore-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        prepare_tree(
            &staging.path().join(&rel),
            &tmp.path().join("incoming"),
            *owners.get(&rel).unwrap_or(&system_owner),
            &rel,
        )?;
        items.push(Replacement { destination: dest, staging: tmp, moved_old: false, installed: false });
    }
    drop(staging);
    let copies =
        items.iter().map(|item| (item.staging.path().to_owned(), item.destination.clone())).collect();
    let result = quiesce(
        manager,
        &manifest.roles,
        manifest.all,
        &format!("restore --archive {}", archive_path.display()),
        copies,
        |damaged| {
            if let Err(error) = switch_trees(&mut items) {
                let mut failures = vec![];
                for item in items.iter_mut().rev() {
                    let rollback = (|| -> Result<()> {
                        if item.installed {
                            fs::rename(&item.destination, item.staging.path().join("incoming"))?;
                            item.installed = false;
                        }
                        if item.moved_old {
                            fs::rename(item.staging.path().join("previous"), &item.destination)?;
                            item.moved_old = false;
                        }
                        Ok(())
                    })();
                    if let Err(e) = rollback {
                        failures.push(format!("{}：{e:#}", item.destination.display()));
                        for role in &manifest.roles {
                            if role_paths(role).iter().any(|(p, _)| manager.root.join(p) == item.destination)
                            {
                                damaged.insert(role.clone());
                            }
                        }
                        if item.destination.starts_with(manager.path(CERTS)) {
                            damaged.extend([
                                "panel-cert-renew".to_owned(),
                                "chain-panel-cert-renew.timer".to_owned(),
                            ]);
                        }
                        if role_paths("ingress").iter().any(|(p, _)| manager.root.join(p) == item.destination)
                        {
                            damaged.extend(["ingress".to_owned(), "chain-ingress.path".to_owned()]);
                        }
                    }
                }
                if !failures.is_empty() {
                    return Err(error.context(format!("恢复原目录失败：{}", failures.join("；"))));
                }
                return Err(error.context("切换失败，已恢复原目录"));
            }
            Ok(())
        },
        async {
            if !reload_nginx {
                return Ok(());
            }
            super::platform::related(manager, "reload", "nginx")
                .await
                .context("重载受管证书或统一入口失败")?;
            if manifest.roles.iter().any(|r| r == "panel")
                && let Some(public) = manager.environment("panel")?.get("CHAIN_PUBLIC_URL")
            {
                let url = url::Url::parse(public)?;
                if let Some(domain) = url.domain().filter(|_| url.scheme() == "https") {
                    let cert = crate::acme::paths(&manager.path(CERTS), &format!("chain-panel-{domain}"))
                        .join("fullchain.pem");
                    if cert.try_exists()? {
                        let leaf = openssl::x509::X509::from_pem(&fs::read(cert)?)?.to_der()?;
                        super::https::await_served_leaf(domain, &leaf).await?;
                    }
                }
            }
            Ok(())
        },
    )
    .await;
    if let Err(e) = result {
        let mut preserved = vec![];
        for item in items.into_iter().filter(|i| i.moved_old) {
            preserved.push(format!(
                "{} -> {}/previous",
                item.destination.display(),
                item.staging.keep().display()
            ));
        }
        if preserved.is_empty() {
            return Err(e);
        }
        bail!("{e:#}；已保留切换前数据：{}", preserved.join("；"));
    }
    println!(
        "已恢复 {}。{}",
        manifest.roles.join("、"),
        if manager.live() {
            "已按原状态验收运行服务。"
        } else {
            "离线安装树已恢复，未运行服务健康检查。"
        }
    );
    Ok(())
}

fn pending_state(manager: &Manager, state: &Value) -> Result<Vec<String>> {
    let mut pending = vec![];
    for file in [".update-pending.json", ".core-pending.json", SERVICE_JOURNAL] {
        if manager.base.join(file).try_exists()? {
            pending.push(file.to_owned());
        }
    }
    if !state["core_blocked"].is_null() {
        pending.push("core_blocked".into());
    }
    if manager.path("var/lib/chain-agent/.core-upgrade-blocked").try_exists()? {
        pending.push(".core-upgrade-blocked".into());
    }
    Ok(pending)
}

fn core_versions(manager: &Manager, state: &Value, inspect_binaries: bool) -> Result<String> {
    let Some((release, manifest)) = super::cores::installed_release(manager, state)? else {
        return Ok("未安装 Agent".into());
    };
    let mut versions = Vec::new();
    for (core, label) in [("xray", "Xray"), ("mihomo", "Mihomo")] {
        let file = format!("bin/{core}");
        let version = manifest[core].as_str().filter(|v| !v.is_empty());
        let recorded = manifest["files"][&file].is_object();
        if inspect_binaries {
            if core == "xray" {
                ensure!(recorded, "发行清单缺少 {file}");
            }
            if version.is_some() || recorded {
                let path = release.join(&file);
                ordinary(&path)?;
                let info = fs::metadata(&path).with_context(|| format!("读取 {}", path.display()))?;
                ensure!(info.is_file() && info.mode() & 0o111 != 0, "{} 不是可执行文件", path.display());
                let shown = version.unwrap_or("当前包");
                ensure!(
                    manifest["files"][&file]["sha256"] == super::package::digest(&path)?,
                    "{label} 程序与版本 {shown} 的发行清单不符"
                );
                versions.push(match version {
                    Some(v) => format!("{label} {v}"),
                    None => format!("{label} 已校验"),
                });
            }
        } else if let Some(v) = version {
            versions.push(format!("{label} {v}"));
        } else if recorded {
            versions.push(format!("{label} 已随包安装"));
        }
    }
    Ok(if versions.is_empty() { "未记录版本".into() } else { versions.join(" · ") })
}

pub fn status_summary(manager: &Manager, state: &Value) -> Result<()> {
    let pending = pending_state(manager, state)?;
    println!(
        "内核：{}；挂起/停用：{}",
        core_versions(manager, state, false)?,
        if pending.is_empty() { "无".into() } else { pending.join("、") }
    );
    Ok(())
}

async fn check_role(manager: &Manager, state: &Value, role: &str) -> Result<String> {
    let release = state["roles"][role]["current"].as_str().unwrap();
    let link = manager.base.join(format!("current-{role}"));
    let selected = fs::read_link(&link)?;
    let expected = manager.base.join("releases").join(release);
    ensure!(
        link.canonicalize()? == expected.canonicalize()?,
        "当前链接 {} 指向 {}，安装记录为 {release}",
        link.display(),
        selected.display()
    );
    let binary = expected.join(format!("bin/chain-{role}")).canonicalize()?;
    let version = state["roles"][role]["version"].as_str().unwrap();
    if !manager.live() {
        return Ok(format!("v{version} · {} · 离线树未检查运行进程", binary.display()));
    }
    #[cfg(target_os = "macos")]
    let (pid, running) = {
        let label = format!("system/org.vless-chain.chain-{role}");
        let out = super::upgrade::output("launchctl", &["print", &label], 15).await?;
        ensure!(out.status.success(), "无法读取 {label}");
        let pid: i32 = std::str::from_utf8(&out.stdout)?
            .lines()
            .find_map(|line| line.trim().strip_prefix("pid = "))
            .context("服务未运行")?
            .parse()?;
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if len <= 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        use std::os::unix::ffi::OsStrExt;
        (
            pid,
            PathBuf::from(std::ffi::OsStr::from_bytes(
                std::ffi::CStr::from_bytes_until_nul(&buf)?.to_bytes(),
            )),
        )
    };
    #[cfg(not(target_os = "macos"))]
    let (pid, running) = {
        let pid = super::lifecycle::service_process(manager, role).await?.context("服务未运行")?;
        (pid, fs::read_link(format!("/proc/{pid}/exe"))?)
    };
    ensure!(running == binary, "PID {pid} 实际运行 {}，目标 {}", running.display(), binary.display());
    Ok(format!("v{version} · {} · PID {pid}", running.display()))
}

async fn check_maintenance(manager: &Manager) -> Result<String> {
    use super::maintenance::{MAINTENANCE_SOCKET, maintenance_response};
    if !manager.live() {
        return Ok("离线安装树，未连接本机服务".into());
    }
    if manager.kind() == "launchd" {
        return Ok("此平台无 Linux 维护服务".into());
    }
    let path = manager.path(MAINTENANCE_SOCKET);
    let metadata = fs::symlink_metadata(&path).with_context(|| path.display().to_string())?;
    let (_, gid) = super::platform::system_account("chain-panel")?.context("缺少面板账户")?;
    ensure!(
        metadata.file_type().is_socket()
            && (metadata.uid(), metadata.gid(), metadata.mode() & 0o777) == (0, gid, 0o660),
        "{} 权限异常：{}:{} {:04o}",
        path.display(),
        metadata.uid(),
        metadata.gid(),
        metadata.mode() & 0o777
    );
    let status = tokio::time::timeout(std::time::Duration::from_secs(6), async {
        let stream = tokio::net::UnixStream::connect(&path).await;
        maintenance_response(json!({"id":crate::model::id(),"action":"core-status"}), stream, true).await
    })
    .await
    .context("维护连接超时")??;
    ensure!(status["supported"].is_boolean() && manager.active("maintenance").await?, "维护服务未就绪");
    Ok(format!("服务已响应 · {} · 0:{gid} 0660", path.display()))
}

fn ingress_state(manager: &Manager) -> Result<String> {
    let data = manager.path("/var/lib/chain-ingress");
    let enabled = data.join("state.json").try_exists()?;
    let path = data.join("status.json");
    if !enabled && !path.try_exists()? {
        return Ok("未启用".into());
    }
    let status: Value = serde_json::from_reader(File::open(path)?)?;
    ensure!(
        status["applied"] == true
            && status["ready"] == enabled
            && status["error"].as_str().unwrap_or("").is_empty(),
        "统一入口状态异常：{}",
        status
    );
    Ok(format!(
        "{} · applied={} · ready={}",
        if enabled { "已启用" } else { "已关闭" },
        status["applied"],
        status["ready"]
    ))
}

fn certificate_days(manager: &Manager, role: &str) -> Result<String> {
    let config =
        if role == "panel" { manager.path(CERTS) } else { manager.path("var/lib/chain-agent/acme/config") };
    let mut names = BTreeSet::new();
    for prefix in ["rust/live", "live"] {
        let dir = config.join(prefix);
        if !dir.try_exists()? {
            continue;
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if role == "panel" && !managed_name(&name)
                || !entry.path().is_dir() && !entry.file_type()?.is_symlink()
            {
                continue;
            }
            names.insert(name.into_string().map_err(|_| anyhow::anyhow!("证书名称不是 UTF-8"))?);
        }
    }
    let mut results = vec![];
    let mut failed = false;
    for name in names {
        let domain = if role == "panel" { name.strip_prefix("chain-panel-").unwrap() } else { &name };
        match crate::acme::remaining(&config, &name, domain) {
            Ok(Some(seconds)) => {
                failed |= seconds <= 0;
                results.push(format!("{domain} {} 天", seconds.div_euclid(86400)));
            }
            other => {
                failed = true;
                results.push(format!(
                    "{domain} {}",
                    match other {
                        Err(e) => format!("{e:#}"),
                        _ => "缺少证书".into(),
                    }
                ));
            }
        }
    }
    ensure!(!failed, "{}", results.join("、"));
    Ok(if results.is_empty() { "无受管证书".into() } else { results.join("、") })
}

pub async fn doctor(manager: &Manager, roles: &[String]) -> Result<()> {
    let state = manager.state()?;
    let mut checks = vec![];
    for role in roles {
        checks.push((format!("chain-{role}"), check_role(manager, &state, role).await));
        checks.push((format!("{role} TLS"), certificate_days(manager, role)));
    }
    checks.push((
        "挂起 / 停用".into(),
        pending_state(manager, &state).and_then(|pending| {
            ensure!(pending.is_empty(), "{}", pending.join("、"));
            Ok("无挂起或停用标记".into())
        }),
    ));
    if roles.iter().any(|r| r == "panel") {
        checks.push(("维护服务和 socket".into(), check_maintenance(manager).await));
    }
    checks.push(("内核版本".into(), core_versions(manager, &state, true)));
    checks.push(("统一 443".into(), ingress_state(manager)));
    let mut failures = 0;
    for (label, checked) in checks {
        match checked {
            Ok(detail) => println!("{label}：{detail}"),
            Err(e) => {
                failures += 1;
                eprintln!("{label}：异常 · {e:#}");
            }
        }
    }
    ensure!(failures == 0, "自检发现 {failures} 项异常");
    Ok(())
}

pub async fn reset_auth(manager: &Manager, non_interactive: bool) -> Result<()> {
    if !non_interactive {
        let answer = super::lifecycle::prompt(
            "此操作清除 TOTP、Passkey 和全部会话，保留管理员密钥与业务线路；输入 RESET 确认",
            "",
        )?;
        ensure!(answer == "RESET", "已取消操作");
    }
    let _guard = manager.lock()?;
    ensure!(
        manager.state()?["roles"]["panel"].is_object(),
        "尚未安装面板"
    );
    let path = manager.path("/var/lib/chain-panel/panel.db");
    ordinary(&path)?;
    ensure!(path.is_file(), "控制台数据库不存在");
    let active = manager.active("panel").await?;
    manager.service("stop", "panel").await?;
    let result: Result<()> = async {
        backup(manager, "panel")?;
        if manager.live() {
            use std::os::unix::{fs::MetadataExt, process::CommandExt};
            let user = unsafe { libc::getpwnam(c"chain-panel".as_ptr()) };
            ensure!(!user.is_null(), "缺少面板服务账户");
            let (uid, gid) = unsafe { ((*user).pw_uid, (*user).pw_gid) };
            let metadata = fs::metadata(&path)?;
            ensure!(
                uid != 0 && (metadata.uid(), metadata.gid()) == (uid, gid),
                "面板数据库归属与服务身份不一致"
            );
            let mut command = tokio::process::Command::new(std::env::current_exe()?);
            command
                .arg("internal-reset-db")
                .arg(&path)
                .uid(uid)
                .gid(gid)
                .kill_on_drop(true);
            unsafe {
                command.as_std_mut().pre_exec(|| {
                    if libc::setgroups(0, std::ptr::null()) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let status = tokio::time::timeout(std::time::Duration::from_secs(30), command.status())
                .await??;
            ensure!(status.success(), "面板数据库安全设置更新失败");
        } else {
            reset_database(&path)?;
        }
        Ok(())
    }
    .await;
    if active {
        manager
            .service("start", "panel")
            .await
            .context("恢复登录结束后重新启动面板失败")?;
    }
    result?;
    println!("已重置登录二步验证和 Passkey，管理员密钥与业务线路保留");
    Ok(())
}

pub fn reset_database(path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    ordinary(path)?;
    ensure!(
        path.file_name().is_some_and(|s| s == "panel.db")
            && fs::metadata(path)?.uid() == unsafe { libc::geteuid() },
        "数据库路径或执行身份不匹配"
    );
    let mut connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let transaction = connection.transaction()?;
    let body: String =
        transaction.query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0))?;
    let mut document: serde_json::Value = serde_json::from_str(&body)?;
    document["security"] = serde_json::json!({});
    ensure!(
        transaction.execute(
            "UPDATE state SET body=? WHERE id=1",
            [serde_json::to_string(&document)?]
        )? == 1,
        "数据库状态记录不唯一"
    );
    transaction.commit()?;
    Ok(())
}

pub async fn logs(manager: &Manager, role: &str, source: &str, follow: bool) -> Result<()> {
    ensure!(manager.live(), "离线安装树没有服务日志");
    ensure!(
        manager.state()?["roles"][role].is_object(),
        "尚未安装指定组件"
    );
    let mut command;
    if source == "service" && manager.kind() == "systemd" {
        command = tokio::process::Command::new("journalctl");
        command.args([
            "-u",
            &format!("chain-{role}.service"),
            "--no-pager",
            "-n",
            "100",
        ]);
        if follow {
            command.arg("-f");
        }
    } else {
        let data = manager.path(&format!("/var/lib/chain-{role}"));
        let path = match source {
            "application" => data.join("diagnostics.log"),
            "xray" => data.join("xray.log"),
            "mihomo" => data.join("mihomo/mihomo.log"),
            "service" if manager.kind() == "openrc" => data.join("service.log"),
            "service" => manager.path(&format!("/var/log/chain-{role}.log")),
            other => {
                let id = other.strip_prefix("legacy-").context("日志来源无效")?;
                ensure!(
                    uuid::Uuid::parse_str(id)?.to_string() == id,
                    "迁移配置 ID 无效"
                );
                data.join(format!("legacy-{id}/xray.log"))
            }
        };
        ordinary(&path)?;
        ensure!(
            path.is_file() || follow,
            "该日志尚未产生；可添加 --follow 等待"
        );
        command = tokio::process::Command::new("tail");
        command.args(["-n", "100"]);
        if follow {
            command.arg("-F");
        }
        command.arg(path);
    }
    command.kill_on_drop(true).process_group(0);
    let mut child = command.spawn()?;
    let pid = child.id().context("未取得日志进程 PID")?;
    let result = tokio::select! { result = child.wait() => Some(result?), _ = tokio::signal::ctrl_c() => None };
    unsafe {
        libc::kill(-(pid as i32), libc::SIGTERM);
    }
    if result.is_none() {
        if tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
            .await
            .is_err()
        {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            child.wait().await?;
        }
    } else {
        ensure!(result.unwrap().success(), "读取日志失败");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn installation(root: &Path) -> Result<Manager> {
        let base = root.join("opt/chain");
        let release = base.join("releases/v-test");
        fs::create_dir_all(release.join("bin"))?;
        let version = env!("CARGO_PKG_VERSION");
        let record = json!({"version":version,"current":"v-test"});
        fs::write(base.join(".chain-install.json"), json!({"owner":super::super::upgrade::OWNER,
            "roles":{"panel":record,"agent":record}}).to_string())?;
        let mut manifest = json!({"xray":"1.2.3","mihomo":"4.5.6","files":{}});
        for name in ["bin/xray","bin/mihomo"] {
            let path = release.join(name);
            fs::write(&path, name)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
            manifest["files"][name] = json!({"sha256":super::super::package::digest(&path)?,"mode":493});
        }
        fs::write(release.join("release.json"), manifest.to_string())?;
        let m = Manager::open(root)?;
        for role in ["panel","agent"] {
            m.link(role,"v-test")?;
            fs::write(release.join(format!("bin/chain-{role}")), "offline fixture")?;
            for (path, _) in role_paths(role) { fs::create_dir_all(m.root.join(path))?; }
            fs::write(m.path(&format!("etc/chain-{role}/{role}.env")), b"")?;
        }
        Ok(m)
    }

    #[tokio::test]
    async fn batch5_backup_restore_roundtrip_preserves_roles_certificates_and_permissions() -> Result<()> {
        let root = tempfile::tempdir()?;
        let m = installation(root.path())?;
        let panel = m.path("var/lib/chain-panel");
        let agent = m.path("var/lib/chain-agent");
        let db = panel.join("panel.db");
        let conn = rusqlite::Connection::open(&db)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE test(id INTEGER PRIMARY KEY); INSERT INTO test VALUES(7)")?;
        drop(conn);
        let certs = m.path(CERTS);
        let name = "chain-panel-example.test";
        let archive = certs.join("rust/archive").join(name).join("gen-1");
        fs::create_dir_all(&archive)?;
        fs::create_dir_all(certs.join("rust/live"))?;
        fs::write(archive.join("fullchain.pem"), "chain")?;
        symlink(format!("../archive/{name}/gen-1"), certs.join("rust/live").join(name))?;
        fs::write(certs.join(ACCOUNT), "account")?;
        let other = certs.join("rust/archive/unrelated.test");
        fs::create_dir(&other)?;
        fs::write(other.join("privkey.pem"), "unrelated")?;
        fs::create_dir_all(agent.join("acme/config/live/proxy.test"))?;
        fs::write(agent.join("acme/config/live/proxy.test/fullchain.pem"), "leaf")?;
        fs::create_dir(agent.join("tls-live"))?;
        symlink(agent.join("acme/config/live/proxy.test"),agent.join("tls-live/proxy.test"))?;
        for (path, _) in role_paths("ingress") { fs::create_dir_all(m.root.join(path))?; }
        let status = m.path("var/lib/chain-ingress/status.json");
        fs::write(&status, r#"{"ready":true,"applied":true,"error":""}"#)?;
        backup_stopped(&m, "all").await?;
        let file = fs::read_dir(m.path("/var/backups/chain-panel"))?.next().unwrap()?.path();
        let temp = tempfile::tempdir()?;
        let (manifest, roots) = read_backup(&m, &file, temp.path())?;
        assert!(manifest.all && manifest.created_at > 0 && !manifest.version.is_empty());
        assert_eq!(manifest.roles, ["panel","agent"]);
        assert!(!temp.path().join("etc/letsencrypt/rust/archive/unrelated.test").exists());
        assert!(roots.contains(Path::new("etc/chain-ingress")));
        fs::write(other.join("privkey.pem"), "external change")?;
        fs::remove_file(&db)?;
        fs::write(panel.join("obsolete"), "later")?;
        fs::write(archive.join("fullchain.pem"), "later")?;
        for _ in 0..2 {
            restore(&m, &file, true).await?;
            assert_eq!(rusqlite::Connection::open(&db)?.query_row("SELECT id FROM test",[], |row| row.get::<_,i32>(0))?, 7);
            assert!(!panel.join("obsolete").exists());
            assert_eq!(fs::read(agent.join("tls-live/proxy.test/fullchain.pem"))?,b"leaf");
            assert_eq!(fs::read_link(agent.join("tls-live/proxy.test"))?,Path::new("../acme/config/live/proxy.test"));
            assert_eq!(fs::read(certs.join("rust/live").join(name).join("fullchain.pem"))?,b"chain");
            assert_eq!(fs::read(other.join("privkey.pem"))?,b"external change");
            for (path, mode) in [(&db,0o600),(&panel,0o700),(&status,0o644)] {
                let meta = fs::metadata(path)?;
                assert_eq!((meta.uid(),meta.gid(),meta.mode() & 0o777),(unsafe {libc::geteuid()},unsafe {libc::getegid()},mode));
            }
        }
        let single = backup(&m,"agent")?;
        restore(&m,&single,true).await?;
        Ok(())
    }

    #[tokio::test]
    async fn batch5_interrupted_restore_reconciles_without_replacing_live_data_again() -> Result<()> {
        let root = tempfile::tempdir()?;
        let m = installation(root.path())?;
        let roles = vec!["panel".into()];
        let panel = m.path("var/lib/chain-panel/record");
        let verify = std::future::ready(Err(anyhow::anyhow!("health failure")));
        assert!(quiesce(&m, &roles, false, "restore archive", BTreeMap::new(), |_| {
            fs::write(&panel,"restored")?; Ok(())
        }, verify).await.is_err());
        assert!(m.base.join(SERVICE_JOURNAL).exists());
        fs::write(&panel,"live changes")?;
        quiesce(&m, &roles, false, "restore archive", BTreeMap::new(), |_| panic!("恢复数据已切换"), async { Ok(()) }).await?;
        assert_eq!(fs::read(panel)?, b"live changes");
        assert!(!m.base.join(SERVICE_JOURNAL).exists());
        Ok(())
    }

    #[tokio::test]
    async fn batch5_restore_rejects_unsafe_entries_before_switching() -> Result<()> {
        let root = tempfile::tempdir()?;
        let m = installation(root.path())?;
        let archive = root.path().join("agent-fixture.tar.gz");
        let fixture = m.path("etc/chain-agent/agent.env");
        for (name, kind, target) in [
            ("data/../escape", tar::EntryType::Regular, None),
            ("/absolute", tar::EntryType::Regular, None),
            ("data/hard", tar::EntryType::Link, Some("data/real")),
            ("data/dev", tar::EntryType::Char, None),
            ("data/tls-live/bad", tar::EntryType::Symlink, Some("/absolute")),
            ("data/tls-live/bad", tar::EntryType::Symlink, Some("../private")),
            ("data/foreign", tar::EntryType::Symlink, Some("../../etc/passwd")),
            ("foreign/path", tar::EntryType::Regular, None),
        ] {
            let mut bundle = tar::Builder::new(flate2::write::GzEncoder::new(File::create(&archive)?, Default::default()));
            for dir in ["config","data"] {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Directory);
                h.set_mode(0o700);
                h.set_size(0);
                bundle.append_data(&mut h,dir,std::io::empty())?;
            }
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(0);
            if let Some(target) = target { header.set_link_name(target)?; }
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            bundle.append(&header,std::io::empty())?;
            bundle.into_inner()?.finish()?;
            assert!(restore(&m,&archive,true).await.is_err(), "{name}");
            assert_eq!(fs::read(&fixture)?,b"");
        }
        Ok(())
    }

    #[tokio::test]
    async fn batch5_doctor_reports_release_pending_ingress_and_certificate_state() -> Result<()> {
        let root = tempfile::tempdir()?;
        let m = installation(root.path())?;
        let roles = m.roles(&m.state()?,None)?;
        let cert = m.path("var/lib/chain-agent/acme/config/live/agent.test");
        crate::website::tests::install_pair(&cert,"agent.test",60);
        assert!(certificate_days(&m,"agent")?.contains("agent.test"));
        assert_eq!(core_versions(&m, &m.state()?, true)?, "Xray 1.2.3 · Mihomo 4.5.6");
        doctor(&m,&roles).await?;
        for name in [".update-pending.json",".core-pending.json"] { fs::write(m.base.join(name),r#"{"task_id":"x"}"#)?; }
        fs::write(m.path("var/lib/chain-agent/.core-upgrade-blocked"),"{}")?;
        let mut state=m.state()?;
        state["core_blocked"]=json!({"task_id":"x"});
        assert_eq!(pending_state(&m,&state)?.len(),4);
        fs::create_dir_all(m.path("var/lib/chain-ingress"))?;
        fs::write(m.path("var/lib/chain-ingress/state.json"),"{}")?;
        fs::write(m.path("var/lib/chain-ingress/status.json"),r#"{"applied":false,"error":"fixture failure"}"#)?;
        assert!(ingress_state(&m).unwrap_err().to_string().contains("fixture failure"));
        fs::remove_file(cert.join("privkey.pem"))?;
        assert!(certificate_days(&m,"agent").is_err());
        fs::write(m.base.join("releases/v-test/bin/xray"), "wrong version")?;
        assert!(core_versions(&m,&state,true).unwrap_err().to_string().contains("发行清单不符"));
        m.link("agent","v-missing")?;
        assert!(check_role(&m,&state,"agent").await.is_err());
        assert!(doctor(&m,&roles).await.is_err());
        Ok(())
    }

    #[test]
    fn auth_reset_preserves_business_data_and_database_ownership() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("panel.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE state(id INTEGER PRIMARY KEY, body TEXT NOT NULL)")
            .unwrap();
        conn.execute(
            "INSERT INTO state VALUES(1, ?)",
            [json!({"security":{"totp":"secret"},"lines":[{"id":"preserve"}]}).to_string()],
        )
        .unwrap();
        drop(conn);
        let before = fs::metadata(&path).unwrap();
        reset_database(&path).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        let body: String = conn
            .query_row("SELECT body FROM state", [], |r| r.get(0))
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["security"], json!({}));
        assert_eq!(value["lines"][0]["id"], "preserve");
        let after = fs::metadata(&path).unwrap();
        assert_eq!(
            (before.uid(), before.gid(), before.mode()),
            (after.uid(), after.gid(), after.mode())
        );
    }
    #[test]
    fn backup_preserves_wal_and_rejects_external_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("opt/chain");
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join(".chain-install.json"),
            serde_json::to_vec(&json!({"owner":super::super::upgrade::OWNER,"roles":{}})).unwrap(),
        )
        .unwrap();
        let data = root.path().join("var/lib/chain-agent");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("traffic.db"), "database").unwrap();
        fs::write(data.join("traffic.db-wal"), "committed").unwrap();
        let native = data.join("acme/config/rust");
        fs::create_dir_all(native.join("archive/example/gen-1")).unwrap();
        fs::create_dir_all(native.join("live")).unwrap();
        fs::write(
            native.join("archive/example/gen-1/fullchain.pem"),
            "certificate",
        )
        .unwrap();
        let live = native.join("live/example");
        std::os::unix::fs::symlink("../archive/example/gen-1", &live).unwrap();
        let runtime = data.join("tls-live");
        fs::create_dir(&runtime).unwrap();
        fs::create_dir_all(data.join("acme/config/live/imported")).unwrap();
        std::os::unix::fs::symlink(&live, runtime.join("example")).unwrap();
        std::os::unix::fs::symlink("../acme/config/live/imported", runtime.join("imported")).unwrap();
        use std::os::unix::fs::MetadataExt;
        let before = fs::symlink_metadata(&live).unwrap();
        let manager = Manager::open(root.path()).unwrap();
        let archive = backup(&manager, "agent").unwrap();
        let decoder = flate2::read::GzDecoder::new(File::open(&archive).unwrap());
        let mut tar = tar::Archive::new(decoder);
        let names = tar
            .entries()
            .unwrap()
            .map(|e| {
                let entry = e.unwrap();
                let name = entry.path().unwrap().into_owned();
                if let Ok(domain) = name.strip_prefix("data/tls-live") && !domain.as_os_str().is_empty() {
                    let expected = if domain == Path::new("example") {
                        "../acme/config/rust/live/example"
                    } else {
                        "../acme/config/live/imported"
                    };
                    assert!(entry.header().entry_type().is_symlink());
                    assert_eq!(entry.link_name().unwrap().as_deref(), Some(Path::new(expected)));
                }
                name
            })
            .collect::<Vec<_>>();
        assert!(names.contains(&Path::new("data/tls-live/example").to_owned()));
        assert!(names.contains(&Path::new("data/tls-live/imported").to_owned()));
        assert_eq!(fs::read_link(runtime.join("example")).unwrap(), live);
        let restored = root.path().join("restored");
        tar::Archive::new(flate2::read::GzDecoder::new(File::open(&archive).unwrap()))
            .unpack(&restored).unwrap();
        assert_eq!(fs::read(restored.join("data/tls-live/example/fullchain.pem")).unwrap(), b"certificate");
        assert!(names.contains(&Path::new("data/traffic.db-wal").to_path_buf()));
        assert!(names.contains(&Path::new("data/acme/config/rust/live/example").to_path_buf()));
        assert!(names.contains(
            &Path::new("data/acme/config/rust/archive/example/gen-1/fullchain.pem").to_path_buf()
        ));
        let after = fs::symlink_metadata(&live).unwrap();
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
        fs::remove_file(runtime.join("imported")).unwrap();
        std::os::unix::fs::symlink(&data, runtime.join("imported")).unwrap();
        assert!(backup(&manager, "agent").is_err());
        fs::remove_file(runtime.join("imported")).unwrap();
        fs::remove_file(runtime.join("example")).unwrap();
        fs::remove_file(&live).unwrap();
        std::os::unix::fs::symlink("../../../../../traffic.db", &live).unwrap();
        assert!(backup(&manager, "agent").is_err());
        fs::remove_file(&live).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", data.join("foreign")).unwrap();
        assert!(backup(&manager, "agent").is_err());
        assert_eq!(fs::read_dir(archive.parent().unwrap()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn client_routing_countries_and_hardlinked_snapshots_backup_and_restore() -> Result<()> {
        let root = tempfile::tempdir()?;
        let m = installation(root.path())?;
        let routing = m.path("var/lib/chain-panel/client-routing");
        let snap1 = routing.join("snapshots/snapshot-one");
        let snap2 = routing.join("snapshots/snapshot-two");
        fs::create_dir_all(&snap1)?;
        fs::create_dir_all(&snap2)?;
        fs::write(routing.join("countries.yaml"), "overrides:\n  external:e1: US\n")?;
        fs::write(snap1.join("ls-private.yaml"), "payload:\n  - '+.lan'\n")?;
        fs::hard_link(snap1.join("ls-private.yaml"), snap2.join("ls-private.yaml"))?;
        let archive = backup(&m, "panel")?;
        fs::remove_dir_all(&routing)?;
        restore(&m, &archive, true).await?;
        assert_eq!(
            fs::read_to_string(routing.join("countries.yaml"))?,
            "overrides:\n  external:e1: US\n"
        );
        assert_eq!(
            fs::read_to_string(snap2.join("ls-private.yaml"))?,
            "payload:\n  - '+.lan'\n"
        );
        Ok(())
    }
}
