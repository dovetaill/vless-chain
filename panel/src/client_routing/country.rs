use crate::model::{Document, External, Line, Node};
use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use serde::{Deserialize, Deserializer, Serialize, de};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::{ErrorKind, Read},
    net::IpAddr,
    ops::Add,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::LazyLock,
};

struct Ranges<T> {
    starts: Vec<T>,
    ends: Vec<T>,
    codes: Vec<[u8; 2]>,
}

impl<T: Ord> Ranges<T> {
    fn lookup(&self, key: T) -> Option<String> {
        let i = self.starts.partition_point(|s| *s <= key).checked_sub(1)?;
        (key <= self.ends[i]).then(|| std::str::from_utf8(&self.codes[i]).unwrap().to_owned())
    }
}

fn take<const N: usize>(bytes: &mut &[u8]) -> [u8; N] {
    let (head, rest) = bytes.split_first_chunk().expect("内置 GeoIP 表被截断");
    *bytes = rest;
    *head
}

fn read_ranges<T: Copy + Default + Add<Output = T>, const N: usize>(
    bytes: &mut &[u8],
    count: usize,
    from_le: fn([u8; N]) -> T,
) -> Ranges<T> {
    let mut previous = T::default();
    let starts: Vec<_> = (0..count)
        .map(|_| {
            previous = previous + from_le(take(bytes));
            previous
        })
        .collect();
    let ends = starts.iter().map(|&s| s + from_le(take(bytes))).collect();
    let codes = (0..count).map(|_| take(bytes)).collect();
    Ranges {
        starts,
        ends,
        codes,
    }
}

static GEOIP: LazyLock<(Ranges<u32>, Ranges<u64>)> = LazyLock::new(|| {
    let mut data = Vec::new();
    GzDecoder::new(&include_bytes!("country-ip.bin.gz")[..])
        .read_to_end(&mut data)
        .expect("内置 GeoIP 表解压失败");
    let mut bytes = data
        .strip_prefix(b"CGEO\x01")
        .expect("内置 GeoIP 表格式错误");
    let v4_len = u32::from_le_bytes(take(&mut bytes)) as usize;
    let v6_len = u32::from_le_bytes(take(&mut bytes)) as usize;
    assert_eq!(
        bytes.len(),
        v4_len * 10 + v6_len * 18,
        "内置 GeoIP 表长度错误"
    );
    let v4 = read_ranges(&mut bytes, v4_len, u32::from_le_bytes);
    let v6 = read_ranges(&mut bytes, v6_len, u64::from_le_bytes);
    (v4, v6)
});

pub fn lookup_ip_country(ip: IpAddr) -> Option<String> {
    let ip = ip.to_canonical();
    if !crate::rules::public_ip(ip) {
        return None;
    }
    match ip {
        IpAddr::V4(v4) => GEOIP.0.lookup(u32::from(v4)),
        IpAddr::V6(v6) => GEOIP.1.lookup((u128::from(v6) >> 64) as u64),
    }
}

// 代码、展示名、英文及拼音词元、中文别名。展示名本身也参与中文匹配。
const REGIONS: &[(&str, &str, &str, &str)] = &[
    ("HK", "香港", "hkg hkt hongkong", "沪港 广港 深港 京港"),
    ("TW", "台湾", "twn taiwan taipei hinet", "台北 新北 彰化"),
    ("MO", "澳门", "mac macau macao", ""),
    ("CN", "中国", "chn china beijing shanghai", "中国大陆"),
    (
        "JP",
        "日本",
        "jpn japan tokyo osaka nrt kix tyo",
        "东京 大阪 沪日 京日",
    ),
    ("SG", "新加坡", "sgp singapore sin", "狮城"),
    (
        "US",
        "美国",
        "usa usisp att verizon nj nyc lax sjc sea ord dfw mia iad",
        "洛杉矶 圣何塞 西雅图 纽约 硅谷 芝加哥 美西 美东 沪美",
    ),
    ("GB", "英国", "uk gbr britain london lhr", "伦敦"),
    ("DE", "德国", "deu germany frankfurt fra", "法兰克福"),
    ("FR", "法国", "france paris cdg", "巴黎"),
    ("KR", "韩国", "kor korea seoul icn", "首尔 春川 沪韩"),
    ("NL", "荷兰", "nld netherlands amsterdam ams", "阿姆斯特丹"),
    (
        "CA",
        "加拿大",
        "can canada toronto vancouver",
        "多伦多 温哥华",
    ),
    (
        "AU",
        "澳大利亚",
        "aus australia sydney melbourne",
        "澳洲 悉尼",
    ),
    ("RU", "俄罗斯", "rus russia moscow", "莫斯科 伯力"),
    ("IN", "印度", "ind india mumbai", "孟买"),
    ("TR", "土耳其", "tur turkey istanbul", ""),
    ("MY", "马来西亚", "mys malaysia", "大马"),
    ("TH", "泰国", "tha thailand bangkok", "曼谷"),
    ("VN", "越南", "vnm vietnam", ""),
    ("PH", "菲律宾", "phl philippines manila", ""),
    ("ID", "印尼", "idn indonesia jakarta", "印度尼西亚"),
    ("BR", "巴西", "bra brazil", ""),
    ("AR", "阿根廷", "arg argentina", ""),
    ("IT", "意大利", "ita italy rome milan", "罗马 米兰"),
    ("ES", "西班牙", "esp spain madrid", "马德里"),
    ("CH", "瑞士", "che switzerland zurich", "苏黎世"),
    ("SE", "瑞典", "swe sweden stockholm", ""),
    ("FI", "芬兰", "fin finland helsinki", ""),
    ("PL", "波兰", "pol poland warsaw", ""),
    ("AE", "阿联酋", "uae emirates dubai", "迪拜"),
    ("ZA", "南非", "zaf southafrica", ""),
    ("MX", "墨西哥", "mex mexico", ""),
    ("CL", "智利", "chl chile", ""),
    ("NG", "尼日利亚", "nga nigeria", ""),
    ("PK", "巴基斯坦", "pak pakistan", ""),
    ("EG", "埃及", "egy egypt", ""),
    ("IL", "以色列", "isr israel", ""),
    ("UA", "乌克兰", "ukr ukraine", ""),
    ("IS", "冰岛", "isl iceland", ""),
    ("AT", "奥地利", "aut austria vienna", "维也纳"),
    ("ME", "黑山", "mne montenegro", ""),
    ("TO", "汤加", "tonga", ""),
    ("NO", "挪威", "nor norway oslo", "奥斯陆"),
    ("AM", "亚美尼亚", "armenia", ""),
    ("DO", "多米尼加", "dominican", ""),
];

static TOKENS: LazyLock<BTreeMap<String, &'static str>> = LazyLock::new(|| {
    let mut tokens = BTreeMap::new();
    for &(code, _, aliases, _) in REGIONS {
        tokens.insert(code.to_ascii_lowercase(), code);
        for alias in aliases.split_whitespace() {
            tokens.insert(alias.into(), code);
        }
    }
    tokens
});

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct CountryTag {
    pub code: Option<String>,
    pub name: String,
    pub flag: String,
    pub source: String,
}

fn canonical(code: &str) -> &str {
    if code == "UK" { "GB" } else { code }
}

impl CountryTag {
    fn new(code: &str, source: &str) -> Self {
        let code = canonical(code);
        let name = REGIONS.iter().find(|r| r.0 == code).map_or(code, |r| r.1);
        let flag = code
            .bytes()
            .map(|b| char::from_u32(0x1F1E6 + u32::from(b - b'A')).unwrap())
            .collect();
        Self {
            code: Some(code.into()),
            name: name.into(),
            flag,
            source: source.into(),
        }
    }

    fn unknown() -> Self {
        Self {
            code: None,
            name: "未识别".into(),
            flag: "🌐".into(),
            source: "unknown".into(),
        }
    }
}

fn flag_code(text: &str) -> Option<(usize, String)> {
    let mut first: Option<(usize, u8)> = None;
    let mut last: Option<(usize, [u8; 2])> = None;
    for (idx, c) in text.char_indices() {
        if ('\u{1F1E6}'..='\u{1F1FF}').contains(&c) {
            let letter = b'A' + (u32::from(c) - 0x1F1E6) as u8;
            if let Some((start, a)) = first.take() {
                last = Some((start, [a, letter]));
            } else {
                first = Some((idx, letter));
            }
        } else {
            first = None;
        }
    }
    last.map(|(pos, pair)| (pos, canonical(std::str::from_utf8(&pair).unwrap()).to_owned()))
}

fn last_token(text: &str) -> Option<(usize, &'static str)> {
    let mut rest = text;
    loop {
        let words = rest.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
        if words.is_empty() {
            return None;
        }
        rest = words.trim_end_matches(|c: char| c.is_ascii_alphanumeric());
        let token = &words[rest.len()..];
        let lower = token.to_ascii_lowercase();
        let tail = &text.as_bytes()[words.len()..];
        let code = match lower.as_str() {
            "at" if tail.get(..2).is_some_and(|s| s.eq_ignore_ascii_case(b"&t"))
                && !tail.get(2).is_some_and(u8::is_ascii_alphanumeric) =>
            {
                Some("US")
            }
            "or" => None,
            "in" | "it" | "is" | "at" | "me" | "to" | "no" | "am" | "do"
                if token.bytes().any(|b| b.is_ascii_lowercase()) =>
            {
                None
            }
            _ => TOKENS.get(&lower).copied(),
        };
        if let Some(code) = code {
            return Some((rest.len(), code));
        }
    }
}

pub fn infer_name_country(
    text: &str,
    custom_keywords: &BTreeMap<String, String>,
) -> Option<String> {
    if !custom_keywords.is_empty() {
        let lower = text.to_lowercase();
        // 先取最右侧匹配的末端；多个关键词在同一处结束时，取最长的词。
        if let Some((_, code)) = custom_keywords
            .iter()
            .filter_map(|(word, code)| {
                lower
                    .rfind(word)
                    .map(|pos| ((pos + word.len(), word.len()), code))
            })
            .max_by_key(|(position, _)| *position)
        {
            return Some(code.clone());
        }
    }
    let mut best: Option<(usize, String)> = last_token(text).map(|(p, c)| (p, c.to_owned()));
    if let Some((pos, code)) = flag_code(text)
        && best.as_ref().is_none_or(|(prev, _)| pos >= *prev)
    {
        best = Some((pos, code));
    }
    if !text.is_ascii() {
        for &(code, name, _, aliases) in REGIONS {
            for word in std::iter::once(name).chain(aliases.split_whitespace()) {
                if let Some(pos) = text.rfind(word)
                    && best.as_ref().is_none_or(|(previous, _)| pos >= *previous)
                {
                    best = Some((pos, code.to_owned()));
                }
            }
        }
    }
    best.map(|(_, code)| code)
}

fn manual(cfg: &CountriesConfig, kind: &str, id: &str) -> Option<CountryTag> {
    cfg.overrides
        .get(&format!("{kind}:{id}"))
        .map(|code| CountryTag::new(code, "manual"))
}

fn named(text: &str, cfg: &CountriesConfig) -> Option<CountryTag> {
    infer_name_country(text, &cfg.custom_keywords).map(|code| CountryTag::new(&code, "name"))
}

fn endpoint(name: &str, host: &str, cfg: &CountriesConfig) -> CountryTag {
    let ip = host.parse().ok().and_then(lookup_ip_country);
    ip.map(|code| CountryTag::new(&code, "geoip"))
        .or_else(|| named(name, cfg))
        .or_else(|| named(host, cfg))
        .unwrap_or_else(CountryTag::unknown)
}

pub fn resolve_node(node: &Node, cfg: &CountriesConfig) -> CountryTag {
    manual(cfg, "node", &node.id).unwrap_or_else(|| endpoint(&node.name, &node.host, cfg))
}

pub fn resolve_external(ext: &External, cfg: &CountriesConfig) -> CountryTag {
    if let Some(tag) = manual(cfg, "external", &ext.id) {
        return tag;
    }
    let proxy = crate::external::mihomo(&ext.url, &ext.name).ok();
    let host = proxy
        .as_ref()
        .and_then(|p| p["server"].as_str())
        .unwrap_or("");
    let host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    endpoint(&ext.name, host, cfg)
}

pub fn resolve_line<'a>(
    mut line: &'a Line,
    doc: &'a Document,
    cfg: &CountriesConfig,
) -> CountryTag {
    let mut visited = BTreeSet::new();
    while visited.len() < 16 && visited.insert(line.id.as_str()) {
        if let Some(tag) = manual(cfg, "line", &line.id) {
            return tag;
        }
        match line
            .proxy_chain()
            .last()
            .map(|target| target.split_once(':'))
        {
            Some(Some(("external", id))) => {
                return doc
                    .externals
                    .iter()
                    .chain(&doc.applied_externals)
                    .find(|e| e.id == id)
                    .map(|e| resolve_external(e, cfg))
                    .unwrap_or_else(CountryTag::unknown);
            }
            Some(Some(("exit_group", id))) => {
                let Some(group) = doc
                    .exit_groups
                    .iter()
                    .chain(&doc.applied_exit_groups)
                    .find(|g| g.id == id)
                else {
                    return CountryTag::unknown();
                };
                let mut common: Option<CountryTag> = None;
                for ext_id in &group.external_ids {
                    let Some(ext) = doc.externals.iter().chain(&doc.applied_externals).find(|e| e.id == *ext_id) else {
                        return CountryTag::unknown();
                    };
                    let tag = resolve_external(ext, cfg);
                    let Some(code) = tag.code.as_deref() else {
                        return CountryTag::unknown();
                    };
                    match &common {
                        None => common = Some(tag),
                        Some(prev) if prev.code.as_deref() == Some(code) => {}
                        Some(_) => return CountryTag::unknown(),
                    }
                }
                return common.unwrap_or_else(CountryTag::unknown);
            }
            Some(Some(("line", id))) => {
                let Some(next) = doc
                    .lines
                    .iter()
                    .chain(&doc.applied_lines)
                    .find(|l| l.id == id)
                else {
                    break;
                };
                line = next;
            }
            Some(_) => break,
            None => {
                let node = line
                    .hops
                    .last()
                    .and_then(|hop| {
                        doc.nodes
                            .iter()
                            .chain(&doc.applied_nodes)
                            .find(|n| n.id == hop.node_id)
                    })
                    .map(|n| resolve_node(n, cfg));
                if let Some(tag) = node.as_ref()
                    && matches!(tag.source.as_str(), "manual" | "geoip")
                {
                    return tag.clone();
                }
                return named(&line.name, cfg)
                    .or_else(|| node.filter(|tag| tag.code.is_some()))
                    .unwrap_or_else(|| endpoint("", &line.access.host, cfg));
            }
        }
    }
    CountryTag::unknown()
}

const HEADER: &str =
    "# 节点与线路出口国家/地区配置（ISO 3166-1 二位代码，如 US, JP, SG, HK, TW, GB, DE, FR, KR）\n";
const TEMPLATE_MAPS: &str = "overrides: {}\ncustom_keywords: {}\n";

fn normalize_code(raw: &str) -> Result<String> {
    ensure!(
        raw.len() == 2 && raw.bytes().all(|b| b.is_ascii_alphabetic()),
        "无效国家/地区代码 {raw:?}，请输入两个 ASCII 字母"
    );
    Ok(canonical(&raw.to_ascii_uppercase()).into())
}

fn validate_target(target: &str) -> Result<()> {
    ensure!(
        matches!(target.split_once(':'), Some(("line" | "external" | "node", id)) if !id.is_empty())
            && !target.contains(|c: char| c.is_whitespace() || c.is_control()),
        "无效目标 {target:?}，须为 line:<id>、external:<id> 或 node:<id>，且不能含空白或控制字符"
    );
    Ok(())
}

fn normalize_keyword(keyword: &str) -> Result<String> {
    let normalized = keyword.trim().to_lowercase();
    ensure!(
        !normalized.is_empty() && normalized.chars().count() <= 80,
        "无效关键词 {keyword:?}，去除首尾空白后须为 1–80 个字符"
    );
    Ok(normalized)
}

// 在 YAML 标量反序列化时校验，让解析器在错误中保留字段路径及行列号。
struct CheckedString(fn(&str) -> Result<String>);

impl<'de> de::DeserializeSeed<'de> for CheckedString {
    type Value = String;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<String, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> de::Visitor<'de> for CheckedString {
    type Value = String;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("字符串")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<String, E> {
        (self.0)(value).map_err(E::custom)
    }
}

struct CountryMap(fn(&str) -> Result<String>);

impl<'de> de::Visitor<'de> for CountryMap {
    type Value = BTreeMap<String, String>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("键到二位国家/地区代码的映射")
    }

    fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut entries = BTreeMap::new();
        while let Some(key) = map.next_key_seed(CheckedString(self.0))? {
            let code = map.next_value_seed(CheckedString(normalize_code))?;
            if entries.contains_key(&key) {
                return Err(de::Error::custom(format!("重复的配置键 {key:?}")));
            }
            entries.insert(key, code);
        }
        Ok(entries)
    }
}

fn read_overrides<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, String>, D::Error> {
    d.deserialize_map(CountryMap(|key| {
        validate_target(key)?;
        Ok(key.to_owned())
    }))
}

fn read_keywords<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, String>, D::Error> {
    d.deserialize_map(CountryMap(normalize_keyword))
}

#[derive(Clone, Default, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CountriesConfig {
    #[serde(deserialize_with = "read_overrides")]
    pub overrides: BTreeMap<String, String>,
    #[serde(deserialize_with = "read_keywords")]
    pub custom_keywords: BTreeMap<String, String>,
}

impl CountriesConfig {
    pub fn set_overrides(&mut self, targets: &[String], country: Option<&str>) -> Result<()> {
        ensure!(
            (1..=500).contains(&targets.len()),
            "一次须指定 1–500 个地区目标"
        );
        let code = country
            .filter(|s| !s.is_empty())
            .map(normalize_code)
            .transpose()?;
        for target in targets {
            validate_target(target)?;
        }
        for target in targets {
            if let Some(code) = &code {
                self.overrides.insert(target.clone(), code.clone());
            } else {
                self.overrides.remove(target);
            }
        }
        Ok(())
    }

    pub fn to_yaml(&self) -> Result<String> {
        Ok(format!("{HEADER}{}", serde_yaml_ng::to_string(self)?))
    }
}

#[derive(Default)]
pub struct CountriesStore {
    config: CountriesConfig,
    content: String,
    etag: String,
    error: Option<String>,
}

impl CountriesStore {
    pub fn config(&self) -> &CountriesConfig {
        &self.config
    }
    pub fn content(&self) -> &str {
        &self.content
    }
    pub fn etag(&self) -> &str {
        &self.etag
    }
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn refresh(&mut self, path: &Path) -> Result<()> {
        let bytes =
            match read_regular(path).with_context(|| format!("读取 {} 失败", path.display()))? {
                Some(bytes) => bytes,
                None => [HEADER, TEMPLATE_MAPS].concat().into_bytes(),
            };
        let etag = hex::encode(Sha256::digest(&bytes));
        if self.etag != etag {
            let parsed = std::str::from_utf8(&bytes)
                .context("countries.yaml 不是有效的 UTF-8")
                .and_then(|text| Ok(serde_yaml_ng::from_str(text)?));
            self.error = match parsed {
                Ok(config) => {
                    self.config = config;
                    None
                }
                Err(err) => Some(format!("{err:#}")),
            };
            // 即使语法损坏，源码编辑器也必须读到当前磁盘内容和对应的 etag。
            self.content = String::from_utf8_lossy(&bytes).into_owned();
            self.etag = etag;
        }
        Ok(())
    }

    pub fn save(&mut self, path: &Path, content: String, config: CountriesConfig) -> Result<()> {
        fs::create_dir_all(path.parent().unwrap())?;
        crate::runtime::atomic_write(path, content.as_bytes())
            .with_context(|| format!("保存 {} 失败", path.display()))?;
        self.etag = hex::encode(Sha256::digest(content.as_bytes()));
        self.content = content;
        self.config = config;
        self.error = None;
        Ok(())
    }
}

fn read_regular(path: &Path) -> Result<Option<Vec<u8>>> {
    let parent = path.parent().unwrap();
    match fs::symlink_metadata(parent) {
        Ok(meta) => ensure!(
            meta.is_dir(),
            "{} 必须是普通目录，不能是符号链接",
            parent.display()
        ),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let mut file = match fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        file.metadata()?.is_file(),
        "{} 必须是普通文件",
        path.display()
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bundled_geoip_covers_both_families_and_closed_ranges() {
        for (ip, code) in [
            ("8.8.8.8", "US"),
            ("::ffff:8.8.8.8", "US"),
            ("1.1.1.1", "AU"),
            ("202.12.27.33", "JP"),
            ("193.0.0.1", "NL"),
            ("223.5.5.5", "CN"),
            ("2001:4860:4860::8888", "US"),
            ("2606:4700:4700::1111", "US"),
            ("2001:67c:2e8::1", "NL"),
            ("2400:3200::1", "CN"),
        ] {
            assert_eq!(
                lookup_ip_country(ip.parse().unwrap()).as_deref(),
                Some(code),
                "{ip}"
            );
        }
        for ip in [
            "10.2.3.4",
            "127.0.0.1",
            "::ffff:192.168.1.2",
            "fd00::1",
            "2001:db8::1",
        ] {
            assert_eq!(lookup_ip_country(ip.parse().unwrap()), None, "{ip}");
        }
        let ranges = Ranges {
            starts: vec![10, 20],
            ends: vec![12, 20],
            codes: vec![*b"US", *b"HK"],
        };
        for (key, expected) in [
            (9, None),
            (10, Some("US")),
            (12, Some("US")),
            (13, None),
            (20, Some("HK")),
            (21, None),
        ] {
            assert_eq!(ranges.lookup(key).as_deref(), expected);
        }
    }

    #[test]
    fn names_match_the_rightmost_exit_with_token_boundaries() {
        let keywords = BTreeMap::new();
        for (name, code) in [
            ("US AT&T", "US"),
            ("at&t", "US"),
            ("blo-us-verizon · TLS + Vision", "US"),
            ("cdt-hk-hkt", "HK"),
            ("sharon-hk-bage-uk · TLS + Vision", "GB"),
            ("sharon-hk-misaka-de · TLS + Vision", "DE"),
            ("sharon-hk-tung-fr · TLS + Vision", "FR"),
            ("aether-nj · TLS + Vision", "US"),
            ("VLESS-cdt-hk-zouter-jp-216", "JP"),
            ("香港-relay-osaka", "JP"),
            ("jp-洛杉矶", "US"),
            ("fra_paris", "FR"),
            ("jp-fra", "DE"),
            ("node-IN-TLS", "IN"),
            ("node-IT", "IT"),
            ("🇺🇸🇺🇰", "GB"),
            ("🇺🇸🇺🇰-Tokyo", "JP"),
            ("🇭🇰 sharon-hk -> bage-uk", "GB"),
        ] {
            assert_eq!(
                infer_name_country(name, &keywords).as_deref(),
                Some(code),
                "{name}"
            );
        }
        for name in [
            "node plus vision line",
            "nodes are online",
            "in it is at or me to no am do",
            "TLS-OR-TCP",
            "business housing canary sharon sunset",
            "VLESS-ws-TCP-SS-TLS-ipv6-cn2-home",
        ] {
            assert_eq!(infer_name_country(name, &keywords), None, "{name}");
        }
        let cfg: CountriesConfig =
            serde_yaml_ng::from_str("custom_keywords: {' MaGic ': lu, exit-magic: uk, 港口: SG}")
                .unwrap();
        for (name, code) in [
            ("🇺🇸-EXIT-MAGIC-jp", "GB"),
            ("magic-港口-jp", "SG"),
            ("港口-magic", "LU"),
        ] {
            assert_eq!(
                infer_name_country(name, &cfg.custom_keywords).as_deref(),
                Some(code)
            );
        }
        assert_eq!(
            CountryTag::new("LU", "manual"),
            CountryTag {
                code: Some("LU".into()),
                name: "LU".into(),
                flag: "🇱🇺".into(),
                source: "manual".into()
            }
        );
    }

    fn line(id: &str, name: &str, chain: &[&str]) -> Line {
        serde_json::from_value(json!({"id":id,"name":name,"kind":"vless",
            "hops":[{"node_id":"entry","port":443,"uuid":"fixture"}],"chain":chain}))
        .unwrap()
    }

    fn entry(host: &str) -> Node {
        serde_json::from_value(json!({"id":"entry","name":"香港","host":host,"token_hash":"fixture",
            "reality":{"target":"","server_name":"","private_key":"","public_key":"","short_id":""}})).unwrap()
    }

    #[test]
    fn chain_follows_only_the_last_reference_and_limits_recursion() {
        let a = line("A", "香港", &["external:uk", "line:B"]);
        let b = line("B", "香港", &["external:jp"]);
        let external = |id: &str, name: &str| External {
            id: id.into(),
            name: name.into(),
            url: "trojan://pass@relay.example:443".into(),
        };
        let mut doc = Document {
            nodes: vec![entry("hk.example")],
            lines: vec![a.clone()],
            applied_lines: vec![b.clone()],
            externals: vec![external("uk", "sharon-hk-bage-uk")],
            applied_externals: vec![external("jp", "东京")],
            ..Default::default()
        };
        let mut cfg = CountriesConfig::default();
        assert_eq!(
            resolve_line(&line("single", "香港", &["external:uk"]), &doc, &cfg),
            CountryTag::new("GB", "name")
        );
        assert_eq!(resolve_line(&a, &doc, &cfg), CountryTag::new("JP", "name"));
        doc.externals.push(external("jp", "SG"));
        assert_eq!(resolve_line(&a, &doc, &cfg), CountryTag::new("SG", "name"));
        cfg.set_overrides(&["external:jp".into()], Some("tw"))
            .unwrap();
        assert_eq!(
            resolve_line(&a, &doc, &cfg),
            CountryTag::new("TW", "manual")
        );
        doc.lines.push(line("B", "香港", &["line:A"]));
        assert_eq!(resolve_line(&a, &doc, &cfg), CountryTag::unknown());
        for missing in ["external:missing", "line:missing", "invalid"] {
            assert_eq!(
                resolve_line(&line("missing", "香港", &[missing]), &doc, &cfg),
                CountryTag::unknown()
            );
        }
        doc.lines = (0..16)
            .map(|i| line(&i.to_string(), "hk", &[&format!("line:{}", i + 1)]))
            .collect();
        doc.lines.push(b);
        doc.lines[15].chain = vec!["external:uk".into()];
        assert_eq!(
            resolve_line(&doc.lines[0], &doc, &cfg),
            CountryTag::new("GB", "name")
        );
        doc.lines[15].chain = vec!["line:B".into()];
        assert_eq!(
            resolve_line(&doc.lines[0], &doc, &cfg),
            CountryTag::unknown()
        );
    }

    #[test]
    fn unchained_exits_prefer_final_node_manual_or_geoip_then_line_name() {
        let mut doc = Document {
            nodes: vec![entry("hk.example")],
            ..Default::default()
        };
        let mut cfg = CountriesConfig::default();
        let mut direct = line("single", "zouter-jp-216", &[]);
        assert_eq!(
            resolve_line(&direct, &doc, &cfg),
            CountryTag::new("JP", "name")
        );
        let mut entrance = entry("8.8.8.8");
        entrance.id = "first".into();
        doc.nodes.push(entrance);
        let mut first_hop = direct.hops[0].clone();
        first_hop.node_id = "first".into();
        direct.hops.insert(0, first_hop);
        assert_eq!(
            resolve_line(&direct, &doc, &cfg),
            CountryTag::new("JP", "name")
        );
        doc.nodes[0].host = "223.5.5.5".into();
        assert_eq!(
            resolve_line(&direct, &doc, &cfg),
            CountryTag::new("CN", "geoip")
        );
        cfg.set_overrides(&["node:entry".into()], Some("UK"))
            .unwrap();
        assert_eq!(
            resolve_line(&direct, &doc, &cfg),
            CountryTag::new("GB", "manual")
        );
        cfg.set_overrides(&["line:single".into()], Some("LU"))
            .unwrap();
        assert_eq!(
            resolve_line(&direct, &doc, &cfg),
            CountryTag::new("LU", "manual")
        );
        direct.name = "node".into();
        direct.access.host = "lax.example".into();
        assert_eq!(
            resolve_line(&direct, &Document::default(), &CountriesConfig::default()),
            CountryTag::new("US", "name")
        );

        let mut ext = External {
            id: "x".into(),
            name: "香港".into(),
            url: "trojan://pass@[2001:4860:4860::8888]:443".into(),
        };
        assert_eq!(resolve_external(&ext, &cfg), CountryTag::new("US", "geoip"));
        ext.name = "node".into();
        ext.url = "trojan://jp@relay-lhr.example:443#hk".into();
        assert_eq!(resolve_external(&ext, &cfg), CountryTag::new("GB", "name"));
    }

    #[test]
    fn invalid_inputs_report_errors_before_mutating_overrides() {
        let mut cfg = CountriesConfig::default();
        for bad in ["line:", "x:a", "line:abc def", " node:x", "external:\u{7f}"] {
            assert!(
                cfg.set_overrides(&["line:good".into(), bad.into()], Some("fr"))
                    .is_err()
            );
            assert!(cfg.overrides.is_empty());
        }
        for code in ["U", "USA", "U1", " us", "法"] {
            assert!(
                cfg.set_overrides(&["line:good".into()], Some(code))
                    .is_err()
            );
        }
        for yaml in [
            "overides: {}",
            "overrides: {wrong: US}",
            "overrides:\n  'node:x': USA",
            "custom_keywords: {' ': UK}",
            "custom_keywords: {West: US, west: GB}",
            &format!("custom_keywords: {{'{}': US}}", "港".repeat(81)),
        ] {
            assert!(
                serde_yaml_ng::from_str::<CountriesConfig>(yaml).is_err(),
                "{yaml}"
            );
        }
        for bad_entry in ["  wrong: JP", "  'node:two': J1"] {
            let yaml = format!("overrides:\n  'line:one': US\n{bad_entry}\n");
            let err = serde_yaml_ng::from_str::<CountriesConfig>(&yaml).unwrap_err();
            assert_eq!(err.location().unwrap().line(), 3, "{err}");
        }
        assert!(cfg.set_overrides(&[], None).is_err());
        assert!(
            cfg.set_overrides(&vec!["node:a".into(); 501], None)
                .is_err()
        );
        cfg.set_overrides(&["line:one".into(), "external:two".into()], Some("uk"))
            .unwrap();
        assert_eq!(cfg.overrides["external:two"], "GB");
        cfg.set_overrides(&["line:one".into()], None).unwrap();
        cfg.set_overrides(&["external:two".into()], Some(""))
            .unwrap();
        assert!(cfg.overrides.is_empty());
    }

    #[test]
    fn store_reads_live_bytes_retains_valid_config_and_refuses_links() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("client-routing");
        let path = parent.join("countries.yaml");
        let mut store = CountriesStore::default();
        store.refresh(&path).unwrap();
        assert!(!parent.exists());
        let template = store.content().to_owned();
        assert!(template.starts_with('#'));
        let yaml = "# my comment\noverrides: {'node:entry': uk}\n";
        store
            .save(&path, yaml.into(), serde_yaml_ng::from_str(yaml).unwrap())
            .unwrap();
        assert!(path.symlink_metadata().unwrap().is_file());
        assert_eq!(fs::read_to_string(&path).unwrap(), yaml);
        let mut restarted = CountriesStore::default();
        restarted.refresh(&path).unwrap();
        assert_eq!(restarted.config(), store.config());
        let invalid = "overrides:\n  'line:no': [";
        fs::write(&path, invalid).unwrap();
        store.refresh(&path).unwrap();
        assert_eq!(store.config().overrides["node:entry"], "GB");
        assert_eq!(store.etag(), hex::encode(Sha256::digest(invalid)));
        assert!(store.error().unwrap().contains("line"));
        assert_eq!(store.content(), invalid);
        fs::remove_file(&path).unwrap();
        store.refresh(&path).unwrap();
        assert!(store.config().overrides.is_empty() && store.error().is_none());
        assert_eq!(store.content(), template);
        let other = dir.path().join("other.yaml");
        fs::write(&other, yaml).unwrap();
        symlink(&other, &path).unwrap();
        assert!(store.refresh(&path).is_err());
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&parent).unwrap();
        symlink(dir.path(), &parent).unwrap();
        assert!(store.refresh(&path).is_err());
    }
}
