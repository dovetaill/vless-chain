pub mod compiler;
pub mod country {
    include!("country.rs");

    // Profile editors also need labels for regions before any nodes are selected.
    fn display_tag(code: &str) -> CountryTag {
        normalize_code(code).map_or_else(|_| CountryTag::unknown(), |c| CountryTag::new(&c, "name"))
    }

    pub fn country_name(code: &str) -> String { display_tag(code).name }
    pub fn country_flag(code: &str) -> String { display_tag(code).flag }
}
pub mod modules;
pub mod sync;

use anyhow::{Context, Result, bail, ensure};

pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
}

fn rule_label_valid(label: &str, allow_wildcard: bool) -> bool {
    if allow_wildcard && label == "*" {
        return true;
    }
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn valid_domain_ext(value: &str, allow_wildcard: bool) -> bool {
    if !value.is_ascii() {
        return value.bytes().all(|c| {
            !c.is_ascii()
                || c.is_ascii_alphanumeric()
                || matches!(c, b'.' | b'-' | b'_')
                || (allow_wildcard && c == b'*')
        }) && value
            .split('.')
            .filter(|l| !(allow_wildcard && *l == "*"))
            .all(|l| {
                if l.is_ascii() {
                    rule_label_valid(l, false)
                } else {
                    matches!(url::Host::parse(l), Ok(url::Host::Domain(ascii)) if rule_label_valid(&ascii, false))
                }
            });
    }
    !value.is_empty()
        && value.len() <= 253
        && value
            .split('.')
            .all(|l| rule_label_valid(l, allow_wildcard))
        && !value
            .rsplit('.')
            .next()
            .unwrap()
            .bytes()
            .all(|c| c.is_ascii_digit())
}

fn valid_domain(value: &str) -> bool {
    valid_domain_ext(value, false)
}

fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value == value.trim()
        && !value.contains(',')
        && !value.chars().any(char::is_control)
}

fn valid_ranges(value: &str, max: u32) -> bool {
    value.split('/').all(|range| {
        let (low, high) = range.split_once('-').unwrap_or((range, range));
        matches!((low.parse::<u32>(), high.parse::<u32>()), (Ok(a), Ok(b)) if a <= b && b <= max)
    })
}

// Extract siblings without splitting commas inside a nested logical predicate.
fn operands(mut text: &str) -> Result<Vec<&str>> {
    let mut parts = Vec::new();
    loop {
        text = text
            .trim()
            .strip_prefix('(')
            .context("逻辑子规则需要括号")?;
        let mut depth = 0;
        let end = text
            .char_indices()
            .find_map(|(i, c)| {
                match c {
                    '(' => depth += 1,
                    ')' if depth == 0 => return Some(i),
                    ')' => depth -= 1,
                    _ => {}
                }
                None
            })
            .context("逻辑规则缺少右括号")?;
        parts.push(text[..end].trim());
        let rest = text[end + 1..].trim();
        if rest.is_empty() {
            return Ok(parts);
        }
        text = rest.strip_prefix(',').context("逻辑子规则之间需要逗号")?;
    }
}

// Keep regexp2 expressions intact, including escapes, groups and {min,max}.
fn regex_payload(value: &str) -> Result<()> {
    let mut chars = value.char_indices().peekable();
    let (mut groups, mut class, mut atom) = (0u32, false, false);
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next().context("正则转义不完整")?;
                atom = true;
            }
            ']' if class => class = false,
            _ if class => {}
            '[' => {
                class = true;
                atom = true;
            }
            '(' => {
                groups += 1;
                chars.next_if(|&(_, c)| c == '?');
                atom = false;
            }
            ')' => {
                groups = groups.checked_sub(1).context("正则表达式右括号多余")?;
                atom = true;
            }
            '^' | '$' | '|' => atom = false,
            '*' | '+' | '?' => {
                ensure!(atom, "正则量词缺少匹配项");
                chars.next_if(|&(_, c)| c == '?');
                atom = false;
            }
            '{' if chars.peek().is_some_and(|(_, c)| c.is_ascii_digit()) => {
                let (end, _) = chars
                    .by_ref()
                    .find(|&(_, c)| c == '}')
                    .context("正则重复次数缺少右花括号")?;
                let bounds = &value[i + 1..end];
                let (min, max) = bounds.split_once(',').unwrap_or((bounds, bounds));
                let min: u32 = min.parse().context("正则重复次数无效")?;
                ensure!(
                    atom && (max.is_empty() || max.parse::<u32>().is_ok_and(|n| min <= n)),
                    "正则重复区间无效"
                );
                chars.next_if(|&(_, c)| c == '?');
                atom = false;
            }
            ',' if groups == 0 => bail!("正则谓词含多余目标或未转义的逗号"),
            _ => atom = true,
        }
    }
    ensure!(groups == 0 && !class, "正则表达式括号未闭合");
    Ok(())
}

/// Validate a target-free predicate. Only upstream providers are rewritten.
fn predicate(line: &str, upstream: bool, depth: usize) -> Result<String> {
    ensure!(depth < 64, "逻辑规则嵌套过深");
    ensure!(!line.chars().any(char::is_control), "规则含控制字符");
    let (kind, value) = line.split_once(',').context("规则缺少匹配值")?;
    let (kind, value) = (kind.trim(), value.trim());
    ensure!(!value.is_empty(), "{kind} 匹配值为空");
    match kind {
        "MATCH" => bail!("禁止在模块或规则集中使用 MATCH"),
        "AND" | "OR" | "NOT" => {
            let mut parts = operands(value)?;
            if parts.len() == 1 && parts[0].starts_with('(') {
                parts = operands(parts[0])?;
            } else {
                ensure!(upstream, "模块逻辑规则需要 ((子规则),...)");
            }
            ensure!(
                if kind == "NOT" {
                    parts.len() == 1
                } else {
                    parts.len() >= 2
                },
                "{kind} 子规则数量错误"
            );
            let children = parts
                .into_iter()
                .map(|p| predicate(p, upstream, depth + 1).map(|p| format!("({p})")))
                .collect::<Result<Vec<_>>>()?;
            return Ok(format!("{kind},({})", children.join(",")));
        }
        "DOMAIN-REGEX" => {
            regex_payload(value)?;
            return Ok(format!("{kind},{value}"));
        }
        _ => {}
    }
    let ip = matches!(kind, "IP-CIDR" | "IP-CIDR6" | "SRC-IP-CIDR" | "IP-ASN");
    let mut fields = value.split(',').map(str::trim);
    let operand = fields.next().unwrap();
    let modifier = fields.next();
    ensure!(
        fields.next().is_none()
            && (modifier.is_none() || ((ip || kind == "GEOIP") && modifier == Some("no-resolve"))),
        "{kind} 的谓词含多余目标或无效修饰符"
    );
    let valid = match kind {
        "DOMAIN" | "DOMAIN-SUFFIX" => valid_domain(operand),
        "DOMAIN-WILDCARD" => valid_domain_ext(operand, true),
        "IP-CIDR" | "IP-CIDR6" | "SRC-IP-CIDR" => operand.parse::<ipnet::IpNet>().is_ok(),
        "IP-ASN" => operand.parse::<u32>().is_ok(),
        "DST-PORT" | "SRC-PORT" => valid_ranges(operand, u16::MAX.into()),
        "UID" => valid_ranges(operand, u32::MAX),
        "NETWORK" => operand.eq_ignore_ascii_case("tcp") || operand.eq_ignore_ascii_case("udp"),
        "DOMAIN-KEYWORD" | "GEOIP" | "GEOSITE" => {
            !operand.is_empty() && !operand.contains(char::is_whitespace)
        }
        "PROCESS-NAME" | "PROCESS-PATH" => !operand.is_empty(),
        _ => bail!("未知规则前缀 {kind}"),
    };
    ensure!(valid, "{kind} 匹配值无效：{operand}");
    let suffix = if modifier.is_some() || upstream && ip {
        ",no-resolve"
    } else {
        ""
    };
    Ok(format!("{kind},{operand}{suffix}"))
}
