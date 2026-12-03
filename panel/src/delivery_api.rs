use super::*;
use chain_panel::{access::SubscriptionFormat, plans, rental};

pub async fn export(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let doc = app.store.lock().unwrap().doc.applied_view();
    let line = doc
        .lines
        .iter()
        .find(|l| l.id == id && l.enabled)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "请先应用并启用此线路"))?;
    let node = chain_panel::access::mihomo_node(line, &doc)?;
    Ok(Json(
        json!({"share":share(line,&doc)?,"node":format!("- {}\n", serde_json::to_string(&node)?)}),
    ))
}
pub async fn external_export(
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let store = app.store.lock().unwrap();
    let proxy = store
        .doc
        .externals
        .iter()
        .find(|e| e.id == id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "外部代理不存在"))?;
    let node = chain_panel::external::mihomo(&proxy.url, &proxy.name)?;
    Ok(Json(
        json!({"share":proxy.url,"node":format!("- {}\n", serde_json::to_string(&node)?)}),
    ))
}
#[derive(Deserialize)]
pub struct SubscriptionInput {
    name: String,
    #[serde(default)]
    line_ids: Vec<String>,
    #[serde(default)]
    external_ids: Vec<String>,
    #[serde(default)]
    routing_profile_id: Option<String>,
    #[serde(default)]
    policy: SubscriptionPolicy,
}

#[derive(Deserialize)]
pub struct SubscriptionSettings {
    name: String,
    policy: SubscriptionPolicy,
    line_ids: Option<Vec<String>>,
    external_ids: Option<Vec<String>>,
    routing_profile_id: Option<String>,
}

fn normalize_members(sub: &mut Subscription, lines: &[Line], externals: &[External]) -> Result<()> {
    for ids in [&mut sub.line_ids, &mut sub.external_ids] {
        let mut seen = BTreeSet::new();
        ids.retain(|id| seen.insert(id.clone()));
    }
    ensure!(!sub.line_ids.is_empty() || !sub.external_ids.is_empty(), "请至少选择一条代理线路或外部代理");
    ensure!(sub.line_ids.iter().all(|id| lines.iter().any(|l| &l.id == id)), "订阅引用了不存在的代理线路");
    ensure!(sub.external_ids.iter().all(|id| externals.iter().any(|e| &e.id == id)), "订阅引用了不存在的外部代理");
    Ok(())
}

fn normalize_policy(policy: &mut SubscriptionPolicy) -> Result<()> {
    ensure!(policy.max_devices.is_none_or(|n| (1..=200).contains(&n)), "订阅设备数上限须为 1–200");
    ensure!(policy.expires_at != Some(0), "订阅到期时间须大于零");
    for keywords in [&mut policy.allowed_ua, &mut policy.blocked_ua] {
        let mut seen = BTreeSet::new();
        let mut normalized = Vec::new();
        for keyword in keywords.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            ensure!(keyword.chars().count() <= 80 && !keyword.contains(char::is_control),
                "UA 关键词不能超过 80 个字符或包含控制字符");
            if seen.insert(keyword.to_lowercase()) {
                normalized.push(keyword.to_owned());
            }
        }
        ensure!(normalized.len() <= 32, "每组 UA 关键词最多 32 项");
        *keywords = normalized;
    }
    Ok(())
}

fn normalize_settings(name: &str, policy: &mut SubscriptionPolicy) -> Result<()> {
    ensure!(!name.trim().is_empty() && name.len() <= 120, "订阅名称无效");
    normalize_policy(policy)
}

pub async fn subscribe(
    State(app): State<App>,
    Json(mut input): Json<SubscriptionInput>,
) -> ApiResult<Json<Value>> {
    normalize_settings(&input.name, &mut input.policy)?;
    let token = secret();
    let id = id();
    let mut subscription = Subscription {
        id: id.clone(),
        name: input.name,
        token_hash: digest(&token),
        line_ids: input.line_ids,
        external_ids: input.external_ids,
        routing_profile_id: input.routing_profile_id.and_then(normalize_routing_profile_id),
        created: now(),
        policy: input.policy,
        clients: Vec::new(),
        rejected: Vec::new(),
    };
    edit_with_connection(&app, |d, conn| {
        ensure!(d.subscriptions.len() < 100, "最多创建 100 个订阅");
        routing_api::check_binding(conn, subscription.routing_profile_id.as_deref())?;
        normalize_members(&mut subscription, &d.lines, &d.externals)?;
        d.subscriptions.push(subscription);
        Ok(())
    })?;
    Ok(Json(
        json!({"id":id,"path":format!("/subscription/{token}")}),
    ))
}

fn subscription_mut<'a>(subscriptions: &'a mut [Subscription], id: &str) -> Result<&'a mut Subscription> {
    subscriptions.iter_mut().find(|s| s.id == id).context("订阅不存在或已撤销")
}

pub async fn update_subscription(
    State(app): State<App>, Path(id): Path<String>, Json(mut settings): Json<SubscriptionSettings>,
) -> ApiResult<Json<Value>> {
    normalize_settings(&settings.name, &mut settings.policy)?;
    edit_with_connection(&app, |doc, conn| {
        let s = subscription_mut(&mut doc.subscriptions, &id)?;
        if let Some(ids) = settings.line_ids { s.line_ids = ids; }
        if let Some(ids) = settings.external_ids { s.external_ids = ids; }
        normalize_members(s, &doc.lines, &doc.externals)?;
        if let Some(id) = settings.routing_profile_id { s.routing_profile_id = normalize_routing_profile_id(id); }
        routing_api::check_binding(conn, s.routing_profile_id.as_deref())?;
        s.name = settings.name;
        s.policy = settings.policy;
        trim_clients(s, now());
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}

#[derive(Deserialize)]
pub struct ClientKey { key: String }

pub async fn unbind_client(State(app): State<App>, Path(id): Path<String>, Json(client): Json<ClientKey>) -> ApiResult<Json<Value>> {
    edit(&app, |doc| {
        let s = subscription_mut(&mut doc.subscriptions, &id)?;
        let index = s.clients.iter().position(|c| c.key == client.key).context("设备绑定不存在")?;
        s.clients.remove(index);
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}

pub async fn rotate_subscription(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let token = secret();
    edit(&app, |doc| {
        subscription_mut(&mut doc.subscriptions, &id)?.token_hash = digest(&token);
        Ok(())
    })?;
    Ok(Json(json!({"path":format!("/subscription/{token}")})))
}

pub async fn reset_subscription_clients(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    edit(&app, |doc| {
        let s = subscription_mut(&mut doc.subscriptions, &id)?;
        s.clients.clear();
        s.rejected.clear();
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}

pub async fn revoke(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    edit(&app, |d| {
        d.subscriptions.retain(|s| s.id != id);
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
static PULLS: rental_public::RequestCounts = Mutex::new(BTreeMap::new());

fn client_header(headers: &HeaderMap, name: &str, limit: usize) -> String {
    headers.get(name).map(|value| {
        String::from_utf8_lossy(value.as_bytes()).trim().chars()
            .filter(|c| !c.is_control()).take(limit).collect()
    }).unwrap_or_default()
}

pub(super) fn active_client(client: &SubscriptionClient, at: u64) -> bool {
    let days = if client.key.starts_with("hwid:") { 30 } else { 7 };
    at.saturating_sub(client.last_seen) < days * 86400
}

fn ip_ua_key(ip: std::net::IpAddr, ua: &str) -> String {
    let product = ua.split('/').next().unwrap_or_default().trim().to_ascii_lowercase();
    format!("ip-ua:{ip}|{product}")
}

fn trim_clients(s: &mut Subscription, at: u64) {
    s.clients.sort_by_key(|c| std::cmp::Reverse((active_client(c, at), c.last_seen)));
    if let Some(limit) = s.policy.max_devices {
        let active = s.clients.partition_point(|c| active_client(c, at));
        if active > limit { s.clients.drain(limit..active); }
    }
    s.clients.truncate(s.policy.max_devices.unwrap_or(32).max(32));
}

pub(super) fn normalize_bindings(sub: &mut Subscription) {
    let mut positions = BTreeMap::<String, usize>::new();
    for mut client in std::mem::take(&mut sub.clients) {
        if client.key.starts_with("ip-ua:") && let Ok(ip) = client.ip.parse() {
            let ip = chain_panel::rules::normalize_client_ip(ip);
            client.ip = ip.to_string();
            client.key = ip_ua_key(ip, &client.user_agent);
        }
        if let Some(&index) = positions.get(&client.key) {
            let stored = &mut sub.clients[index];
            if client.last_seen > stored.last_seen { std::mem::swap(stored, &mut client); }
            stored.first_seen = stored.first_seen.min(client.first_seen);
            stored.pulls = stored.pulls.saturating_add(client.pulls);
        } else {
            positions.insert(client.key.clone(), sub.clients.len());
            sub.clients.push(client);
        }
    }
    trim_clients(sub, now());
}

struct SubscriptionUsage {
    upload: u64,
    download: u64,
    total: Option<u64>,
    expires_at: Option<u64>,
}

fn subscription_usage(doc: &Document, sub: &Subscription, at: u64) -> Option<SubscriptionUsage> {
    if !sub.external_ids.is_empty() { return None; }
    let id = sub.line_ids.first()?;
    let lease = plans::lease(doc, id);
    let expiry = lease.map(|r| r.expires_at).filter(|&t| t > 0);
    let traffic = |line: &Line| rental::safe_traffic(lease, &line.limits, rental::traffic(doc, line), at).unwrap_or_default();
    let (quota, upload, download, used) = if let Some(p) = plans::for_line(doc, id) {
        if !sub.line_ids.iter().all(|id| p.lines().any(|l| l == id)) { return None; }
        let used = plans::current_ledger(doc, &p.key(), lease, at).map_or(0, |l|
            l.allocations.values().fold(0u64, |sum, a| sum.saturating_add(a.used)));
        let (up, down) = doc.applied_lines.iter().filter(|l| p.lines().any(|id| id == &l.id))
            .map(traffic).fold((0u64, 0u64), |(up, down), t| (up.saturating_add(t.upload), down.saturating_add(t.download)));
        (Some(p.monthly_gib), up, down, used)
    } else {
        if sub.line_ids.len() != 1 { return None; }
        let line = doc.applied_lines.iter().find(|l| &l.id == id)?;
        if line.limits.monthly_gib.is_none() && !lease.is_some_and(|r| r.started_at > 0 || r.expires_at > 0) { return None; }
        let t = traffic(line);
        (line.limits.monthly_gib, t.upload, t.download, t.used())
    };
    // The billing ledger has no directional breakdown for multiplier charges or offline grants.
    let (upload, download) = if upload.saturating_add(download) == used { (upload, download) } else { (0, used) };
    Some(SubscriptionUsage {
        upload, download, total: quota.map(|gib| (gib * 1073741824.0) as u64),
        expires_at: expiry.into_iter().chain(sub.policy.expires_at).min(),
    })
}

fn subscription_userinfo(doc: &Document, sub: &Subscription, at: u64) -> Option<String> {
    let usage = subscription_usage(doc, sub, at)?;
    let mut value = format!("upload={}; download={}", usage.upload, usage.download);
    if let Some(total) = usage.total { value.push_str(&format!("; total={total}")); }
    if let Some(t) = usage.expires_at { value.push_str(&format!("; expire={t}")); }
    Some(value)
}

#[derive(Deserialize)]
struct FormatQuery {
    #[serde(default, deserialize_with = "subscription_format")]
    format: Option<SubscriptionFormat>,
}

fn subscription_format<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<SubscriptionFormat>, D::Error> {
    use serde::de::IntoDeserializer;
    let value = String::deserialize(d)?;
    if value == "links" { Ok(Some(SubscriptionFormat::Uri)) }
    else { SubscriptionFormat::deserialize(value.as_str().into_deserializer()).map(Some) }
}

pub(super) fn ordered_members<'a, T: 'a>(
    ids: &'a [String], members: impl Iterator<Item = (&'a String, &'a T)>,
) -> impl Iterator<Item = &'a T> {
    let mut available: HashMap<_, _> = if ids.is_empty() { HashMap::new() } else { members.collect() };
    // Old subscriptions could list the same line more than once.
    ids.iter().filter_map(move |id| available.remove(id))
}

fn commit_pull(store: &mut Store, index: usize, next: Subscription) -> ApiResult<()> {
    write_subscription_runtime(&store.conn, &next).context("保存订阅拉取记录失败").context(StatusCode::INTERNAL_SERVER_ERROR)?;
    store.doc.subscriptions[index] = next;
    Ok(())
}

fn authorize_pull(store: &mut Store, index: usize, client: &SubscriptionClient, ua: &str, preview: bool) -> ApiResult<Subscription> {
    let at = client.last_seen;
    let mut next = store.doc.subscriptions[index].clone();
    if !preview { trim_clients(&mut next, at); }
    let policy = &next.policy;
    let matches = |keywords: &[String]| keywords.iter().any(|word| ua.contains(&word.to_lowercase()));
    let denied = if policy.expires_at.is_some_and(|exp| at >= exp) {
        Some(("订阅已过期", "此订阅链接已过期"))
    } else if matches(&policy.blocked_ua) {
        Some(("禁止的客户端或浏览器", "当前客户端或浏览器被禁止拉取此订阅"))
    } else if !policy.allowed_ua.is_empty() && !matches(&policy.allowed_ua) {
        Some(("非允许的客户端", "请使用允许的代理客户端更新订阅"))
    } else if !preview && policy.max_devices.is_some_and(|limit| {
        let active = next.clients.partition_point(|c| active_client(c, at));
        active >= limit && !next.clients[..active].iter().any(|c| c.key == client.key)
    }) {
        Some(("超出设备数量上限", "订阅绑定设备数量已达上限"))
    } else {
        None
    };
    if let Some((reason, message)) = denied {
        next.rejected.insert(0, SubscriptionRejection {
            at, ip: client.ip.clone(), user_agent: client.user_agent.clone(), device: client.device.clone(), reason: reason.into(),
        });
        next.rejected.truncate(16);
        commit_pull(store, index, next)?;
        return Err(error(StatusCode::FORBIDDEN, message));
    }
    Ok(next)
}

fn record_pull(store: &mut Store, id: &str, token_hash: &str, mut client: SubscriptionClient, ua: &str) -> ApiResult<()> {
    let index = store.doc.subscriptions.iter().position(|s| s.id == id && equal(&s.token_hash, token_hash))
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "订阅不存在或已撤销"))?;
    client.last_seen = now();
    let mut next = authorize_pull(store, index, &client, ua, false)?;
    if let Some(i) = next.clients.iter().position(|c| c.key == client.key) {
        let previous = next.clients.remove(i);
        client.first_seen = previous.first_seen.min(client.first_seen);
        client.pulls = previous.pulls.saturating_add(1);
    }
    let at = client.last_seen;
    next.clients.insert(0, client);
    trim_clients(&mut next, at);
    commit_pull(store, index, next)
}

fn browser_preview(query: &FormatQuery, hwid: &str, detected: Option<SubscriptionFormat>, headers: &HeaderMap) -> bool {
    query.format.is_none() && hwid.is_empty() && detected.is_none() &&
        headers.get_all("accept").iter().any(|h| h.to_str().is_ok_and(|value| {
            value.split(',').any(|item| {
                let mut parts = item.split(';').map(str::trim);
                if !parts.next().unwrap_or("").eq_ignore_ascii_case("text/html") {
                    return false;
                }
                !parts.any(|param| {
                    param
                        .strip_prefix("q=")
                        .or_else(|| param.strip_prefix("Q="))
                        .and_then(|v| v.trim().parse::<f32>().ok())
                        .is_some_and(|q| q <= 0.0)
                })
            })
        }))
}

fn portal_response(request: &Request, token: &str, sub: &Subscription, usage: Option<SubscriptionUsage>) -> ApiResult<Response> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use chain_panel::ctl::platform::xml;
    let base = routing_api::request_base(request).context("无法确定订阅的公网访问地址")?;
    let url = format!("{base}/subscription/{token}");
    let encoded: String = url::form_urlencoded::byte_serialize(url.as_bytes()).collect();
    let shadowrocket = STANDARD.encode(&url);
    let expiry = usage.as_ref().and_then(|u| u.expires_at).or(sub.policy.expires_at);
    let expiry = expiry.map_or_else(|| "未设到期时间".to_owned(), |t| {
        let zone = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
        if let Ok(seconds) = i64::try_from(t) && let Some(date) = chrono::DateTime::from_timestamp(seconds, 0) {
            date.with_timezone(&zone).format("%Y-%m-%d %H:%M:%S（北京时间）").to_string()
        } else {
            format!("Unix 时间戳 {t}")
        }
    });
    let traffic = match usage {
        Some(usage) => {
            let used = usage.upload.saturating_add(usage.download);
            let bytes = |n: u64| {
                for (unit, size) in [("TiB", 1 << 40), ("GiB", 1 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)] {
                    if n >= size { return format!("{:.2} {unit}", n as f64 / size as f64); }
                }
                format!("{n} B")
            };
            match usage.total {
                Some(total) => format!("已用 {} / 共 {}<progress aria-label=\"流量使用进度\" value=\"{}\" max=\"{}\"></progress>",
                    bytes(used), bytes(total), used.min(total), total.max(1)),
                None => format!("已用 {} · 不限量", bytes(used)),
            }
        }
        None if !sub.external_ids.is_empty() => "包含外部代理，无法统一统计所有成员的用量与额度。".into(),
        None => "暂无统一用量与额度，请分别查看各成员的流量信息。".into(),
    };
    let body = format!(include_str!("subscription_portal.html"), name = xml(&sub.name), url = xml(&url),
        encoded = encoded, shadowrocket = shadowrocket, traffic = traffic, expiry = expiry);
    Ok(([("vary", "Accept, User-Agent")], axum::response::Html(body)).into_response())
}

pub async fn subscription(State(app): State<App>, Path(token): Path<String>, request: Request) -> ApiResult<Response> {
    let at = now();
    let peer = client_ip_from_request(&request);
    rental_public::count_request(&PULLS, peer, at, 60, "订阅拉取")?;
    let token_hash = digest(&token);
    let headers = request.headers();
    let ip = peer.to_string();
    let user_agent = client_header(headers, "user-agent", 200);
    let hwid = client_header(headers, "x-hwid", 120);
    let mut parts = Vec::new();
    let hwid_hash = (!hwid.is_empty()).then(|| digest(&hwid));
    if let Some(hash) = &hwid_hash {
        parts.push(format!("HWID {}", &hash[..8]));
    }
    parts.extend(["x-device-model", "x-device-os", "x-ver-os"].map(|name| client_header(headers, name, 120))
        .into_iter().filter(|s| !s.is_empty()));
    let device = parts.join(" · ").chars().take(120).collect();
    let key = match hwid_hash {
        None => ip_ua_key(peer, &user_agent),
        Some(hash) => format!("hwid:{hash}"),
    };
    let ua = user_agent.to_lowercase();
    let client = SubscriptionClient { key, ip, user_agent, device, first_seen: at, last_seen: at, pulls: 1 };
    let (id, line_ids, doc, externals, userinfo, format, routing) = {
        let mut store = app.store.lock().unwrap();
        let index = store.doc.subscriptions.iter().position(|s| equal(&s.token_hash, &token_hash))
            .ok_or_else(|| error(StatusCode::NOT_FOUND, "订阅不存在或已撤销"))?;
        let query = axum::extract::Query::<FormatQuery>::try_from_uri(request.uri());
        let detected = SubscriptionFormat::detect_ua(&ua);
        let preview = query.as_ref().is_ok_and(|q| browser_preview(q, &hwid, detected, headers));
        let next = authorize_pull(&mut store, index, &client, &ua, preview)?;
        if preview {
            let usage = subscription_usage(&store.doc, &next, at);
            drop(store);
            return portal_response(&request, &token, &next, usage);
        }
        let format = query.map_err(|e| error(StatusCode::BAD_REQUEST, &e.body_text()))?
            .format.or(detected).unwrap_or_default();
        let routing = match (&next.routing_profile_id, format) {
            (Some(pid), SubscriptionFormat::Mihomo) => Some(routing_api::CompileState::load(&mut store, &app, pid, None)?),
            _ => None,
        };
        let externals = ordered_members(&next.external_ids, store.doc.externals.iter().map(|e| (&e.id, e)))
            .cloned().collect::<Vec<_>>();
        let userinfo = subscription_userinfo(&store.doc, &next, at);
        (next.id, next.line_ids, store.doc.applied_view(), externals, userinfo, format, routing)
    };

    let (mime, filename, body) = if let Some(routing) = routing {
        let base = routing_api::provider_base(&request, &token_hash);
        let compiled = routing.render(app.clone(), doc, line_ids, externals, base, None).await?;
        ("application/yaml; charset=utf-8", "attachment; filename=chain-panel.yaml", compiled.yaml)
    } else {
        let enabled = doc.lines.iter().filter(|l| l.enabled).map(|l| (&l.id, l));
        let lines = ordered_members(&line_ids, enabled).collect::<Vec<_>>();
        format.render_mixed(&lines, &externals, &doc)?
    };
    let mut response = body.into_response();
    let headers = response.headers_mut();
    headers.insert("content-type", HeaderValue::from_static(mime));
    headers.insert("content-disposition", HeaderValue::from_static(filename));
    headers.insert("vary", HeaderValue::from_static("Accept, User-Agent"));
    headers.insert("profile-update-interval", HeaderValue::from_static("24"));
    if let Some(info) = userinfo {
        headers.insert("subscription-userinfo", HeaderValue::from_str(&info).context("订阅用量头无效")?);
    }
    record_pull(&mut app.store.lock().unwrap(), &id, &token_hash, client, &ua)?;
    Ok(response)
}
pub fn alerts(doc: &Document) -> Vec<Value> {
    let mut alerts = vec![];
    let at = now();
    for node in &doc.nodes {
        if node.report.system["certificate"]["ok"] == false {
            alerts.push(json!({"id":format!("cert-{}",node.id),"level":"error","message":format!("{}：证书续期失败，请检查域名解析、80 端口或 Cloudflare DNS-01 凭据及 Agent 日志",node.name)}));
        }
        if at.saturating_sub(node.seen) >= 15 {
            alerts.push(json!({"id":format!("node-{}",node.id),"level":"warning","message":format!("{}：服务器离线或尚未接入",node.name)}));
        } else if !node.report.error.is_empty() {
            alerts.push(json!({"id":format!("node-{}",node.id),"level":"error","message":format!("{}：{}",node.name,node.report.error)}));
        }
    }
    for line in &doc.lines {
        if let Some(ratio) = chain_panel::rental::quota_ratio(doc, line, at)
            && ratio >= 0.8
        {
            alerts.push(json!({"id":format!("quota-{}",line.id),"level":if ratio>=1.0 {"error"} else {"warning"},"message":format!("{}：{}，本周期额度已使用 {:.1}%",line.name,if ratio>=1.0 {"额度用尽"} else if ratio>=0.95 {"接近流量上限"} else {"流量提醒"},ratio*100.0)}));
        }
        if let Some(check) = doc.checks.get(&line.id) {
            if check["ok"] == false {
                alerts.push(json!({"id":format!("check-{}",line.id),"level":"warning","message":format!("{}：最近一次连接检查未通过",line.name)}));
            }
        }
    }
    alerts
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn issued(dir: &std::path::Path) -> (App, String, String) {
        let app = fleet_api::tests::app(dir);
        app.store.lock().unwrap().doc = rental_public::tests::document();
        let (id, token) = issue(&app, json!({"name":"测试订阅","line_ids":["one"]})).await;
        (app, id, token)
    }

    async fn issue(app: &App, input: Value) -> (String, String) {
        let Json(result) = subscribe(State(app.clone()), Json(serde_json::from_value(input).unwrap())).await.unwrap();
        let token = result["path"].as_str().unwrap().strip_prefix("/subscription/").unwrap().to_owned();
        (result["id"].as_str().unwrap().to_owned(), token)
    }

    async fn members(app: &App, id: &str, mut fields: Value) -> ApiResult<Json<Value>> {
        fields["name"] = json!("订阅");
        fields["policy"] = json!({});
        update_subscription(State(app.clone()), Path(id.into()), Json(serde_json::from_value(fields)?)).await
    }

    async fn pull(app: &App, token: &str, ip: &str, ua: &str, hwid: &str) -> ApiResult<Response> {
        let peer = std::net::SocketAddr::new(ip.parse().unwrap(), 1234);
        let request = Request::builder().extension(axum::extract::ConnectInfo(peer))
            .header("user-agent", ua).header("x-hwid", hwid)
            .header("x-device-model", "Phone").header("x-device-os", "OS").header("x-ver-os", "17")
            .body(axum::body::Body::empty()).unwrap();
        subscription(State(app.clone()), Path(token.into()), request).await
    }

    async fn policy(app: &App, id: &str, value: Value) {
        let input = serde_json::from_value(json!({"name":"新名称","policy":value})).unwrap();
        let Json(_) = update_subscription(State(app.clone()), Path(id.into()), Json(input)).await.unwrap();
    }

    #[tokio::test]
    async fn client_routing_external_only_and_mixed_subscriptions_export_in_member_order() -> Result<()> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use percent_encoding::percent_decode_str;
        let dir = tempfile::tempdir()?;
        let app = fleet_api::tests::app(dir.path());
        let mut doc = rental_public::tests::document();
        for line in &mut doc.applied_lines { line.name = "同名".into(); }
        let vmess = json!({"v":"2","ps":"旧名称","net":"tcp","add":"vm.example","port":"1443",
            "id":id(),"aid":0,"scy":"auto","tls":"tls","fp":"firefox","alpn":"h2","udp":false});
        let https = "https://user:p%40ss@ext.example:8443?sni=tls.example&tfo=true&allowInsecure=true";
        let mut draft = doc.lines[0].clone();
        draft.id = "draft".into();
        let mut disabled = doc.applied_lines[0].clone();
        disabled.id = "disabled".into();
        disabled.enabled = false;
        doc.lines.extend([draft, disabled.clone()]);
        doc.applied_lines.push(disabled);
        doc.externals = vec![
            External { id:"vm".into(), name:"同名".into(), url:format!("vmess://{}", STANDARD.encode(vmess.to_string())) },
            External { id:"web".into(), name:"REJECT-DROP".into(), url:format!("{https}#old") },
        ];
        app.store.lock().unwrap().doc = doc;
        let (id, token) = issue(&app, json!({"name":"外部订阅","external_ids":["web","vm","web"],"routing_profile_id":" preset-minimal "})).await;
        for mixed in [false, true] {
            let expected = if mixed {
                let Json(_) = members(&app, &id, json!({"line_ids":["draft","two","disabled","one","two"]})).await.unwrap();
                vec!["同名","同名 · one","REJECT-DROP · web","同名 · vm"]
            } else {
                vec!["REJECT-DROP · web","同名"]
            };
            let view = &snapshot(&app.store.lock().unwrap())["subscriptions"][0];
            assert_eq!(view["line_ids"], if mixed { json!(["draft","two","disabled","one"]) } else { json!([]) });
            assert_eq!(view["external_ids"], json!(["web","vm"]));
            assert_eq!(view["routing_profile_id"], "preset-minimal");
            if mixed {
                let mut store = app.store.lock().unwrap();
                store.doc.subscriptions[0].line_ids.push("two".into());
                store.save()?;
                store.doc = load_document(&store.conn)?;
            }
            let web = expected.len() - 2;
            for ua in ["Mihomo", "Loon", "sing-box"] {
                let response = pull(&app, &token, "192.0.2.61", ua, "same-device").await.unwrap();
                assert!(!response.headers().contains_key("subscription-userinfo"));
                let body = axum::body::to_bytes(response.into_body(), 65536).await?;
                if ua == "Loon" {
                    let decoded = String::from_utf8(STANDARD.decode(body)?)?;
                    let links: Vec<_> = decoded.lines().collect();
                    assert_eq!(links.len(), expected.len());
                    for (i, link) in links[..=web].iter().enumerate() {
                        let (base, name) = link.split_once('#').unwrap();
                        assert_eq!(percent_decode_str(name).decode_utf8()?, expected[i]);
                        if i == web { assert_eq!(base, https); }
                        else { assert_eq!(url::Url::parse(base)?.port(), Some(444 - i as u16)); }
                    }
                    let data: Value = serde_json::from_slice(&STANDARD.decode(links[web + 1].strip_prefix("vmess://").unwrap())?)?;
                    let mut renamed = vmess.clone();
                    renamed["ps"] = json!(expected[web + 1]);
                    assert_eq!(data, renamed);
                } else {
                    let (nodes, name) = if ua == "Mihomo" {
                        (serde_yaml_ng::from_slice::<Value>(&body)?["proxies"].clone(), "name")
                    } else { (serde_json::from_slice::<Value>(&body)?["outbounds"].clone(), "tag") };
                    let nodes = nodes.as_array().unwrap();
                    assert_eq!(nodes.iter().map(|n| n[name].as_str().unwrap()).collect::<Vec<_>>(), expected);
                    assert_eq!(nodes[web]["password"], "p@ss");
                    if ua == "sing-box" {
                        assert_eq!(nodes[web]["tls"]["insecure"], true);
                        assert_eq!(nodes[web]["tcp_fast_open"], true);
                        assert_eq!(nodes[web + 1]["network"], "tcp");
                    }
                }
            }
        }
        let Json(_) = members(&app, &id, json!({"line_ids":["one"],"routing_profile_id":"preset-complex"})).await.unwrap();
        let response = pull(&app, &token, "192.0.2.61", "Mihomo", "same-device").await.unwrap();
        assert!(!response.headers().contains_key("subscription-userinfo"));
        assert_eq!(app.store.lock().unwrap().doc.subscriptions[0].routing_profile_id.as_deref(), Some("preset-complex"));
        let Json(_) = members(&app, &id, json!({"external_ids":[],"routing_profile_id":"  "})).await.unwrap();
        assert!(pull(&app, &token, "192.0.2.61", "Mihomo", "same-device").await.unwrap().headers().contains_key("subscription-userinfo"));
        let sub = &load_document(&app.store.lock().unwrap().conn)?.subscriptions[0];
        assert_eq!(sub.routing_profile_id, None);
        assert!(serde_json::to_value(sub)?.get("external_ids").is_none());
        assert_eq!(sub.clients[0].pulls, 8);
        Ok(())
    }

    #[tokio::test]
    async fn incompatible_member_fails_the_entire_pull_and_empty_subscription_can_be_repaired() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (app, mixed, token) = issued(dir.path()).await;
        let Json(ext) = add_external(State(app.clone()), Json(ExternalInput { name:"上游 SSR".into(),
            url:"{type: ssr, server: proxy.example, port: 443, cipher: aes-128-cfb, password: test, obfs: plain, protocol: origin}".into() })).await.unwrap();
        let ext_id = ext["id"].as_str().unwrap();
        let (only, shell_token) = issue(&app, json!({"name":"外部订阅","external_ids":[ext_id]})).await;
        let Json(_) = members(&app, &mixed, json!({"external_ids":[ext_id]})).await.unwrap();
        let Json(single) = external_export(State(app.clone()), Path(ext_id.into())).await.unwrap();
        assert_eq!(single["share"], ext["url"]);
        assert!(single["share"].as_str().unwrap().starts_with("mihomo://"));
        let response = pull(&app, &token, "192.0.2.62", "Mihomo", "device").await.unwrap();
        let body: Value = serde_yaml_ng::from_slice(&axum::body::to_bytes(response.into_body(), 65536).await?)?;
        assert_eq!(body["proxies"][1]["type"], "ssr");
        assert_eq!(body["proxies"][1]["obfs"], "plain");
        let before = app.store.lock().unwrap().doc.subscriptions.clone();
        for ua in ["Loon", "sing-box"] {
            let err = pull(&app, &token, "192.0.2.62", ua, "device").await.unwrap_err();
            assert_eq!(err.0, StatusCode::BAD_REQUEST);
            assert!(err.1.contains("上游 SSR") && err.1.contains("Mihomo"));
        }
        for (fields, message) in [
            (json!({"line_ids":["missing"]}), "订阅引用了不存在的代理线路"),
            (json!({"external_ids":["missing"]}), "订阅引用了不存在的外部代理"),
            (json!({"line_ids":[],"external_ids":[]}), "请至少选择一条代理线路或外部代理"),
        ] {
            let err = members(&app, &mixed, fields.clone()).await.unwrap_err();
            assert_eq!((err.0, err.1.as_str()), (StatusCode::BAD_REQUEST, message));
            let mut input = fields;
            input["name"] = json!("无效订阅");
            let err = subscribe(State(app.clone()), Json(serde_json::from_value(input)?)).await.unwrap_err();
            assert_eq!((err.0, err.1.as_str()), (StatusCode::BAD_REQUEST, message));
        }
        {
            let store = app.store.lock().unwrap();
            assert_eq!(store.doc.subscriptions, before);
            assert_eq!(load_document(&store.conn)?.subscriptions, before);
        }
        let Json(_) = remove_external(State(app.clone()), Path(ext_id.into())).await.unwrap();
        {
            let mut store = app.store.lock().unwrap();
            store.doc = load_document(&store.conn)?;
            assert!(store.doc.subscriptions.iter().all(|s| s.external_ids.is_empty()));
            assert!(store.doc.subscriptions[1].line_ids.is_empty());
        }
        assert!(pull(&app, &token, "192.0.2.62", "Mihomo", "device").await.is_ok());
        let err = pull(&app, &shell_token, "192.0.2.62", "Mihomo", "device").await.unwrap_err();
        assert_eq!((err.0, err.1.as_str()), (StatusCode::BAD_REQUEST, "没有已应用且启用的代理线路或外部代理"));
        assert!(members(&app, &only, json!({})).await.is_err());
        assert!(app.store.lock().unwrap().doc.subscriptions[1].clients.is_empty());
        let Json(_) = members(&app, &only, json!({"line_ids":["two"]})).await.unwrap();
        pull(&app, &shell_token, "192.0.2.62", "Mihomo", "device").await.unwrap();
        Ok(())
    }

    #[tokio::test]
    async fn p0_browser_previews_do_not_bind_devices_and_still_enforce_policy() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (app, id, token) = issued(dir.path()).await;
        let at = now();
        {
            let mut store = app.store.lock().unwrap();
            store.doc.applied_lines[0].limits.monthly_gib = Some(1.0);
            let lease = store.doc.rentals.get_mut("one").unwrap();
            lease.started_at = at;
            lease.expires_at = at + 3600;
            store.doc.nodes[0].report.traffic.insert("one".into(), Traffic {
                cycle_start: at, upload: 4, download: 5, ..Default::default()
            });
        }
        let settings = serde_json::from_value(json!({"name":"<测试 & 订阅>","policy":{"max_devices":1}}))?;
        let Json(_) = update_subscription(State(app.clone()), Path(id.clone()), Json(settings)).await.unwrap();
        let fetch = |key: &str, query: &str, ua: &str, accept: &str, hwid: &str| {
            let req = Request::builder().uri(format!("https://portal.example/subscription/{key}{query}"))
                .extension(axum::extract::ConnectInfo("192.0.2.117:1234".parse::<std::net::SocketAddr>().unwrap()))
                .header("accept", accept).header("user-agent", ua).header("x-hwid", hwid)
                .body(axum::body::Body::empty()).unwrap();
            subscription(State(app.clone()), Path(key.to_owned()), req)
        };
        let accept = "application/xhtml+xml, TEXT/HTML;q=0.9";
        let preview = || fetch(&token, "", "Mozilla/5.0 Safari", accept, "");
        app.store.lock().unwrap().conn.execute_batch("PRAGMA query_only=ON")?;
        for _ in 0..10 {
            let res = preview().await.unwrap();
            assert_eq!(res.headers()["content-type"], "text/html; charset=utf-8");
            assert_eq!(res.headers()["vary"], "Accept, User-Agent");
            let body = String::from_utf8(axum::body::to_bytes(res.into_body(), 65536).await?.to_vec())?;
            for text in ["&lt;测试 &amp; 订阅&gt;", "已用 9 B / 共 1.00 GiB", "（北京时间）", "data-url=\"https://portal.example/subscription/",
                "/assets/portal.js", "/assets/theme.js", "clash://install-config?", "sing-box://import-remote-profile?",
                "shadowrocket://add/sub://", "v2rayng://install-config?", "?format=mihomo", "?format=singbox", "?format=uri"] {
                assert!(body.contains(text), "{text}");
            }
            assert!(!body.contains("<script>"));
        }
        {
            let store = app.store.lock().unwrap();
            assert!(store.doc.subscriptions[0].clients.is_empty());
            assert!(load_document(&store.conn)?.subscriptions[0].clients.is_empty());
            store.conn.execute_batch("PRAGMA query_only=OFF")?;
        }
        let res = fetch(&token, "", "Clash/1", accept, "").await.unwrap();
        assert_eq!(res.headers()["vary"], "Accept, User-Agent");
        assert_eq!(res.headers()["content-type"], "application/yaml; charset=utf-8");
        assert_eq!(res.headers()["subscription-userinfo"], format!("upload=4; download=5; total=1073741824; expire={}", at + 3600));
        let bound = app.store.lock().unwrap().doc.subscriptions[0].clients.clone();
        assert_eq!(bound.len(), 1);
        assert_eq!(preview().await.unwrap().status(), StatusCode::OK);
        assert_eq!(load_document(&app.store.lock().unwrap().conn)?.subscriptions[0].clients, bound);
        for (query, ua, media, hwid) in [("?format=uri", "Mozilla", accept, ""), ("", "Mozilla", accept, "phone"),
            ("", "curl/8", accept, ""), ("", "Mozilla", "*/*", "")] {
            assert_eq!(fetch(&token, query, ua, media, hwid).await.unwrap_err().0, StatusCode::FORBIDDEN);
        }
        for rules in [json!({"blocked_ua":["safari"]}), json!({"allowed_ua":["mihomo"]}), json!({"expires_at":1})] {
            policy(&app, &id, rules).await;
            assert_eq!(preview().await.unwrap_err().0, StatusCode::FORBIDDEN);
        }
        assert_eq!(fetch("unknown", "", "Mozilla", accept, "").await.unwrap_err().0, StatusCode::NOT_FOUND);
        Ok(())
    }

    #[test]
    fn p0_client_and_command_line_agents_do_not_preview_html() {
        let mut headers = HeaderMap::new();
        headers.insert("accept", HeaderValue::from_static("text/html"));
        let query = FormatQuery { format: None };
        for ua in ["mihomo", "clash", "stash", "shadowrocket", "quantumult", "loon", "surge", "sing-box",
            "sfi/1", "sfa/1", "v2ray", "streisand", "nekobox", "nekoray", "hiddify", "karing", "surfboard",
            "flclash", "verge", "nyanpasu", "passwall", "openclash", "nikki", "curl/8", "wget/1", "go-http-client"] {
            assert!(!browser_preview(&query, "", SubscriptionFormat::detect_ua(ua), &headers), "{ua}");
        }
    }

    #[tokio::test]
    async fn batch5_subscription_formats_headers_bindings_and_rotation() -> Result<()> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let dir = tempfile::tempdir()?;
        let (app, id, token) = issued(dir.path()).await;
        let at = now();
        {
            let mut store = app.store.lock().unwrap();
            let d = &mut store.doc;
            d.applied_lines[0].limits.monthly_gib = Some(2.0);
            d.applied_lines[1].access.publish_host = "edge.example".into();
            d.applied_lines[1].access.publish_port = Some(8443);
            d.rentals.get_mut("one").unwrap().started_at = at;
            d.rentals.get_mut("one").unwrap().expires_at = at + 3600;
            d.nodes[0].report.traffic.insert("one".into(), Traffic { cycle_start:at, upload:4, download:5, ..Default::default() });
        }
        let fetch = |query: &str, ua: &str| {
            let peer = axum::extract::ConnectInfo("192.0.2.51:80".parse::<std::net::SocketAddr>().unwrap());
            let request = Request::builder().uri(format!("/subscription/{token}{query}")).extension(peer)
                .header("user-agent", ua).body(axum::body::Body::empty()).unwrap();
            subscription(State(app.clone()), Path(token.clone()), request)
        };
        let before = fetch("", "Mihomo").await.unwrap();
        assert_eq!(before.headers()["subscription-userinfo"], format!("upload=4; download=5; total=2147483648; expire={}", at + 3600));
        assert_eq!(before.headers()["profile-update-interval"], "24");
        for invalid in [json!([]), json!(["missing"])] {
            let settings = serde_json::from_value(json!({"name":"bad","policy":{},"line_ids":invalid}))?;
            assert!(update_subscription(State(app.clone()), Path(id.clone()), Json(settings)).await.is_err());
        }
        let settings = serde_json::from_value(json!({"name":"combined","policy":{"blocked_ua":["blocked"]},"line_ids":["one","two"]}))?;
        let Json(_) = update_subscription(State(app.clone()), Path(id.clone()), Json(settings)).await.unwrap();
        for (query, ua, mime) in [
            ("", "Loon/1", "text/plain; charset=utf-8"), ("?format=singbox", "Clash", "application/json"),
            ("", "SFI/1.2", "application/json"), ("?format=uri", "sing-box", "text/plain; charset=utf-8"),
            ("", "Shadowrocket Clash", "application/yaml; charset=utf-8"), ("?format=mihomo", "Shadowrocket", "application/yaml; charset=utf-8"),
        ] {
            let response = fetch(query, ua).await.unwrap();
            assert_eq!(response.headers()["content-type"], mime);
            assert!(!response.headers().contains_key("subscription-userinfo"));
            let body = axum::body::to_bytes(response.into_body(), 65536).await?;
            if mime.starts_with("text/") {
                let decoded = String::from_utf8(STANDARD.decode(body)?)?;
                let d = app.store.lock().unwrap().doc.applied_view();
                assert_eq!(decoded, d.lines.iter().map(|l| share(l, &d)).collect::<Result<Vec<_>>>()?.join("\n"));
            } else if mime == "application/json" {
                let v: Value = serde_json::from_slice(&body)?;
                let nodes = v["outbounds"].as_array().unwrap();
                assert_eq!(nodes.len(), 2);
                assert_eq!(nodes[1], json!({"type":"trojan","tag":"two","server":"edge.example","server_port":8443,"password":"secret",
                    "tls":{"enabled":true,"server_name":"proxy.example"}}));
            } else {
                let v: Value = serde_yaml_ng::from_slice(&body)?;
                assert_eq!(v["proxies"].as_array().unwrap().len(), 2);
                assert_eq!(v["proxies"][1]["server"], "edge.example");
                assert_eq!(v["proxies"][1]["port"], 8443);
                assert_eq!(v["proxy-groups"][1]["type"], "url-test");
            }
        }
        assert_eq!(fetch("?format=invalid", "Test").await.unwrap_err().0, StatusCode::BAD_REQUEST);
        assert_eq!(fetch("", "blocked").await.unwrap_err().0, StatusCode::FORBIDDEN);
        let before = app.store.lock().unwrap().doc.subscriptions[0].clone();
        let key = before.clients[0].key.clone();
        let Json(_) = unbind_client(State(app.clone()), Path(id.clone()), Json(ClientKey {key:key.clone()})).await.unwrap();
        let Json(issued) = rotate_subscription(State(app.clone()), Path(id)).await.unwrap();
        let rotated = issued["path"].as_str().unwrap().strip_prefix("/subscription/").unwrap();
        assert_ne!(rotated, token);
        assert_eq!(fetch("", "Mihomo").await.unwrap_err().0, StatusCode::NOT_FOUND);
        {
            let store = app.store.lock().unwrap();
            let s = &load_document(&store.conn)?.subscriptions[0];
            assert_eq!(s.clients, before.clients.into_iter().filter(|c| c.key != key).collect::<Vec<_>>());
            assert_eq!(s.rejected, before.rejected);
            assert_eq!(s.token_hash, digest(rotated));
        }
        pull(&app, rotated, "192.0.2.52", "Mihomo", "").await.unwrap();
        Ok(())
    }

    #[test]
    fn batch5_singbox_protocols_preserve_authentication_and_transport() -> Result<()> {
        let doc = rental_public::tests::document().applied_view();
        let mut line = doc.lines[0].clone();
        line.access.username = "user".into();
        line.access.method = "aes-256-gcm".into();
        for (protocol, kind) in [(Protocol::Http,"http"), (Protocol::Socks,"socks"), (Protocol::Trojan,"trojan"),
            (Protocol::Shadowsocks,"shadowsocks"), (Protocol::Vmess,"vmess"), (Protocol::Tuic,"tuic"),
            (Protocol::Hysteria2,"hysteria2"), (Protocol::Vless,"vless")] {
            line.access.protocol = protocol;
            line.access.tls.mode = match kind { "vless" => "reality", "socks"|"shadowsocks" => "", _ => "manual" }.into();
            let (_,_,body) = SubscriptionFormat::Singbox.render(&[&line], &doc)?;
            let value: Value = serde_json::from_str(&body)?;
            let node = &value["outbounds"][0];
            assert_eq!(node["type"],kind);
            assert_eq!(node["server_port"],443);
            match kind {
                "vless" => {
                    assert_eq!(node["tls"]["reality"]["public_key"],"public");
                    assert_eq!(node["flow"],"xtls-rprx-vision");
                }
                "vmess" => assert_eq!(node["security"],"auto"),
                "shadowsocks" => assert_eq!(node["method"],"aes-256-gcm"),
                "tuic" => assert_eq!(node["congestion_control"],"bbr"),
                "hysteria2" => assert_eq!(node["tls"]["alpn"],json!(["h3"])),
                "http"|"socks" => assert_eq!(node["username"],"user"),
                _ => assert_eq!(node["password"],"secret"),
            }
        }
        line.access.transport.network = "xhttp".into();
        assert!(SubscriptionFormat::Singbox.render(&[&line], &doc).unwrap_err().to_string().contains("XHTTP"));
        Ok(())
    }

    #[test]
    fn subscription_and_alerts_follow_one_time_usage_across_months_and_reset() {
        let mut doc = rental_public::tests::document();
        doc.rentals.remove("one");
        let line = &mut doc.applied_lines[0];
        line.limits = Limits {monthly_gib:Some(1.0), quota_cycle:QuotaCycle::OneTime, ..Default::default()};
        let used = 1_u64 << 30;
        let at = 1_800_000_000;
        doc.nodes[0].report.traffic.insert("one".into(), Traffic {cycle_start:1, download:used, ..Default::default()});
        let sub = Subscription {line_ids:vec!["one".into()], ..Default::default()};
        for at in [at, at + 32 * 86400] {
            assert_eq!(subscription_usage(&doc, &sub, at).unwrap().download, used);
            assert_eq!(rental::quota_ratio(&doc, &doc.applied_lines[0], at), Some(1.0));
        }
        doc.applied_lines[0].limits.quota_reset_at = at;
        assert_eq!(subscription_usage(&doc, &sub, at).unwrap().download, 0);
        assert_eq!(rental::quota_ratio(&doc, &doc.applied_lines[0], at), Some(0.0));
    }

    #[test]
    fn batch5_userinfo_uses_the_whole_plan_and_current_ledger() {
        let mut doc = rental_public::tests::document();
        let plan: plans::Plan = serde_json::from_value(json!({"id":"p","name":"team","customer_id":"c","monthly_gib":1.0,
            "members":[{"id":"m","name":"m","line_ids":["one","two"],"monthly_gib":null}]})).unwrap();
        let key = plan.key();
        let at = now();
        doc.rentals.insert(key.clone(), Rental {started_at:at,..Default::default()});
        doc.customer_plans.push(plan);
        doc.customer_ledgers.insert(key.clone(), chain_panel::resources::Ledger {cycle:at,
            allocations:[("server".into(), chain_panel::resources::Allocation {granted:999,used:123,..Default::default()})].into(), ..Default::default()});
        let mut sub: Subscription = serde_json::from_value(json!({"id":"s","name":"sub","line_ids":["one"],"token_hash":"","created":0})).unwrap();
        assert_eq!(subscription_userinfo(&doc,&sub,at).unwrap(), "upload=0; download=123; total=1073741824");
        doc.customer_ledgers.get_mut(&key).unwrap().cycle -= 1;
        assert_eq!(subscription_userinfo(&doc,&sub,at).unwrap(), "upload=0; download=0; total=1073741824");
        sub.line_ids.push("other".into());
        assert!(subscription_userinfo(&doc,&sub,at).is_none());
        doc.customer_plans.clear();
        sub.line_ids.truncate(1);
        assert_eq!(subscription_userinfo(&doc,&sub,at).unwrap(), "upload=0; download=0; expire=2");
    }

    #[test]
    fn subscription_rules_normalize_once_and_reject_invalid_limits() {
        let mut policy: SubscriptionPolicy = serde_json::from_value(json!({
            "allowed_ua":[" Clash ", "cLaSh", "", "猫".repeat(80)], "max_devices":200
        })).unwrap();
        normalize_policy(&mut policy).unwrap();
        assert_eq!(policy.allowed_ua, vec!["Clash", &"猫".repeat(80)]);
        for invalid in [json!({"max_devices":0}), json!({"max_devices":201}), json!({"expires_at":0}),
            json!({"blocked_ua":["a\tb"]}), json!({"allowed_ua":["猫".repeat(81)]}),
            json!({"allowed_ua": (0..33).map(|i| format!("ua{i}")).collect::<Vec<_>>()})] {
            assert!(normalize_policy(&mut serde_json::from_value(invalid).unwrap()).is_err());
        }
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", HeaderValue::from_bytes(" A\t猫犬 ".as_bytes()).unwrap());
        assert_eq!(client_header(&headers, "user-agent", 2), "A猫");
    }

    #[tokio::test]
    async fn pull_tracks_devices_applies_ordered_rules_and_reset_releases_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let (app, id, token) = issued(dir.path()).await;
        let peer = "198.51.100.11";
        let ua = "Clash/Mihomo";
        let first = pull(&app, &token, "::ffff:198.51.100.11", ua, "private-hwid").await.unwrap();
        assert_eq!(first.headers()["content-type"], "application/yaml; charset=utf-8");
        assert!(String::from_utf8(axum::body::to_bytes(first.into_body(), 65536).await.unwrap().to_vec()).unwrap().contains("proxies:"));
        {
            let store = app.store.lock().unwrap();
            let sub = &store.doc.subscriptions[0];
            let c = &sub.clients[0];
            let expected_key = format!("hwid:{}", digest("private-hwid"));
            assert_eq!((&*c.ip, &*c.user_agent, &*c.key, c.pulls), (peer, ua, &*expected_key, 1));
            assert!(c.device.contains("Phone · OS · 17") && c.device.contains("HWID") && !c.device.contains("private-hwid"));
            let view = &snapshot(&store)["subscriptions"][0];
            assert_eq!(view["clients"][0]["pulls"], 1);
            assert_eq!(view["clients"][0]["key"], expected_key);
            assert!(!view.to_string().contains("private-hwid"));
            assert!(view.get("token_hash").is_none());
        }
        policy(&app, &id, json!({"max_devices":1,"allowed_ua":[" clash "],"blocked_ua":["BROWSER"]})).await;
        let peer2 = "198.51.100.12";
        pull(&app, &token, peer2, ua, "private-hwid").await.unwrap();
        for (raw, reason, message) in [("Clash Browser", "禁止的客户端或浏览器", "当前客户端或浏览器被禁止拉取此订阅"),
            ("", "非允许的客户端", "请使用允许的代理客户端更新订阅"), ("Other", "非允许的客户端", "请使用允许的代理客户端更新订阅"),
            ("cLaSh", "超出设备数量上限", "订阅绑定设备数量已达上限")] {
            let err = pull(&app, &token, peer2, raw, "new-device").await.unwrap_err();
            assert_eq!((err.0, err.1.as_str()), (StatusCode::FORBIDDEN, message));
            let store = app.store.lock().unwrap();
            let s = &store.doc.subscriptions[0];
            assert_eq!((s.clients.len(), s.clients[0].pulls, s.clients[0].ip.as_str()), (1, 2, peer2));
            assert_eq!((&*s.rejected[0].reason, &*s.rejected[0].ip, &*s.rejected[0].user_agent), (reason, peer2, raw));
        }
        policy(&app, &id, json!({"expires_at":now(), "blocked_ua":["clash"]})).await;
        assert_eq!(pull(&app, &token, peer, ua, "").await.unwrap_err().1, "此订阅链接已过期");
        assert_eq!(app.store.lock().unwrap().doc.subscriptions[0].rejected[0].reason, "订阅已过期");
        policy(&app, &id, json!({"max_devices":1})).await;
        let Json(_) = reset_subscription_clients(State(app.clone()), Path(id)).await.unwrap();
        {
            let store = app.store.lock().unwrap();
            assert!(store.doc.subscriptions[0].clients.is_empty() && store.doc.subscriptions[0].rejected.is_empty());
        }
        pull(&app, &token, peer, ua, "").await.unwrap();
        {
            let mut store = app.store.lock().unwrap();
            let c = &mut store.doc.subscriptions[0].clients[0];
            assert_eq!(c.key, "ip-ua:198.51.100.11|clash");
            c.last_seen = now() - 7 * 86400;
        }
        pull(&app, &token, peer2, ua, "").await.unwrap();
        assert_eq!(pull(&app, &token, peer, ua, "").await.unwrap_err().0, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn device_limit_keeps_bindings_beyond_the_recent_detail_window() {
        let dir = tempfile::tempdir().unwrap();
        let (app, id, token) = issued(dir.path()).await;
        policy(&app, &id, json!({"max_devices":33})).await;
        let peer = "198.51.100.41";
        for n in 0..33 {
            pull(&app, &token, peer, "Clash", &format!("device{n}")).await.unwrap();
        }
        assert_eq!(pull(&app, &token, peer, "Clash", "device33").await.unwrap_err().1, "订阅绑定设备数量已达上限");
        {
            let mut store = app.store.lock().unwrap();
            store.doc = load_document(&store.conn).unwrap();
            let s = &store.doc.subscriptions[0];
            assert_eq!(s.clients.len(), 33);
            assert_eq!(snapshot(&store)["subscriptions"][0]["clients"].as_array().unwrap().len(), 33);
        }
        pull(&app, &token, "198.51.100.42", "Clash", "device0").await.unwrap();
        assert_eq!(app.store.lock().unwrap().doc.subscriptions[0].clients[0].pulls, 2);
        for n in 0..18 {
            assert_eq!(pull(&app, &token, peer, &format!("UA{n}"), "new").await.unwrap_err().0, StatusCode::FORBIDDEN);
        }
        {
            let store = app.store.lock().unwrap();
            let denied = &store.doc.subscriptions[0].rejected;
            assert_eq!((denied.len(), &*denied[0].user_agent, &*denied[15].user_agent), (16, "UA17", "UA2"));
        }
        let Json(_) = reset_subscription_clients(State(app.clone()), Path(id)).await.unwrap();
        assert!(app.store.lock().unwrap().doc.subscriptions[0].clients.is_empty());
        pull(&app, &token, peer, "Clash", "new").await.unwrap();
    }

    #[tokio::test]
    async fn failed_pulls_restore_the_subscription_and_invalid_tokens_do_not_write() {
        let dir = tempfile::tempdir().unwrap();
        let (app, id, token) = issued(dir.path()).await;
        let peer = "198.51.100.21";
        pull(&app, &token, peer, "Mihomo", "a").await.unwrap();
        policy(&app, &id, json!({"max_devices":1})).await;
        let before = {
            let store = app.store.lock().unwrap();
            store.conn.execute_batch("PRAGMA query_only=ON").unwrap();
            store.doc.subscriptions[0].clone()
        };
        assert_eq!(pull(&app, "unknown", peer, "", "").await.unwrap_err().0, StatusCode::NOT_FOUND);
        for hwid in ["a", "b"] {
            assert_eq!(pull(&app, &token, peer, "changed", hwid).await.unwrap_err().0, StatusCode::INTERNAL_SERVER_ERROR);
            let store = app.store.lock().unwrap();
            assert_eq!(store.doc.subscriptions[0], before);
            assert_eq!(load_document(&store.conn).unwrap().subscriptions[0], before);
        }
        app.store.lock().unwrap().doc.applied_lines.clear();
        assert!(pull(&app, &token, peer, "Mihomo", "a").await.unwrap_err().1.contains("没有已应用且启用的代理线路"));
        assert_eq!(app.store.lock().unwrap().doc.subscriptions[0], before);
    }

    #[tokio::test]
    async fn commit_rechecks_device_slots_and_token_after_rendering() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (app, id, token) = issued(dir.path()).await;
        let hash = digest(&token);
        policy(&app, &id, json!({"max_devices":1})).await;
        let device = |key: &str| SubscriptionClient {
            key:format!("hwid:{key}"), ip:"192.0.2.63".into(), user_agent:"Mihomo".into(),
            device:key.into(), first_seen:now(), last_seen:now(), pulls:1,
        };
        {
            let mut store = app.store.lock().unwrap();
            for key in ["a", "b"] { authorize_pull(&mut store, 0, &device(key), "mihomo", false).unwrap(); }
            record_pull(&mut store, &id, &hash, device("a"), "mihomo").unwrap();
            let before = store.doc.subscriptions.clone();
            store.conn.execute_batch("PRAGMA query_only=ON")?;
            assert_eq!(record_pull(&mut store, &id, &hash, device("b"), "mihomo").unwrap_err().0, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(store.doc.subscriptions, before);
            store.conn.execute_batch("PRAGMA query_only=OFF")?;
            assert_eq!(record_pull(&mut store, &id, &hash, device("b"), "mihomo").unwrap_err().0, StatusCode::FORBIDDEN);
            record_pull(&mut store, &id, &hash, device("a"), "mihomo").unwrap();
            let sub = &load_document(&store.conn)?.subscriptions[0];
            assert_eq!(sub.clients.len(), 1);
            assert_eq!(sub.clients[0].pulls, 2);
            assert_eq!(sub.rejected[0].reason, "超出设备数量上限");
        }
        let Json(_) = rotate_subscription(State(app.clone()), Path(id.clone())).await.unwrap();
        {
            let mut store = app.store.lock().unwrap();
            let before = store.doc.subscriptions.clone();
            assert_eq!(record_pull(&mut store, &id, &hash, device("a"), "mihomo").unwrap_err().0, StatusCode::NOT_FOUND);
            assert_eq!(store.doc.subscriptions, before);
        }
        let rotated_hash = app.store.lock().unwrap().doc.subscriptions[0].token_hash.clone();
        let Json(_) = revoke(State(app.clone()), Path(id.clone())).await.unwrap();
        let mut store = app.store.lock().unwrap();
        assert_eq!(record_pull(&mut store, &id, &rotated_hash, device("a"), "mihomo").unwrap_err().0, StatusCode::NOT_FOUND);
        assert!(load_document(&store.conn)?.subscriptions.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn batch3_pulls_only_write_their_row_and_reduced_limits_keep_the_newest_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let (app, id, token) = issued(dir.path()).await;
        let at = now();
        let addr = "2606:4700:a:b::1111";
        pull(&app, &token, addr, "Mihomo/1.0", "older-phone").await.unwrap();
        {
            let mut store = app.store.lock().unwrap();
            let s = &mut store.doc.subscriptions[0];
            s.clients[0].last_seen = at - 20 * 86400;
            let mut expired = s.clients[0].clone();
            expired.last_seen = at - 8 * 86400;
            expired.user_agent = "old".into();
            for i in 0..32 {
                expired.ip = format!("192.0.2.{i}");
                expired.key = format!("ip-ua:{}|old", expired.ip);
                s.clients.push(expired.clone());
            }
            store.save().unwrap();
            store.conn.execute_batch("CREATE TRIGGER forbid_state BEFORE UPDATE ON state BEGIN SELECT RAISE(ABORT,'pull rewrote state'); END;
                CREATE TRIGGER forbid_ledger BEFORE INSERT ON resource_ledgers BEGIN SELECT RAISE(ABORT,'pull rewrote ledger'); END;
                CREATE TRIGGER forbid_audit BEFORE INSERT ON operator_audit_log BEGIN SELECT RAISE(ABORT,'pull wrote audit'); END;").unwrap();
        }
        pull(&app, &token, addr, "Mihomo/1.0", "").await.unwrap();
        pull(&app, &token, "2606:4700:a:b::2222", "Mihomo/2.4 build", "").await.unwrap();
        {
            let store = app.store.lock().unwrap();
            let s = &store.doc.subscriptions[0];
            assert_eq!(s.clients[0].pulls, 2);
            assert_eq!(s.clients[1].key, format!("hwid:{}", digest("older-phone")));
            assert_eq!(s.clients.len(), 32);
            let summary = &snapshot(&store)["subscriptions"][0];
            assert_eq!(summary["active_client_count"], 2);
            assert_eq!(summary["total_client_count"], 32);
            store.conn.execute_batch("DROP TRIGGER forbid_state").unwrap();
        }
        policy(&app, &id, json!({"max_devices":1})).await;
        {
            let store = app.store.lock().unwrap();
            assert_eq!(snapshot(&store)["subscriptions"][0]["active_client_count"], 1);
            assert!(!load_document(&store.conn).unwrap().subscriptions[0].clients.iter().any(|c| c.key.starts_with("hwid:")));
            store.conn.execute_batch("CREATE TRIGGER forbid_state BEFORE UPDATE ON state BEGIN SELECT RAISE(ABORT,'pull rewrote state'); END").unwrap();
        }
        assert_eq!(pull(&app, &token, addr, "Mihomo", "older-phone").await.unwrap_err().0, StatusCode::FORBIDDEN);
        {
            let mut store = app.store.lock().unwrap();
            let s = &mut store.doc.subscriptions[0];
            let mut extra = s.clients[0].clone();
            extra.key = format!("hwid:{}", digest("excess"));
            extra.last_seen -= 1;
            s.clients.insert(0, extra);
        }
        assert_eq!(pull(&app, &token, addr, "Mihomo", "excess").await.unwrap_err().0, StatusCode::FORBIDDEN);
        pull(&app, &token, addr, "Mihomo/3.0", "").await.unwrap();
        let store = app.store.lock().unwrap();
        let saved = load_document(&store.conn).unwrap();
        assert_eq!(saved.subscriptions[0], store.doc.subscriptions[0]);
        assert_eq!(saved.subscriptions[0].rejected.len(), 2);
        let mut hwid = saved.subscriptions[0].clients[0].clone();
        hwid.key = "hwid:fixture".into();
        hwid.last_seen = at - 30 * 86400;
        assert!(!active_client(&hwid, at));
        assert!(active_client(&hwid, at-1));
    }

    #[tokio::test]
    async fn pull_rate_limit_counts_mapped_ipv4_as_the_same_source() {
        let dir = tempfile::tempdir().unwrap();
        let (app, _, _) = issued(dir.path()).await;
        for _ in 0..60 {
            assert_eq!(pull(&app, "unknown", "198.51.100.31", "", "").await.unwrap_err().0, StatusCode::NOT_FOUND);
        }
        assert_eq!(pull(&app, "unknown", "::ffff:198.51.100.31", "", "").await.unwrap_err().0, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(pull(&app, "unknown", "198.51.100.32", "", "").await.unwrap_err().0, StatusCode::NOT_FOUND);
    }

    #[test]
    fn quota_alerts_use_charged_current_cycle_and_applied_entry() {
        let at = now();
        let gib = 1_u64 << 30;
        let applied: Line = serde_json::from_value(json!({"id":"line","name":"proxy","kind":"vless",
            "hops":[{"node_id":"node","port":443,"uuid":"fixture"}],"limits":{"monthly_gib":1.0}})).unwrap();
        let mut node: Node = serde_json::from_value(json!({"id":"node","name":"node","host":"192.0.2.1",
            "token_hash":"","seen":at,"reality":{"target":"","server_name":"","private_key":"","public_key":"","short_id":""}})).unwrap();
        node.report.traffic.insert("line".into(), Traffic { cycle_start:rental::effective_cycle(None, &applied.limits, at).0, upload: 1, charged: Some(gib), ..Default::default() });
        let mut draft = applied.clone();
        draft.hops[0].node_id = "unsaved-entry".into();
        let mut doc = Document { nodes: vec![node], lines: vec![draft], applied_lines: vec![applied], ..Default::default() };
        let quota = |doc: &Document| alerts(doc).into_iter().filter(|a| a["id"] == "quota-line").collect::<Vec<_>>();
        let messages = quota(&doc);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["level"], "error");
        assert!(messages[0]["message"].as_str().unwrap().contains("100.0%"));

        let traffic = doc.nodes[0].report.traffic.get_mut("line").unwrap();
        traffic.charged = Some(0);
        traffic.upload = gib;
        traffic.blocked = true;
        assert!(quota(&doc).is_empty(), "停用或到期不能当作额度耗尽，也不能覆盖权威扣量");
        doc.nodes[0].report.traffic.get_mut("line").unwrap().charged = None;
        assert_eq!(quota(&doc).len(), 1, "旧 Agent 没有扣量字段时仍使用上下行合计");

        doc.rentals.insert("line".into(), Rental { started_at: at - 86400, expires_at: at + 86400, ..Default::default() });
        assert!(quota(&doc).is_empty(), "旧周期上报不能产生本周期额度告警");
    }
}
