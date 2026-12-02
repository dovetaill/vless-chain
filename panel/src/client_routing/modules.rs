use super::{predicate, valid_id, valid_name};
use anyhow::{Context, Result, bail, ensure};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, DeserializeSeed, Visitor},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fmt,
};

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[serde(rename_all = "snake_case")]
pub enum RuleStage {
    Stage1Intranet,
    Stage2DirectKeep,
    Stage3BlockPatch,
    Stage4Ai,
    Stage5Service,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ModulePlatform {
    #[default]
    All,
    DesktopOnly,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
pub struct RoutingModule {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub stage: RuleStage,
    #[serde(default)]
    pub platform: ModulePlatform,
    #[serde(default)]
    pub default_enabled: bool,
    #[serde(default)]
    pub fake_ip_filter: Vec<String>,
    #[serde(default)]
    pub local_proxies: Vec<Value>,
    #[serde(default)]
    pub allow_rules: Vec<String>,
    #[serde(default)]
    pub rules: Vec<String>,
    #[serde(default)]
    pub when_disabled_allow_rules: Vec<String>,
}

#[derive(Default)]
pub struct ModuleRules<'a> {
    pub stages: BTreeMap<RuleStage, Vec<&'a str>>,
    pub fake_ip_filter: Vec<&'a str>,
    pub local_proxies: Vec<&'a Value>,
}

/// Collect the module portion of a profile in administrator-defined order.
/// An explicit empty selection still contributes disabled-module allow rules.
pub fn module_rules<'a>(
    modules: &'a [RoutingModule],
    selected: Option<&HashSet<String>>,
    desktop: bool,
) -> ModuleRules<'a> {
    let mut output = ModuleRules::default();
    let mut keep = Vec::new();
    for module in modules {
        if !desktop
            && (module.platform == ModulePlatform::DesktopOnly
                || module
                    .local_proxies
                    .iter()
                    .any(|p| p.get("interface-name").is_some()))
        {
            continue;
        }
        let enabled = selected.map_or(module.default_enabled, |ids| ids.contains(&module.id));
        if enabled {
            output
                .fake_ip_filter
                .extend(module.fake_ip_filter.iter().map(String::as_str));
            output.local_proxies.extend(&module.local_proxies);
            output
                .stages
                .entry(module.stage)
                .or_default()
                .extend(module.rules.iter().map(String::as_str));
            keep.extend(module.allow_rules.iter().map(String::as_str));
        } else {
            keep.extend(module.when_disabled_allow_rules.iter().map(String::as_str));
        }
    }
    if !keep.is_empty() {
        let direct = output
            .stages
            .entry(RuleStage::Stage2DirectKeep)
            .or_default();
        keep.append(direct);
        *direct = keep;
    }
    output
}

fn local_proxy(value: &Value) -> Result<&str> {
    let proxy = value.as_object().context("本地出站必须是对象")?;
    ensure!(
        proxy.get("type").and_then(Value::as_str) == Some("direct"),
        "本地出站 type 只允许 direct"
    );
    let name = proxy
        .get("name")
        .and_then(Value::as_str)
        .context("本地出站缺少 name")?;
    ensure!(
        valid_name(name)
            && !name.starts_with('$')
            && !matches!(
                name.to_ascii_uppercase().as_str(),
                "DIRECT"
                    | "REJECT"
                    | "REJECT-DROP"
                    | "REJECT-NO-DROP"
                    | "REJECT-TINYGIF"
                    | "PASS"
                    | "PASS-RULE"
                    | "COMPATIBLE"
                    | "GLOBAL"
                    | "DNS"
                    | "NO-RESOLVE"
            ),
        "无效或保留的本地出站名 {name:?}"
    );
    for (key, val) in proxy {
        let valid = match key.as_str() {
            "name" | "type" => true,
            "interface-name" => val
                .as_str()
                .is_some_and(|s| !s.trim().is_empty() && !s.chars().any(char::is_control)),
            "ip-version" => matches!(
                val.as_str(),
                Some("dual" | "ipv4" | "ipv6" | "ipv4-prefer" | "ipv6-prefer")
            ),
            "udp" => val.is_boolean(),
            "routing-mark" => val.as_u64().is_some_and(|n| u32::try_from(n).is_ok()),
            _ => bail!("本地出站不允许字段 {key}"),
        };
        ensure!(valid, "本地出站字段 {key} 的值无效");
    }
    Ok(name)
}

fn validate_rule(line: &str, locals: &HashSet<&str>) -> Result<()> {
    ensure!(!line.chars().any(char::is_control), "规则含控制字符");
    let (kind, rest) = line.split_once(',').context("规则缺少匹配值与目标动作")?;
    let kind = kind.trim();
    ensure!(kind != "MATCH", "模块禁止使用 MATCH");
    let (condition, target) = if matches!(kind, "AND" | "OR" | "NOT" | "DOMAIN-REGEX") {
        let (value, target) = rest.rsplit_once(',').context("缺少目标动作")?;
        (format!("{kind},{value}"), target.trim())
    } else {
        let mut fields = rest.split(',').map(str::trim);
        let value = fields.next().unwrap();
        let target = fields.next().context("缺少目标动作")?;
        let mut condition = format!("{kind},{value}");
        if let Some(option) = fields.next() {
            ensure!(
                option == "no-resolve" && fields.next().is_none(),
                "无效的动作修饰符"
            );
            condition.push_str(",no-resolve");
        }
        (condition, target)
    };
    predicate(&condition, false, 0)?;
    ensure!(
        valid_name(target)
            && !target.eq_ignore_ascii_case("no-resolve")
            && (!target.starts_with('$') || matches!(target, "$PROXY" | "$AI")),
        "目标动作无效：{target:?}"
    );
    // Other names refer to profile policy groups, which are resolved by the template compiler.
    if !locals.contains(target)
        && let Some(name) = locals.iter().find(|name| name.eq_ignore_ascii_case(target))
    {
        bail!("本地出站名称须精确匹配 {name}");
    }
    Ok(())
}

#[derive(Debug)]
struct FieldLocation {
    module: String,
    field: &'static str,
    index: Option<usize>,
}

impl fmt::Display for FieldLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "模块「{}」{}", self.module, self.field)?;
        if let Some(i) = self.index {
            write!(f, " 第 {} 行", i + 1)?;
        }
        Ok(())
    }
}

impl RoutingModule {
    fn at(&self, field: &'static str, index: Option<usize>) -> FieldLocation {
        FieldLocation {
            module: if self.name.trim().is_empty() {
                &self.id
            } else {
                &self.name
            }
            .clone(),
            field,
            index,
        }
    }
}

pub fn validate_module(module: &RoutingModule) -> Result<()> {
    if !valid_id(&module.id) {
        return Err(anyhow::anyhow!("id 必须为 1..64 个小写字母、数字、- 或 _")
            .context(module.at("id", None)));
    }
    if module.name.trim().is_empty() || module.name.chars().count() > 120 {
        return Err(anyhow::anyhow!("name 不能为空或超过 120 字").context(module.at("name", None)));
    }
    let mut locals = HashSet::new();
    for (i, value) in module.local_proxies.iter().enumerate() {
        let at = || module.at("local_proxies", Some(i));
        let proxy = local_proxy(value).with_context(at)?;
        if !locals.insert(proxy) {
            return Err(anyhow::anyhow!("本地出站 {proxy} 重名").context(at()));
        }
    }
    for (field, lines) in [
        ("rules", &module.rules),
        ("allow_rules", &module.allow_rules),
        (
            "when_disabled_allow_rules",
            &module.when_disabled_allow_rules,
        ),
    ] {
        for (i, line) in lines.iter().enumerate() {
            validate_rule(line, &locals)
                .with_context(|| line.clone())
                .with_context(|| module.at(field, Some(i)))?;
        }
    }
    Ok(())
}

// On a syntax error serde supplies the source line. Recover the surrounding
// module label when the editor's document is too incomplete to deserialize.
fn editor_label(source: &str, line: usize) -> String {
    let lines: Vec<_> = source.lines().collect();
    let start_of_module = |s: &&str| s.starts_with("- ") || *s == "-";
    let at = line.saturating_sub(1).min(lines.len().saturating_sub(1));
    let before = &lines[..(at + 1).min(lines.len())];
    let start = before.iter().rposition(start_of_module).unwrap_or(0);
    let end = lines
        .iter()
        .enumerate()
        .skip(at + 1)
        .find(|(_, s)| start_of_module(s))
        .map_or(lines.len(), |(i, _)| i);
    for field in ["name", "id"] {
        for line in &lines[start..end] {
            let s = line
                .trim()
                .trim_start_matches("- ")
                .trim_start_matches('{')
                .trim();
            if let Some((key, value)) = s.split_once(':')
                && key.trim().trim_matches('"') == field
            {
                return value
                    .trim()
                    .trim_end_matches(',')
                    .trim_matches(['\'', '"'])
                    .to_owned();
            }
        }
    }
    "未命名".into()
}

pub fn module_from_json(bytes: &[u8]) -> Result<RoutingModule> {
    serde_json::from_slice(bytes).map_err(|err| {
        let name = serde_json::from_slice::<Value>(bytes)
            .ok()
            .and_then(|v| v["name"].as_str().map(str::to_owned))
            .or_else(|| {
                let text = std::str::from_utf8(bytes).ok()?;
                text.match_indices("\"name\"").find_map(|(i, key)| {
                    let rest = text[i + key.len()..].trim_start().strip_prefix(':')?;
                    String::deserialize(&mut serde_json::Deserializer::from_str(rest)).ok()
                })
            })
            .unwrap_or_else(|| editor_label(&String::from_utf8_lossy(bytes), err.line()));
        anyhow::anyhow!("模块「{name}」JSON 第 {} 行：{err}", err.line())
    })
}

// On a semantic error, ask the YAML deserializer for the mark of precisely
// this field/item. This works with comments, quoted scalars and flow-style YAML.
#[derive(Clone, Copy)]
enum Step {
    Index(usize),
    Key(&'static str),
}
struct YamlLocation<'a>(&'a [Step]);
struct Mark;
impl Visitor<'_> for Mark {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("位置标记")
    }
}
impl<'de> DeserializeSeed<'de> for YamlLocation<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        match self.0.first() {
            Some(Step::Index(_)) => d.deserialize_seq(self),
            Some(Step::Key(_)) => d.deserialize_map(self),
            None => d.deserialize_any(Mark),
        }
    }
}
impl<'de> Visitor<'de> for YamlLocation<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("模块列表或字段")
    }
    fn visit_seq<S: de::SeqAccess<'de>>(self, mut seq: S) -> Result<(), S::Error> {
        let Step::Index(index) = self.0[0] else {
            unreachable!()
        };
        for _ in 0..index {
            seq.next_element::<de::IgnoredAny>()?;
        }
        seq.next_element_seed(YamlLocation(&self.0[1..]))?;
        Ok(())
    }
    fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        let Step::Key(field) = self.0[0] else {
            unreachable!()
        };
        while let Some(key) = map.next_key::<String>()? {
            if key == field {
                return map.next_value_seed(YamlLocation(&self.0[1..]));
            }
            map.next_value::<de::IgnoredAny>()?;
        }
        Ok(())
    }
}

pub fn modules_from_yaml(source: &str) -> Result<Vec<RoutingModule>> {
    let modules = serde_yaml_ng::from_str::<Option<Vec<RoutingModule>>>(source)
        .map_err(|err| {
            let line = err.location().map_or(1, |loc| loc.line());
            anyhow::anyhow!(
                "模块「{}」YAML 第 {line} 行：{err}",
                editor_label(source, line)
            )
        })?
        .context("模块 YAML 第 1 行需要模块列表，清空列表请使用 []")?;
    let mut ids = HashSet::new();
    for (i, module) in modules.iter().enumerate() {
        let result = if ids.insert(&module.id) {
            validate_module(module)
        } else {
            Err(anyhow::anyhow!("id {} 重复", module.id).context(module.at("id", None)))
        };
        if let Err(error) = result {
            if let Some(location) = error.downcast_ref::<FieldLocation>() {
                let mut path = vec![Step::Index(i), Step::Key(location.field)];
                path.extend(location.index.map(Step::Index));
                if let Err(mark) =
                    YamlLocation(&path).deserialize(serde_yaml_ng::Deserializer::from_str(source))
                    && let Some(loc) = mark.location()
                {
                    return Err(error.context(format!("YAML 第 {} 行", loc.line())));
                }
            }
            return Err(error);
        }
    }
    Ok(modules)
}

fn preset(id: &str, name: &str, stage: RuleStage, enabled: bool, rules: &[&str]) -> RoutingModule {
    RoutingModule {
        id: id.into(),
        name: name.into(),
        description: String::new(),
        stage,
        platform: ModulePlatform::All,
        default_enabled: enabled,
        fake_ip_filter: vec![],
        local_proxies: vec![],
        allow_rules: vec![],
        rules: rules.iter().map(|s| (*s).into()).collect(),
        when_disabled_allow_rules: vec![],
    }
}

pub fn presets() -> Vec<RoutingModule> {
    use RuleStage::*;
    let mut office = preset(
        "office-qilu-intranet",
        "🏢 办公内网直连 (齐鲁内网)",
        Stage1Intranet,
        false,
        &[
            "DOMAIN-SUFFIX,qiludev.com,DIRECT",
            "DOMAIN-SUFFIX,codecenter.iqilu.com,DIRECT",
            "IP-CIDR,119.164.0.0/10,DIRECT,no-resolve",
        ],
    );
    office.fake_ip_filter = vec!["+.qiludev.com".into(), "+.iqilu.com".into()];
    let mut wired = preset(
        "desktop-wired-nic",
        "🔌 桌面端有线网卡绑定 (iNode 专线)",
        Stage1Intranet,
        false,
        &[
            "PROCESS-NAME,iNode Client,有线直连",
            "IP-CIDR,119.164.219.28/32,有线直连,no-resolve",
        ],
    );
    wired.platform = ModulePlatform::DesktopOnly;
    wired
        .local_proxies
        .push(json!({"name":"有线直连","type":"direct","interface-name":"以太网","udp":true}));
    let mut privacy = preset(
        "carrier-vivo-privacy-block",
        "🛡️ 运营商 DM 与 vivo 隐私统计阻断",
        Stage3BlockPatch,
        true,
        &[],
    );
    privacy.allow_rules = ["passport.vivo.com.cn", "cloud.vivo.com", "yun.vivo.com.cn"]
        .map(|d| format!("DOMAIN,{d},DIRECT"))
        .into();
    privacy.rules = [
        "dm.wo.com.cn",
        "a.fxltsbl.com",
        "b.fxltsbl.com",
        "auc.fxltsbl.com",
        "vcode-api.vivo.com.cn",
        "vcode-od.vivo.com.cn",
        "vcode-or.vivo.com.cn",
        "vcodevisual.vivo.xyz",
        "vmd.vivo.com.cn",
        "adlog.vivo.com.cn",
        "st-usdk.vivo.com.cn",
        "browserconf.vivo.com.cn",
        "f-up.vivo.com.cn",
    ]
    .map(|d| format!("DOMAIN,{d},REJECT"))
    .into();
    let mut volte = preset(
        "telecom-volte-block",
        "📡 可选阻断：电信终端自注册 (关闭时保活 VoLTE)",
        Stage3BlockPatch,
        false,
        &[
            "DOMAIN,zzhc.vnet.cn,REJECT",
            "DOMAIN,typdm.tydevice.com,REJECT",
        ],
    );
    volte.when_disabled_allow_rules = vec![
        "DOMAIN,zzhc.vnet.cn,DIRECT".into(),
        "DOMAIN,typdm.tydevice.com,DIRECT".into(),
    ];
    let mut download = preset(
        "remote-desktop-downloader-direct",
        "🖥️ 远程桌面与 BT/网盘下载工具直连",
        Stage2DirectKeep,
        true,
        &[
            "DOMAIN,dns.alidns.com,DIRECT",
            "DOMAIN,doh.pub,DIRECT",
            "DOMAIN-SUFFIX,tmall.hk,DIRECT",
            "DOMAIN-SUFFIX,jd.hk,DIRECT",
            "DOMAIN-SUFFIX,xiumi.us,DIRECT",
            "IP-CIDR,157.254.53.77/32,DIRECT,no-resolve",
        ],
    );
    download.rules.extend(
        [
            "rustdesk.exe",
            "aria2c.exe",
            "fdm.exe",
            "Folx.exe",
            "NetTransport.exe",
            "Thunder.exe",
            "Transmission.exe",
            "uTorrent.exe",
            "WebTorrent.exe",
            "WebTorrent Helper.exe",
            "qbittorrent.exe",
            "DownloadService.exe",
            "Weiyun.exe",
            "baidunetdisk.exe",
        ]
        .map(|p| format!("PROCESS-NAME,{p},DIRECT")),
    );
    let overseas = preset(
        "overseas-ai-custom-supplement",
        "✨ 海外 AI 与云服务特例补丁",
        Stage3BlockPatch,
        true,
        &[
            "DOMAIN-SUFFIX,trae-api-sg.mchost.guru,$PROXY",
            "DOMAIN-SUFFIX,auth.meta.com,$PROXY",
            "DOMAIN-SUFFIX,cloudflare.com,$PROXY",
            "DOMAIN-SUFFIX,copilot.cloud.microsoft,$PROXY",
            "DOMAIN-SUFFIX,ai.azure.com,$PROXY",
        ],
    );
    vec![office, wired, privacy, volte, download, overseas]
}

pub fn reset_presets(modules: &mut Vec<RoutingModule>) {
    for preset in presets() {
        if let Some(slot) = modules.iter_mut().find(|m| m.id == preset.id) {
            *slot = preset;
        } else {
            modules.push(preset);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_selection_places_keep_rules_first_and_limits_wired_proxies_to_desktop() {
        use RuleStage::*;
        let mut items = presets();
        items.swap(2, 4); // Direct rules also precede the privacy module in storage order.
        let standard = module_rules(&items, None, false);
        let keep = &standard.stages[&Stage2DirectKeep];
        let vivo = keep
            .iter()
            .position(|s| *s == "DOMAIN,passport.vivo.com.cn,DIRECT")
            .unwrap();
        let download = keep
            .iter()
            .position(|s| *s == "DOMAIN,dns.alidns.com,DIRECT")
            .unwrap();
        assert!(vivo < download);
        let all = items.iter().map(|m| m.id.clone()).collect();
        let desktop = module_rules(&items, Some(&all), true);
        assert_eq!(desktop.local_proxies[0]["name"], "有线直连");
        assert!(desktop.stages[&Stage1Intranet].contains(&"PROCESS-NAME,iNode Client,有线直连"));
        assert!(desktop.fake_ip_filter.contains(&"+.qiludev.com"));
        let mobile = module_rules(&items, Some(&all), false);
        assert!(mobile.local_proxies.is_empty());
        assert!(
            !mobile.stages[&Stage1Intranet]
                .iter()
                .any(|s| s.contains("有线直连"))
        );
        for (result, expected) in [(&standard, "DIRECT"), (&desktop, "REJECT")] {
            let first = result
                .stages
                .values()
                .flatten()
                .copied()
                .chain(["DOMAIN,zzhc.vnet.cn,REJECT"])
                .find_map(|s| s.strip_prefix("DOMAIN,zzhc.vnet.cn,"))
                .unwrap();
            assert_eq!(first, expected);
        }
    }

    #[test]
    fn presets_validate_and_yaml_preserves_order_fields_and_disabled_exceptions() {
        let mut items = presets();
        assert_eq!(items.len(), 6);
        for m in &items {
            validate_module(m).unwrap();
        }
        assert_eq!(items[1].platform, ModulePlatform::DesktopOnly);
        assert!(
            items[2]
                .allow_rules
                .iter()
                .all(|line| line.ends_with(",DIRECT"))
        );
        assert_eq!(
            items[3].when_disabled_allow_rules[0],
            "DOMAIN,zzhc.vnet.cn,DIRECT"
        );
        assert_eq!(items[3].rules[0], "DOMAIN,zzhc.vnet.cn,REJECT");
        items.reverse();
        items[0].name = "自定义 YAML #1".into();
        items[0].default_enabled = false;
        let yaml = serde_yaml_ng::to_string(&items).unwrap();
        assert_eq!(modules_from_yaml(&yaml).unwrap(), items);
        let mut custom = items[0].clone();
        custom.id = "mine".into();
        items[1] = custom.clone();
        reset_presets(&mut items);
        assert_eq!(items.len(), 7);
        assert_eq!(items[1], custom);
        reset_presets(&mut items);
        assert_eq!(items.len(), 7);
        for preset in presets() {
            assert!(items.contains(&preset));
        }
    }

    #[test]
    fn rules_require_an_action_and_validate_nested_predicates_and_all_three_sections() {
        let mut m = presets().remove(1);
        m.rules.extend(
            [
                "AND,((DST-PORT,443),(NETWORK,udp)),REJECT",
                "OR,((DOMAIN-SUFFIX,one.test),(NOT,((PROCESS-NAME,client)))),自选策略组",
                "DOMAIN-REGEX,^a[0-9]{1,3}\\.com$,$AI",
                "UID,1000/2000-3000,REJECT-DROP",
            ]
            .map(str::to_owned),
        );
        validate_module(&m).unwrap();
        for invalid in [
            "MATCH,DIRECT",
            "DOMAIN-SUFFIX,example.com",
            "DOMAIN,example.com,",
            "UNKNOWN,example.com,DIRECT",
            "DOMAIN,example.com,$UNDEFINED",
            "DOMAIN,example.com,DIRECT,no-resolve",
            "IP-CIDR,10.0.0.0/8,no-resolve",
            "IP-CIDR,10.0.0.0/8,no-resolve,DIRECT",
            "DOMAIN-REGEX,^a{1,3}$",
            "DOMAIN-REGEX,*,DIRECT",
            "DOMAIN-REGEX,foo{3,2},DIRECT",
            "AND,((DST-PORT,65536),(NETWORK,udp)),DIRECT",
            "NOT,((MATCH,DIRECT)),DIRECT",
            "AND,((DST-PORT,443),(NETWORK,udp))",
            "AND,((DST-PORT,443),(NETWORK,udp),DIRECT",
        ] {
            m.when_disabled_allow_rules = vec!["DOMAIN,a.test,DIRECT".into(), invalid.into()];
            let err = format!("{:#}", validate_module(&m).unwrap_err());
            assert!(
                err.contains(&m.name) && err.contains("when_disabled_allow_rules 第 2 行"),
                "{invalid}: {err}"
            );
        }
        m.when_disabled_allow_rules.clear();
        m.allow_rules = vec!["MATCH,REJECT".into()];
        assert!(format!("{:#}", validate_module(&m).unwrap_err()).contains("allow_rules 第 1 行"));
    }

    #[test]
    fn invalid_proxies_schema_and_yaml_errors_identify_the_module() {
        let mut m = presets().remove(1);
        m.local_proxies = vec![
            json!({"name":"Wire","type":"direct"}),
            json!({"name":"wire","type":"direct"}),
        ];
        m.rules = vec![
            "PROCESS-NAME,client,wire".into(),
            "PROCESS-NAME,helper,Wire".into(),
        ];
        validate_module(&m).unwrap();
        m.rules[0] = "PROCESS-NAME,client,WIRE".into();
        assert!(format!("{:#}", validate_module(&m).unwrap_err()).contains("精确匹配"));
        for proxy in [
            json!(null),
            json!({"name":"wire","type":"trojan"}),
            json!({"name":"GLOBAL","type":"direct"}),
            json!({"name":"wire","type":"direct","server":"example.com"}),
            json!({"name":"wire","type":"direct","udp":"yes"}),
            json!({"name":"wire","type":"direct","routing-mark":-1}),
            json!({"name":"wire","type":"direct","ip-version":[]}),
        ] {
            m.local_proxies = vec![proxy];
            let err = format!("{:#}", validate_module(&m).unwrap_err());
            assert!(err.contains(&m.name) && err.contains("local_proxies 第 1 行"));
        }
        let source = "- id: bad\n  name: 测试模块\n  stage: stage4_ai\n  rules: [\n";
        let error = modules_from_yaml(source).unwrap_err().to_string();
        assert!(
            error.contains("测试模块") && error.contains("行"),
            "{error}"
        );
        let source =
            "- id: bad\n  name: 测试模块\n  stage: stage4_ai\n  rules: [\"MATCH,DIRECT\"]\n";
        let error = format!("{:#}", modules_from_yaml(source).unwrap_err());
        assert!(
            error.contains("MATCH") && error.contains("YAML 第 4 行"),
            "{error}"
        );
        assert!(modules_from_yaml("# empty editor buffer").is_err());
        assert!(modules_from_yaml("[]").unwrap().is_empty());
        let err =
            module_from_json(br#"{"name":"example","id":"one","stage":"unknown"}"#).unwrap_err();
        assert!(err.to_string().contains("example") && err.to_string().contains("第 1 行"));
    }
}
