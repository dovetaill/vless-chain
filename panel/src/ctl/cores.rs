use super::{
    package,
    upgrade::{Manager, OWNER, atomic, ordinary, output},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Seek},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
const LIMIT: u64 = 128 * 1024 * 1024;
fn valid(core: &str) -> Result<&'static str> {
    match core {
        "xray" => Ok("XTLS/Xray-core"),
        "mihomo" => Ok("MetaCubeX/mihomo"),
        _ => anyhow::bail!("请选择 Xray 或 Mihomo"),
    }
}
pub fn validate(v: &Value) -> Result<()> {
    valid(v["core"].as_str().unwrap_or_default())?;
    let has = |keys: &[&str]| keys.iter().any(|k| v.get(*k).is_some_and(|v| !v.is_null()));
    match v["action"].as_str() {
        Some("core-upgrade") => {
            package::core_version(v["version"].as_str().context("缺少内核版本")?)?;
            ensure!(!has(&["task_id"]), "升级不能指定原任务 ID");
            for k in ["security_update", "rollback_safe", "prerelease"] {
                ensure!(
                    v.get(k).is_none_or(|v| v.is_null() || v.is_boolean()),
                    "内核选项无效"
                );
            }
            ensure!(
                v["rollback_safe"] != true || v["security_update"] == true,
                "仅安全升级可确认回退安全"
            );
        }
        Some("core-confirm" | "core-reject") => {
            ensure!(
                !has(&["version", "security_update", "rollback_safe", "prerelease"]),
                "确认不能修改升级参数"
            );
            let id = v["task_id"].as_str().context("缺少原任务 ID")?;
            ensure!(
                uuid::Uuid::parse_str(id)?.to_string() == id,
                "原任务 ID 无效"
            );
        }
        _ => anyhow::bail!("内核操作无效"),
    };
    Ok(())
}
pub async fn download(core: &str, version: &str, directory: &Path, allow: bool) -> Result<Value> {
    let repo = valid(core)?;
    package::core_version(version)?;
    let client = reqwest::Client::builder()
        .https_only(true)
        .user_agent("chainctl")
        .timeout(Duration::from_secs(60))
        .build()?;
    let meta = directory.join("metadata.json");
    package::fetch(
        &client,
        &format!("https://api.github.com/repos/{repo}/releases/tags/v{version}"),
        &meta,
        2 * 1024 * 1024,
    )
    .await?;
    let release: Value = serde_json::from_slice(&fs::read(meta)?)?;
    let (url, digest, name) = asset(core, version, &release, allow)?;
    let archive = directory.join(&name);
    package::fetch(&client, &url, &archive, LIMIT).await?;
    ensure!(package::digest(&archive)? == digest, "附件摘要不匹配");
    fs::create_dir_all(directory.join("bin"))?;
    fs::create_dir_all(directory.join("share"))?;
    if core == "xray" {
        let (binary, license) = package::xray_files(&archive)?;
        fs::write(directory.join("bin/xray"), binary)?;
        fs::write(directory.join("share/Xray-LICENSE"), license)?;
    } else {
        let mut bytes = vec![];
        flate2::read::GzDecoder::new(fs::File::open(archive)?)
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            !bytes.is_empty() && bytes.len() as u64 <= LIMIT,
            "内核解压大小无效"
        );
        fs::write(directory.join("bin/mihomo"), bytes)?;
        package::fetch(
            &client,
            &format!("https://raw.githubusercontent.com/{repo}/v{version}/LICENSE"),
            &directory.join("share/Mihomo-LICENSE"),
            65536,
        )
        .await?;
    }
    fs::set_permissions(
        directory.join(format!("bin/{core}")),
        fs::Permissions::from_mode(0o755),
    )?;
    Ok(
        json!({"version":version,"source":url,"archive_sha256":digest,"prerelease":release["prerelease"]==true}),
    )
}
pub(crate) fn asset(
    core: &str,
    version: &str,
    release: &Value,
    allow: bool,
) -> Result<(String, String, String)> {
    let repo = valid(core)?;
    ensure!(
        release["tag_name"] == format!("v{version}")
            && release["draft"] == false
            && (release["prerelease"] != true || allow),
        "官方版本信息无效或未允许预发布"
    );
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let arm = std::env::consts::ARCH == "aarch64";
    let name = if core == "xray" {
        format!(
            "Xray-{}-{}.zip",
            if os == "darwin" { "macos" } else { os },
            if arm { "arm64-v8a" } else { "64" }
        )
    } else {
        format!(
            "mihomo-{os}-{}-v{version}.gz",
            if arm { "arm64" } else { "amd64-compatible" }
        )
    };
    let assets = release["assets"]
        .as_array()
        .context("缺少附件")?
        .iter()
        .filter(|v| v["name"] == name)
        .collect::<Vec<_>>();
    let url = format!("https://github.com/{repo}/releases/download/v{version}/{name}");
    ensure!(
        assets.len() == 1 && assets[0]["browser_download_url"] == url,
        "附件来源或架构不匹配"
    );
    let digest = assets[0]["digest"]
        .as_str()
        .and_then(|s| s.strip_prefix("sha256:"))
        .context("附件缺少摘要")?;
    ensure!(
        digest.len() == 64 && digest.bytes().all(|c| c.is_ascii_hexdigit()),
        "附件摘要无效"
    );
    Ok((url, digest.into(), name))
}
pub fn replace(stage: &Path, core: &str, source: &Path, meta: &Value) -> Result<()> {
    valid(core)?;
    let mut manifest: Value = serde_json::from_slice(&fs::read(stage.join("release.json"))?)?;
    let license = if core == "xray" {
        "Xray-LICENSE"
    } else {
        "Mihomo-LICENSE"
    };
    for (name, mode) in [
        (format!("bin/{core}"), 0o755),
        (format!("share/{license}"), 0o644),
    ] {
        fs::create_dir_all(stage.join(&name).parent().unwrap())?;
        // The private candidate may have hard links to the running release.
        let path = stage.join(&name);
        if path.try_exists()? {
            fs::remove_file(&path)?;
        }
        package::copy_file(&source.join(&name), &path, mode, true)?;
        manifest["files"][&name] =
            json!({"sha256":package::digest(&stage.join(&name))?,"mode":mode});
    }
    if core == "xray" {
        let old = stage.join("share/Xray-PATCHES.txt");
        if old.exists() {
            fs::remove_file(old)?;
        }
        manifest["files"]
            .as_object_mut()
            .unwrap()
            .remove("share/Xray-PATCHES.txt");
    }
    manifest[core] = meta["version"].clone();
    manifest[format!("{core}_selected")] = json!(true);
    if !meta["channel"].is_null() {
        manifest[format!("{core}_channel")] = meta["channel"].clone();
    }
    for key in ["source", "archive_sha256", "prerelease"] {
        manifest[format!("{core}_{key}")] = meta[key].clone();
    }
    atomic(
        &stage.join("release.json"),
        &serde_json::to_vec_pretty(&manifest)?,
        0o644,
    )?;
    package::verify(stage, true)?;
    Ok(())
}
pub fn preserve(manager: &Manager, stage: &Path, skip_xray: bool) -> Result<()> {
    let state = manager.state()?;
    if let Some(id) = state["roles"]["agent"]["current"].as_str() {
        super::upgrade::release_name(id)?;
        let source = manager.base.join("releases").join(id);
        if !source.try_exists()? {
            let manifest = package::verify(stage, true)?;
            let digest = package::digest(&stage.join("release.json"))?;
            let exact = format!("{}-{}-{}-{}", manifest.version, manifest.os, manifest.arch, &digest[..12]);
            ensure!(id == exact, "现用发行目录 {id} 缺失，须先恢复对应发行包及此前独立更新的内核");
            return Ok(());
        }
        let old: Value = serde_json::from_slice(&fs::read(source.join("release.json"))?)?;
        for core in ["xray", "mihomo"] {
            if skip_xray && core == "xray" {
                continue;
            }
            if old[format!("{core}_selected")] == true {
                let license = if core == "xray" {
                    "Xray-LICENSE"
                } else {
                    "Mihomo-LICENSE"
                };
                let valid = [format!("bin/{core}"), format!("share/{license}")]
                    .into_iter()
                    .all(|name| {
                        package::digest(&source.join(&name))
                            .ok()
                            .as_deref()
                            == old["files"][&name]["sha256"].as_str()
                    });
                if !valid {
                    ensure!(
                        !state["core_blocked"].is_null(),
                        "现用内核文件校验失败：{core}"
                    );
                    continue;
                }
                replace(
                    stage,
                    core,
                    &source,
                    &json!({"version":old[core],"source":old[format!("{core}_source")],"archive_sha256":old[format!("{core}_archive_sha256")],"prerelease":old[format!("{core}_prerelease")]}),
                )?;
            }
        }
    }
    Ok(())
}
fn configs(env: &BTreeMap<String, String>, core: &str) -> Result<Vec<(PathBuf, String)>> {
    let data = Path::new(env.get("CHAIN_AGENT_DIR").context("缺少 Agent 数据目录")?);
    let active = data.join("active.json");
    if !active.exists() {
        return Ok(vec![]);
    }
    let active: Value = serde_json::from_slice(&fs::read(active)?)?;
    let config = &active["config"];
    if core == "mihomo" {
        return Ok(if config.get("_mihomo").is_some_and(|v| !v.is_null()) {
            vec![(data.join("mihomo/config.json"), String::new())]
        } else {
            vec![]
        });
    }
    let mut result = vec![(data.join("xray.json"), String::new())];
    if let Some(profiles) = config["_legacy"].as_array() {
        for p in profiles {
            let id = p["id"].as_str().context("旧实例缺少 ID")?;
            ensure!(
                uuid::Uuid::parse_str(id)?.to_string() == id,
                "旧实例 ID 无效"
            );
            result.push((
                data.join(format!("legacy-{id}/config.json")),
                p["asset_dir"].as_str().unwrap_or_default().into(),
            ));
        }
    }
    Ok(result)
}
fn snapshot(env: &BTreeMap<String, String>, core: &str) -> Result<Value> {
    let agent_dir = env.get("CHAIN_AGENT_DIR").context("缺少 Agent 数据目录")?;
    let mut paths = configs(env, core)?
        .into_iter()
        .map(|p| p.0)
        .collect::<Vec<_>>();
    paths.push(Path::new(agent_dir).join("active.json"));
    let mut result = serde_json::Map::new();
    for path in paths {
        ordinary(&path)?;
        result.insert(
            path.to_string_lossy().into(),
            if path.exists() {
                json!(package::digest(&path)?)
            } else {
                Value::Null
            },
        );
    }
    Ok(Value::Object(result))
}
pub(super) fn installed_release(manager: &Manager, state: &Value) -> Result<Option<(PathBuf, Value)>> {
    let Some(id) = state["roles"]["agent"]["current"].as_str() else { return Ok(None); };
    let release = manager.base.join("releases").join(id);
    let manifest = serde_json::from_reader(fs::File::open(release.join("release.json"))?)?;
    Ok(Some((release, manifest)))
}

pub fn status(manager: &Manager) -> Result<Value> {
    let state = manager.state()?;
    let Some((_, m)) = installed_release(manager, &state)? else {
        return Ok(json!({"supported":false}));
    };
    let p = manager.base.join(".core-pending.json");
    ordinary(&p)?;
    let pending = if p.exists() {
        serde_json::from_slice::<Value>(&fs::read(p)?)?["task_id"].clone()
    } else {
        Value::Null
    };
    Ok(
        json!({"supported":true,"verification_failure_keeps_agent":true,"versions":{"xray":m["xray"],"mihomo":m["mihomo"]},"recommended":serde_json::from_str::<Value>(include_str!("../core-versions.json"))?,"blocked":state["core_blocked"],"pending":pending}),
    )
}
async fn block(
    manager: &Manager,
    state: &mut Value,
    core: &str,
    id: &str,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    let agent_dir = env.get("CHAIN_AGENT_DIR").context("缺少 Agent 数据目录")?;
    let path = Path::new(agent_dir).join(".core-upgrade-blocked");
    ordinary(&path)?;
    if path.exists() {
        ensure!(
            serde_json::from_slice::<Value>(&fs::read(&path)?)?["owner"] == "chain-core-upgrade-v1",
            "停用标记归属不匹配"
        );
    }
    atomic(
        &path,
        serde_json::to_string(&json!({"owner":"chain-core-upgrade-v1","core":core,"task_id":id}))?
            .as_bytes(),
        0o600,
    )?;
    state["core_blocked"] = json!({"core":core,"task_id":id});
    save(manager, state)?;
    manager.service("start", "agent").await?;
    manager.healthy("agent".into()).await
}
fn save(manager: &Manager, state: &Value) -> Result<()> {
    atomic(
        &manager.base.join(".chain-install.json"),
        &serde_json::to_vec_pretty(state)?,
        0o600,
    )
}

// A core-only switch may share the installed release only if every non-core file is identical.
async fn share_panel(
    manager: &Manager,
    state: &mut Value,
    journal: &Path,
    task: &mut Value,
) -> Result<()> {
    let Some(panel) = state["roles"]["panel"]["current"].as_str().map(str::to_owned) else {
        return Ok(());
    };
    let agent = state["roles"]["agent"]["current"].as_str().context("Agent 版本缺失")?.to_owned();
    if panel == agent || state["roles"]["panel"]["version"] != state["roles"]["agent"]["version"] {
        return Ok(());
    }
    let releases = manager.base.join("releases");
    let program = |id: &str| -> Result<Value> {
        let root = releases.join(id);
        ordinary(&root)?;
        let mut m: Value = serde_json::from_slice(&fs::read(root.join("release.json"))?)?;
        let files = m["files"].as_object_mut().context("发行清单缺少文件")?;
        for name in [
            "bin/xray", "bin/mihomo", "share/Xray-LICENSE", "share/Mihomo-LICENSE",
            "share/Xray-PATCHES.txt",
        ] {
            files.remove(name);
        }
        Ok(json!([m["version"], m["os"], m["arch"], m["commit"], m["files"]]))
    };
    if program(&panel)? != program(&agent)? {
        return Ok(());
    }
    let linked = manager.base.join("current-panel").canonicalize()?;
    ensure!(
        linked == releases.join(&panel) || (task["panel_before"] == panel && linked == releases.join(&agent)),
        "面板当前链接与安装状态不一致"
    );
    if task["panel_before"].is_null() {
        task["panel_before"] = json!(panel);
        task["panel_running"] = json!(manager.active("panel").await?);
        atomic(journal, &serde_json::to_vec(task)?, 0o600)?;
    }
    ensure!(task["panel_before"] == panel, "待验收任务的面板版本已变化");
    let running = task["panel_running"] == true;
    let before = state.clone();
    manager.link("panel", &agent)?;
    let result: Result<()> = async {
        if running {
            manager.service("restart", "panel").await?;
            manager.healthy("panel".into()).await?;
        }
        state["roles"]["panel"]["current"] = json!(agent);
        save(manager, state)
    }.await;
    if let Err(error) = result {
        manager.link("panel", &panel)?;
        save(manager, &before)?;
        if running {
            manager.service("restart", "panel").await?;
            manager.healthy("panel".into()).await?;
        }
        return Err(error.context("面板共用内核失败，已恢复原面板目录，Agent 继续运行"));
    }
    Ok(())
}
async fn recover(manager: &Manager, j: &Value) -> Result<String> {
    let mut state = manager.state()?;
    let env: BTreeMap<String, String> = serde_json::from_value(j["env"].clone())?;
    let core = j["core"].as_str().context("缺少内核名")?;
    let services = super::lifecycle::ServiceMigration::prepare(manager, &["agent".into()])?;
    let old = &j["before"];
    let rollback_release = (|| -> Result<_> {
        ensure!(j["rollback_allowed"] == true, "此升级不允许回退");
        let release = old["current"].as_str().context("缺少回退发行目录")?;
        super::upgrade::release_name(release)?;
        ensure!(snapshot(&env, core)? == j["config_snapshot"], "待验收期间配置已变化");
        let manifest = package::verify(&manager.base.join("releases").join(release), false)?;
        let installed = state["roles"]["agent"]["version"].as_str().context("Agent 版本缺失")?;
        ensure!(package::version(&manifest.version)? >= package::version(installed)?,
            "回退内核会将 Agent 程序从 {installed} 降至 {}", manifest.version);
        Ok((release, manifest.version))
    })();
    manager.service("stop", "agent").await?;
    services.ingress(manager, "stop").await?;
    let detail = match rollback_release {
        Ok((release, version)) => {
            manager.link("agent", release)?;
            state["roles"]["agent"]["current"] = json!(release);
            state["roles"]["agent"]["version"] = json!(version);
            save(manager, &state)?;
            if j["was_running"] == true {
                let baseline = services.request(manager)?;
                services.ingress(manager, "start").await?;
                manager.service("start", "agent").await?;
                manager.healthy("agent".into()).await?;
                services.applied(manager, baseline).await?;
            }
            "已恢复原内核；配置和节点身份保持原样".to_owned()
        }
        Err(reason) => {
            block(
                manager,
                &mut state,
                core,
                j["task_id"].as_str().context("缺少任务 ID")?,
                &env,
            )
            .await?;
            format!("代理内核已隔离，Agent 保持管理和心跳；请安装安全内核。无法安全回退：{reason:#}")
        }
    };
    fs::remove_file(manager.base.join(".core-pending.json"))?;
    Ok(detail)
}
fn account_groups(account: &std::ffi::CStr, gid: libc::gid_t) -> Result<Vec<libc::gid_t>> {
    // Darwin's getgrouplist uses signed int IDs; setgroups still takes gid_t IDs.
    let base_gid = gid.try_into().context("服务主组超出系统接口范围")?;
    // Darwin does not report the required size when the output buffer is null.
    let mut count = 1023;
    let mut groups = vec![0; count as usize];
    ensure!(
        unsafe { libc::getgrouplist(account.as_ptr(), base_gid, groups.as_mut_ptr(), &mut count) }
            >= 0,
        "服务组解析失败"
    );
    ensure!(
        count > 0 && count as usize <= groups.len(),
        "服务组数量已改变"
    );
    groups.truncate(count as usize);
    groups
        .into_iter()
        .map(|id| libc::gid_t::try_from(id).context("服务组 ID 无效"))
        .collect()
}
async fn identity(
    manager: &Manager,
    env: &BTreeMap<String, String>,
) -> Result<(u32, u32, Vec<u32>)> {
    let unit = manager.unit_path("agent");
    ordinary(&unit)?;
    ensure!(
        fs::read_to_string(&unit)?.contains(OWNER),
        "Agent 服务归属不匹配"
    );
    if !manager.live() {
        return Ok((
            unsafe { libc::geteuid() },
            unsafe { libc::getegid() },
            vec![],
        ));
    }
    let definition = fs::read_to_string(&unit)?;
    let (account, group, supplements) = if manager.kind() == "systemd" {
        let result = output(
            "systemctl",
            &[
                "show",
                "chain-agent.service",
                "--property=User,Group,SupplementaryGroups,MainPID",
            ],
            15,
        )
        .await?;
        ensure!(result.status.success(), "无法读取实际 Agent 服务身份");
        let text = String::from_utf8(result.stdout)?;
        let fields = text
            .lines()
            .filter_map(|s| s.split_once('='))
            .collect::<BTreeMap<_, _>>();
        (
            fields.get("User").context("服务缺少 User")?.to_string(),
            fields.get("Group").copied().unwrap_or("").to_owned(),
            fields
                .get("SupplementaryGroups")
                .copied()
                .unwrap_or("")
                .to_owned(),
        )
    } else {
        ensure!(manager.kind() == "openrc", "此平台不支持内核隔离升级");
        let value = definition
            .lines()
            .find_map(|s| s.strip_prefix("command_user="))
            .context("服务缺少 command_user")?
            .trim()
            .trim_matches(['\'', '"']);
        let (user, group) = value.split_once(':').context("服务身份格式无效")?;
        (user.to_owned(), group.to_owned(), String::new())
    };
    let account = std::ffi::CString::new(account)?;
    let user = unsafe { libc::getpwnam(account.as_ptr()) };
    ensure!(!user.is_null(), "服务账户不存在");
    let (uid, default_gid) = unsafe { ((*user).pw_uid, (*user).pw_gid) };
    let group_id = |name: &str| -> Result<u32> {
        if let Ok(id) = name.parse::<u32>() {
            return Ok(id);
        }
        let name = std::ffi::CString::new(name)?;
        let entry = unsafe { libc::getgrnam(name.as_ptr()) };
        ensure!(!entry.is_null(), "服务组不存在");
        Ok(unsafe { (*entry).gr_gid })
    };
    let gid = if group.is_empty() {
        default_gid
    } else {
        group_id(&group)?
    };
    let data = fs::metadata(env.get("CHAIN_AGENT_DIR").context("缺少 Agent 数据目录")?)?;
    ensure!(
        uid != 0 && (data.uid(), data.gid()) == (uid, gid),
        "Agent 数据归属与服务身份不匹配"
    );
    let mut groups = account_groups(&account, gid)?;
    for name in supplements.split_whitespace() {
        groups.push(group_id(name)?);
    }
    groups.sort_unstable();
    groups.dedup();
    Ok((uid, gid, groups))
}
#[cfg(target_os = "linux")]
fn sandbox(directory: &Path) -> Result<()> {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    struct Rules {
        access: u64,
    }
    #[repr(C, packed)]
    struct Rule {
        access: u64,
        parent: i32,
    }
    ensure!(
        unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } == 0,
        "无法设置预检权限边界"
    );
    let abi = unsafe { libc::syscall(444, 0, 0, 1) };
    if abi >= 1 {
        let max_bit = match abi {
            1 => 12,
            2 => 13,
            _ => 14,
        };
        let access = (1u64 << 1) | (4..=max_bit).map(|b| 1u64 << b).sum::<u64>();
        let attr = Rules { access };
        let fd = unsafe { libc::syscall(444, &attr, std::mem::size_of::<Rules>(), 0) } as i32;
        ensure!(fd >= 0, "无法创建隔离规则");
        let parent = fs::File::open(directory)?;
        let rule = Rule {
            access,
            parent: parent.as_raw_fd(),
        };
        let result =
            unsafe { libc::syscall(445, fd, 1, &rule, 0) == 0 && libc::syscall(446, fd, 0) == 0 };
        unsafe { libc::close(fd) };
        ensure!(result, "无法启用写入隔离");
    } else {
        let error = std::io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EPERM | libc::EACCES)) {
            return Err(error).context("查询 Landlock 状态失败");
        }
    }
    let (arch, denied): (u32, &[u32]) = if cfg!(target_arch = "x86_64") {
        (
            0xc000003e,
            &[
                42, 43, 44, 46, 49, 50, 90, 91, 92, 93, 94, 132, 188, 189, 190, 197, 198, 199,
                235, 260, 261, 268, 280, 288, 307, 452,
            ],
        )
    } else {
        (
            0xc00000b7,
            &[
                5, 6, 7, 14, 15, 16, 52, 53, 54, 55, 88, 200, 201, 202, 203, 206, 211, 242,
                269, 452,
            ],
        )
    };
    let f = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    let mut code = vec![
        f(0x20, 0, 0, 4),
        f(0x15, 1, 0, arch),
        f(0x06, 0, 0, 0x80000000),
        f(0x20, 0, 0, 0),
    ];
    if cfg!(target_arch = "x86_64") {
        code.extend([f(0x45, 0, 1, 0x40000000), f(0x06, 0, 0, 0x80000000)]);
    }
    let errno = |e| f(0x06, 0, 0, libc::SECCOMP_RET_ERRNO | e as u32);
    code.extend([f(0x15, 0, 1, libc::SYS_openat2 as u32), errno(libc::ENOSYS)]);
    for &nr in denied {
        code.extend([f(0x15, 0, 1, nr), errno(libc::EPERM)]);
    }
    code.push(f(0x06, 0, 0, 0x7fff0000));
    let program = libc::sock_fprog {
        len: code.len() as u16,
        filter: code.as_mut_ptr(),
    };
    ensure!(
        unsafe { libc::prctl(libc::PR_SET_SECCOMP, 2, &program) } == 0,
        "无法禁止预检网络和元数据修改"
    );
    Ok(())
}
#[cfg(target_os = "macos")]
fn sandbox(directory: &Path) -> Result<()> {
    #[link(name = "sandbox")]
    unsafe extern "C" {
        fn sandbox_init(
            profile: *const libc::c_char,
            flags: u64,
            error: *mut *mut libc::c_char,
        ) -> libc::c_int;
        fn sandbox_free_error(error: *mut libc::c_char);
    }
    let directory = serde_json::to_string(directory.to_str().context("隔离路径无效")?)?;
    let profile = std::ffi::CString::new(format!(
        "(version 1)(allow default)(deny network*)(deny file-write*)(allow file-write* (subpath {directory}))"
    ))?;
    let mut error = std::ptr::null_mut();
    let result = unsafe { sandbox_init(profile.as_ptr(), 0, &mut error) };
    let detail = if error.is_null() {
        String::new()
    } else {
        let text = unsafe { std::ffi::CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned();
        unsafe { sandbox_free_error(error) };
        text
    };
    ensure!(result == 0, "无法隔离预检：{detail}");
    Ok(())
}
pub fn worker(directory: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let directory = directory.canonicalize()?;
    let request: Value = serde_json::from_slice(&fs::read(directory.join("request.json"))?)?;
    sandbox(&directory)?;
    let limit = libc::rlimit {
        rlim_cur: 8 * 1024 * 1024,
        rlim_max: 8 * 1024 * 1024,
    };
    ensure!(
        unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) } == 0,
        "无法限制预检输出"
    );
    let args = request["args"]
        .as_array()
        .context("参数无效")?
        .iter()
        .map(|v| v.as_str().context("参数无效"))
        .collect::<Result<Vec<_>>>()?;
    ensure!(!args.is_empty(), "缺少程序");
    let env: BTreeMap<String, String> = serde_json::from_value(request["env"].clone())?;
    Err(std::process::Command::new(args[0])
        .args(&args[1..])
        .env_clear()
        .envs(env)
        .current_dir(directory)
        .exec()
        .into())
}
fn preflight_identity(cmd: &mut tokio::process::Command, uid: libc::uid_t, gid: libc::gid_t, groups: Vec<libc::gid_t>) {
    // Set supplementary groups before dropping the privilege needed to change them.
    unsafe {
        cmd.pre_exec(move || {
            let count = groups.len().try_into().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "服务组数量超出系统接口范围",
                )
            })?;
            if libc::setgroups(count, groups.as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
async fn preflight(
    manager: &Manager,
    env: &BTreeMap<String, String>,
    core: &str,
    binary: &Path,
    version: &str,
) -> Result<()> {
    let (uid, gid, groups) = identity(manager, env).await?;
    let work = tempfile::Builder::new()
        .prefix("chain-core-check-")
        .tempdir_in(manager.path("/var/tmp"))?;
    let root = work.path();
    let target = root.join(core);
    fs::copy(binary, &target)?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
    let agent_dir = env.get("CHAIN_AGENT_DIR").context("缺少 Agent 数据目录")?;
    if core == "mihomo" {
        for name in [
            "GeoSite.dat",
            "GeoIP.dat",
            "Country.mmdb",
            "ASN.mmdb",
            "geoip.metadb",
        ] {
            let path = Path::new(agent_dir).join("mihomo").join(name);
            if path.is_file() {
                ordinary(&path)?;
                fs::copy(path, root.join(name))?;
            }
        }
    }
    let mut checks = vec![(
        vec![
            target.to_string_lossy().into_owned(),
            if core == "xray" {
                "version".into()
            } else {
                "-v".into()
            },
        ],
        String::new(),
    )];
    for (i, (path, assets)) in configs(env, core)?.iter().enumerate() {
        ordinary(path)?;
        let mut config: Value = serde_json::from_slice(&fs::read(path)?)?;
        if core == "xray" {
            config["log"] = json!({"loglevel":"none"});
        }
        let candidate = root.join(format!("config-{i}.json"));
        fs::write(&candidate, serde_json::to_vec(&config)?)?;
        let args = if core == "xray" {
            vec![
                target.display().to_string(),
                "run".into(),
                "-test".into(),
                "-config".into(),
                candidate.display().to_string(),
            ]
        } else {
            vec![
                target.display().to_string(),
                "-t".into(),
                "-f".into(),
                candidate.display().to_string(),
                "-d".into(),
                root.display().to_string(),
            ]
        };
        checks.push((args, assets.clone()));
    }
    if unsafe { libc::geteuid() } == 0 {
        use std::os::fd::AsRawFd;
        for path in std::iter::once(root.to_path_buf())
            .chain(fs::read_dir(root)?.map(|p| p.unwrap().path()))
        {
            let file = fs::File::open(path)?;
            ensure!(
                unsafe { libc::fchown(file.as_raw_fd(), uid, gid) } == 0,
                "无法设置临时预检目录身份"
            );
        }
    }
    let mut log = fs::OpenOptions::new().create_new(true).read(true).write(true)
        .open(root.join("check.log")).context("创建内核预检日志 check.log 失败")?;
    for (i, (args, assets)) in checks.into_iter().enumerate() {
        let child_env = json!({"PATH":super::platform::PATH,"HOME":root,"TMPDIR":root,"SAFE_PATHS":Path::new(agent_dir).join("acme/config"),"XRAY_LOCATION_ASSET":if assets.is_empty(){root.to_string_lossy().into_owned()}else{assets}});
        let req = serde_json::to_vec(&json!({"args":args,"env":child_env}))?;
        super::install::owned_write(&root.join("request.json"), &req, 0o600, uid, gid)?;
        log.set_len(0)?;
        log.rewind()?;
        let mut cmd = tokio::process::Command::new(std::env::current_exe()?);
        cmd.args(["internal-core-worker", root.to_str().unwrap()])
            .env_clear()
            .env("PATH", super::platform::PATH)
            .current_dir(root)
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?)
            .kill_on_drop(true)
            .process_group(0);
        if unsafe { libc::geteuid() } == 0 {
            preflight_identity(&mut cmd, uid, gid, groups.clone());
        }
        let mut child = cmd.spawn().context("无法以 Agent 身份启动内核预检进程")?;
        let pid = child.id().context("预检进程未启动")?;
        let result = tokio::time::timeout(Duration::from_secs(30), child.wait()).await;
        if unsafe { libc::kill(-(pid as i32), libc::SIGKILL) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error).context("结束内核预检进程组失败");
            }
        }
        let status = match result {
            Ok(result) => Some(result.context("等候内核预检进程失败")?),
            Err(_) => {
                child.wait().await.context("回收超时的内核预检进程失败")?;
                None
            }
        };
        check_output(core, &mut log, status, (i == 0).then_some(version))?;
    }
    Ok(())
}
fn check_output(core: &str, log: &mut fs::File, status: Option<std::process::ExitStatus>, version: Option<&str>) -> Result<()> {
    if status.is_some_and(|s| s.success()) && version.is_none() {
        return Ok(());
    }
    log.rewind()?;
    let mut bytes = Vec::new();
    log.read_to_end(&mut bytes).context("读取内核预检日志 check.log 失败")?;
    let text = String::from_utf8_lossy(&bytes);
    let summary = || super::maintenance::redact_error(&text).chars().take(2000).collect::<String>();
    if !status.is_some_and(|s| s.success()) {
        let cause = status.map_or_else(|| "预检超时".to_owned(), |s| s.to_string());
        anyhow::bail!("{core} 隔离版本/配置预检失败，未替换现用配置：{cause} {}", summary());
    }
    if let Some(version) = version {
        ensure!(text.split_whitespace().any(|word| word.strip_prefix('v').unwrap_or(word) == version),
            "候选 {core} 实际版本不匹配，期望 {version}，实际输出：{}", summary());
    }
    Ok(())
}
pub async fn operate(manager: &Manager, job: &Value, directory: &Path) -> Result<Value> {
    validate(job)?;
    let core = job["core"].as_str().unwrap();
    let action = job["action"].as_str().unwrap();
    let journal = manager.base.join(".core-pending.json");
    ordinary(&journal)?;
    let _lock = manager.lock()?;
    if matches!(action, "core-confirm" | "core-reject") {
        let receipt = directory.join(format!("{}.json", job["task_id"].as_str().unwrap()));
        ordinary(&receipt)?;
        let mut original: Value = serde_json::from_slice(&fs::read(&receipt)?)?;
        ensure!(
            original["id"] == job["task_id"]
                && original["core"] == core
                && original["action"] == "core-upgrade",
            "原内核回执不匹配"
        );
        let mut j: Value = serde_json::from_slice(&fs::read(&journal)?)?;
        ensure!(
            j["task_id"] == job["task_id"] && j["core"] == core,
            "待确认任务不匹配"
        );
        let mut state = manager.state()?;
        let current = &state["roles"]["agent"]["current"];
        ensure!(
            current == &j["target"]
                || (action == "core-reject" && current == &j["before"]["current"]),
            "当前版本已变化"
        );
        let release = current.as_str().context("Agent 版本缺失")?;
        super::upgrade::release_name(release)?;
        ensure!(
            manager.base.join("current-agent").canonicalize()?
                == manager.base.join("releases").join(release).canonicalize()?,
            "Agent 链接与状态不一致"
        );
        let verification_failed = action == "core-reject"
            && current == &j["target"]
            && (original["state"] == "awaiting_verification"
                || original["verification_failed"] == true);
        let detail = if verification_failed {
            original["verification_failed"] = json!(true);
            "原链接验收未通过，Agent 和现有服务继续运行。可修复线路或提交新的内核升级。".into()
        } else if action == "core-reject" {
            ensure!(
                matches!(original["state"].as_str(), Some("failed" | "unknown"))
                    || (original["state"] == "awaiting_verification"
                        && current == &j["before"]["current"]
                        && j["rollback_allowed"] == true),
                "原任务未处于中断恢复阶段"
            );
            recover(manager, &j).await?
        } else {
            ensure!(
                original["state"] == "awaiting_verification" || original["state"] == "succeeded",
                "原任务尚未完成切换"
            );
            let env = serde_json::from_value(j["env"].clone())?;
            ensure!(
                snapshot(&env, core)? == j["config_snapshot"],
                "配置已变化，未确认旧检查结果"
            );
            if manager.live() {
                ensure!(manager.active("agent").await?, "Agent 未运行");
                if manager.kind() != "launchd" {
                    let pid = super::lifecycle::service_process(manager, "agent")
                        .await?
                        .context("未取得 Agent 进程")?;
                    ensure!(
                        super::lifecycle::process_matches(
                            pid,
                            &manager.base.join("current-agent/bin/chain-agent")
                        )?,
                        "Agent 进程与目标发行版不匹配"
                    );
                }
            }
            share_panel(manager, &mut state, &journal, &mut j).await?;
            state.as_object_mut().unwrap().remove("core_blocked");
            save(manager, &state)?;
            "内核及实际连接已确认；原配置保持不变".into()
        };
        original["state"] = json!(if action == "core-confirm" {
            "succeeded"
        } else {
            "failed"
        });
        original["detail"] = json!(detail);
        atomic(&receipt, &serde_json::to_vec(&original)?, 0o600)?;
        if verification_failed || action == "core-confirm" {
            fs::remove_file(&journal)?;
        }
        if let Err(error) = manager.prune_locked().await {
            eprintln!("已记录内核验收结果，旧目录清理延后：{error:#}");
        }
        return Ok(json!({"state":"succeeded","detail":detail}));
    }
    ensure!(!journal.exists(), "请先确认或恢复上次内核升级");
    manager.prune_locked().await?;
    let mut state = manager.state()?;
    let before = state["roles"]["agent"].clone();
    let id = before["current"].as_str().context("本机尚未安装 Agent")?;
    super::upgrade::release_name(id)?;
    let source = manager.base.join("releases").join(id);
    ensure!(
        manager.base.join("current-agent").canonicalize()? == source.canonicalize()?,
        "Agent 链接与状态不一致"
    );
    let manifest = package::verify(&source, true)?;
    let old: Value = serde_json::from_slice(&fs::read(source.join("release.json"))?)?;
    let env = manager.environment("agent")?;
    let agent_dir = env.get("CHAIN_AGENT_DIR").context("缺少 Agent 数据目录")?;
    if let Some(xray_bin) = env.get("CHAIN_XRAY_BIN") {
        ensure!(
            Path::new(xray_bin).canonicalize()? == source.join("bin/xray").canonicalize()?,
            "自定义内核路径不支持替换"
        );
    }
    if let Some(mihomo_bin) = env.get("CHAIN_MIHOMO_BIN") {
        let managed = source.join("bin/mihomo");
        ensure!(
            managed.exists() && Path::new(mihomo_bin).canonicalize()? == managed.canonicalize()?,
            "自定义内核路径不支持替换"
        );
    }
    ensure!(
        fs::read_to_string(Path::new(agent_dir).join(".chain-owner"))?.trim() == "chain-agent",
        "Agent 数据归属不匹配"
    );
    let baseline = snapshot(&env, core)?;
    let security = job["security_update"] == true;
    let allowed = !security || job["rollback_safe"] == true;
    let work = tempfile::Builder::new()
        .prefix(&format!(
            "work-{}-",
            job["id"].as_str().context("缺少任务 ID")?
        ))
        .tempdir_in(directory)?;
    let candidate = manager.release_stage()?;
    let stage = candidate.path().join("release");
    package::copy_release(&source, &stage, &manifest, true)?;
    let preparation: Result<Value> = async {
        let download_dir = work.path().join("download");
        fs::create_dir(&download_dir)?;
        let meta = download(
            core,
            job["version"].as_str().unwrap(),
            &download_dir,
            job["prerelease"] == true,
        )
        .await?;
        preflight(
            manager,
            &env,
            core,
            &download_dir.join(format!("bin/{core}")),
            meta["version"].as_str().context("缺少候选版本")?,
        )
        .await?;
        ensure!(snapshot(&env, core)? == baseline, "预检期间配置已变化");
        replace(&stage, core, &download_dir, &meta)?;
        Ok(meta)
    }
    .await;
    // Preparation has not switched kernels; preserve the existing service and any prior block.
    let meta = preparation.context("内核准备失败，未切换内核，原服务及停用状态保持不变")?;
    let (release, _) = manager.publish_stage(&stage, &manifest)?;
    let j = json!({"task_id":job["id"],"core":core,"before":before,"target":release,"env":env,"config_snapshot":baseline,"previous_version":old[core],"rollback_allowed":allowed&&state["core_blocked"].is_null(),"was_running":manager.active("agent").await?});
    let services = super::lifecycle::ServiceMigration::prepare(manager, &["agent".into()])?;
    atomic(&journal, &serde_json::to_vec(&j)?, 0o600)?;
    let result: Result<()> = async {
        manager.service("stop", "agent").await?;
        services.ingress(manager, "stop").await?;
        let baseline = services.request(manager)?;
        manager.link("agent", &release)?;
        state["roles"]["agent"]["current"] = json!(release);
        state.as_object_mut().unwrap().remove("core_blocked");
        save(manager, &state)?;
        let marker = Path::new(agent_dir).join(".core-upgrade-blocked");
        ordinary(&marker)?;
        if marker.exists() {
            ensure!(
                serde_json::from_slice::<Value>(&fs::read(&marker)?)?["owner"]
                    == "chain-core-upgrade-v1",
                "停用标记不匹配"
            );
            fs::remove_file(marker)?;
        }
        services.ingress(manager, "start").await?;
        manager.service("start", "agent").await?;
        manager.healthy("agent".into()).await?;
        services.applied(manager, baseline).await?;
        Ok(())
    }
    .await;
    if let Err(e) = result {
        let detail = recover(manager, &j).await?;
        anyhow::bail!("内核切换失败：{e:#}；{detail}");
    }
    Ok(
        json!({"state":"awaiting_verification","core_version":meta["version"],"detail":"内核已切换，等待验收目标版本、配置和原链接的实际传输"}),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    #[test]
    fn preflight_tolerates_container_blocked_landlock_and_keeps_seccomp_boundaries() -> Result<()> {
        let root = tempfile::tempdir()?;
        let protected = root.path().join("config.json");
        fs::write(&protected, "{}")?;
        for blocked in [libc::EPERM, libc::EACCES] {
            std::thread::scope(|threads| threads.spawn(|| -> Result<()> {
                let f = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
                let mut filter = [
                    f(0x20, 0, 0, 0), f(0x15, 0, 1, libc::SYS_landlock_create_ruleset as u32),
                    f(0x06, 0, 0, libc::SECCOMP_RET_ERRNO | blocked as u32),
                    f(0x06, 0, 0, libc::SECCOMP_RET_ALLOW),
                ];
                let program = libc::sock_fprog { len: filter.len() as u16, filter: filter.as_mut_ptr() };
                assert_eq!(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) }, 0);
                assert_eq!(unsafe { libc::prctl(libc::PR_SET_SECCOMP, 2, &program) }, 0);
                sandbox(root.path())?;
                // Preflight working directory must stay writable (e.g. Mihomo cache.db & sandbox-worker fixture).
                fs::write(root.path().join("allowed"), "ok")?;
                assert_eq!(fs::set_permissions(&protected, fs::Permissions::from_mode(0o777)).unwrap_err().raw_os_error(), Some(libc::EPERM));
                assert_eq!(std::net::TcpStream::connect("127.0.0.1:9").unwrap_err().raw_os_error(), Some(libc::EPERM));
                assert_eq!(unsafe { libc::syscall(libc::SYS_openat2, -1, c"".as_ptr(), 0, 0) }, -1);
                assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENOSYS));
                drop(std::os::unix::net::UnixStream::pair()?);
                Ok(())
            }).join().unwrap())?;
        }
        Ok(())
    }
    #[test]
    fn account_groups_preserve_native_gid_type_and_primary_group() {
        let entry = unsafe { libc::getpwuid(libc::geteuid()) };
        assert!(!entry.is_null());
        let account = unsafe { std::ffi::CStr::from_ptr((*entry).pw_name) }.to_owned();
        let gid = unsafe { (*entry).pw_gid };
        let groups: Vec<libc::gid_t> = account_groups(&account, gid).unwrap();
        assert!(groups.contains(&gid));
        assert!(!groups.is_empty() && groups.len() < 1024);
    }
    #[tokio::test]
    #[ignore = "requires root inside a disposable container"]
    async fn preflight_identity_sets_groups_before_dropping_root() {
        assert_eq!(std::env::var("CHAIN_TEST_IDENTITY_CONTAINER").as_deref(), Ok("1"));
        assert_eq!(unsafe { libc::geteuid() }, 0);
        let entry = unsafe { libc::getpwnam(c"nobody".as_ptr()) };
        assert!(!entry.is_null());
        let (uid, gid) = unsafe { ((*entry).pw_uid, (*entry).pw_gid) };
        assert_ne!(uid, 0);
        let mut old = tokio::process::Command::new("/usr/bin/id");
        old.uid(uid).gid(gid);
        unsafe {
            old.pre_exec(move || {
                if libc::setgroups(1, &gid) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        assert_eq!(old.output().await.unwrap_err().raw_os_error(), Some(libc::EPERM));
        for field in ["-u", "-g", "-G"] {
            let mut cmd = tokio::process::Command::new("/usr/bin/id");
            cmd.arg(field).env_clear();
            preflight_identity(&mut cmd, uid, gid, vec![gid]);
            let result = cmd.output().await.unwrap();
            assert!(result.status.success());
            assert_eq!(String::from_utf8(result.stdout).unwrap().trim(),
                if field == "-u" { uid } else { gid }.to_string());
        }
    }
    fn installed(root: &Path) -> (Manager, BTreeMap<String, String>) {
        let m = super::super::lifecycle::open(root).unwrap();
        let release = m.base.join("releases/old");
        package::tests::fixture(&release);
        let data = m.path("/var/lib/chain-agent");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join(".chain-owner"), "chain-agent").unwrap();
        fs::write(data.join("active.json"), r#"{"config":{"inbounds":[]}}"#).unwrap();
        fs::write(data.join("xray.json"), r#"{"inbounds":[]}"#).unwrap();
        m.link("agent", "old").unwrap();
        save(
            &m,
            &json!({"owner":OWNER,"roles":{"agent":{"current":"old","version":"0.3.0"}}}),
        )
        .unwrap();
        let env = BTreeMap::from([(
            "CHAIN_AGENT_DIR".into(),
            data.to_string_lossy().into_owned(),
        )]);
        let unit = m.unit_path("agent");
        fs::create_dir_all(unit.parent().unwrap()).unwrap();
        fs::write(&unit, super::super::install::unit_with_env(&m, "agent", &env).unwrap()).unwrap();
        (m, env)
    }
    #[tokio::test]
    #[ignore = "requires a network-disabled disposable container"]
    async fn preparation_failure_preserves_service_state() {
        for blocked in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (m, mut env) = installed(root.path());
            env.insert("CHAIN_XRAY_BIN".into(), m.base.join("current-agent/bin/xray").to_string_lossy().into_owned());
            let path = m.path("/etc/chain-agent/agent.env");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, env.iter().map(|(k,v)| format!("{k}={}\n", serde_json::to_string(v).unwrap())).collect::<String>()).unwrap();
            if blocked { block(&m, &mut m.state().unwrap(), "xray", "previous", &env).await.unwrap(); }
            let before = fs::read(m.base.join(".chain-install.json")).unwrap();
            let marker = Path::new(&env["CHAIN_AGENT_DIR"]).join(".core-upgrade-blocked");
            let prior = fs::read(&marker).ok();
            let job = json!({"id":uuid::Uuid::new_v4().to_string(),"action":"core-upgrade","core":"xray","version":"26.10.31","security_update":true,"rollback_safe":false});
            let error = operate(&m, &job, root.path()).await.unwrap_err();
            assert!(format!("{error:#}").contains("内核准备失败"), "{error:#}");
            assert_eq!(fs::read(m.base.join(".chain-install.json")).unwrap(), before);
            assert_eq!(fs::read(marker).ok(), prior);
            assert_eq!(fs::read_link(m.base.join("current-agent")).unwrap(), std::path::PathBuf::from("releases/old"));
            assert!(!m.base.join(".core-pending.json").exists());
        }
    }
    #[tokio::test]
    async fn failed_link_verification_closes_only_the_receipt() {
        let root = tempfile::tempdir().unwrap();
        let (m, env) = installed(root.path());
        package::tests::fixture(&m.base.join("releases/panel-original"));
        let mut state = m.state().unwrap();
        state["roles"]["panel"] = json!({"current":"panel-original","version":"0.3.0"});
        m.link("panel", "panel-original").unwrap();
        save(&m, &state).unwrap();
        let original = uuid::Uuid::new_v4().to_string();
        let record = root.path().join(format!("{original}.json"));
        let journal = m.base.join(".core-pending.json");
        let task = json!({"id":original,"action":"core-upgrade","core":"mihomo","state":"awaiting_verification","core_version":"1.19.34"});
        fs::write(&record, serde_json::to_vec(&task).unwrap()).unwrap();
        fs::write(&journal, serde_json::to_vec(&json!({"task_id":original,"core":"mihomo","target":"old","rollback_allowed":false,"env":env})).unwrap()).unwrap();
        let expected = m.state().unwrap();
        let reject = json!({"id":uuid::Uuid::new_v4().to_string(),"action":"core-reject","task_id":original,"core":"mihomo"});
        assert_eq!(operate(&m, &reject, root.path()).await.unwrap()["state"], "succeeded");
        let receipt: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        assert_eq!(receipt["state"], "failed");
        assert_eq!(receipt["verification_failed"], true);
        assert_eq!(m.state().unwrap(), expected);
        assert!(!journal.exists());
        assert!(!Path::new(&env["CHAIN_AGENT_DIR"]).join(".core-upgrade-blocked").exists());
        assert_eq!(fs::read_link(m.base.join("current-agent")).unwrap(), Path::new("releases/old"));
        assert_eq!(fs::read_link(m.base.join("current-panel")).unwrap(), Path::new("releases/panel-original"));
        assert!(m.base.join("current-panel/release.json").is_file());
    }
    #[test]
    fn core_preflight_matches_the_entire_prerelease_tag() {
        use std::{io::Write, os::unix::process::ExitStatusExt, process::ExitStatus};
        for (core, output) in [("xray", "Xray 26.10.21-rc.2 (Xray)"), ("mihomo", "Mihomo Meta v26.10.21-rc.2 linux amd64")] {
            let mut log = tempfile::tempfile().unwrap();
            writeln!(log, "{output}").unwrap();
            let status = Some(ExitStatus::from_raw(0));
            check_output(core, &mut log, status, Some("26.10.21-rc.2")).unwrap();
            assert!(check_output(core, &mut log, status, Some("26.10.21")).is_err());
            assert!(check_output(core, &mut log, status, Some("26.10.21-rc.1")).is_err());
        }
    }

    #[test]
    fn preflight_failures_include_bounded_redacted_output() {
        use std::{io::Write, os::unix::process::ExitStatusExt, process::ExitStatus};
        let mut log = tempfile::tempfile().unwrap();
        writeln!(log, "Xray 1.2.3: invalid configuration token=do-not-log\n{}", "长".repeat(3000)).unwrap();
        for status in [None, Some(ExitStatus::from_raw(256)), Some(ExitStatus::from_raw(0))] {
            let err = check_output("xray", &mut log, status, Some("2.0.0")).unwrap_err().to_string();
            assert!(err.contains("Xray 1.2.3") && !err.contains("do-not-log"), "{err}");
            assert!(err.chars().count() < 2100);
            if status.is_none() { assert!(err.contains("超时")); }
        }
    }
    #[tokio::test]
    async fn recovery_uses_the_program_repaired_while_the_core_was_pending() -> Result<()> {
        for version in ["0.3.0", "0.3.1"] {
            let root = tempfile::tempdir()?;
            let (m, env) = installed(root.path());
            let agent_env = m.path("/etc/chain-agent/agent.env");
            fs::create_dir_all(agent_env.parent().unwrap())?;
            fs::write(agent_env, format!("CHAIN_AGENT_DIR={}\n", env["CHAIN_AGENT_DIR"]))?;
            let journal = m.base.join(".core-pending.json");
            let before = m.state()?["roles"]["agent"].clone();
            let pending = json!({"core":"xray","task_id":"pending","target":"interrupted","before":before,
                "env":env,"config_snapshot":snapshot(&env, "xray")?,"rollback_allowed":true,"was_running":false});
            fs::write(&journal, serde_json::to_vec(&pending)?)?;
            let source = root.path().join("program");
            package::tests::fixture(&source);
            let manifest = source.join("release.json");
            let mut release: Value = serde_json::from_slice(&fs::read(&manifest)?)?;
            release["version"] = json!(version);
            fs::write(manifest, serde_json::to_vec(&release)?)?;
            m.update(&source, Some("agent")).await?;
            let repaired = m.state()?["roles"]["agent"].clone();
            let pending: Value = serde_json::from_slice(&fs::read(&journal)?)?;
            assert_eq!(pending["before"], repaired);
            let link = fs::read_link(m.base.join("current-agent"))?;
            recover(&m, &pending).await?;
            assert_eq!(m.state()?["roles"]["agent"], repaired);
            assert_eq!(fs::read_link(m.base.join("current-agent"))?, link);
            assert!(!journal.try_exists()?);
        }
        Ok(())
    }
    #[tokio::test]
    async fn recovery_restores_safe_binary_but_never_changed_customer_config() {
        for (safe, changed, newer_program) in [
            (true, false, false), (false, false, false), (true, true, false), (true, false, true),
        ] {
            let root = tempfile::tempdir().unwrap();
            let (m, env) = installed(root.path());
            let baseline = snapshot(&env, "xray").unwrap();
            let old = m.state().unwrap()["roles"]["agent"].clone();
            package::tests::fixture(&m.base.join("releases/new"));
            m.link("agent", "new").unwrap();
            let mut state = m.state().unwrap();
            state["roles"]["agent"]["current"] = json!("new");
            if newer_program {
                let path = m.base.join("releases/new/release.json");
                let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                manifest["version"] = json!("0.3.1");
                fs::write(path, serde_json::to_vec(&manifest).unwrap()).unwrap();
                state["roles"]["agent"]["version"] = manifest["version"].clone();
            }
            save(&m, &state).unwrap();
            let config = Path::new(&env["CHAIN_AGENT_DIR"]).join("xray.json");
            if changed {
                fs::write(&config, "customer changed config").unwrap();
            }
            let before = fs::read(&config).unwrap();
            let metadata = fs::metadata(&config).unwrap();
            let id = uuid::Uuid::new_v4().to_string();
            let j = json!({"task_id":id,"core":"xray","before":old,"env":env,"config_snapshot":baseline,"rollback_allowed":safe,"was_running":false});
            fs::write(
                m.base.join(".core-pending.json"),
                serde_json::to_vec(&j).unwrap(),
            )
            .unwrap();
            let detail = recover(&m, &j).await.unwrap();
            assert_eq!(fs::read(&config).unwrap(), before);
            assert_eq!(
                fs::metadata(&config).unwrap().ctime_nsec(),
                metadata.ctime_nsec()
            );
            let state = m.state().unwrap();
            if safe && !changed && !newer_program {
                assert_eq!(state["roles"]["agent"]["current"], "old");
            } else {
                assert_eq!(state["core_blocked"]["task_id"], id);
                if newer_program {
                    assert!(detail.contains("从 0.3.1 降至 0.3.0"), "{detail}");
                    assert_eq!(state["roles"]["agent"]["version"], "0.3.1");
                    assert_eq!(fs::read_link(m.base.join("current-agent")).unwrap(), Path::new("releases/new"));
                }
                assert!(
                    Path::new(&env["CHAIN_AGENT_DIR"])
                        .join(".core-upgrade-blocked")
                        .exists()
                );
            }
            assert!(!m.base.join(".core-pending.json").exists());
        }
    }
    #[tokio::test]
    async fn core_update_shares_only_identical_programs_and_keeps_the_old_kernel_intact() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let (manager, _) = installed(root.path());
        let old = manager.base.join("releases/old");
        let manifest = package::verify(&old, true).unwrap();
        package::install_modes(&old, &manifest).unwrap();
        let stage = manager.release_stage().unwrap();
        let next = stage.path().join("release");
        package::copy_release(&old, &next, &manifest, true).unwrap();
        let inode = |path: &Path| fs::metadata(path).unwrap().ino();
        assert_eq!(inode(&next.join("bin/chain-panel")), inode(&old.join("bin/chain-panel")));
        let download = root.path().join("download");
        fs::create_dir_all(download.join("bin")).unwrap();
        fs::create_dir_all(download.join("share")).unwrap();
        fs::write(download.join("bin/xray"), "new xray").unwrap();
        fs::write(download.join("share/Xray-LICENSE"), "licence").unwrap();
        replace(&next, "xray", &download, &json!({"version":"26.11.9"})).unwrap();
        assert_eq!(fs::read(old.join("bin/xray")).unwrap(), b"xray");
        let (id, _) = manager.publish_stage(&next, &manifest).unwrap();
        let mut state = manager.state().unwrap();
        state["roles"]["panel"] = state["roles"]["agent"].clone();
        state["roles"]["agent"]["current"] = json!(id);
        manager.link("agent", &id).unwrap();
        manager.link("panel", "old").unwrap();
        let journal = manager.base.join(".core-pending.json");
        let mut job = json!({});
        state["roles"]["panel"]["version"] = json!("0.2.76");
        share_panel(&manager, &mut state, &journal, &mut job).await.unwrap();
        assert_eq!(state["roles"]["panel"]["current"], "old");
        state["roles"]["panel"]["version"] = state["roles"]["agent"]["version"].clone();
        for _ in 0..2 {
            share_panel(&manager, &mut state, &journal, &mut job).await.unwrap();
        }
        assert_eq!(manager.state().unwrap()["roles"]["panel"]["current"], id);
        assert_eq!(manager.base.join("current-panel").canonicalize().unwrap(),
            manager.base.join("current-agent").canonicalize().unwrap());
    }

    #[test]
    fn selected_kernel_survives_application_update() {
        let root = tempfile::tempdir().unwrap();
        let (m, _) = installed(root.path());
        let old = m.base.join("releases/old");
        fs::create_dir(old.join("share")).unwrap();
        fs::write(old.join("share/Xray-LICENSE"), "license").unwrap();
        let mut v: Value =
            serde_json::from_slice(&fs::read(old.join("release.json")).unwrap()).unwrap();
        v["xray_selected"] = json!(true);
        v["xray"] = json!("26.10.21");
        v["files"]["share/Xray-LICENSE"] =
            json!({"sha256":package::digest(&old.join("share/Xray-LICENSE")).unwrap(),"mode":420});
        fs::write(old.join("release.json"), serde_json::to_vec(&v).unwrap()).unwrap();
        let stage = root.path().join("stage");
        package::tests::fixture(&stage);
        preserve(&m, &stage, false).unwrap();
        let updated: Value =
            serde_json::from_slice(&fs::read(stage.join("release.json")).unwrap()).unwrap();
        assert_eq!(updated["xray"], "26.10.21");
        assert_eq!(updated["xray_selected"], true);
        assert_eq!(
            fs::read(stage.join("bin/xray")).unwrap(),
            fs::read(old.join("bin/xray")).unwrap()
        );
        package::verify(&stage, true).unwrap();
    }
    #[test]
    fn rejects_unsafe_core_operations() {
        let id = uuid::Uuid::new_v4();
        assert!(
            validate(&json!({"action":"core-upgrade","core":"xray","version":"26.10.21"})).is_ok()
        );
        for v in [
            json!({"action":"core-upgrade","core":"xray","version":"latest"}),
            json!({"action":"core-upgrade","core":"xray","version":"26.10.21","rollback_safe":true}),
            json!({"action":"core-confirm","core":"xray","task_id":id,"version":"26.10.21"}),
        ] {
            assert!(validate(&v).is_err());
        }
    }
}
