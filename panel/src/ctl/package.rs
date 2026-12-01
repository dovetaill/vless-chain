use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path},
    time::Duration,
};

pub const REPO: &str = "dovetaill/vless-chain";
const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;
const MAX_EXPANDED: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct Entry {
    pub sha256: String,
    pub mode: u32,
}
#[derive(Debug, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub version: String,
    pub arch: String,
    #[serde(default = "linux")]
    pub os: String,
    pub files: BTreeMap<String, Entry>,
}
fn linux() -> String {
    "linux".into()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum PreSegment {
    Num(u64),
    Str(String),
}

pub fn version(value: &str) -> Result<[u64; 3]> {
    let parts = value
        .split('.')
        .map(|s| {
            ensure!(
                !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
                "发行版本无效"
            );
            Ok(s.parse::<u64>()?)
        })
        .collect::<Result<Vec<_>>>()?;
    parts
        .try_into()
        .map_err(|_| anyhow::anyhow!("发行版本无效"))
}

pub fn core_version(value: &str) -> Result<([u64; 3], bool, Vec<PreSegment>)> {
    ensure!(!value.is_empty() && value.len() <= 64 && !value.contains('+'), "内核版本无效");
    let (base, pre) = match value.split_once('-') {
        Some((base, pre)) => (base, Some(pre)),
        None => (value, None),
    };
    let nums = version(base).map_err(|_| anyhow::anyhow!("内核版本无效"))?;
    let Some(pre) = pre else {
        return Ok((nums, true, Vec::new()));
    };
    ensure!(!pre.is_empty(), "内核版本无效");
    let mut segments = Vec::new();
    for seg in pre.split('.') {
        ensure!(
            !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "内核版本无效"
        );
        if seg.bytes().all(|b| b.is_ascii_digit()) {
            segments.push(PreSegment::Num(seg.parse::<u64>()?));
        } else {
            segments.push(PreSegment::Str(seg.to_owned()));
        }
    }
    Ok((nums, false, segments))
}

pub fn relative(name: &str) -> Result<&Path> {
    let path = Path::new(name);
    ensure!(
        !name.is_empty()
            && !name.contains(['\\', '\0'])
            && path.components().all(|c| matches!(c, Component::Normal(_)))
            && path
                .components()
                .map(|s| s.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/")
                == name,
        "发行路径不安全：{name}"
    );
    Ok(path)
}

pub fn digest(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hex::encode(hash.finalize()))
}

fn inventory(root: &Path, directory: &Path, result: &mut BTreeSet<String>) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        ensure!(kind.is_file() || kind.is_dir(), "发行目录含链接或特殊文件");
        if kind.is_dir() {
            inventory(root, &entry.path(), result)?;
        } else {
            result.insert(
                entry
                    .path()
                    .strip_prefix(root)?
                    .to_str()
                    .context("发行路径须为 UTF-8")?
                    .into(),
            );
        }
        ensure!(result.len() <= 300, "发行包文件数量超限");
    }
    Ok(())
}

pub fn verify(root: &Path, native: bool) -> Result<Manifest> {
    ensure!(fs::symlink_metadata(root)?.is_dir(), "发行目录不能是链接");
    let mut actual = BTreeSet::new();
    inventory(root, root, &mut actual)?;
    let path = root.join("release.json");
    ensure!(fs::metadata(&path)?.len() <= 1024 * 1024, "发行清单过大");
    let manifest: Manifest = serde_json::from_reader(File::open(path)?)?;
    ensure!(manifest.format == 1, "发行包格式无效");
    version(&manifest.version)?;
    for name in ["bin/chain-panel", "bin/chain-agent", "bin/xray"] {
        ensure!(manifest.files.contains_key(name), "发行包缺少 {name}");
    }
    if native {
        ensure!(
            manifest.files.contains_key("bin/chainctl"),
            "目标发行包没有原生 chainctl，拒绝降回 Python 管理器"
        );
    }
    let expected = manifest
        .files
        .keys()
        .cloned()
        .chain(["release.json".into()])
        .collect();
    ensure!(actual == expected, "发行包文件清单与实际内容不一致");
    for (name, info) in &manifest.files {
        relative(name)?;
        ensure!(
            name != "release.json" && matches!(info.mode, 0o644 | 0o755),
            "发行文件权限或路径无效"
        );
        ensure!(
            info.sha256.len() == 64
                && info
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "清单摘要无效"
        );
        ensure!(
            digest(&root.join(name))? == info.sha256,
            "发行文件校验失败：{name}"
        );
        if name.starts_with("bin/") {
            ensure!(info.mode == 0o755, "发行程序必须可执行：{name}");
        }
    }
    Ok(manifest)
}

pub fn compatible(manifest: &Manifest) -> Result<()> {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    ensure!(
        manifest.os == os && manifest.arch == std::env::consts::ARCH,
        "发行包与本机操作系统或 CPU 架构不匹配"
    );
    Ok(())
}

pub fn checksum(archive: &Path) -> Result<()> {
    ensure!(
        fs::metadata(archive)?.len() <= MAX_ARCHIVE,
        "发行附件大小超限"
    );
    let sums_path = archive.with_file_name("SHA256SUMS");
    let sums = fs::read_to_string(&sums_path).context("请将 SHA256SUMS 与发行包放在同一目录")?;
    ensure!(sums.len() <= 65536, "校验清单过大");
    let name = archive
        .file_name()
        .and_then(|s| s.to_str())
        .context("安装包文件名无效")?;
    let matches = sums
        .lines()
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            (fields.len() == 2 && fields[1].trim_start_matches('*') == name).then_some(fields[0])
        })
        .collect::<Vec<_>>();
    ensure!(
        matches.len() == 1 && matches[0] == digest(archive)?,
        "安装包 SHA256 不匹配"
    );
    Ok(())
}

pub fn extract(archive: &Path, destination: &Path) -> Result<Manifest> {
    checksum(archive)?;
    let parent = destination.parent().context("缺少解包父目录")?;
    let available = crate::task::workspace::free_space(parent)?;
    if available < MAX_EXPANDED + 1024 * 1024 {
        let mut bundle = tar::Archive::new(flate2::read::GzDecoder::new(File::open(archive)?));
        let mut needed = 1024 * 1024u64;
        for (index, entry) in bundle.entries()?.enumerate() {
            let entry = entry?;
            ensure!(index < 300 && entry.header().entry_type().is_file() && entry.size() <= MAX_EXPANDED, "发行包条目无效");
            needed = needed.checked_add(entry.size().div_ceil(4096) * 4096).context("发行包展开体积溢出")?;
            ensure!(needed <= MAX_EXPANDED + 300 * 4096 + 1024 * 1024, "发行包展开体积超过 1 GiB");
        }
        ensure!(available >= needed, "{} 所在分区解包需要约 {} MiB，当前可用 {} MiB；尚未切换服务",
            parent.display(), needed.div_ceil(1024 * 1024), available / (1024 * 1024));
    }
    fs::create_dir(destination)?;
    let result = (|| {
        let decoder = flate2::read::GzDecoder::new(File::open(archive)?);
        let mut bundle = tar::Archive::new(decoder);
        let mut seen = BTreeSet::new();
        let mut total = 0u64;
        for entry in bundle.entries()? {
            let mut entry = entry?;
            ensure!(
                entry.header().entry_type().is_file(),
                "发行包只能包含普通文件"
            );
            let name = String::from_utf8(entry.path_bytes().to_vec())?;
            relative(&name)?;
            ensure!(
                seen.insert(name.clone()) && seen.len() <= 300,
                "发行包文件重复或数量超限"
            );
            total = total
                .checked_add(entry.size())
                .context("发行包展开体积溢出")?;
            ensure!(total <= MAX_EXPANDED, "发行包展开体积超过 1 GiB");
            let path = destination.join(&name);
            fs::create_dir_all(path.parent().unwrap())?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            let written = std::io::copy(&mut entry, &mut file)?;
            ensure!(written == entry.size(), "发行文件截断");
        }
        // The caller publishes only a fully verified tree.
        verify(destination, true)
    })();
    if result.is_err() {
        fs::remove_dir_all(destination).context("清理未通过校验的临时发行目录失败")?;
    }
    result
}

pub fn copy(source: &Path, destination: &Path, manifest: &Manifest) -> Result<()> {
    copy_release(source, destination, manifest, false)
}

pub(super) fn copy_file(source: &Path, destination: &Path, mode: u32, share: bool) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    if share {
        let info = fs::symlink_metadata(source)?;
        if info.is_file()
            && info.uid() == unsafe { libc::geteuid() }
            && info.gid() == unsafe { libc::getegid() }
            && info.mode() & 0o7777 == mode
            && fs::hard_link(source, destination).is_ok()
        {
            return Ok(());
        }
    }
    fs::copy(source, destination)?;
    fs::set_permissions(destination, fs::Permissions::from_mode(mode))?;
    Ok(())
}

pub(super) fn copy_release(source: &Path, destination: &Path, manifest: &Manifest, share: bool) -> Result<()> {
    fs::create_dir(destination)?;
    for name in manifest
        .files
        .keys()
        .map(String::as_str)
        .chain(["release.json"])
    {
        let path = destination.join(relative(name)?);
        fs::create_dir_all(path.parent().unwrap())?;
        let mode = manifest.files.get(name).map_or(0o644, |entry| entry.mode);
        copy_file(&source.join(name), &path, mode, share && name != "release.json")?;
    }
    install_modes(destination, manifest)?;
    Ok(())
}

pub(super) fn install_modes(destination: &Path, manifest: &Manifest) -> Result<()> {
    for name in manifest.files.keys().map(String::as_str).chain(["release.json"]) {
        let path = destination.join(relative(name)?);
        for directory in path
            .parent()
            .unwrap()
            .ancestors()
            .take_while(|p| p.starts_with(destination))
        {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o755))?;
        }
        let mode = manifest.files.get(name).map_or(0o644, |v| v.mode);
        if fs::metadata(&path)?.permissions().mode() & 0o7777 != mode {
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

pub(super) async fn fetch(
    client: &reqwest::Client,
    url: &str,
    path: &Path,
    limit: u64,
) -> Result<()> {
    let request = download_request(client, url, std::env::var("GH_TOKEN").ok().as_deref());
    let mut response = request.send().await?.error_for_status()?;
    ensure!(response.url().scheme() == "https", "下载必须使用 HTTPS");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let mut total = 0u64;
    while let Some(chunk) = response.chunk().await? {
        total += chunk.len() as u64;
        ensure!(total <= limit, "发行附件大小超限");
        file.write_all(&chunk)?;
    }
    file.sync_all()?;
    Ok(())
}
pub(crate) fn download_request(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> reqwest::RequestBuilder {
    let request = client.get(url);
    match token.filter(|v| !v.is_empty() && url.starts_with("https://api.github.com/")) {
        Some(token) => request.bearer_auth(token),
        None => request,
    }
}

pub async fn download(
    directory: &Path,
    requested: Option<&str>,
) -> Result<(std::path::PathBuf, String)> {
    if let Some(v) = requested {
        version(v)?;
    }
    let client = reqwest::Client::builder()
        .https_only(true)
        .user_agent("chainctl")
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(600))
        .build()?;
    let endpoint = requested.map_or("latest".into(), |v| format!("tags/v{v}"));
    let metadata = directory.join("github-release.json");
    fetch(
        &client,
        &format!("https://api.github.com/repos/{REPO}/releases/{endpoint}"),
        &metadata,
        1024 * 1024,
    )
    .await?;
    let release: serde_json::Value = serde_json::from_reader(File::open(&metadata)?)?;
    let tag = release["tag_name"].as_str().context("发行版本缺失")?;
    let version_string = tag.strip_prefix('v').context("发行版本无效")?;
    version(version_string)?;
    ensure!(
        requested.is_none_or(|v| v == version_string)
            && release["draft"] == false
            && release["prerelease"] == false,
        "正式版本信息无效"
    );
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    let name = format!(
        "chain-panel-{version_string}-{os}-{}.tar.gz",
        std::env::consts::ARCH
    );
    for (filename, limit) in [("SHA256SUMS", 65536), (name.as_str(), MAX_ARCHIVE)] {
        let assets = release["assets"].as_array().context("发行附件缺失")?;
        let matches = assets
            .iter()
            .filter(|a| a["name"] == filename)
            .collect::<Vec<_>>();
        let url = format!("https://github.com/{REPO}/releases/download/{tag}/{filename}");
        ensure!(
            matches.len() == 1 && matches[0]["browser_download_url"] == url,
            "发行附件来源不匹配或附件缺失"
        );
        fetch(&client, &url, &directory.join(filename), limit).await?;
    }
    let archive = directory.join(name);
    checksum(&archive)?;
    Ok((archive, version_string.into()))
}

fn xray_asset(releases: &serde_json::Value) -> Result<(String, String, String, bool)> {
    let releases = releases.as_array().context("Xray 发行信息无效")?;
    let (parsed_version, release) = releases
        .iter()
        .filter(|r| r["draft"] == false)
        .filter_map(|r| {
            let tag = r["tag_name"].as_str()?.strip_prefix('v')?;
            core_version(tag).ok().map(|parsed| (parsed, tag, r))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, v, r)| (v, r))
        .context("未找到官方 Xray 发行版本")?;
    let (url, digest, _) = super::cores::asset("xray", parsed_version, release, true)?;
    Ok((
        parsed_version.into(),
        url,
        digest,
        release["prerelease"] == true,
    ))
}

pub(super) fn xray_files(archive: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut bundle = zip::ZipArchive::new(File::open(archive)?)?;
    ensure!(bundle.len() <= 100, "Xray 附件文件数量超限");
    let mut result = Vec::new();
    for name in ["xray", "LICENSE"] {
        let matches = (0..bundle.len())
            .filter(|i| bundle.by_index(*i).is_ok_and(|e| e.name() == name))
            .collect::<Vec<_>>();
        ensure!(matches.len() == 1, "Xray 附件缺少或重复 {name}");
        let mut entry = bundle.by_index(matches[0])?;
        ensure!(
            entry.is_file() && !entry.is_symlink() && entry.size() <= 128 * 1024 * 1024,
            "Xray 文件类型或展开大小无效"
        );
        let mut bytes = Vec::new();
        (&mut entry)
            .take(128 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == entry.size() && bytes.len() <= 128 * 1024 * 1024,
            "Xray 文件展开大小无效"
        );
        result.push(bytes);
    }
    Ok((result.remove(0), result.remove(0)))
}

pub async fn latest_xray(stage: &Path, directory: &Path) -> Result<()> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .user_agent("chainctl")
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(600))
        .build()?;
    let metadata = directory.join("xray-releases.json");
    fetch(
        &client,
        "https://api.github.com/repos/XTLS/Xray-core/releases?per_page=30",
        &metadata,
        2 * 1024 * 1024,
    )
    .await?;
    let (version, url, expected, prerelease) =
        xray_asset(&serde_json::from_reader(File::open(metadata)?)?)?;
    let archive = directory.join("xray.zip");
    fetch(&client, &url, &archive, 128 * 1024 * 1024).await?;
    ensure!(
        digest(&archive)? == expected,
        "Xray 下载校验失败，未替换内核"
    );
    let (binary, license) = xray_files(&archive)?;
    let extracted = directory.join("xray-extracted");
    fs::create_dir_all(extracted.join("bin"))?;
    fs::create_dir_all(extracted.join("share"))?;
    fs::write(extracted.join("bin/xray"), binary)?;
    fs::write(extracted.join("share/Xray-LICENSE"), license)?;
    super::cores::replace(
        stage,
        "xray",
        &extracted,
        &serde_json::json!({
            "version": version,
            "channel": "latest",
            "prerelease": prerelease,
            "source": url,
            "archive_sha256": expected,
        }),
    )?;
    println!(
        "主动选择官方最新版 Xray {version}{}；可能要求更新客户端",
        if prerelease { "（预发布）" } else { "" }
    );
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub fn fixture(root: &Path) {
        fs::create_dir_all(root.join("bin")).unwrap();
        let mut files = serde_json::Map::new();
        for name in ["chainctl", "chain-panel", "chain-agent", "xray"] {
            let path = root.join("bin").join(name);
            fs::write(&path, name).unwrap();
            files.insert(
                format!("bin/{name}"),
                json!({"sha256":digest(&path).unwrap(),"mode":493}),
            );
        }
        fs::write(root.join("release.json"), serde_json::to_vec(&json!({"format":1,"version":"0.3.0","arch":std::env::consts::ARCH,"os":if cfg!(target_os="macos") {"darwin"}else{"linux"},"files":files})).unwrap()).unwrap();
    }

    #[test]
    fn strict_paths_versions_and_manifest() {
        for path in [
            "",
            "/etc/passwd",
            "../x",
            "a/../b",
            "a//b",
            "./a",
            "a/",
            "a\\b",
        ] {
            assert!(relative(path).is_err(), "{path}");
        }
        for v in ["v1.2.3", "1.2", "1.2.3.4", "1.2.-3", "1.2.3\n", "1.2."] {
            assert!(version(v).is_err());
        }
        let root = tempfile::tempdir().unwrap();
        fixture(root.path());
        assert!(verify(root.path(), true).is_ok());
        fs::write(root.path().join("bin/xray"), "tampered").unwrap();
        assert!(verify(root.path(), true).is_err());
        fs::remove_file(root.path().join("bin/xray")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", root.path().join("bin/xray")).unwrap();
        assert!(verify(root.path(), true).is_err());
    }

    #[test]
    fn checked_extraction_rejects_links_and_duplicates() {
        for variant in [
            "valid", "escape", "symlink", "duplicate", "checksum", "tampered", "truncated",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let source = tmp.path().join("source");
            fixture(&source);
            if variant == "tampered" {
                fs::write(source.join("bin/xray"), "tampered").unwrap();
            }
            let archive = tmp.path().join("release.tar.gz");
            let encoder = flate2::write::GzEncoder::new(
                File::create(&archive).unwrap(),
                flate2::Compression::default(),
            );
            let mut tar = tar::Builder::new(encoder);
            for name in [
                "release.json",
                "bin/chainctl",
                "bin/chain-panel",
                "bin/chain-agent",
                "bin/xray",
            ] {
                tar.append_path_with_name(source.join(name), name).unwrap();
            }
            if variant == "symlink" {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                header.set_mode(0o644);
                tar.append_link(&mut header, "bad", "/etc/passwd").unwrap();
            }
            if variant == "escape" {
                let mut header = tar::Header::new_gnu();
                header.as_mut_bytes()[..10].copy_from_slice(b"../outside");
                header.set_size(1);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append(&header, b"x".as_slice()).unwrap();
            }
            if variant == "duplicate" {
                tar.append_path_with_name(source.join("release.json"), "release.json")
                    .unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
            if variant == "truncated" {
                let file = OpenOptions::new().write(true).open(&archive).unwrap();
                file.set_len(file.metadata().unwrap().len() / 2).unwrap();
            }
            let sum = if variant == "checksum" {
                "0".repeat(64)
            } else {
                digest(&archive).unwrap()
            };
            fs::write(
                tmp.path().join("SHA256SUMS"),
                format!("{sum}  release.tar.gz\n"),
            )
            .unwrap();
            let target = tmp.path().join("stage");
            let result = extract(&archive, &target);
            assert_eq!(result.is_ok(), variant == "valid", "{variant}: {result:?}");
            assert_eq!(target.exists(), variant == "valid");
            assert!(!tmp.path().join("outside").exists());
        }
    }

    #[test]
    fn latest_xray_requires_official_url_and_checksum() {
        let os = if cfg!(target_os = "macos") {
            "macos"
        } else {
            "linux"
        };
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64-v8a"
        } else {
            "64"
        };
        let name = format!("Xray-{os}-{arch}.zip");
        let mut releases = json!([{"tag_name":"v26.9.9","draft":false,"prerelease":true,"assets":[{"name":name,"digest":format!("sha256:{}","a".repeat(64)),"browser_download_url":format!("https://github.com/XTLS/Xray-core/releases/download/v26.9.9/{name}")}]}]);
        assert_eq!(xray_asset(&releases).unwrap().0, "26.9.9");
        assert!(xray_asset(&releases).unwrap().3);
        releases[0]["assets"][0]["browser_download_url"] = json!("https://other.example/xray.zip");
        assert!(xray_asset(&releases).is_err());
    }

    #[test]
    fn core_prerelease_tags_preserve_selection_and_package_rules() {
        let name = if cfg!(target_arch = "aarch64") { "arm64-v8a" } else { "64" };
        let os = if cfg!(target_os = "macos") { "macos" } else { "linux" };
        let asset = format!("Xray-{os}-{name}.zip");
        let mut releases = vec![];
        for tag in ["1.2.3-beta.2", "1.2.3-rc.1", "1.2.3-alpha"] {
            let item = json!({"tag_name":format!("v{tag}"),"draft":false,"prerelease":true,"assets":[{
                "name":asset,"digest":format!("sha256:{}", "a".repeat(64)),
                "browser_download_url":format!("https://github.com/XTLS/Xray-core/releases/download/v{tag}/{asset}")
            }]});
            super::super::cores::validate(&json!({"action":"core-upgrade","core":"xray","version":tag})).unwrap();
            assert!(super::super::cores::asset("xray", tag, &item, false).is_err());
            assert!(version(tag).is_err());
            releases.push(item);
        }
        assert_eq!(xray_asset(&json!(releases)).unwrap().0, "1.2.3-rc.1");
    }
}
