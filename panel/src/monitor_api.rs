use super::*;
use chain_panel::management::{Channels, Policy};

pub fn routes(router: Router<App>) -> Router<App> {
    router
        .route("/api/monitoring", get(view).post(save))
        .route("/api/monitoring/test", post(test))
}
async fn view(State(app): State<App>) -> Json<Value> {
    let s = app.store.lock().unwrap();
    let m = &s.doc.monitoring;
    let mut channels = m.channels.clone();
    let telegram_set = !channels.telegram_token.is_empty();
    let password_set = !channels.smtp_password.is_empty();
    let webhook_set = !channels.webhook_url.is_empty();
    channels.telegram_token.clear();
    channels.smtp_password.clear();
    channels.webhook_url.clear();
    Json(
        json!({"local":m.local,"effective":m.policy(),"override":m.override_policy,
        "controller":s.doc.fleet.controller_name,"channels":channels,"telegram_set":telegram_set,"password_set":password_set,"webhook_set":webhook_set,
        "conditions":m.conditions,"checks":m.checks,"notices":m.notices.iter().rev().take(100).collect::<Vec<_>>()}),
    )
}
#[derive(Deserialize)]
struct Settings {
    local: Policy,
    channels: Channels,
    #[serde(default)]
    clear_telegram: bool,
    #[serde(default)]
    clear_password: bool,
    #[serde(default)]
    clear_webhook: bool,
}
async fn save(State(app): State<App>, Json(mut input): Json<Settings>) -> ApiResult<Json<Value>> {
    input.local.validate()?;
    edit(&app, |d| {
        if input.channels.telegram_token.is_empty() && !input.clear_telegram {
            input.channels.telegram_token = d.monitoring.channels.telegram_token.clone();
        }
        if input.channels.smtp_password.is_empty() && !input.clear_password {
            input.channels.smtp_password = d.monitoring.channels.smtp_password.clone();
        }
        if input.channels.webhook_url.is_empty() && !input.clear_webhook {
            input.channels.webhook_url = d.monitoring.channels.webhook_url.clone();
        }
        input.channels.validate()?;
        if d.monitoring.channels.webhook_url.is_empty() && !input.channels.webhook_url.is_empty() {
            for notice in &mut d.monitoring.notices {
                notice.webhook_done = true;
            }
        }
        d.monitoring.local = input.local;
        d.monitoring.channels = input.channels;
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
async fn test(State(app): State<App>) -> ApiResult<Json<Value>> {
    edit(&app, |d| {
        ensure!(
            d.fleet.controller_hash.is_empty(),
            "已接入总控，请在总控测试通知"
        );
        ensure!(
            !d.monitoring.channels.telegram_token.is_empty()
                || !d.monitoring.channels.smtp_host.is_empty()
                || !d.monitoring.channels.webhook_url.is_empty(),
            "请先配置通知渠道"
        );
        d.monitoring.notice("Chain Panel 测试通知".into(), now());
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
fn observe(
    doc: &mut Document,
    key: String,
    failed: bool,
    message: String,
    policy: &Policy,
    immediate: bool,
) {
    if let Some(message) = doc.monitoring.conditions.entry(key).or_default().observe(
        failed,
        message,
        now(),
        policy,
        immediate,
    ) {
        doc.monitoring.notice(message, now());
    }
}
fn local_conditions(doc: &mut Document, policy: &Policy) {
    let at = now();
    for n in doc.nodes.clone() {
        let offline = at.saturating_sub(n.seen) >= policy.offline;
        observe(
            doc,
            format!("agent:{}", n.id),
            offline,
            format!("{}：Agent 连接", n.name),
            policy,
            true,
        );
        if offline {
            continue;
        }
        let idle = n.report.applied
            && n.desired.as_ref().is_none_or(|d| d.revision.is_empty())
            && n.report.revision.is_empty()
            && doc.lines.is_empty()
            && doc.legacy_configs.is_empty();
        observe(
            doc,
            format!("runtime:{}", n.id),
            (!n.report.running && !idle) || !n.report.error.is_empty(),
            format!("{}：代理运行组件，请查看节点应用结果", n.name),
            policy,
            true,
        );
        let system = &n.report.system;
        for (field, title) in [("traffic_error", "流量账本"), ("traffic_sync_error", "流量快照同步")] {
            if let Some(detail) = system.get(field) {
                let reason = detail.as_str().unwrap_or_default();
                observe(doc, format!("{field}:{}", n.id), !reason.is_empty(), format!("{}：{title} {reason}", n.name), policy, false);
            }
        }
        if let Some(count) = system["listener_error_count"].as_u64() {
            let detail = system["listener_errors"].as_object().and_then(|errors| errors.iter().next())
                .map(|(endpoint, error)| format!(" {endpoint} {}", error.as_str().unwrap_or_default())).unwrap_or_default();
            observe(doc, format!("listeners:{}", n.id), count > 0, format!("{}：{count} 个监听异常{detail}", n.name), policy, false);
        }
        let clock = &n.report.system["clock"];
        let sample = clock["checked_at"].as_u64().unwrap_or(0);
        let key = format!("clock:{}", n.id);
        let previous = doc.monitoring.checks.get(&key).and_then(|v| v["checked_at"].as_u64()).unwrap_or(0);
        if sample != 0 && sample != previous {
            doc.monitoring.checks.insert(key.clone(), json!({"checked_at":sample,"ok":clock["verified"] == true && clock["offset_seconds"].as_i64().is_some_and(|v| v.abs() <= 60),"detail":clock["detail"]}));
            let mut clock_policy = policy.clone(); clock_policy.failures = 3;
            if clock["verified"] == true {
                if let Some(offset) = clock["offset_seconds"].as_i64() {
                    observe(doc, key, offset.unsigned_abs() > 60, format!("{}：系统时钟偏差 {} 秒，请启用时间同步", n.name, offset), &clock_policy, false);
                }
            } else if let Some(condition) = doc.monitoring.conditions.get_mut(&key) {
                condition.bad = 0; condition.good = 0;
            }
            if let Some(enabled) = clock["ntp_enabled"].as_bool() {
                // An explicit enabled state needs no repeated recovery samples.
                observe(doc, format!("ntp:{}", n.id), !enabled, format!("{}：自动时间同步未启用", n.name), &clock_policy, enabled);
            }
        }
        let cert = &n.report.system["certificate"];
        if cert["ok"].is_boolean() {
            observe(
                doc,
                format!("cert:{}", n.id),
                cert["ok"] == false,
                format!("{}：证书续期", n.name),
                policy,
                true,
            );
        }
        if let Some(certs) = n.report.system["certificate_expiry"].as_array() {
            for cert in certs {
                let expiry = cert["expires_at"].as_u64().unwrap_or(0);
                if expiry == 0 {
                    continue;
                }
                for days in &policy.expiry_days {
                    if expiry.saturating_sub(at) <= u64::from(*days) * 86400 {
                        doc.monitoring.milestone(
                            format!("cert:{}:{}:{expiry}:{days}", n.id, cert["name"]),
                            format!(
                                "{}：证书 {} 距离到期不超过 {days} 天",
                                n.name,
                                cert["name"].as_str().unwrap_or("")
                            ),
                            at,
                        );
                    }
                }
            }
        }
    }
    let leases = doc.lines.iter().map(|l| (l.id.clone(), &l.name))
        .chain(doc.customer_plans.iter().map(|p| (p.key(), &p.name)));
    for (key, name) in leases {
        let Some(rental) = doc.rentals.get(&key) else { continue };
        let expiry = rental.expires_at;
        if expiry == 0 || at.saturating_sub(expiry) > 7 * 86400 { continue; }
        for days in &policy.expiry_days {
            if expiry.saturating_sub(at) <= u64::from(*days) * 86400 {
                doc.monitoring.milestone(format!("expiry:{key}:{expiry}:{days}"),
                    format!("{name}：租期到期提醒（{days} 天档）"), at);
            }
        }
    }
    let quota = |monitoring: &mut chain_panel::management::Monitoring, key: String, name: &str, used: u64, limit: f64| {
        let ratio = used as f64 / (limit * 1073741824.0) * 100.0;
        for threshold in &policy.quota {
            if ratio >= f64::from(*threshold) {
                monitoring.milestone(format!("quota:{key}:{threshold}"),
                    format!("{name}：流量已达到 {threshold}%（当前 {ratio:.1}%）"), at);
            }
        }
    };
    for line in &doc.lines {
        if let (Some(t), Some(limit)) = (
            chain_panel::rental::safe_traffic(
                chain_panel::plans::lease(doc, &line.id),
                &line.limits,
                chain_panel::rental::traffic(doc, line),
                at,
            ),
            line.limits.monthly_gib,
        ) {
            quota(&mut doc.monitoring, format!("{}:{}:{}", line.id, t.epoch, t.cycle_start), &line.name, t.used(), limit);
        }
    }
    for plan in &doc.customer_plans {
        let key = plan.key();
        if let Some(ledger) = doc.customer_ledgers.get(&key)
            && let Some(rental) = doc.rentals.get(&key)
            && ledger.cycle == chain_panel::rental::cycle(rental.started_at, at).0
        {
            let used = ledger.allocations.values().fold(0u64, |sum, a| sum.saturating_add(a.used));
            quota(&mut doc.monitoring, format!("{key}:{}", ledger.cycle), &plan.name, used, plan.monthly_gib);
        }
    }
}

fn prune_probe_conditions(doc: &mut Document) {
    let obsolete: Vec<_> = doc.monitoring.conditions.keys().filter(|key| {
        let Some((source, id)) = key.strip_prefix("probe:").and_then(|key| key.split_once(':')) else { return false; };
        if source == "local" {
            !doc.applied_lines.iter().any(|line| line.id == id
                && matches!(chain_panel::rental::status(doc, line, now()), "active" | "offline"))
        } else {
            match doc.fleet.remotes.iter().find(|r| r.id == source) {
                None => true,
                Some(remote) if remote.error.is_empty() => remote.snapshot["lines"].as_array().is_some_and(|lines|
                    !lines.iter().any(|line| line["id"] == id && matches!(line["rental_status"].as_str(), Some("active" | "offline")))),
                _ => false,
            }
        }
    }).cloned().collect();
    for key in obsolete {
        doc.monitoring.conditions.remove(&key);
        doc.monitoring.checks.remove(&key);
    }
}

fn record_probe(doc: &mut Document, key: String, name: &str, line: &Line, p: &Policy, local: bool, result: Value) {
    if doc.monitoring.checks.get(&key).is_some_and(|previous| previous["checked_at"].as_u64() > result["checked_at"].as_u64()) {
        return;
    }
    let failed = result["ok"] == false;
    let summary: String = result["detail"].as_str().unwrap_or("").lines().take(2).collect::<Vec<_>>().join("；").chars().take(600).collect();
    doc.monitoring.checks.insert(key.clone(), result);
    observe(doc, key, failed, format!("{name} / {}：{}检测{}。{summary}", line.name,
        if local { "本机发起的连接" } else { "总控发起的连接" }, if failed { "未通过" } else { "通过" }), p, false);
}

pub fn record_manual_probe(doc: &mut Document, line: &Line, request: &ProbeRequest, result: Value) {
    let policy = doc.monitoring.policy().clone();
    let key = format!("probe:local:{}", line.id);
    // A TCP-only check or a different destination cannot resolve the monitored HTTP failure.
    if (!policy.enabled && !doc.monitoring.conditions.contains_key(&key))
        || request.mode != "http" || request.url != policy.url || doc.busy()
        || !doc.applied_lines.iter().any(|current| current.id == line.id
            && chain_panel::rental::status(doc, current, now()) == "active"
            && current == line) {
        return;
    }
    record_probe(doc, key, "本机", line, &policy, true, result);
}

async fn notify(app: &App) -> Result<()> {
    let pending = {
        let s = app.store.lock().unwrap();
        if !s.doc.fleet.controller_hash.is_empty() {
            return Ok(());
        }
        let channels = s.doc.monitoring.channels.clone();
        s.doc
            .monitoring
            .notices
            .iter()
            .find(|n| {
                n.retry_at <= now()
                    && ((!n.telegram_done && !channels.telegram_token.is_empty())
                        || (!n.mail_done && !channels.smtp_host.is_empty())
                        || (!n.webhook_done && !channels.webhook_url.is_empty()))
            })
            .map(|n| (n.clone(), channels))
    };
    let Some((mut notice, channels)) = pending else {
        return Ok(());
    };
    let mut failures = vec![];
    if !notice.telegram_done && !channels.telegram_token.is_empty() {
        match chain_panel::notifications::telegram(&channels, &notice.message).await {
            Ok(()) => notice.telegram_done = true,
            Err(e) => failures.push(e.to_string()),
        }
    }
    if !notice.webhook_done && !channels.webhook_url.is_empty() {
        match chain_panel::notifications::webhook(&channels, &notice.message).await {
            Ok(()) => notice.webhook_done = true,
            Err(e) => failures.push(e.to_string()),
        }
    }
    if !notice.mail_done && !channels.smtp_host.is_empty() {
        let secret = channels.smtp_password.clone();
        let channels = channels.clone();
        let message = notice.message.clone();
        match tokio::task::spawn_blocking(move || {
            chain_panel::notifications::email(&channels, &message)
        })
        .await?
        {
            Ok(()) => notice.mail_done = true,
            Err(e) => {
                let raw = format!("{e:#}");
                let masked = if secret.is_empty() {
                    raw
                } else {
                    raw.replace(&secret, "[已隐藏]")
                };
                failures.push(format!(
                    "邮件发送失败：{}",
                    chain_panel::diagnostics::redact(&masked)
                ));
            }
        }
    }
    notice.attempts += 1;
    notice.retry_at = now() + (30 * 2_u64.pow(notice.attempts.min(7))).min(3600);
    notice.error = failures.join("；");
    let mut s = app.store.lock().unwrap();
    if let Some(existing) = s
        .doc
        .monitoring
        .notices
        .iter_mut()
        .find(|n| n.id == notice.id)
    {
        existing.telegram_done |= notice.telegram_done;
        existing.mail_done |= notice.mail_done;
        existing.webhook_done |= notice.webhook_done;
        existing.attempts = notice.attempts;
        existing.retry_at = notice.retry_at;
        existing.error = notice.error;
    }
    s.save()?;
    Ok(())
}

pub(super) async fn poll_remote(
    app: &App,
    remote: chain_panel::management::Remote,
    fetch_document: bool,
) -> Result<Option<Document>> {
    let result = fleet_api::request(&remote, "GET", "/api/federation/state", None).await;
    let policy = app.store.lock().unwrap().doc.fleet.policy.clone();
    let mut policy_error = String::new();
    if result.is_ok() {
        // Avoid an unnecessary disk write on the remote when its policy is already current.
        if result.as_ref().unwrap()["monitoring"]["override"] != json!(policy) {
            if let Err(error) = fleet_api::request(
                &remote,
                "POST",
                "/api/federation/policy",
                Some(json!(policy)),
            )
            .await {
                policy_error = format!("{error:#}");
            }
        }
    }
    let document = if fetch_document
        && result
            .as_ref()
            .is_ok_and(|v| v["monitoring"]["effective"]["enabled"] == true)
    {
        match fleet_api::request(&remote, "GET", "/api/federation/document", None)
            .await
            .and_then(|v| serde_json::from_value::<Document>(v).context("解析远端探测配置失败"))
        {
            Ok(doc) => Some(doc),
            Err(error) => {
                let detail = format!("拉取探测配置失败：{error:#}");
                eprintln!("{}：{detail}", remote.name);
                if policy_error.is_empty() {
                    policy_error = detail;
                } else {
                    policy_error = format!("{policy_error}；{detail}");
                }
                None
            }
        }
    } else {
        None
    };
    let mut s = app.store.lock().unwrap();
    let Some(index) = s.doc.fleet.remotes.iter().position(|r| r.id == remote.id) else {
        return Ok(None);
    };
    let p = s
        .doc
        .fleet
        .policy
        .clone()
        .unwrap_or_else(|| s.doc.monitoring.policy());
    match result {
        Ok(value) => {
            if let Some(notices) = value["monitoring"]["notices"].as_array() {
                for notice in notices.iter().rev() {
                    s.doc.monitoring.milestone(
                        format!("remote:{}:{}", remote.id, notice["id"]),
                        format!(
                            "{}：{}",
                            remote.name,
                            notice["message"].as_str().unwrap_or("告警")
                        ),
                        now(),
                    );
                }
            }
            s.doc.fleet.remotes[index].snapshot = value;
            s.doc.fleet.remotes[index].seen = now();
            s.doc.fleet.remotes[index].error.clear();
            s.doc.fleet.remotes[index].policy_error = policy_error;
            if p.enabled {
                observe(
                    &mut s.doc,
                    format!("panel:{}", remote.id),
                    false,
                    format!("{}：远端面板连接", remote.name),
                    &p,
                    true,
                );
            }
        }
        Err(e) => {
            s.doc.fleet.remotes[index].error = format!("{e:#}");
            if p.enabled && now().saturating_sub(remote.seen) >= p.offline {
                observe(
                    &mut s.doc,
                    format!("panel:{}", remote.id),
                    true,
                    format!("{}：远端面板失联，线路状态未知", remote.name),
                    &p,
                    true,
                );
            }
        }
    }
    s.save()?;
    Ok(document)
}

async fn check(
    app: App,
    source: String,
    name: String,
    doc: Document,
    line: Line,
    p: Policy,
    local: bool,
) {
    let local_id = if local {
        chain_panel::local_agent::node_id(app.token_file.parent().unwrap())
    } else {
        None
    };
    let request = ProbeRequest {
        mode: "http".into(),
        url: p.url.clone(),
    };
    let mut result = match tokio::time::timeout(
        Duration::from_secs(40),
        probe(&app.xray, &line, &doc, &request, local_id.as_deref()),
    )
    .await
    {
        Ok(Ok(value)) => value,
        Ok(Err(e)) => {
            json!({"ok":false,"detail":chain_panel::diagnostics::redact(&format!("{e:#}")),"checked_at":now()})
        }
        Err(_) => json!({"ok":false,"detail":"整链检测超时","checked_at":now()}),
    };
    let key = format!("probe:{source}:{}", line.id);
    // Diagnose sustained local failures using the applied outbound, without restarting the live proxy.
    let diagnose = local && result["ok"] == false && {
        let s = app.store.lock().unwrap();
        s.doc.monitoring.conditions.get(&key).is_some_and(|c| c.active || c.bad.saturating_add(1) >= p.failures)
            || p.failures == 1
    };
    if diagnose {
        if let Some(entry) = line.hops.first() {
            let diagnosis = tokio::time::timeout(Duration::from_secs(40), diagnostics_api::dispatch(&app, &entry.node_id,
                json!({"operation":"path","request":{"line_id":line.id,"url":p.url}}), 35)).await;
            let detail = match diagnosis {
                Ok(Ok(value)) => {
                    result["outbound"] = value["result"].clone();
                    format!("自动分段检查：{}\n{}", if value["result"]["ok"] == true {
                        "出口及后续链路通过；入口检测仍未通过，需结合上述错误区分握手、本机转发或检测程序问题；其他入口未受本次验证。"
                    } else { "出口及后续链路也未通过；不能仅归因于入口或 SNI。" }, value["result"]["detail"].as_str().unwrap_or(""))
                }
                Ok(Err(e)) => format!("自动分段检查暂未完成：{e:#}；下轮自动重查。"),
                Err(_) => "自动分段检查超时；下轮自动重查。".into(),
            };
            result["detail"] = json!(format!("{}\n{}", result["detail"].as_str().unwrap_or(""), chain_panel::diagnostics::redact(&detail)));
        }
    }
    let mut s = app.store.lock().unwrap();
    if local && (s.doc.busy() || !s.doc.applied_lines.iter().any(|current| current.id == line.id
        && chain_panel::rental::status(&s.doc, current, now()) == "active"
        && *current == line)) {
        return;
    }
    if !local
        && s.doc
            .fleet
            .remotes
            .iter()
            .find(|r| r.id == source)
            .is_none_or(|r| !r.error.is_empty() || r.snapshot["lines"].as_array().is_some_and(|lines|
                !lines.iter().any(|current| current["id"] == line.id && current["rental_status"] == "active")))
    {
        return;
    }
    record_probe(&mut s.doc, key, &name, &line, &p, local, result);
    if let Err(e) = s.save() {
        eprintln!("保存监控结果失败：{e}");
    }
}

enum MonitorTask<'a> {
    Poll(&'a chain_panel::management::Remote),
    Probe {
        remote: &'a str,
        name: &'a str,
        document: &'a Document,
        line: &'a Line,
        policy: Policy,
        local: bool,
    },
}

fn due_tasks<T>(mut pending: Vec<(u64, T)>, at: u64, capacity: usize) -> Vec<T> {
    pending.retain(|(due, _)| *due <= at);
    pending.sort_by_key(|(due, _)| *due);
    pending.into_iter().take(capacity).map(|(_, task)| task).collect()
}

fn chain_touches_awaiting_first_use(
    doc: &Document,
    line: &Line,
    at: u64,
    visited: &mut BTreeSet<String>,
) -> bool {
    if !visited.insert(line.id.clone()) {
        return false;
    }
    if chain_panel::rental::status(doc, line, at) == "awaiting_first_use" {
        return true;
    }
    for r in line.proxy_chain() {
        if let Some(next_id) = r.strip_prefix("line:")
            && let Some(next_line) = doc.lines.iter().find(|l| l.id == next_id)
            && chain_touches_awaiting_first_use(doc, next_line, at, visited)
        {
            return true;
        }
    }
    false
}

fn telegram_bot_reply(doc: &Document, raw_command: &str) -> String {
    let token = raw_command.split_whitespace().next().unwrap_or("");
    let cmd = token.split('@').next().unwrap_or(token);
    let at = now();
    match cmd {
        "/status" => {
            let online_nodes = doc.nodes.iter().filter(|n| at.saturating_sub(n.seen) < 15).count();
            let active_lines = doc
                .lines
                .iter()
                .filter(|l| l.enabled && chain_panel::rental::status(doc, l, at) == "active")
                .count();
            let alerts = delivery_api::alerts(doc).len();
            let mut summary = format!(
                "Chain Panel v{}\n节点在线：{}/{}\n运行线路：{}/{}\n当前告警：{} 项",
                env!("CARGO_PKG_VERSION"),
                online_nodes,
                doc.nodes.len(),
                active_lines,
                doc.lines.len(),
                alerts
            );
            if !doc.fleet.remotes.is_empty() {
                let policy = doc.monitoring.policy();
                let online_remotes = doc
                    .fleet
                    .remotes
                    .iter()
                    .filter(|r| r.error.is_empty() && at.saturating_sub(r.seen) < policy.offline)
                    .count();
                summary.push_str(&format!(
                    "\n受管远端 VPS：{}/{}",
                    online_remotes,
                    doc.fleet.remotes.len()
                ));
            }
            summary
        }
        "/nodes" => {
            if doc.nodes.is_empty() {
                return "当前尚未接入任何服务器节点。".into();
            }
            let mut rows = vec![format!("服务器节点状态（共 {} 台）：", doc.nodes.len())];
            for node in doc.nodes.iter().take(20) {
                let online = at.saturating_sub(node.seen) < 15;
                let cpu = node.report.system["cpu_percent"]
                    .as_f64()
                    .map(|v| format!(" · CPU {v:.0}%"))
                    .unwrap_or_default();
                let state_text = if !online {
                    "离线"
                } else if !node.report.error.is_empty() {
                    "运行异常"
                } else {
                    "在线"
                };
                rows.push(format!("• {}：{state_text}{cpu}", node.name));
            }
            rows.join("\n")
        }
        "/expiring" => {
            let mut items = Vec::new();
            for line in &doc.lines {
                if let Some(rental) = doc.rentals.get(&line.id)
                    && rental.expires_at > 0
                    && rental.expires_at <= at + 7 * 86_400
                {
                    let label = if rental.expires_at <= at {
                        "已到期".to_owned()
                    } else {
                        format!("余 {} 天", (rental.expires_at - at).div_ceil(86_400))
                    };
                    items.push(format!("• {}（{label}）", line.name));
                } else if let Some(ratio) = chain_panel::rental::quota_ratio(doc, line, at)
                    && ratio >= 0.8
                {
                    items.push(format!("• {}（流量 {:.0}%）", line.name, ratio * 100.0));
                }
            }
            for plan in &doc.customer_plans {
                if let Some(rental) = doc.rentals.get(&plan.key())
                    && rental.expires_at > 0
                    && rental.expires_at <= at + 7 * 86_400
                {
                    let label = if rental.expires_at <= at {
                        "已到期".to_owned()
                    } else {
                        format!("余 {} 天", (rental.expires_at - at).div_ceil(86_400))
                    };
                    items.push(format!("• 套餐 {}（{label}）", plan.name));
                }
            }
            if items.is_empty() {
                "未来 7 天内无即将到期或流量 ≥80% 的线路/套餐。".into()
            } else {
                let mut out = vec![format!("到期 / 高用量提醒（共 {} 项）：", items.len())];
                out.extend(items.into_iter().take(20));
                out.join("\n")
            }
        }
        _ => "Chain Panel 只读监控助手\n可用命令：\n/status — 节点与代理运行总览\n/nodes — 各服务器在线与负载摘要\n/expiring — 7 天内到期或流量 ≥80% 提醒".into(),
    }
}

pub async fn run(app: App, stop: tokio_util::sync::CancellationToken) {
    let mut jobs = tokio::task::JoinSet::new();
    let mut running_tasks = HashMap::new();
    let mut due = BTreeMap::<String, u64>::new();
    let documents = Arc::new(Mutex::new(BTreeMap::<String, (Document, u64)>::new()));
    let mut next_state = 0;
    let mut next_notice = 0;
    let mut notification_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut next_tg_poll = 0;
    let mut tg_offset: Option<(String, i64)> = None;
    let mut tg_task: Option<tokio::task::JoinHandle<(String, Result<(i64, Vec<String>, bool)>)>> = None;
    let mut next_batch = 0;
    let mut batch_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut next_verification = 0;
    let mut verification_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! { _ = stop.cancelled() => break, _ = interval.tick() => {} }
        while let Some(result) = jobs.try_join_next_with_id() {
            let id = match &result { Ok((id, _)) => *id, Err(e) => e.id() };
            running_tasks.retain(|_, task| *task != id);
            if let Err(e) = result {
                eprintln!("监控任务失败：{e}");
            }
        }
        let p = app.store.lock().unwrap().doc.monitoring.policy();
        if now() >= next_state && p.enabled {
            let mut s = app.store.lock().unwrap();
            prune_probe_conditions(&mut s.doc);
            local_conditions(&mut s.doc, &p);
            if let Err(e) = s.save() {
                eprintln!("保存监控状态失败：{e}");
            }
            next_state = now() + 15;
        }
        if notification_task
            .as_ref()
            .is_some_and(|task| task.is_finished())
        {
            let _ = notification_task.take().unwrap().await;
        }
        if now() >= next_notice && notification_task.is_none() {
            if let Err(e) = crate::flush_login_notices(&app) {
                eprintln!("保存登录安全提醒失败：{e}");
            }
            let app = app.clone();
            notification_task = Some(tokio::spawn(async move {
                if let Err(e) = notify(&app).await {
                    eprintln!("通知任务：{e}");
                }
            }));
            next_notice = now() + 5;
        }
        if tg_task.as_ref().is_some_and(|task| task.is_finished()) {
            if let Ok((token_key, result)) = tg_task.take().unwrap().await {
                match result {
                    Ok((next_off, commands, conflict)) => {
                        if conflict {
                            eprintln!("Telegram Bot 轮询遇到 409 Conflict（已有其他实例或 Webhook 消费此 Bot），退避 120 秒");
                            next_tg_poll = now() + 120;
                        } else {
                            tg_offset = Some((token_key, next_off));
                            if !commands.is_empty() {
                                let (channels, replies) = {
                                    let s = app.store.lock().unwrap();
                                    let replies: Vec<String> = commands
                                        .iter()
                                        .map(|cmd| telegram_bot_reply(&s.doc, cmd))
                                        .collect();
                                    (s.doc.monitoring.channels.clone(), replies)
                                };
                                let send_app = app.clone();
                                tokio::spawn(async move {
                                    let _ = send_app;
                                    for reply in replies {
                                        if let Err(e) = chain_panel::notifications::telegram(&channels, &reply).await {
                                            eprintln!("Telegram 命令回复失败：{e}");
                                        }
                                    }
                                });
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("Telegram 命令轮询：{e}");
                        next_tg_poll = now() + 30;
                    }
                }
            }
        }
        if now() >= next_tg_poll && tg_task.is_none() {
            let poll_cfg = {
                let s = app.store.lock().unwrap();
                let ch = &s.doc.monitoring.channels;
                (s.doc.fleet.controller_hash.is_empty()
                    && ch.telegram_bot_commands
                    && !ch.telegram_token.is_empty()
                    && !ch.telegram_chat.is_empty())
                .then(|| ch.clone())
            };
            if let Some(channels) = poll_cfg {
                let token_key = digest(&format!("{}:{}", channels.telegram_token, channels.telegram_chat));
                let offset = tg_offset.as_ref().and_then(|(k, off)| (k == &token_key).then_some(*off));
                tg_task = Some(tokio::spawn(async move {
                    let res = chain_panel::notifications::telegram_updates(&channels, offset).await;
                    (token_key, res)
                }));
            }
            next_tg_poll = now() + 6;
        }
        if batch_task.as_ref().is_some_and(|task| task.is_finished()) {
            let _ = batch_task.take().unwrap().await;
        }
        if now() >= next_batch && batch_task.is_none() {
            let app = app.clone();
            batch_task = Some(tokio::spawn(async move {
                if let Err(e) = fleet_api::work_batch(&app).await {
                    eprintln!("批量任务：{e}");
                }
            }));
            next_batch = now() + 10;
        }
        if verification_task.as_ref().is_some_and(|task| task.is_finished()) {
            let _ = verification_task.take().unwrap().await;
        }
        if now() >= next_verification && verification_task.is_none() {
            let app = app.clone();
            verification_task = Some(tokio::spawn(async move {
                let (local, manual, batches) = tokio::join!(
                    fleet_api::core_verification::work_local(&app),
                    fleet_api::reconcile_manual_cores(&app),
                    fleet_api::verify_batches(&app)
                );
                if let Err(e) = local {
                    eprintln!("本机内核自动验收：{e}");
                }
                if let Err(e) = manual { eprintln!("核对人工处理结果：{e}"); }
                if let Err(e) = batches {
                    eprintln!("维护后自动验证：{e}");
                }
            }));
            next_verification = now() + 10;
        }
        if jobs.len() >= 8 {
            continue;
        }
        {
            let at = now();
            let local;
            let remotes;
            let mut pending = vec![];
            {
                let s = app.store.lock().unwrap();
                remotes = s.doc.fleet.remotes.clone();
                if p.enabled && !s.doc.busy() {
                    local = s.doc.applied_view();
                    for line in local.lines.iter().filter(|l| {
                        chain_panel::rental::status(&s.doc, l, at) == "active"
                            && !chain_touches_awaiting_first_use(&local, l, at, &mut BTreeSet::new())
                    }) {
                        let key = format!("local:{}", line.id);
                        if !running_tasks.contains_key(&key) {
                            pending.push((*due.get(&key).unwrap_or(&0), (key, MonitorTask::Probe {
                                remote: "local", name: "本机", document: &local, line, policy: p.clone(), local: true,
                            })));
                        }
                    }
                }
            }
            let cached_documents = documents.lock().unwrap();
            // Remote policies apply to remote self-checks and the controller's external checks alike.
            for remote in &remotes {
                let key = format!("panel:{}", remote.id);
                if !running_tasks.contains_key(&key) {
                    pending.push((*due.get(&key).unwrap_or(&0), (key, MonitorTask::Poll(remote))));
                }
                if !remote.error.is_empty() || at.saturating_sub(remote.seen) >= p.offline {
                    continue;
                }
                let rp: Policy = match serde_json::from_value(remote.snapshot["monitoring"]["effective"].clone()) {
                    Ok(rp) => rp,
                    Err(e) => {
                        if !remote.snapshot["monitoring"]["effective"].is_null() {
                            eprintln!("解析远端 {} 监控策略失败：{e}", remote.name);
                        }
                        continue;
                    }
                };
                if !rp.enabled || remote.snapshot["busy"] == true {
                    continue;
                }
                let Some((document, fetched)) = cached_documents.get(&remote.id) else { continue; };
                if at.saturating_sub(*fetched) > 120 {
                    continue;
                }
                for line in document.lines.iter().filter(|l| remote.snapshot["lines"].as_array().is_some_and(|lines|
                    lines.iter().any(|v| v["id"] == l.id && v["rental_status"] == "active"))) {
                    let key = format!("{}:{}", remote.id, line.id);
                    if !running_tasks.contains_key(&key) {
                        pending.push((*due.get(&key).unwrap_or(&0), (key, MonitorTask::Probe {
                            remote: &remote.id, name: &remote.name, document, line, policy: rp.clone(), local: false,
                        })));
                    }
                }
            }
            // Oldest due work wins across polling and probes, so slow early remotes cannot starve the rest.
            for (key, task) in due_tasks(pending, at, 8_usize.saturating_sub(jobs.len())) {
                let handle = match task {
                    MonitorTask::Poll(remote) => {
                        due.insert(key.clone(), at + 30);
                        let fetch = cached_documents.get(&remote.id).is_none_or(|(_, fetched)| at.saturating_sub(*fetched) >= 60);
                        let (app, remote, documents) = (app.clone(), remote.clone(), documents.clone());
                        jobs.spawn(async move {
                            match poll_remote(&app, remote.clone(), fetch).await {
                                Ok(Some(d)) => { documents.lock().unwrap().insert(remote.id, (d, now())); }
                                Ok(None) => {}
                                Err(e) => eprintln!("远端同步：{e}"),
                            }
                        })
                    }
                    MonitorTask::Probe { remote, name, document, line, policy, local } => {
                        due.insert(key.clone(), at + policy.interval);
                        jobs.spawn(check(app.clone(), remote.into(), name.into(), document.clone(), line.clone(), policy, local))
                    }
                };
                running_tasks.insert(key, handle.id());
            }
        }
    }
    // Let bounded probes finish so their core processes are stopped and reaped before shutdown.
    while jobs.join_next().await.is_some() {}
    if let Some(task) = batch_task {
        let _ = task.await;
    }
    if let Some(task) = verification_task {
        let _ = task.await;
    }
    if let Some(task) = notification_task {
        let _ = task.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overdue_polling_and_probes_run_before_slow_remotes_repeat() {
        let tasks: Vec<_> = (0..17).map(|n| format!("panel:{n}"))
            .chain(["local:line".into(), "remote:line".into()]).collect();
        let mut due = BTreeMap::new();
        let mut seen = BTreeSet::new();
        // The first sixteen polls each time out after fifteen seconds.
        for at in [1000, 1016, 1032] {
            let selected = due_tasks(tasks.iter().map(|key| (*due.get(key).unwrap_or(&0), key)).collect(), at, 8);
            assert!(selected.len() <= 8);
            if at == 1032 {
                assert_eq!(&selected[..3], &[&tasks[16], &tasks[17], &tasks[18]], "后排轮询与检测必须先于前排重试");
            }
            for key in selected {
                seen.insert(key);
                due.insert(key.clone(), at + if key.starts_with("panel:") { 30 } else { 300 });
            }
        }
        assert_eq!(seen.len(), tasks.len());
        assert!(due_tasks(vec![(1100, "future")], 1099, 8).is_empty());
        assert!(due_tasks(vec![(0, "ready")], 1000, 0).is_empty(), "在途任务占满时不能超出并发上限");
    }

    #[test]
    fn batch3_shared_plan_monitors_current_usage_and_skips_old_expirations() {
        use chain_panel::{plans::Plan, resources::{Allocation, Ledger}};
        let at = now();
        let policy = Policy { expiry_days: vec![1], quota: vec![80,95,100], ..Default::default() };
        let plan = Plan { id:"team".into(), name:"客户团队".into(), customer_id:"c".into(), monthly_gib:1.0, members:vec![] };
        let historical = Plan { id:"old".into(), ..plan.clone() };
        let key = plan.key();
        let old = Rental { started_at: at-20*86400, expires_at:at-8*86400, ..Default::default() };
        let mut doc = Document::default();
        doc.lines.push(line());
        doc.rentals.insert(doc.lines[0].id.clone(), old.clone());
        doc.rentals.insert(historical.key(), old);
        doc.customer_plans = vec![plan, historical];
        doc.rentals.insert(key.clone(), Rental {started_at:at-100, expires_at:at+100, ..Default::default()});
        let gib = 1u64 << 30;
        doc.customer_ledgers.insert(key.clone(), Ledger {cycle:at-100, end:at+100,
            allocations:BTreeMap::from([("a".into(), Allocation {used:gib/2, granted:gib/2, ..Default::default()}),
                ("b".into(), Allocation {used:gib*4/10, granted:gib/2, ..Default::default()})]), alerted:100});
        local_conditions(&mut doc, &policy);
        let notices = &doc.monitoring.notices;
        assert_eq!(notices.len(), 2);
        assert!(notices.iter().any(|n| n.message.contains("客户团队：租期到期提醒")));
        assert!(notices.iter().any(|n| n.message.contains("客户团队：流量已达到 80%")));
        local_conditions(&mut doc, &policy);
        assert_eq!(doc.monitoring.notices.len(), 2);
        doc.customer_ledgers.get_mut(&key).unwrap().allocations.get_mut("b").unwrap().used = gib/2;
        local_conditions(&mut doc, &policy);
        assert_eq!(doc.monitoring.notices.len(), 4);
        assert!(doc.monitoring.notices.last().unwrap().message.contains("100%"));
    }

    #[test]
    fn empty_online_node_clears_runtime_alarm_without_hiding_failures() {
        let mut empty = Document::default();
        empty.nodes.push(serde_json::from_value(json!({"id":"node","name":"node","host":"192.0.2.1",
            "token_hash":"","reality":Reality::new("example.com:443".into(),"example.com".into()),
            "seen":now(),"report":{"running":false,"applied":true}})).unwrap());
        let policy = Policy::default();
        let key = "runtime:node";
        local_conditions(&mut empty, &policy);
        assert!(!empty.monitoring.conditions[key].active);
        assert!(empty.monitoring.notices.is_empty());
        empty.monitoring.conditions.get_mut(key).unwrap().active = true;
        local_conditions(&mut empty, &policy);
        assert!(!empty.monitoring.conditions[key].active);
        assert!(empty.monitoring.notices.last().unwrap().message.starts_with("恢复"));
        for case in 0..6 {
            let mut doc = empty.clone();
            match case {
                0 => doc.nodes[0].report.error = "fixture failure".into(),
                1 => doc.nodes[0].report.applied = false,
                2 => doc.nodes[0].report.revision = "previous-config".into(),
                3 => doc.nodes[0].desired = Some(Desired { revision: "pending-config".into(), config: json!({}) }),
                4 => doc.lines.push(line()),
                _ => doc.legacy_configs.push(serde_json::from_value(json!({
                    "id":"legacy","node_id":"node","name":"legacy","config":{}})).unwrap()),
            }
            local_conditions(&mut doc, &policy);
            assert!(doc.monitoring.conditions[key].active, "case {case}");
        }
        empty.nodes[0].seen = now() - policy.offline;
        local_conditions(&mut empty, &policy);
        assert!(empty.monitoring.conditions["agent:node"].active);
    }
    fn line() -> Line {
        serde_json::from_value(json!({"id":"line", "name":"REALITY", "kind":"vless",
            "hops":[{"node_id":"node", "port":20000, "uuid":id()}]})).unwrap()
    }
    #[test]
    fn automatic_probe_keeps_evidence_and_recovers_without_manual_action() {
        let mut doc = Document::default();
        let p = Policy::default();
        let line = line();
        let key = "probe:local:line";
        let failed = json!({"ok":false,"checked_at":now(),"detail":"入口 127.0.0.1:20000 · SNI example.com：Connection reset by peer",
            "outbound":{"ok":true,"detail":"HTTP 200"}});
        for _ in 0..p.failures {
            record_probe(&mut doc, key.into(), "本机", &line, &p, true, failed.clone());
        }
        assert!(doc.monitoring.conditions[key].active);
        assert_eq!(doc.monitoring.checks[key], failed);
        assert!(doc.monitoring.conditions[key].message.contains("Connection reset by peer"));
        assert_eq!(doc.monitoring.notices.len(), 1);
        for sample in 1..=p.recoveries {
            record_probe(&mut doc, key.into(), "本机", &line, &p, true,
                json!({"ok":true,"checked_at":now(),"detail":"入口 HTTP 200"}));
            assert_eq!(doc.monitoring.conditions[key].active, sample < p.recoveries);
        }
        assert_eq!(doc.monitoring.notices.len(), 2);
        assert!(doc.monitoring.notices[1].message.starts_with("恢复："));
        assert!(!doc.monitoring.checks[key]["outbound"].is_object(), "成功后不能沿用旧失败诊断");
    }
    #[test]
    fn manual_probe_updates_the_same_alert_without_accepting_other_or_stale_checks() {
        let line = line();
        let node: Node = serde_json::from_value(json!({"id":"node","name":"node","host":"127.0.0.1",
            "token_hash":"test","seen":now(),"reality":Reality::new("example.com:443".into(), "example.com".into()),
            "report":{"running":true}})).unwrap();
        let mut doc = Document { nodes: vec![node], applied_lines: vec![line.clone()], ..Default::default() };
        let p = Policy::default();
        let key = "probe:local:line";
        for _ in 0..p.failures {
            record_probe(&mut doc, key.into(), "本机", &line, &p, true,
                json!({"ok":false,"detail":"failed","checked_at":now()}));
        }
        let mut request = ProbeRequest { mode:"tcp".into(), url:p.url.clone() };
        let passed = json!({"ok":true,"detail":"HTTP 200","checked_at":now()});
        record_manual_probe(&mut doc, &line, &request, passed.clone());
        request.mode = "http".into(); request.url = "https://other.example/".into();
        record_manual_probe(&mut doc, &line, &request, passed.clone());
        request.url = p.url.clone();
        let mut changed = line.clone(); changed.name = "changed".into();
        record_manual_probe(&mut doc, &changed, &request, passed.clone());
        record_manual_probe(&mut doc, &line, &request, json!({"ok":true,"checked_at":1}));
        assert_eq!(doc.monitoring.conditions[key].good, 0);
        for n in 1..=p.recoveries {
            record_manual_probe(&mut doc, &line, &request, passed.clone());
            assert_eq!(doc.monitoring.conditions[key].active, n < p.recoveries);
        }
        assert_eq!(doc.monitoring.checks[key], passed);
        assert_eq!(doc.monitoring.notices.len(), 2);
        doc.monitoring.conditions.clear();
        record_manual_probe(&mut doc, &line, &request, json!({"ok":false,"checked_at":now()}));
        assert!(doc.monitoring.conditions.is_empty(), "手动诊断不能擅自开启监控告警");
    }
    #[test]
    fn obsolete_probes_clear_but_offline_nodes_keep_their_evidence() {
        let mut doc = Document::default();
        let mut line = line();
        let key = "probe:local:line";
        doc.applied_lines.push(line.clone());
        doc.monitoring.conditions.insert(key.into(), chain_panel::management::Condition { active: true, ..Default::default() });
        doc.monitoring.checks.insert(key.into(), json!({"ok":false}));
        doc.monitoring.notice("historical failure".into(), now());
        prune_probe_conditions(&mut doc);
        assert!(doc.monitoring.conditions[key].active, "节点离线不是检测恢复");
        line.enabled = false;
        doc.applied_lines[0] = line;
        prune_probe_conditions(&mut doc);
        assert!(!doc.monitoring.conditions.contains_key(key));
        assert!(!doc.monitoring.checks.contains_key(key));
        assert_eq!(doc.monitoring.notices.len(), 1, "保留历史通知，不能伪造恢复");
        doc.monitoring.conditions.insert("probe:removed:line".into(), Default::default());
        doc.monitoring.conditions.insert("ntp:node".into(), Default::default());
        prune_probe_conditions(&mut doc);
        assert!(!doc.monitoring.conditions.contains_key("probe:removed:line"));
        assert!(doc.monitoring.conditions.contains_key("ntp:node"));
        doc.monitoring.conditions.insert(key.into(), Default::default());
        doc.applied_lines.clear();
        prune_probe_conditions(&mut doc);
        assert!(!doc.monitoring.conditions.contains_key(key));
    }
    #[tokio::test]
    async fn sustained_failure_automatically_requests_outbound_diagnosis() {
        let dir = tempfile::tempdir().unwrap();
        let mut line = line();
        line.id = id();
        let node: Node = serde_json::from_value(json!({"id":"node", "name":"node", "host":"192.0.2.1",
            "token_hash":digest("test-agent"), "seen":now(), "reality":Reality::new("example.com:443".into(), "example.com".into()),
            "report":{"running":true}})).unwrap();
        std::fs::write(dir.path().join("local-agent.json"), br#"{"id":"node","token":"test-agent"}"#).unwrap();
        let doc = Document { nodes: vec![node.clone()], applied_nodes: vec![node], applied_lines: vec![line.clone()], ..Default::default() };
        let conn = open_panel_database(std::path::Path::new(":memory:")).unwrap();
        let app = App {
            traffic_uploads: Default::default(),
            diagnostics: Arc::new(diagnostics_api::Broker::default()),
            store: Arc::new(Mutex::new(Store { conn, doc: doc.clone(), compiled: Default::default() })),
            sessions: Default::default(), tickets: Default::default(),
            admin_hash: Default::default(), token_file: dir.path().join("token"),
            auth: Arc::new(chain_panel::security::AuthState::default()), secure_cookie: true,
            xray: dir.path().join("deliberately-missing-core"), probe_lock: Arc::new(tokio::sync::Mutex::new(())),
            apply_timeout: 10, local_agent: Arc::new(tokio::sync::Mutex::new(chain_panel::local_agent::LocalAgent::default())),
            local_url: String::new(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = diagnostics_api::routes(Router::new()).with_state(app.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
        let key = format!("probe:local:{}", line.id);
        let policy = Policy { failures: 1, ..Default::default() };
        let checking = check(app.clone(), "local".into(), "本机".into(), doc, line.clone(), policy, true);
        let answering = async {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let endpoint = format!("http://{address}/api/agent/node/diagnostics");
            loop {
                let task: Value = client.post(&endpoint).bearer_auth("test-agent").json(&json!({})).send().await.unwrap().json().await.unwrap();
                if !task.is_null() {
                    assert_eq!(task["request"]["operation"], "path");
                    assert_eq!(task["request"]["request"]["line_id"], line.id);
                    assert_eq!(task["request"]["request"]["url"], "https://example.com/");
                    client.post(&endpoint).bearer_auth("test-agent").json(&json!({"id":task["id"],
                        "result":{"result":{"ok":true,"detail":"HTTP 200"}}})).send().await.unwrap().error_for_status().unwrap();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let completed = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(checking, answering); }).await;
        server.abort();
        let _ = server.await;
        let _released = std::net::TcpListener::bind(address).unwrap();
        completed.unwrap();
        assert!(app.diagnostics.0.lock().unwrap().is_empty());
        let store = app.store.lock().unwrap();
        let result = &store.doc.monitoring.checks[&key];
        assert_eq!(result["ok"], false, "出口通过不能伪造入口恢复");
        assert_eq!(result["outbound"]["ok"], true);
        assert!(result["detail"].as_str().unwrap().contains("出口及后续链路通过"));
        assert!(store.doc.monitoring.conditions[&key].active);
    }
    #[test]
    fn diagnostics_clock_requires_distinct_samples_and_reports_recovery() {
        let mut doc = Document::default(); let at = now();
        doc.nodes.push(serde_json::from_value(json!({"id":"clock-node","name":"node","host":"192.0.2.1","token_hash":"","reality":Reality::new("example.com:443".into(),"example.com".into()),"seen":at,"report":{"running":true}})).unwrap());
        let p = Policy::default();
        for sample in 1..=3 {
            doc.nodes[0].report.system = json!({"clock":{"checked_at":sample,"verified":true,"offset_seconds":120,"detail":"late"}});
            local_conditions(&mut doc,&p); local_conditions(&mut doc,&p);
            assert_eq!(doc.monitoring.notices.len(),if sample==3 {1} else {0});
        }
        doc.nodes[0].report.system["clock"] = json!({"checked_at":4,"verified":false,"detail":"unverified"});
        local_conditions(&mut doc,&p); assert!(doc.monitoring.conditions["clock:clock-node"].active);
        for sample in 5..=6 {
            doc.nodes[0].report.system["clock"] = json!({"checked_at":sample,"verified":true,"offset_seconds":0,"detail":"ok"});
            local_conditions(&mut doc,&p);
        }
        assert_eq!(doc.monitoring.notices.len(),2); assert!(!doc.monitoring.conditions["clock:clock-node"].active);
    }
    #[test]
    fn ntp_recovers_on_first_enabled_sample_without_treating_correct_time_as_enabled() {
        let mut doc = Document::default();
        doc.nodes.push(serde_json::from_value(json!({"id":"ntp-node","name":"node","host":"192.0.2.1","token_hash":"","reality":Reality::new("example.com:443".into(),"example.com".into()),"seen":now(),"report":{"running":true}})).unwrap());
        let p = Policy::default();
        for sample in 1..=3 {
            doc.nodes[0].report.system = json!({"clock":{"checked_at":sample,"verified":true,"offset_seconds":0,"ntp_enabled":false}});
            local_conditions(&mut doc, &p);
            local_conditions(&mut doc, &p);
            assert_eq!(doc.monitoring.conditions["ntp:ntp-node"].active, sample == 3);
        }
        doc.nodes[0].report.system["clock"] = json!({"checked_at":4,"verified":true,"offset_seconds":0});
        local_conditions(&mut doc, &p);
        assert!(doc.monitoring.conditions["ntp:ntp-node"].active);
        doc.nodes[0].report.system["clock"] = json!({"checked_at":5,"ntp_enabled":true});
        local_conditions(&mut doc, &p);
        assert!(!doc.monitoring.conditions["ntp:ntp-node"].active);
        assert_eq!(doc.monitoring.notices.len(), 2);
        local_conditions(&mut doc, &p);
        assert_eq!(doc.monitoring.notices.len(), 2);
    }
    #[test]
    fn offline_threshold_and_recovery_do_not_repeat_notices() {
        let at = now();
        let mut doc = Document::default();
        doc.nodes.push(
            serde_json::from_value(json!({"id":"node","name":"node","host":"192.0.2.1",
            "token_hash":"","reality":Reality::new("example.com:443".into(),"example.com".into()),
            "seen":at-59,"report":{"running":true}}))
            .unwrap(),
        );
        let policy = Policy::default();
        local_conditions(&mut doc, &policy);
        assert!(doc.monitoring.notices.is_empty());
        doc.nodes[0].seen = at - 61;
        local_conditions(&mut doc, &policy);
        local_conditions(&mut doc, &policy);
        assert_eq!(doc.monitoring.notices.len(), 1);
        doc.nodes[0].seen = now();
        local_conditions(&mut doc, &policy);
        assert_eq!(doc.monitoring.notices.len(), 2);
        assert!(doc.monitoring.notices[1].message.starts_with("恢复"));
    }
}
