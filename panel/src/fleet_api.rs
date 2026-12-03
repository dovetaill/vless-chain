use super::*;
use chain_panel::management::{self, Policy, Remote};
use futures_util::StreamExt;
#[path = "core_verification.rs"]
pub(super) mod core_verification;

use chain_panel::ctl::maintenance::{MAINTENANCE_SOCKET, maintenance_response};

pub(super) fn maintenance_installed() -> bool {
    std::path::Path::new(MAINTENANCE_SOCKET).exists()
        || std::path::Path::new("/etc/init.d/chain-maintenance").exists()
        || std::path::Path::new("/etc/systemd/system/chain-maintenance.socket").exists()
}

pub fn routes(router: Router<App>) -> Router<App> {
    router
        .route("/api/fleet", get(view))
        .route("/api/fleet/invite", post(invite))
        .route("/api/fleet/connect", post(connect))
        .route("/api/fleet/policy", post(set_policy))
        .route("/api/fleet/unbind", post(revoke))
        .route("/api/fleet/batch", post(batch))
        .route("/api/fleet/batch/{id}/resume", post(resume_batch))
        .route("/api/fleet/batch/{id}/archive", post(archive_batch))
        .route("/api/fleet/batch/{id}/verify/{remote_id}", post(recheck_batch))
        .route("/api/fleet/release/{version}", get(release_info))
        .route("/api/fleet/cores/{core}", get(core_releases))
        .route("/api/fleet/{id}", delete(disconnect))
        .route("/api/fleet/{id}/forward", post(forward))
        .route("/api/fleet/{id}/login", post(remote_login))
        .route("/api/federation/pair", post(pair))
        .route("/api/federation/state", get(remote_state))
        .route("/api/federation/document", get(probe_document))
        .route("/api/federation/policy", post(receive_policy))
        .route("/api/federation/revoke", post(revoke))
        .route("/api/federation/ticket", post(ticket))
        .route("/api/federation/login", post(exchange))
        .route("/api/federation/task", get(task_status).post(task_submit))
}
pub async fn view(State(app): State<App>) -> Json<Value> {
    let s = app.store.lock().unwrap();
    let f = &s.doc.fleet;
    let remotes: Vec<_> = f
        .remotes
        .iter()
        .map(|r| {
            json!({"id":r.id,"name":r.name,"url":r.url,
        "seen":r.seen,"error":r.error,"policy_error":r.policy_error,"snapshot":r.snapshot})
        })
        .collect();
    Json(
        json!({"server_now":now(),"remotes":remotes,"controller":f.controller_name,"policy":f.policy,"tasks":f.receipts}),
    )
}
async fn invite(State(app): State<App>) -> ApiResult<Json<Value>> {
    let code = secret();
    edit(&app, |d| {
        ensure!(d.fleet.controller_hash.is_empty(), "请先解除已有总控绑定");
        ensure!(
            d.fleet.remotes.is_empty(),
            "总控不能再作为下级面板接入；请先解除它管理的 VPS"
        );
        if d.fleet.instance_id.is_empty() {
            d.fleet.instance_id = id();
        }
        d.fleet.invitation_hash = digest(&code);
        d.fleet.invitation_expires = now() + 600;
        Ok(())
    })?;
    Ok(Json(json!({"code":code,"expires":now()+600})))
}
#[derive(Deserialize)]
struct Pair {
    code: String,
    name: String,
    controller_id: String,
}
async fn pair(
    State(app): State<App>,
    headers: HeaderMap,
    connect: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Json(input): Json<Pair>,
) -> ApiResult<Json<Value>> {
    let bucket = format!("pair:{}", client_ip(&headers, connect.map(|Extension(c)| c.0.ip())));
    app.auth.check_rate_limit(&bucket)?;
    let token = secret();
    if let Err(e) = edit(&app, |d| {
        ensure!(
            uuid::Uuid::parse_str(&input.controller_id).is_ok()
                && input.controller_id != d.fleet.instance_id,
            "不能接入自己"
        );
        ensure!(d.fleet.remotes.is_empty(), "不支持多级总控");
        ensure!(
            d.fleet.controller_hash.is_empty()
                && !d.fleet.invitation_hash.is_empty()
                && d.fleet.invitation_expires > now()
                && equal(&digest(&input.code), &d.fleet.invitation_hash),
            "接入码无效或已使用"
        );
        ensure!(
            !input.name.trim().is_empty() && input.name.len() <= 120,
            "总控名称无效"
        );
        d.fleet.invitation_hash.clear();
        d.fleet.invitation_expires = 0;
        d.fleet.controller_hash = digest(&token);
        d.fleet.controller_name = input.name;
        Ok(())
    }) {
        app.auth.record_failure(&bucket);
        return Err(e);
    }
    Ok(Json(
        json!({"token":token,"version":env!("CARGO_PKG_VERSION")}),
    ))
}
#[derive(Deserialize)]
struct Connect {
    name: String,
    url: String,
    code: String,
}
async fn connect(State(app): State<App>, Json(input): Json<Connect>) -> ApiResult<Json<Value>> {
    let url = management::panel_url(&input.url)?;
    let controller_id = edit(&app, |d| {
        ensure!(
            d.fleet.controller_hash.is_empty(),
            "已授权给其他总控的面板不能继续接入下级面板"
        );
        if d.fleet.instance_id.is_empty() {
            d.fleet.instance_id = id();
        }
        Ok(d.fleet.instance_id.clone())
    })?;
    {
        let s = app.store.lock().unwrap();
        if s.doc.fleet.remotes.iter().any(|r| r.url == url) {
            return Err(error(StatusCode::CONFLICT, "该面板已经接入"));
        }
    }
    if input.name.trim().is_empty() || input.name.len() > 120 {
        return Err(error(StatusCode::BAD_REQUEST, "名称无效"));
    }
    let mut remote = Remote {
        id: id(),
        name: input.name,
        url,
        token: String::new(),
        seen: now(),
        error: String::new(),
        policy_error: String::new(),
        snapshot: Value::Null,
    };
    let result = request(
        &remote,
        "POST",
        "/api/federation/pair",
        Some(json!({"code":input.code,"name":"Chain 总控","controller_id":controller_id})),
    )
    .await?;
    remote.token = result["token"]
        .as_str()
        .context("远端未返回接入令牌")?
        .into();
    let saved = edit(&app, |d| {
        ensure!(
            d.fleet.controller_hash.is_empty()
                && !d.fleet.remotes.iter().any(|r| r.url == remote.url),
            "接入期间授权状态发生变化，请重试"
        );
        d.fleet.invitation_hash.clear();
        d.fleet.remotes.push(remote.clone());
        Ok(())
    });
    if let Err(e) = saved {
        let _ = request(&remote, "POST", "/api/federation/revoke", Some(json!({}))).await;
        return Err(e);
    }
    Ok(Json(json!({"id":remote.id})))
}
pub fn remote(app: &App, id: &str) -> Result<Remote> {
    app.store
        .lock()
        .unwrap()
        .doc
        .fleet
        .remotes
        .iter()
        .find(|r| r.id == id)
        .cloned()
        .context("远端面板不存在")
}
pub async fn request(
    remote: &Remote,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<Value> {
    if method == "POST" && path == "/api/federation/task" {
        check_maintenance_version(&remote.snapshot, body.as_ref().unwrap_or(&Value::Null))?;
    }
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(if path.contains("/diagnostics/") || path == "/api/publish" {
            600
        } else if path.starts_with("/api/rules/") && path.ends_with("/update") {
            30
        } else if path.ends_with("/probe") {
            45
        } else {
            15
        }))
        .redirect(reqwest::redirect::Policy::none());
    if let Some(cert) = std::env::var_os("SSL_CERT_FILE") {
        builder = builder.add_root_certificate(reqwest::Certificate::from_pem(&std::fs::read(cert)?)?);
    }
    let client = builder.build()?;
    let mut request = client
        .request(method.parse()?, format!("{}{path}", remote.url))
        .header("x-chain-request", "1")
        .bearer_auth(&remote.token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let mut response = request
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("远端连接失败或超时（{}）；操作结果需重新查询", e.without_url()))?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 8 * 1024 * 1024,
            "远端响应超过 8 MiB"
        );
        bytes.extend_from_slice(&chunk);
    }
    let decoded = serde_json::from_slice::<Value>(&bytes).with_context(|| {
        format!("远端 HTTP {} 响应不是 JSON；可能正在重启或入口暂不可用，操作结果需重新查询", status.as_u16())
    }).and_then(|value| {
        ensure!(status.is_success(), "远端 HTTP {}：{}", status.as_u16(), value["error"].as_str().unwrap_or("请求失败"));
        Ok(value)
    });
    if status == StatusCode::SERVICE_UNAVAILABLE && path.split('?').next() == Some("/api/federation/task") {
        return decoded.context(status);
    }
    decoded
}
fn check_maintenance_version(state: &Value, request: &Value) -> Result<()> {
    let Some(version) = state["version"].as_str() else { return Ok(()) };
    let Ok(version) = chain_panel::ctl::package::version(version) else { return Ok(()) };
    let blocked = state["core_maintenance"]["blocked"].is_object();
    let core_upgrade = request["action"] == "core-upgrade";
    if (core_upgrade && version < [0, 2, 69])
        || (request["action"] == "upgrade" && blocked && version < [0, 2, 70])
    {
        if blocked {
            anyhow::bail!("旧版维护程序已进入安全停用状态，Web 无法自行升级。请在该 VPS 执行一次程序恢复，再返回更新内核并验证原链接：\ncurl -fsSL https://chain.bareai.io/install-server.sh | sh -s -- update --non-interactive\n此操作更新程序和维护入口；不会将代理停用状态误报为业务恢复。");
        }
        anyhow::bail!("该 VPS 的旧版内核预检存在 EPERM 缺陷，已阻止下发以免停掉 Agent。请先执行程序升级至 0.2.71 或更新正式版本，等待新维护程序接管后再升级内核。");
    }
    Ok(())
}
async fn disconnect(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let r = remote(&app, &id)?;
    let revocation = request(&r, "POST", "/api/federation/revoke", Some(json!({}))).await;
    let (remote_revoked, warning) = match revocation {
        Ok(value) if value["ok"] == true => (true, None),
        Ok(_) => (false, Some("远端未返回明确的撤销确认".to_string())),
        Err(error) => (false, Some(error.to_string())),
    };
    edit(&app, |d| {
        d.fleet.remotes.retain(|r| r.id != id);
        Ok(())
    })?;
    Ok(Json(json!({"ok":true,"remote_revoked":remote_revoked,"warning":warning})))
}
async fn revoke(State(app): State<App>) -> ApiResult<Json<Value>> {
    let revoked = edit(&app, |d| {
        let revoked = std::mem::take(&mut d.fleet.controller_hash);
        d.fleet.controller_name.clear();
        d.fleet.invitation_hash.clear();
        d.monitoring.override_policy = None;
        // Old delegated notices must not be replayed on local channels after unbinding.
        for notice in &mut d.monitoring.notices {
            notice.telegram_done = true;
            notice.mail_done = true;
        }
        Ok(revoked)
    })?;
    app.tickets.lock().unwrap().retain(|_, (_, owner)| owner != &revoked);
    Ok(Json(json!({"ok":true})))
}
async fn set_policy(
    State(app): State<App>,
    Json(policy): Json<Option<Policy>>,
) -> ApiResult<Json<Value>> {
    if let Some(p) = &policy {
        p.validate()?;
    }
    edit(&app, |d| {
        d.fleet.policy = policy;
        Ok(())
    })?;
    Ok(Json(
        json!({"ok":true,"detail":"远端下次同步时应用；以远端显示的策略为准"}),
    ))
}
async fn receive_policy(
    State(app): State<App>,
    Json(policy): Json<Option<Policy>>,
) -> ApiResult<Json<Value>> {
    if let Some(p) = &policy {
        p.validate()?;
    }
    edit(&app, |d| {
        d.monitoring.override_policy = policy;
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
async fn remote_state(State(app): State<App>) -> Json<Value> {
    let Json(mut value) = state(State(app.clone())).await;
    for line in value["lines"].as_array_mut().into_iter().flatten() {
        line["access"]["tls"]["key"] = json!("");
        for path in ["/access/reality/credentials/private_key", "/access/reality/private_key", "/reality/private_key"] {
            if let Some(key) = line.pointer_mut(path) { *key = json!(""); }
        }
    }
    for key in ["customers", "customer_plans", "payments", "rental_orders", "payment_adjustments", "subscriptions", "pending_imports"] {
        value[key] = json!([]);
    }
    value["renewal_contact"] = json!("");
    let s = app.store.lock().unwrap();
    value["published_legacy_enabled"] = json!(s.doc.applied_legacy_configs.iter().any(|profile| profile.enabled));
    value["monitoring"] = json!({"effective":s.doc.monitoring.policy(),"override":s.doc.monitoring.override_policy,
        "checks":s.doc.monitoring.checks,"conditions":s.doc.monitoring.conditions,
        "notices":s.doc.monitoring.notices.iter().rev().take(100).collect::<Vec<_>>()});
    Json(value)
}
fn release_version(release: &Value) -> Result<&str> {
    ensure!(release["draft"] == false && release["prerelease"] == false, "请选择正式发行版本");
    let version = release["tag_name"].as_str().and_then(|tag| tag.strip_prefix('v'))
        .filter(|version| chain_panel::ctl::package::version(version).is_ok()).context("正式发行版本标签无效")?;
    Ok(version)
}

async fn cached_release(key: &str, fetch: impl Future<Output = Result<Value>>) -> Result<Value> {
    use tokio::{sync::OnceCell, time::Instant};
    type Entry = Arc<OnceCell<(Instant, Value)>>;
    static CACHE: Mutex<BTreeMap<String, Entry>> = Mutex::new(BTreeMap::new());
    let entry = {
        let mut cache = CACHE.lock().unwrap();
        cache.retain(|_, entry| match entry.get() {
            Some((at, _)) => at.elapsed() < Duration::from_secs(300),
            None => Arc::strong_count(entry) > 1,
        });
        cache.entry(key.to_owned()).or_default().clone()
    };
    let (_, value) = entry.get_or_try_init(|| async {
        let value = fetch.await?;
        Ok::<_, anyhow::Error>((Instant::now(), value))
    }).await?;
    Ok(value.clone())
}

async fn release_info(Path(version): Path<String>) -> ApiResult<Json<Value>> {
    if version != "latest" && chain_panel::ctl::package::version(&version).is_err() {
        return Err(error(StatusCode::BAD_REQUEST, "正式版本无效"));
    }
    Ok(Json(cached_release(&version, fetch_release(&version)).await?))
}

async fn fetch_release(version: &str) -> Result<Value> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("chain-panel")
        .build()?;
    let endpoint = if version == "latest" { "latest".to_string() } else { format!("tags/v{version}") };
    let release: Value = client
        .get(format!(
            "https://api.github.com/repos/dovetaill/vless-chain/releases/{endpoint}"
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let resolved = release_version(&release)?;
    ensure!(version == "latest" || version == resolved, "发行版本不匹配");
    let version = resolved;
    let response = client.get(format!("https://raw.githubusercontent.com/dovetaill/vless-chain/v{version}/panel/src/core-versions.json"))
        .send().await?;
    let versions: Value = if response.status() == StatusCode::NOT_FOUND { json!({}) } else {
        response.error_for_status()?.json().await?
    };
    let constant = |key: &str| -> Result<&str> {
        let Some(value) = versions.get(key) else { return Ok("") };
        let version = value.as_str().context("推荐内核版本无效")?;
        chain_panel::ctl::package::core_version(version).context("推荐内核版本无效")?;
        Ok(version)
    };
    Ok(json!({"version":version,"xray":constant("xray")?,"mihomo":constant("mihomo")?}))
}
async fn probe_document(State(app): State<App>) -> Json<Value> {
    let local = chain_panel::local_agent::node_id(app.token_file.parent().unwrap());
    let s = app.store.lock().unwrap();
    let d = &s.doc;
    let mut nodes = d.applied_nodes.clone();
    for n in &mut nodes {
        n.token_hash.clear();
        n.reality.private_key.clear();
        n.desired = None;
    }
    let lines: Vec<_> = d
        .applied_lines
        .iter()
        .filter(|l| {
            local.as_ref().is_none_or(|id| l.hops.iter().any(|h| &h.node_id == id)) && matches!(
                chain_panel::rental::status(d, l, now()),
                "active" | "offline" | "awaiting_first_use"
            )
        })
        .cloned()
        .collect();
    let rentals = d
        .rentals
        .iter()
        .map(|(k, r)| {
            let mut redacted = r.clone();
            redacted.customer_id.clear();
            redacted.query_token_hash.clear();
            (k.clone(), redacted)
        })
        .collect();
    let customer_plans = d
        .customer_plans
        .iter()
        .map(|p| {
            let mut redacted = p.clone();
            redacted.customer_id.clear();
            redacted
        })
        .collect();
    Json(json!(Document {
        nodes,
        lines,
        externals: d.applied_externals.clone(),
        exit_groups: d.applied_exit_groups.clone(),
        rentals,
        customer_plans,
        access_policies: d.access_policies.clone(),
        rule_sources: d.rule_sources.clone(),
        ..Default::default()
    }))
}
#[derive(Deserialize)]
struct Forward {
    path: String,
    method: String,
    body: Option<Value>,
}
async fn forward(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(input): Json<Forward>,
) -> ApiResult<Json<Value>> {
    let path = if input.path == "/state" {
        "/api/federation/state".to_string()
    } else {
        format!("/api{}", input.path)
    };
    if !management::machine_route(&input.method, &path) {
        return Err(error(StatusCode::FORBIDDEN, "总控不支持此操作"));
    }
    Ok(Json(
        request(&remote(&app, &id)?, &input.method, &path, input.body).await?,
    ))
}
async fn ticket(State(app): State<App>) -> ApiResult<Json<Value>> {
    let controller = app.store.lock().unwrap().doc.fleet.controller_hash.clone();
    if controller.is_empty() {
        return Err(error(StatusCode::FORBIDDEN, "面板未绑定总控"));
    }
    let value = secret();
    let mut tickets = app.tickets.lock().unwrap();
    tickets.retain(|_, (expires, _)| *expires > now());
    if tickets.len() >= 100 {
        return Err(anyhow::anyhow!("登录票据过多").context(StatusCode::TOO_MANY_REQUESTS).into());
    }
    tickets.insert(digest(&value), (now() + 60, controller));
    Ok(Json(json!({"ticket":value})))
}
#[derive(Deserialize)]
struct Ticket {
    ticket: String,
}
async fn exchange(
    State(app): State<App>,
    headers: HeaderMap,
    connect: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Json(input): Json<Ticket>,
) -> ApiResult<Response> {
    let peer_ip = client_ip(&headers, connect.map(|Extension(c)| c.0.ip()));
    let bucket = format!("ticket:{peer_ip}");
    app.auth.check_rate_limit(&bucket)?;
    let store = app.store.lock().unwrap();
    let controller = &store.doc.fleet.controller_hash;
    let ticket = app
        .tickets
        .lock()
        .unwrap()
        .remove(&digest(&input.ticket))
        .filter(|(expiry, owner)| {
            *expiry > now() && !controller.is_empty() && equal(owner, controller)
        });
    drop(store);
    let Some((_, owner)) = ticket else {
        app.auth.record_failure(&bucket);
        return Err(error(
            StatusCode::UNAUTHORIZED,
            "登录链接已失效，请从总控重新跳转",
        ));
    };
    crate::queue_login_notice(
        &app,
        None,
        format!("安全通知：总控委托管理员跳转登录本面板（来源 IP：{peer_ip}）"),
    );
    app.sessions.lock().unwrap().remove(&digest(&cookie(&headers)));
    member_session_response(&app, Actor { id: "controller".into(), name: "总控委托管理员".into(), role: Role::Admin }, Some(owner))
}
async fn remote_login(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let r = remote(&app, &id)?;
    let result = request(&r, "POST", "/api/federation/ticket", Some(json!({}))).await?;
    let ticket = result["ticket"].as_str().context("远端未返回票据")?;
    let fragment = url::form_urlencoded::byte_serialize(ticket.as_bytes()).collect::<String>();
    Ok(Json(
        json!({"url":format!("{}/admin#fleet-ticket={fragment}",r.url)}),
    ))
}

pub async fn maintenance(value: Value) -> Result<Value> {
    let connection = tokio::net::UnixStream::connect(MAINTENANCE_SOCKET).await;
    maintenance_response(value, connection, maintenance_installed()).await
}
async fn core_releases(Path(core): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(load_core_releases(&core).await?))
}
async fn load_core_releases(core: &str) -> Result<Value> {
    let repo = match core {
        "xray" => "XTLS/Xray-core",
        "mihomo" => "MetaCubeX/mihomo",
        _ => anyhow::bail!("内核无效"),
    };
    cached_release(core, fetch_core_releases(core, repo)).await
}

async fn fetch_core_releases(core: &str, repo: &str) -> Result<Value> {
    let recommended: Value = serde_json::from_str(include_str!("core-versions.json"))?;
    let client = reqwest::Client::builder().https_only(true).user_agent("chain-panel")
        .timeout(Duration::from_secs(15)).build()?;
    let mut releases = Vec::new();
    for endpoint in ["releases/latest", "releases?per_page=5"] {
        let mut response = client.get(format!("https://api.github.com/repos/{repo}/{endpoint}"))
            .send().await?.error_for_status()?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(bytes.len() + chunk.len() <= 2 * 1024 * 1024, "发行信息过大");
            bytes.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&bytes)?;
        if endpoint == "releases/latest" {
            releases.push(value);
        } else {
            releases.extend(value.as_array().context("发行信息无效")?.iter().cloned());
        }
    }
    let mut versions = Vec::new();
    for release in releases.iter().filter(|r| r["draft"] == false) {
        let Some(version) = release["tag_name"].as_str().and_then(|tag| tag.strip_prefix('v')) else { continue };
        if chain_panel::ctl::package::core_version(version).is_ok() && !versions.iter().any(|v: &Value| v["version"] == version) {
            versions.push(json!({"version":version,"prerelease":release["prerelease"] == true}));
        }
    }
    Ok(json!({"recommended":recommended[core],"versions":versions}))
}
async fn task_status(
    State(app): State<App>,
    axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let mut value = maintenance(json!({"action":"status","id":query.get("id")})).await?;
    let store = app.store.lock().unwrap();
    if value["action"] == "core-upgrade" && let Some(check) = query.get("id").and_then(|id| store.doc.fleet.local_core_checks.get(id)) {
        if value["state"] == "awaiting_verification" || value["state"] == check.state {
            value["verification"] = core_verification::summary(check);
        } else if value["state"] == "succeeded" && check.state == "confirming" {
            value["verification"] = json!({"state":"succeeded","detail":format!("原升级任务已验收通过。{}",check.detail)});
        } else if value["verification_failed"] == true && check.state == "rejecting" {
            value["verification"] = json!({"state":"failed","detail":format!("{}。{}",check.detail,value["detail"].as_str().unwrap_or(""))});
        }
    }
    value["last_requested_by"] = json!(store.doc.operator_audit.iter().rev()
        .find(|a| a.path == "/api/federation/task" && a.target.as_ref() == query.get("id")).map(|a| &a.actor));
    Ok(Json(value))
}
async fn confirmation_guard(app: &App, value: &Value) -> ApiResult<Option<Value>> {
    if matches!(value["action"].as_str(), Some("core-confirm" | "core-reject"))
        && maintenance(json!({"id":value["id"],"action":"status"})).await?["state"] == "not_found" {
        chain_panel::ctl::cores::validate(value)?;
        let task = maintenance(json!({"id":value["task_id"],"action":"status"})).await?;
        if task["core"] != value["core"] || task["id"] != value["task_id"] || task["action"] != "core-upgrade" {
            return Err(error(StatusCode::CONFLICT, "原升级任务不存在或内核类型不匹配"));
        }
        if value["action"] == "core-confirm" && task["state"] == "succeeded"
            || value["action"] == "core-reject" && task["state"] == "failed" && task["verification_failed"] == true {
            return Ok(Some(task));
        }
        if value["action"] == "core-reject"
            && matches!(task["state"].as_str(), Some("awaiting_verification" | "failed" | "unknown"))
        {
            return Ok(None);
        }
        if task["state"] != "awaiting_verification" {
            return Err(error(StatusCode::CONFLICT, match task["state"].as_str() {
                Some("queued" | "running") => "内核仍在切换，请等待原任务进入验收阶段",
                Some("succeeded") => "原升级任务已验收通过",
                Some("failed") => "原升级任务已失败，请查看原任务结果",
                _ => "原任务结果待核对",
            }));
        }
        let local = chain_panel::local_agent::node_id(app.token_file.parent().unwrap()).context("本机 Agent 身份未知")?;
        let s = app.store.lock().unwrap();
        let node = s.doc.nodes.iter().find(|n| n.id == local).context("本机 Agent 未接入")?;
        let core = value["core"].as_str().context("内核无效")?;
        if !(now().saturating_sub(node.seen) <= 30 && node.seen > task["finished"].as_u64().unwrap_or(u64::MAX)
            && node.report.applied && node.report.error.is_empty()
            && node.desired.as_ref().map_or("", |d| d.revision.as_str()) == node.report.revision
            && (node.report.running || node.desired.is_none())
            && node.report.system["cores"][core] == task["core_version"]) {
            return Err(error(StatusCode::CONFLICT, "Agent 尚未确认目标内核正常运行，不能标记成功"));
        }
    }
    Ok(None)
}
async fn task_submit(State(app): State<App>, Extension(actor): Extension<Actor>, audit: Option<Extension<AuditContext>>, Json(mut value): Json<Value>) -> ApiResult<Json<Value>> {
    if actor.role == Role::Ops
        && !matches!(
            value["action"].as_str(),
            Some(
                "status"
                    | "upgrade"
                    | "restart-all"
                    | "restart-panel"
                    | "restart-agent"
                    | "sync-time"
                    | "network-status"
                    | "network-tune"
                    | "core-status"
                    | "core-upgrade"
                    | "core-confirm"
                    | "core-reject"
            )
        )
    {
        return Err(error(StatusCode::FORBIDDEN, "运维成员无权执行此维护操作"));
    }
    let interactive = audit.is_some();
    if let Some(Extension(audit)) = audit {
        let target = value["id"].as_str().context("维护任务标识无效")?;
        uuid::Uuid::parse_str(target).context("维护任务标识无效")?;
        *audit.0.lock().unwrap() = Some(target.into());
    }
    if interactive && value["action"] == "core-upgrade" {
        chain_panel::ctl::cores::validate(&value)?;
        let id = value["id"].as_str().context("缺少任务 ID")?;
        core_verification::register_local(&app, id).await
            .map_err(|e| ApiError::from_error(e.context("未提交内核升级"), StatusCode::CONFLICT))?;
        if app.store.lock().unwrap().doc.fleet.local_core_checks.contains_key(id) {
            value["keep_agent_on_failure"] = json!(true);
        }
    }
    let mut result = match confirmation_guard(&app, &value).await? {
        Some(original) => original,
        None => maintenance(value).await?,
    };
    result["last_requested_by"] = json!(actor);
    Ok(Json(result))
}
#[derive(Deserialize)]
struct Batch {
    id: String,
    targets: Vec<String>,
    action: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    xray_channel: String,
    #[serde(default)]
    core: String,
    #[serde(default)]
    security_update: bool,
    #[serde(default)]
    rollback_safe: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    congestion_control: String,
    #[serde(default)]
    qdisc: String,
    #[serde(default)]
    lines: BTreeMap<String, Vec<String>>,
}
async fn archive_batch(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    edit(&app, |d| {
        let job = d.fleet.receipts.get_mut(&id).context("任务不存在")?;
        ensure!(job["state"] != "running", "正在执行的任务不能忽略，请等待任务结束或暂停");
        job["archived"] = json!(true);
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
async fn recheck_batch(State(app): State<App>, Path((id, remote_id)): Path<(String, String)>) -> ApiResult<Json<Value>> {
    if remote_id == "local" {
        return Err(error(StatusCode::BAD_REQUEST, "本机网络状态请从网络算法入口重新检测"));
    }
    edit(&app, |d| {
        let job = d.fleet.receipts.get_mut(&id).context("任务不存在")?;
        ensure!(job["archived"] != true, "已归档任务不再复查");
        ensure!(!matches!(job["action"].as_str(), Some("enable" | "disable" | "core-upgrade")), "此任务不能通过自动复查代替内核确认");
        let target = job["targets"].as_array_mut().context("任务无效")?.iter_mut()
            .find(|target| target["id"] == remote_id).context("VPS 不在此任务中")?;
        ensure!(maintenance_succeeded(target), "请等待组件维护完成");
        target["state"] = json!("succeeded");
        target["result"]["maintenance_state"] = json!("succeeded");
        target.as_object_mut().unwrap().remove("error");
        target["result"].as_object_mut().unwrap().remove("error");
        target["result"]["verification"] = json!({"state":"pending","retry_at":0});
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
async fn resume_batch(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    edit(&app, |d| {
        ensure!(
            !d.fleet.receipts.values().any(|v| v["state"] == "running"),
            "已有批量任务在执行"
        );
        let job = d.fleet.receipts.get_mut(&id).context("任务不存在")?;
        ensure!(job["archived"] != true, "已忽略的任务不能重新查询，请创建新任务");
        ensure!(job["state"] == "paused" || job["state"] == "completed", "只可重新查询暂停或已结束的异常任务");
        let core = job["action"] == "core-upgrade";
        for target in job["targets"].as_array_mut().context("任务无效")? {
            target.as_object_mut().unwrap().remove("unreachable_since");
            if core {
                if !target["core_check"].is_null() && target["state"] != "succeeded" {
                    target["state"] = json!("running");
                    target["query_only"] = json!(true);
                } else if target["state"] != "succeeded" {
                    target["state"] = json!("pending");
                }
                continue;
            }
            target["state"] = json!(if maintenance_succeeded(target) { "succeeded" } else { "pending" });
        }
        job["state"] = json!("running");
        finish_batch(job);
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
async fn batch(State(app): State<App>, Json(input): Json<Batch>) -> ApiResult<Json<Value>> {
    uuid::Uuid::parse_str(&input.id).map_err(|_| error(StatusCode::BAD_REQUEST, "任务 ID 无效"))?;
    if !matches!(
        input.action.as_str(),
        "upgrade" | "restart-all" | "restart-panel" | "restart-agent" | "enable" | "disable" | "network-tune" | "core-upgrade"
    ) {
        return Err(error(StatusCode::BAD_REQUEST, "不支持的批量操作"));
    }
    if input.action == "upgrade" && chain_panel::ctl::package::version(&input.version).is_err() {
        return Err(error(StatusCode::BAD_REQUEST, "请选择正式发行版本"));
    }
    if input.action == "core-upgrade" {
        chain_panel::ctl::cores::validate(&json!({
            "action": "core-upgrade",
            "core": input.core,
            "version": input.version,
            "security_update": input.security_update,
            "rollback_safe": input.rollback_safe,
            "prerelease": input.prerelease,
        }))?;
    } else if !input.core.is_empty() || input.security_update || input.rollback_safe || input.prerelease {
        return Err(error(StatusCode::BAD_REQUEST, "内核参数只用于内核升级"));
    }
    if input.action == "network-tune" {
        chain_panel::ctl::tuning::validate(&input.congestion_control, &input.qdisc)?;
    } else if !input.congestion_control.is_empty() || !input.qdisc.is_empty() {
        return Err(error(StatusCode::BAD_REQUEST, "只有网络设置可选择算法或队列"));
    }
    if !matches!(input.xray_channel.as_str(), "" | "recommended" | "latest")
        || (input.xray_channel == "latest" && input.action != "upgrade") {
        return Err(error(StatusCode::BAD_REQUEST, "Xray 来源无效"));
    }
    edit(&app, |d| {
        if let Some(job) = d.fleet.receipts.get(&input.id) {
            let same_targets = job["targets"].as_array().is_some_and(|targets| {
                targets.iter().map(|t| t["id"].as_str().unwrap_or("")).eq(input.targets.iter().map(String::as_str))
            });
            ensure!(
                job["action"] == input.action
                    && job["version"] == input.version
                    && job["xray_channel"] == input.xray_channel
                    && job["core"] == input.core
                    && job["security_update"] == input.security_update
                    && job["rollback_safe"] == input.rollback_safe
                    && job["prerelease"] == input.prerelease
                    && job["congestion_control"] == input.congestion_control
                    && job["qdisc"] == input.qdisc
                    && job["lines"] == json!(input.lines)
                    && same_targets,
                "任务 ID 已用于其他批量操作"
            );
            return Ok(());
        }
        ensure!(
            !input.targets.is_empty() && input.targets.len() <= 200,
            "请选择 1～200 台 VPS"
        );
        ensure!(
            input.targets.iter().collect::<BTreeSet<_>>().len() == input.targets.len(),
            "VPS 重复"
        );
        ensure!(
            !d.fleet.receipts.values().any(|v| v["state"] == "running"),
            "已有批量任务在执行"
        );
        ensure!(
            input
                .targets
                .iter()
                .all(|id| (input.action == "network-tune" && id == "local")
                    || d.fleet.remotes.iter().any(|r| &r.id == id)),
            "VPS 不存在"
        );
        if matches!(input.action.as_str(), "enable" | "disable") {
            ensure!(
                input.targets.iter().all(|id| input
                    .lines
                    .get(id)
                    .is_some_and(|lines| !lines.is_empty()
                        && lines.len() <= 1000
                        && lines.iter().all(|line| uuid::Uuid::parse_str(line).is_ok()))),
                "请选择有效的代理"
            );
        }
        let targets: Vec<_> = input
            .targets
            .iter()
            .map(|id| {
                let mut target = json!({"id":id,"task_id":crate::id(),"state":"pending"});
                if input.action == "core-upgrade" {
                    target["auto_verify"] = json!(true);
                }
                target
            })
            .collect();
        d.fleet.receipts.insert(
            input.id.clone(),
            json!({"id":input.id,"action":input.action,"version":input.version,"xray_channel":input.xray_channel,
            "core":input.core,"security_update":input.security_update,"rollback_safe":input.rollback_safe,"prerelease":input.prerelease,
            "congestion_control":input.congestion_control,"qdisc":input.qdisc,
            "lines":input.lines,"targets":targets,"state":"running","at":now()}),
        );
        if d.fleet.receipts.len() > 100 {
            if let Some(old) = d
                .fleet
                .receipts
                .iter()
                .filter(|(_, v)| v["state"] != "running")
                .min_by_key(|(_, v)| v["at"].as_u64().unwrap_or(0))
                .map(|(k, _)| k.clone())
            {
                d.fleet.receipts.remove(&old);
            }
        }
        Ok(())
    })?;
    Ok(Json(json!({"id":input.id})))
}

const LEGACY_VERIFICATION_PREFIX: &str = "组件维护已完成，但整链验证失败：";

fn maintenance_succeeded(target: &Value) -> bool {
    target["state"] == "succeeded"
        || target["result"]["maintenance_state"] == "succeeded"
        || target["result"]["verification"]["state"] == "failed"
        || target["error"]
            .as_str()
            .is_some_and(|e| e.starts_with(LEGACY_VERIFICATION_PREFIX))
}

const CORE_CONCURRENCY: usize = 10;

fn core_manual(target: &Value) -> bool {
    target["state"] == "awaiting_verification" && matches!(target["result"]["verification"]["state"].as_str(), Some("manual" | "reconciling"))
}

fn core_active(target: &Value) -> bool {
    matches!(target["state"].as_str(), Some("pending" | "queued" | "running" | "awaiting_verification"))
        && !core_manual(target)
}

fn finish_batch(job: &mut Value) {
    let targets = job["targets"].as_array().unwrap();
    if job["action"] == "core-upgrade" {
        job["state"] = json!(if targets.iter().any(core_active) { "running" }
            else if targets.iter().any(core_manual) { "paused" }
            else if targets.iter().all(|t| t["state"] == "succeeded") { "succeeded" }
            else { "completed" });
        return;
    }
    if targets.iter().any(|t| matches!(t["state"].as_str(), Some("pending" | "queued" | "running" | "awaiting_verification"))) {
        return;
    }
    job["state"] = json!(if targets.iter().all(maintenance_succeeded) { "succeeded" } else { "completed" });
}

pub async fn work_batch(app: &App) -> Result<()> {
    let pending = app
        .store
        .lock()
        .unwrap()
        .doc
        .fleet
        .receipts
        .values()
        .find(|v| v["state"] == "running")
        .cloned();
    let Some(job) = pending else {
        return Ok(());
    };
    let targets = job["targets"].as_array().unwrap();
    if job["action"] == "core-upgrade" {
        // Resume accepted requests before dispatching new ones after a panel restart.
        let indices: Vec<_> = targets.iter().enumerate().filter(|(_, t)| core_active(t) && t["state"] != "pending")
            .chain(targets.iter().enumerate().filter(|(_, t)| t["state"] == "pending"))
            .map(|(i, _)| i).collect();
        if indices.is_empty() {
            let mut s = app.store.lock().unwrap();
            finish_batch(s.doc.fleet.receipts.get_mut(job["id"].as_str().unwrap()).context("任务不存在")?);
            return s.save();
        }
        let mut workers = futures_util::stream::iter(indices).map(|index| {
            let job = &job;
            async move {
                loop {
                    if let Err(e) = work_target(app, job, index).await {
                        let mut s = app.store.lock().unwrap();
                        let current = s.doc.fleet.receipts.get_mut(job["id"].as_str().unwrap()).context("任务不存在")?;
                        let row = &mut current["targets"][index];
                        if row["state"] == "pending" && row["core_check"].is_null() {
                            row["state"] = json!("failed");
                            row["error"] = json!(format!("未下发内核升级：{e:#}"));
                        } else {
                            row["state"] = json!("unknown");
                            row["error"] = json!(format!("{e:#}"));
                        }
                        finish_batch(current);
                        return s.save();
                    }
                    let active = {
                        let s = app.store.lock().unwrap();
                        let current = &s.doc.fleet.receipts[job["id"].as_str().unwrap()];
                        current["state"] == "running" && core_active(&current["targets"][index])
                    };
                    if !active { return Ok::<(), anyhow::Error>(()); }
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
            }
        }).buffer_unordered(CORE_CONCURRENCY);
        let mut result = Ok(());
        while let Some(done) = workers.next().await {
            if let Err(e) = done { result = Err(e); }
        }
        return result;
    }
    // Count remote operations still running, not just concurrent HTTP requests.
    let indices: Vec<_> = targets.iter().enumerate()
        .filter(|(_, t)| matches!(t["state"].as_str(), Some("running" | "queued")))
        .chain(targets.iter().enumerate().filter(|(_, t)| t["state"] == "pending"))
        .take(5).map(|(i, _)| i).collect();
    let mut work = futures_util::stream::iter(indices).map(|index| work_target(app, &job, index)).buffer_unordered(5);
    while let Some(result) = work.next().await { result?; }
    let mut s = app.store.lock().unwrap();
    if let Some(current) = s.doc.fleet.receipts.get_mut(job["id"].as_str().unwrap()) {
        finish_batch(current);
    }
    s.save()?;
    Ok(())
}

async fn work_target(app: &App, job: &Value, index: usize) -> Result<()> {
    let mut target = app.store.lock().unwrap().doc.fleet.receipts[job["id"].as_str().unwrap()]["targets"][index].clone();
    let action = job["action"].as_str().unwrap().to_string();
    let lines = matches!(action.as_str(), "enable" | "disable");
    let dispatch_lines = lines && target["dispatched"] != true;
    let starting = target["state"] == "pending";
    if action == "core-upgrade" && target["auto_verify"] == true && target["core_check"].is_null() {
        let remote = remote(app, target["id"].as_str().context("目标 VPS 缺少 ID")?)?;
        check_maintenance_version(&remote.snapshot, &json!({"action":"core-upgrade"}))?;
        target["core_check"] = serde_json::to_value(core_verification::prepare(app, Some(&remote)).await?)?;
        target["started"] = json!(now());
    }
    if target["state"] == "pending" || target["auto_verify"] != true { target["state"] = json!("running"); }
    if dispatch_lines {
        target["dispatched"] = json!(true);
        target["started"] = json!(now());
    }
    if starting || target["auto_verify"] != true {
        let mut s = app.store.lock().unwrap();
        s.doc
            .fleet
            .receipts
            .get_mut(job["id"].as_str().unwrap())
            .context("任务不存在")?["targets"][index] = target.clone();
        s.save()?;
    }
    let result = async {
        if target["id"] == "local" {
            ensure!(action == "network-tune", "本机批量任务仅支持网络设置");
            return maintenance(json!({"id":target["task_id"],"action":action,
                "congestion_control":job["congestion_control"],"qdisc":job["qdisc"]})).await;
        }
        let remote = remote(app, target["id"].as_str().unwrap())?;
        if action == "core-upgrade" && (!starting || target["result"]["id"] == target["task_id"]) {
            let receipt = request(&remote, "POST", "/api/federation/task", Some(json!({"action":"status","id":target["task_id"]}))).await?;
            ensure!(receipt["id"] == target["task_id"], "远端回执与原升级任务不一致");
            if receipt["state"] != "not_found" { return Ok(receipt); }
            if target["query_only"] == true {
                return Ok(json!({"id":target["task_id"],"action":action,"core":job["core"],"version":job["version"],
                    "state":"unknown","error":"远端没有原升级回执，本次核对已结束"}));
            }
            ensure!(target["result"]["id"] != target["task_id"], "远端已受理的原升级任务回执缺失");
        }
        if lines {
        if dispatch_lines {
            request(&remote, "POST", "/api/lines/operate", Some(json!({"action":action,"line_ids":job["lines"][&remote.id]}))).await
                .map(|value| json!({"state":"running","detail":"已提交，等待 Agent 确认","result":value}))
        } else {
            request(&remote, "GET", "/api/federation/state", None).await.map(|state| {
                let selected = job["lines"][&remote.id].as_array().cloned().unwrap_or_default();
                let lines = state["lines"].as_array().cloned().unwrap_or_default();
                let matched = !selected.is_empty() && selected.iter().all(|id| lines.iter().any(|l| &l["id"] == id && l["enabled"] == (action == "enable")));
                let synced = matched && selected.iter().all(|id| lines.iter().any(|l| &l["id"] == id && l["sync_status"] == "synced"));
                if synced { json!({"state":"succeeded","detail":"所选代理已同步至 Agent"}) }
                else if now().saturating_sub(target["started"].as_u64().unwrap_or(0)) >= 300 {
                    json!({"state":"unknown","detail":"未确认代理已同步；请核对远端状态，未重复执行操作"})
                } else { json!({"state":"running","detail":"正在查询实际同步状态；未重复下发"}) }
            })
        }
    } else {
        // The remote executor persists request IDs before starting, including across panel restarts.
        let mut payload = json!({"id":target["task_id"],"action":action,"version":job["version"]});
        if job["xray_channel"] == "latest" { payload["xray_channel"] = json!("latest"); }
        if action == "core-upgrade" {
            for key in ["core", "security_update", "rollback_safe", "prerelease"] { payload[key] = job[key].clone(); }
            if target["auto_verify"] == true { payload["keep_agent_on_failure"] = json!(true); }
        }
        if action == "network-tune" {
            payload["congestion_control"] = job["congestion_control"].clone();
            payload["qdisc"] = job["qdisc"].clone();
        }
        request(
            &remote,
            "POST",
            "/api/federation/task",
            Some(payload),
        )
        .await
        }
    }.await;
    match result {
        Ok(mut result) => {
            target.as_object_mut().unwrap().remove("error");
            target.as_object_mut().unwrap().remove("unreachable_since");
            if action == "core-upgrade" {
                let remote = remote(app, target["id"].as_str().context("目标 VPS 缺少 ID")?)?;
                let valid_receipt = result["id"] == target["task_id"] && result["action"] == action && result["core"] == job["core"] && result["version"] == job["version"]
                    && matches!(result["state"].as_str(), Some("queued" | "running" | "awaiting_verification" | "succeeded" | "failed" | "unknown"));
                if !valid_receipt {
                    result["state"] = json!("unknown");
                    result["error"] = json!("远端升级回执与原任务不符");
                } else if matches!(result["state"].as_str(), Some("queued" | "running"))
                    && now().saturating_sub(target["started"].as_u64().unwrap_or_else(now)) > 1800
                {
                    result["state"] = json!("unknown");
                    result["error"] = json!("半小时内未收到升级结果，可按原任务 ID 查询");
                }
                if target["core_check"].is_null() {
                    result["verification"] = if result["state"] == "awaiting_verification" {
                        json!({"state":"manual","detail":"请用原链接确认实际连接与传输"})
                    } else {
                        Value::Null
                    };
                } else {
                    let mut check = serde_json::from_value(target["core_check"].clone())?;
                    if valid_receipt {
                        core_verification::update(app, Some(&remote), &result, &mut check).await;
                    }
                    result["verification"] = if result["state"] == "failed" && result["core_version"].is_null() {
                        Value::Null
                    } else {
                        core_verification::summary(&check)
                    };
                    target["core_check"] = serde_json::to_value(check)?;
                }
            } else if !lines {
                result["maintenance_state"] = result["state"].clone();
                result["verification"] = if result["state"] != "succeeded" {
                    Value::Null
                } else if target["id"] == "local" {
                    json!({"state":"succeeded","detail":"已回读本机网络默认值与实际队列；现有连接算法未验证"})
                } else {
                    json!({"state":"pending","detail":"组件维护完成后自动验证；验证失败不阻塞其他 VPS"})
                };
            }
            target["result"] = result.clone();
            let state = result["state"].as_str().unwrap_or("running");
            target["state"] = json!(state);
        }
        Err(e) => {
            target["error"] = json!(format!("{e:#}"));
            let first = target["unreachable_since"].as_u64().unwrap_or(now());
            target["unreachable_since"] = json!(first);
            target["state"] = json!(if now().saturating_sub(first) >= 300 {
                "unknown"
            } else {
                "running"
            });
        }
    }
    let mut s = app.store.lock().unwrap();
    let current = s
        .doc
        .fleet
        .receipts
        .get_mut(job["id"].as_str().unwrap())
        .context("任务不存在")?;
    current["targets"][index] = target;
    finish_batch(current);
    s.save()?;
    Ok(())
}

pub(super) async fn reconcile_manual_cores(app: &App) -> Result<()> {
    let pending: Vec<_> = {
        let s = app.store.lock().unwrap();
        s.doc.fleet.receipts.iter().filter(|(_, job)| job["action"] == "core-upgrade" && job["archived"] != true)
            .flat_map(|(id, job)| job["targets"].as_array().into_iter().flatten().enumerate()
                .filter(|(_, t)| t["auto_verify"] == true && core_manual(t))
                .map(|(i, t)| (id.clone(), i, t.clone()))).collect()
    };
    let mut queries = futures_util::stream::iter(pending).map(|(id, index, target)| async move {
        let remote = remote(app, target["id"].as_str()?).ok()?;
        let result = request(&remote, "POST", "/api/federation/task",
            Some(json!({"id":target["task_id"],"action":"status"}))).await.ok()?;
        (result["id"] == target["task_id"] && result["action"] == "core-upgrade" &&
            matches!(result["state"].as_str(), Some("succeeded" | "failed")))
            .then_some((id, index, result))
    }).buffer_unordered(CORE_CONCURRENCY);
    while let Some(done) = queries.next().await {
        let Some((id, index, mut result)) = done else { continue };
        let mut s = app.store.lock().unwrap();
        let Some(job) = s.doc.fleet.receipts.get_mut(&id) else { continue };
        if job["archived"] == true || job["core"] != result["core"] || job["version"] != result["version"] { continue; }
        let target = &mut job["targets"][index];
        if target["task_id"] != result["id"] || !core_manual(target) { continue; }
        result["verification"] = json!({"state":result["state"],"detail":result["detail"]});
        target["state"] = result["state"].clone();
        target["result"] = result;
        finish_batch(job);
        s.save()?;
    }
    Ok(())
}

pub async fn verify_batches(app: &App) -> Result<()> {
    let pending: Vec<_> = {
        let s = app.store.lock().unwrap();
        s.doc.fleet.receipts.iter().filter(|(_, job)| job["archived"] != true
            && !matches!(job["action"].as_str(), Some("enable" | "disable" | "core-upgrade")))
            .flat_map(|(id, job)| job["targets"].as_array().into_iter().flatten().enumerate()
                .filter(|(_, t)| t["id"] != "local" && maintenance_succeeded(t) && t["result"]["verification"]["state"] != "succeeded"
                    && t["result"]["verification"]["retry_at"].as_u64().unwrap_or(0) <= now())
                .map(|(index, t)| (id.clone(), index, t["id"].as_str().unwrap().to_string())))
            .collect()
    };
    let mut checks = futures_util::stream::iter(pending).map(|(id, index, remote_id)| async move {
        if app.store.lock().unwrap().doc.fleet.receipts.get(&id).is_none_or(|job| job["archived"] == true) {
            return (id, index, None);
        }
        let result = async {
            let remote = remote(app, &remote_id)?;
            verify_remote(app, &remote).await
        }.await;
        (id, index, Some(result))
    }).buffer_unordered(5);
    while let Some((id, index, result)) = checks.next().await {
        let Some(result) = result else { continue; };
        let mut s = app.store.lock().unwrap();
        let interval = s.doc.monitoring.policy().interval;
        let Some(job) = s.doc.fleet.receipts.get_mut(&id).filter(|j| j["archived"] != true) else { continue; };
        let target = &mut job["targets"][index];
        if !maintenance_succeeded(target) { continue; }
        // Old paused receipts may encode successful maintenance as a failed target.
        target["state"] = json!("succeeded");
        target.as_object_mut().unwrap().remove("error");
        target["result"]["state"] = json!("succeeded");
        target["result"]["maintenance_state"] = json!("succeeded");
        target["result"].as_object_mut().unwrap().remove("error");
        target["result"]["verification"] = match result {
            Ok(detail) => json!({"state":"succeeded","detail":detail,"checked_at":now()}),
            Err(e) => json!({"state":"failed","detail":chain_panel::diagnostics::redact(&format!("{e:#}")),
                "checked_at":now(),"retry_at":now() + interval}),
        };
        finish_batch(job);
        s.save()?;
    }
    Ok(())
}

fn agents_ready(state: &Value) -> bool {
    let legacy_active = state["published_legacy_enabled"].as_bool().unwrap_or_else(|| {
        state["legacy_configs"]
            .as_array()
            .is_some_and(|items| items.iter().any(|p| p["enabled"] != false && p["published"] != false))
    });
    state["nodes"].as_array().is_some_and(|nodes| nodes.iter().all(|n| {
        let idle = !legacy_active
            && n["report"]["revision"] == ""
            && (n["desired_revision"].is_null() || n["desired_revision"] == "");
        n["online"] == true
            && (n["report"]["running"] == true || idle)
            && n["report"]["applied"] == true
            && n["report"]["error"] == ""
    }))
}

async fn verify_remote(app: &App, remote: &Remote) -> Result<String> {
    let state = request(remote, "GET", "/api/federation/state", None).await?;
    ensure!(agents_ready(&state), "存在未上线或未运行的 Agent");
    let doc: Document =
        serde_json::from_value(request(remote, "GET", "/api/federation/document", None).await?)?;
    let policy: Policy = serde_json::from_value(state["monitoring"]["effective"].clone())?;
    for line in &doc.lines {
        let result = tokio::time::timeout(
            Duration::from_secs(40),
            probe(
                &app.xray,
                line,
                &doc,
                &ProbeRequest {
                    mode: "http".into(),
                    url: policy.url.clone(),
                },
                None,
            ),
        )
        .await;
        result.with_context(|| format!("{}：公网入口整链检测超时（40 秒）", line.name))?
            .with_context(|| format!("{}：公网入口整链检测未通过", line.name))?;
    }
    if doc.lines.is_empty() {
        return Ok("组件及 Agent 心跳通过；当前无可用代理，未进行公网整链检测".into());
    }
    Ok(format!(
        "组件及 Agent 心跳通过；{} 条可用代理公网整链检测通过（不含 UDP）",
        doc.lines.len()
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn maintenance_handoff_and_truncated_receipts_return_503() -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let task = json!({"action":"status","id":id()});
        use std::io::ErrorKind;
        let missing = ApiError::from(maintenance_response(task.clone(), Err::<tokio::io::DuplexStream, _>(ErrorKind::NotFound.into()), false).await.unwrap_err());
        assert!(missing.1.contains("尚未安装") && missing.0 != StatusCode::SERVICE_UNAVAILABLE);
        let query = |stream| maintenance_response(task.clone(), stream, true);
        for kind in [ErrorKind::NotFound, ErrorKind::ConnectionRefused, ErrorKind::BrokenPipe, ErrorKind::ConnectionReset] {
            assert_eq!(ApiError::from(query(Err(kind.into())).await.unwrap_err()).0, StatusCode::SERVICE_UNAVAILABLE);
        }
        for (reply, expected) in [
            ("", StatusCode::SERVICE_UNAVAILABLE),
            ("{", StatusCode::SERVICE_UNAVAILABLE),
            ("timeout", StatusCode::SERVICE_UNAVAILABLE),
            ("{\"error\":\"维护操作无效\"}\n", StatusCode::BAD_REQUEST),
        ] {
            let (client, mut stream) = tokio::io::duplex(1024);
            let task = &task;
            let server = async move {
                let mut line = String::new();
                tokio::io::BufReader::new(&mut stream).read_line(&mut line).await?;
                assert_eq!(&serde_json::from_str::<Value>(&line)?, task);
                if reply == "timeout" {
                    tokio::time::sleep(Duration::from_secs(6)).await;
                } else {
                    stream.write_all(reply.as_bytes()).await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            let (result, served) = tokio::join!(query(Ok(client)), server);
            served?;
            assert_eq!(ApiError::from(result.unwrap_err()).0, expected);
        }
        Ok(())
    }
    #[test]
    fn old_maintenance_cannot_repeat_the_security_upgrade_deadlock() {
        for version in ["0.2.67", "0.2.68"] {
            let mut state = json!({"version":version,"core_maintenance":{"blocked":null}});
            assert!(check_maintenance_version(&state, &json!({"action":"core-upgrade"})).unwrap_err().to_string().contains("EPERM"));
            assert!(check_maintenance_version(&state, &json!({"action":"upgrade"})).is_ok());
            state["core_maintenance"]["blocked"] = json!({"core":"xray"});
            for action in ["upgrade", "core-upgrade"] {
                assert!(check_maintenance_version(&state, &json!({"action":action})).unwrap_err().to_string().contains("install-server.sh"));
            }
            assert!(check_maintenance_version(&state, &json!({"action":"status"})).is_ok());
        }
        let mut state = json!({"version":"0.2.69","core_maintenance":{"blocked":{"core":"xray"}}});
        assert!(check_maintenance_version(&state, &json!({"action":"core-upgrade"})).is_ok());
        assert!(check_maintenance_version(&state, &json!({"action":"upgrade"})).is_err());
        for version in ["0.2.70", "0.2.71", "0.3.0"] {
            state["version"] = json!(version);
            for action in ["upgrade", "core-upgrade"] {
                assert!(check_maintenance_version(&state, &json!({"action":action})).is_ok());
            }
        }
    }
    #[tokio::test]
    async fn upgrade_retries_html_response_with_same_task_id() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
        let observed = calls.clone();
        let router = Router::new().route("/api/federation/task", post(move |Json(body): Json<Value>| {
            let observed = observed.clone();
            async move {
                let mut calls = observed.lock().unwrap();
                calls.push(body["id"].clone());
                match calls.len() {
                    1 => Json(json!({"state":"queued"})).into_response(),
                    2 => (StatusCode::BAD_GATEWAY, "<html>restarting</html>").into_response(),
                    _ => Json(json!({"state":"succeeded"})).into_response(),
                }
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let (job, remote_id, task) = (id(), id(), id());
        {
            let mut s = app.store.lock().unwrap();
            s.doc.fleet.remotes.push(Remote { id:remote_id.clone(), name:"fixture".into(), url:format!("http://{address}"), token:"test".into(), seen:now(), error:String::new(), policy_error:String::new(), snapshot:Value::Null });
            s.doc.fleet.receipts.insert(job.clone(), json!({"id":job,"action":"upgrade","version":"0.2.71","state":"running","targets":[{"id":remote_id,"task_id":task,"state":"pending"}]}));
        }
        for step in 0..3 {
            work_batch(&app).await.unwrap();
            let saved = app.store.lock().unwrap().doc.fleet.receipts[&job].clone();
            let target = &saved["targets"][0];
            if step < 2 {
                assert!(target["result"]["verification"].is_null());
                assert_ne!(target["state"], "succeeded");
            } else {
                assert_eq!(target["state"], "succeeded");
                assert_eq!(target["result"]["verification"]["state"], "pending");
                assert!(target["error"].is_null());
            }
            if step == 1 { assert!(target["error"].as_str().unwrap().contains("502")); }
        }
        assert_eq!(*calls.lock().unwrap(), vec![json!(task); 3]);
        server.abort(); let _ = server.await;
        let _released = std::net::TcpListener::bind(address).unwrap();
    }
    #[test]
    fn maintenance_accepts_idle_agents_without_hiding_configuration_failures() {
        let idle = json!({"lines":[{"id":"draft"}],"legacy_configs":[],"published_legacy_enabled":false,"nodes":[{
            "online":true,"desired_revision":null,
            "report":{"running":false,"applied":true,"error":"","revision":""}
        }]});
        assert!(agents_ready(&idle));
        for (pointer, value) in [
            ("/nodes/0/online", json!(false)),
            ("/nodes/0/report/applied", json!(false)),
            ("/nodes/0/report/error", json!("failed")),
            ("/nodes/0/report/revision", json!("previous")),
            ("/nodes/0/desired_revision", json!("pending")),
            ("/published_legacy_enabled", json!(true)),
        ] {
            let mut state = idle.clone();
            *state.pointer_mut(pointer).unwrap() = value;
            assert!(!agents_ready(&state), "{pointer}");
        }
        let mut configured = idle;
        configured["lines"] = json!([{"id":"active"}]);
        configured["nodes"][0]["report"]["revision"] = json!("active");
        configured["nodes"][0]["desired_revision"] = json!("active");
        assert!(!agents_ready(&configured));
        configured["nodes"][0]["report"]["running"] = json!(true);
        assert!(agents_ready(&configured));
    }

    #[tokio::test]
    async fn automatic_core_rejection_records_a_repeated_failure_without_recovery() -> Result<()> {
        let task = json!({"id":id(),"action":"core-upgrade","core":"mihomo","version":"1.19.34",
            "core_version":"1.19.34","state":"awaiting_verification","finished":now()-5});
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let decisions = Arc::new(Mutex::new(Vec::new()));
        let observed = decisions.clone();
        let original = task.clone();
        let router = Router::new()
            .route("/api/federation/state",get(|| async {Json(json!({"time":now(),"local_node_id":"node",
                "legacy_configs":[],"nodes":[{"id":"node","seen":now(),"online":true,"report":{"error":"配置未应用","applied":false,
                "system":{"cores":{"mihomo":"1.19.34"}}}}]}))}))
            .route("/api/federation/document",get(|| async { Json(json!(Document::default())) }))
            .route("/api/federation/task",post(move |Json(mut body):Json<Value>| {
                let (original, observed) = (original.clone(), observed.clone());
                async move { Json(match body["action"].as_str() {
                    Some("core-status") => json!({"verification_failure_keeps_agent":true}),
                    Some("status") if body["id"] == original["id"] => original,
                    Some("status") => json!({"id":body["id"],"state":"not_found"}),
                    Some("core-reject") => {
                        observed.lock().unwrap().push(body.clone());
                        body["state"] = json!("queued");
                        body
                    }
                    _ => panic!("意外的维护操作 {body}"),
                }) }
            }));
        let server = tokio::spawn(async move { axum::serve(listener,router).await.unwrap() });
        let directory = tempfile::tempdir()?;
        let app = app(directory.path());
        let remote = Remote {id:id(),name:"fixture".into(),url:format!("http://{addr}"),token:"fixture".into(),
            seen:now(),error:String::new(),policy_error:String::new(),snapshot:Value::Null};
        let mut check = core_verification::prepare(&app,Some(&remote)).await?;
        core_verification::update(&app,Some(&remote),&task,&mut check).await;
        assert!(decisions.lock().unwrap().is_empty());
        check.waiting_since = Some(now()-181);
        core_verification::update(&app,Some(&remote),&task,&mut check).await;
        server.abort(); let _ = server.await;
        let _released = std::net::TcpListener::bind(addr)?;
        assert_eq!(check.state,"rejecting");
        assert_eq!(*decisions.lock().unwrap(),vec![json!({"action":"core-reject","id":check.confirm_id,
            "core":task["core"],"task_id":task["id"],"keep_agent_on_failure":true})]);
        Ok(())
    }

    #[tokio::test]
    async fn hundred_core_upgrades_verify_ten_in_parallel_and_isolate_exceptions() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        #[derive(Default)]
        struct Observed {
            receipts: Mutex<BTreeMap<String, Value>>,
            installs: AtomicUsize,
            confirms: AtomicUsize,
            active: AtomicUsize,
            peak: AtomicUsize,
            verifying: AtomicUsize,
            verifying_peak: AtomicUsize,
        }
        let seen = Arc::new(Observed::default());
        let first_ten = Arc::new(tokio::sync::Barrier::new(10));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let fixture = seen.clone();
        let router = Router::new()
            .route("/{n}/api/federation/state", get(|Path(n): Path<usize>| async move {
                Json(json!({"time":now(),"local_node_id":"local","nodes":[{"id":"local","seen":now(),"online":true,
                    "desired_revision":null,"report":{"applied":true,"running":false,"error":"","revision":"","system":{"cores":{"mihomo":"1.19.34"}}}}],
                    "legacy_configs":if n == 11 {json!([{"enabled":true}])} else {json!([])}}))
            }))
            .route("/{n}/api/federation/document", get(|| async { Json(json!(Document::default())) }))
            .route("/{n}/api/federation/task", post(move |Path(n): Path<usize>, Json(mut body): Json<Value>| {
                let (seen, barrier) = (fixture.clone(), first_ten.clone());
                async move {
                    let id = body["id"].as_str().unwrap().to_owned();
                    match body["action"].as_str() {
                        Some("status") => {
                            let stored = seen.receipts.lock().unwrap().get(&id).cloned();
                            Json(stored.unwrap_or_else(|| json!({"id":id,"state":"not_found"}))).into_response()
                        }
                        Some("core-upgrade") => {
                            seen.installs.fetch_add(1, SeqCst);
                            if n != 10 && n != 11 {
                                seen.peak.fetch_max(seen.active.fetch_add(1, SeqCst) + 1, SeqCst);
                            }
                            body["state"] = json!(if n == 10 { "failed" } else { "awaiting_verification" });
                            body["finished"] = json!(now()-5);
                            body["core_version"] = body["version"].clone();
                            assert!(seen.receipts.lock().unwrap().insert(id, body.clone()).is_none());
                            if n == 12 { (StatusCode::BAD_GATEWAY, "lost upgrade response").into_response() }
                            else { Json(body).into_response() }
                        }
                        Some("core-confirm") => {
                            seen.confirms.fetch_add(1, SeqCst);
                            seen.verifying_peak.fetch_max(seen.verifying.fetch_add(1, SeqCst) + 1, SeqCst);
                            if n < 10 { barrier.wait().await; }
                            tokio::time::sleep(Duration::from_millis(15)).await;
                            seen.verifying.fetch_sub(1, SeqCst);
                            seen.active.fetch_sub(1, SeqCst);
                            body["state"] = json!("succeeded");
                            let mut receipts = seen.receipts.lock().unwrap();
                            receipts.get_mut(body["task_id"].as_str().unwrap()).unwrap()["state"] = json!("succeeded");
                            assert!(receipts.insert(id, body.clone()).is_none());
                            if n == 0 { (StatusCode::BAD_GATEWAY, "lost confirmation response").into_response() }
                            else { Json(body).into_response() }
                        }
                        _ => panic!("unexpected request {body}"),
                    }
                }
            }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let directory = tempfile::tempdir()?;
        let app = app(directory.path());
        let job = id();
        let remotes: Vec<_> = (0..100).map(|_| id()).collect();
        {
            let mut s = app.store.lock().unwrap();
            for (i, id) in remotes.iter().enumerate() {
                let snapshot = if i == 99 { json!({"version":"0.2.68"}) } else { Value::Null };
                s.doc.fleet.remotes.push(Remote { id:id.clone(),name:id.clone(),url:format!("http://{address}/{i}"),token:"fixture".into(),
                    seen:now(),error:String::new(),policy_error:String::new(),snapshot });
            }
        }
        let input = serde_json::from_value(json!({"id":job,"action":"core-upgrade","core":"mihomo","version":"1.19.34",
            "security_update":true,"rollback_safe":false,"targets":remotes}))?;
        let _ = batch(State(app.clone()), Json(input)).await.map_err(|e| anyhow::anyhow!("{}",e.1))?;
        let result = tokio::time::timeout(Duration::from_secs(110), work_batch(&app)).await;
        server.abort(); let _ = server.await;
        let _released = std::net::TcpListener::bind(address)?;
        result??;
        let saved = &app.store.lock().unwrap().doc.fleet.receipts[&job];
        let targets = saved["targets"].as_array().unwrap();
        assert_eq!(saved["state"], "paused");
        assert_eq!(targets[10]["state"], "failed");
        assert!(core_manual(&targets[11]));
        assert_eq!(targets[99]["state"], "failed");
        assert!(targets[99]["error"].as_str().unwrap().contains("未下发"));
        assert_eq!(targets.iter().filter(|t| t["state"] == "succeeded" && t["result"]["verification"]["state"] == "succeeded").count(),97);
        assert_eq!(seen.installs.load(SeqCst),99);
        assert_eq!(seen.confirms.load(SeqCst),97);
        assert_eq!(seen.peak.load(SeqCst),10);
        assert_eq!(seen.verifying_peak.load(SeqCst),10);
        Ok(())
    }
    #[test]
    fn formal_release_tag_is_validated() {
        let mut release = json!({"tag_name":"v0.2.30","draft":false,"prerelease":false});
        assert_eq!(release_version(&release).unwrap(), "0.2.30");
        release["prerelease"] = json!(true);
        assert!(release_version(&release).is_err());
        release["prerelease"] = json!(false);
        release["draft"] = json!(true);
        assert!(release_version(&release).is_err());
        release["draft"] = json!(false);
        release["tag_name"] = json!("v../../main");
        assert!(release_version(&release).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn github_release_cache_coalesces_successes_expires_and_retries_errors() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        let key = id();
        let fetch = || async {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            Ok(json!(call))
        };
        let (a, b) = tokio::join!(cached_release(&key, fetch()), cached_release(&key, fetch()));
        assert_eq!(a.unwrap(), 0);
        assert_eq!(b.unwrap(), 0);
        tokio::time::advance(Duration::from_secs(299)).await;
        assert_eq!(cached_release(&key, fetch()).await.unwrap(), 0);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(cached_release(&key, async { anyhow::bail!("GitHub unavailable") }).await.is_err());
        assert_eq!(cached_release(&key, fetch()).await.unwrap(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let release = json!({"version":"999.0.0"});
        cached_release("999.0.0", async { Ok(release.clone()) }).await.unwrap();
        assert_eq!(release_info(Path("999.0.0".into())).await.unwrap().0, release);
        let cores = json!({"versions":[{"version":"1.2.3-rc.1","prerelease":true}]});
        cached_release("mihomo", async { Ok(cores.clone()) }).await.unwrap();
        assert_eq!(load_core_releases("mihomo").await.unwrap(), cores);
    }
    pub(crate) fn app(dir: &std::path::Path) -> App {
        let conn = open_panel_database(std::path::Path::new(":memory:")).unwrap();
        App {
            traffic_uploads: Default::default(),
            diagnostics: Arc::new(diagnostics_api::Broker::default()),
            store: Arc::new(Mutex::new(Store {
                conn,
                doc: Document::default(),
                compiled: Default::default(),
            })),
            sessions: Default::default(),
            tickets: Default::default(),
            admin_hash: Arc::new(Mutex::new(digest("test"))),
            token_file: dir.join("token"),
            auth: Arc::new(chain_panel::security::AuthState::default()),
            secure_cookie: true,
            xray: dir.join("not-executed"),
            probe_lock: Arc::new(tokio::sync::Mutex::new(())),
            apply_timeout: 10,
            local_agent: Arc::new(tokio::sync::Mutex::new(
                chain_panel::local_agent::LocalAgent::default(),
            )),
            local_url: "http://127.0.0.1:1".into(),
        }
    }
    #[tokio::test]
    async fn disconnect_removes_local_record_and_reports_remote_revocation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let router = Router::new().route("/{case}/api/federation/revoke", post(move |Path(case): Path<String>| {
            let calls = recorded.clone();
            async move {
                calls.lock().unwrap().push(case.clone());
                match case.as_str() {
                    "confirmed" => Json(json!({"ok":true})).into_response(),
                    "ambiguous" => Json(json!({"accepted":true})).into_response(),
                    _ => (StatusCode::BAD_GATEWAY, "upstream unavailable").into_response(),
                }
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
        let directory = tempfile::tempdir().unwrap();
        for case in ["confirmed", "ambiguous", "error"] {
            let app = app(directory.path());
            let removed = Remote { id: "removed".into(), name: "fixture".into(), url: format!("http://{address}/{case}"), token: "test".into(), seen: 0, error: String::new(), policy_error: String::new(), snapshot: Value::Null };
            let mut retained = removed.clone(); retained.id = "retained".into();
            {
                let mut store = app.store.lock().unwrap();
                store.doc.fleet.remotes = vec![removed, retained];
                store.doc.fleet.controller_hash = "preserve-parent-binding".into();
            }
            let result = disconnect(State(app.clone()), Path("removed".into())).await.unwrap().0;
            assert_eq!(result["ok"], true);
            assert_eq!(result["remote_revoked"], case == "confirmed");
            assert_eq!(result["warning"].is_null(), case == "confirmed");
            let store = app.store.lock().unwrap();
            assert_eq!(store.doc.fleet.remotes.len(), 1);
            assert_eq!(store.doc.fleet.remotes[0].id, "retained");
            assert_eq!(store.doc.fleet.controller_hash, "preserve-parent-binding");
            let persisted: String = store.conn.query_row("SELECT body FROM state WHERE id=1", [], |row| row.get(0)).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&persisted).unwrap()["fleet"]["remotes"].as_array().unwrap().len(), 1);
        }
        assert_eq!(*calls.lock().unwrap(), ["confirmed", "ambiguous", "error"]);
        server.abort(); let _ = server.await;
        let _released = std::net::TcpListener::bind(address).unwrap();
    }

    #[tokio::test]
    async fn disconnect_offline_and_failed_local_save_preserve_truth() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let directory = tempfile::tempdir().unwrap();
        let app = app(directory.path());
        let removed = Remote { id: "offline".into(), name: "offline fixture".into(), url: format!("http://{address}"), token: "test".into(), seen: 0, error: String::new(), policy_error: String::new(), snapshot: Value::Null };
        app.store.lock().unwrap().doc.fleet.remotes.push(removed.clone());
        let result = disconnect(State(app.clone()), Path("offline".into())).await.unwrap().0;
        assert_eq!(result["ok"], true);
        assert_eq!(result["remote_revoked"], false);
        assert!(result["warning"].as_str().unwrap().contains("远端连接失败或超时"));
        assert!(app.store.lock().unwrap().doc.fleet.remotes.is_empty());
        {
            let mut store = app.store.lock().unwrap();
            store.doc.fleet.remotes.push(removed);
            store.save().unwrap();
            store.conn.execute_batch("PRAGMA query_only=ON").unwrap();
        }
        assert!(disconnect(State(app.clone()), Path("offline".into())).await.is_err());
        assert_eq!(app.store.lock().unwrap().doc.fleet.remotes[0].id, "offline", "本地保存失败不能丢失接入记录或宣告成功");
    }

    #[tokio::test]
    async fn archive_preserves_failure_and_never_dispatches_or_resumes() {
        let directory = tempfile::tempdir().unwrap();
        let app = app(directory.path());
        let job_id = id();
        let mut receipt = json!({
            "id":job_id,"state":"running","action":"upgrade",
            "targets":[{"id":"no-remote","state":"failed","result":{
                "state":"failed","maintenance_state":"succeeded",
                "verification":{"state":"failed","detail":"fixture probe failed"}
            }}]
        });
        app.store.lock().unwrap().doc.fleet.receipts.insert(job_id.clone(), receipt.clone());
        assert!(archive_batch(State(app.clone()), Path(job_id.clone())).await.is_err());
        assert_eq!(app.store.lock().unwrap().doc.fleet.receipts[&job_id], receipt);
        receipt["state"] = json!("paused");
        app.store.lock().unwrap().doc.fleet.receipts.insert(job_id.clone(), receipt.clone());
        let _ = archive_batch(State(app.clone()), Path(job_id.clone())).await.unwrap();
        receipt["archived"] = json!(true);
        assert_eq!(app.store.lock().unwrap().doc.fleet.receipts[&job_id], receipt);
        let _ = archive_batch(State(app.clone()), Path(job_id.clone())).await.unwrap();
        assert!(resume_batch(State(app.clone()), Path(job_id.clone())).await.is_err());
        assert!(recheck_batch(State(app.clone()), Path((job_id.clone(), "no-remote".into()))).await.is_err());
        // There is no remote: dispatching anything would fail instead of completing here.
        work_batch(&app).await.unwrap();
        verify_batches(&app).await.unwrap();
        assert_eq!(app.store.lock().unwrap().doc.fleet.receipts[&job_id], receipt);
        assert!(archive_batch(State(app), Path(id())).await.is_err());
    }

    #[tokio::test]
    async fn manual_recheck_preserves_maintenance_and_validates_target() {
        let directory = tempfile::tempdir().unwrap();
        let app = app(directory.path());
        let job_id = id();
        let receipt = json!({"id":job_id,"state":"paused","action":"upgrade","targets":[
            {"id":"done","state":"failed","task_id":"original","error":"组件维护已完成，但整链验证失败：timeout"},
            {"id":"waiting","state":"pending"}
        ]});
        app.store.lock().unwrap().doc.fleet.receipts.insert(job_id.clone(), receipt.clone());
        for target in ["missing", "waiting"] {
            assert!(recheck_batch(State(app.clone()), Path((job_id.clone(), target.into()))).await.is_err());
        }
        assert_eq!(app.store.lock().unwrap().doc.fleet.receipts[&job_id], receipt);
        let _ = recheck_batch(State(app.clone()), Path((job_id.clone(), "done".into()))).await.unwrap();
        let saved = app.store.lock().unwrap().doc.fleet.receipts[&job_id].clone();
        assert_eq!(saved["state"], "paused", "连接复查不能启动未执行的维护");
        assert_eq!(saved["targets"][1], receipt["targets"][1]);
        assert_eq!(saved["targets"][0]["task_id"], "original");
        assert!(maintenance_succeeded(&saved["targets"][0]));
        assert_eq!(saved["targets"][0]["result"]["verification"]["state"], "pending");
    }
    #[tokio::test]
    async fn latest_xray_maintenance_retries_verification_without_reinstalling() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task_ids = Arc::new(Mutex::new(Vec::<Value>::new()));
        let recorded_ids = task_ids.clone();
        let mut document = Document::default();
        document.lines.push(serde_json::from_value(json!({
            "id":id(),"name":"fixture broken entry","kind":"vless","hops":[]
        })).unwrap());
        let document = Arc::new(Mutex::new(document));
        let served_document = document.clone();
        let router = Router::new()
            .route("/api/federation/task", post(move |Json(body): Json<Value>| {
                let ids = recorded_ids.clone();
                async move {
                    assert_eq!(body["xray_channel"], "latest");
                    ids.lock().unwrap().push(body["id"].clone());
                    Json(json!({"state":"succeeded","detail":"components updated"}))
                }
            }))
            .route("/api/federation/state", get(|| async {
                Json(json!({"nodes":[],"monitoring":{"effective":Policy::default()}}))
            }))
            .route("/api/federation/document", get(move || {
                let doc = served_document.clone();
                async move { Json(serde_json::to_value(&*doc.lock().unwrap()).unwrap()) }
            }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
        let directory = tempfile::tempdir().unwrap();
        let app = app(directory.path());
        let remote_id = id();
        let job_id = id();
        let task_id = id();
        {
            let mut store = app.store.lock().unwrap();
            store.doc.fleet.remotes.push(Remote {
                id: remote_id.clone(), name: "fixture".into(), url: format!("http://{address}"),
                token: "test".into(), seen: now(), error: String::new(),
                policy_error: String::new(), snapshot: Value::Null,
            });
            store.doc.fleet.receipts.insert(job_id.clone(), json!({
                "id":job_id,"action":"upgrade","version":"0.2.40","xray_channel":"latest","state":"running",
                "targets":[{"id":remote_id,"task_id":task_id,"state":"pending"}]
            }));
        }
        let first = work_batch(&app).await;
        let maintained = app.store.lock().unwrap().doc.fleet.receipts[&job_id].clone();
        let checked = verify_batches(&app).await;
        let failed = app.store.lock().unwrap().doc.fleet.receipts[&job_id].clone();
        let second = work_batch(&app).await;
        verify_batches(&app).await.unwrap();
        let failed_again = app.store.lock().unwrap().doc.fleet.receipts[&job_id].clone();
        document.lock().unwrap().lines.clear();
        let _ = recheck_batch(State(app.clone()), Path((job_id.clone(), remote_id.clone()))).await.unwrap();
        assert_eq!(app.store.lock().unwrap().doc.fleet.receipts[&job_id]["targets"][0]["result"]["verification"]["state"], "pending");
        let third = verify_batches(&app).await;
        let passed = app.store.lock().unwrap().doc.fleet.receipts[&job_id].clone();
        server.abort();
        let _ = server.await;
        first.unwrap(); checked.unwrap(); second.unwrap(); third.unwrap();
        let _released = std::net::TcpListener::bind(address).unwrap();
        assert_eq!(maintained["state"], "succeeded");
        assert_eq!(maintained["targets"][0]["result"]["verification"]["state"], "pending");
        assert_eq!(failed, failed_again, "未到复查时间，不重复检查");
        for job in [&failed, &failed_again] {
            assert_eq!(job["state"], "succeeded");
            assert_eq!(job["targets"][0]["state"], "succeeded");
            let result = &job["targets"][0]["result"];
            assert_eq!(result["maintenance_state"], "succeeded");
            assert_eq!(result["verification"]["state"], "failed");
            assert!(result["verification"]["detail"].as_str().unwrap().contains("无入口"));
            assert!(result["verification"]["detail"].as_str().unwrap().contains("fixture broken entry"));
        }
        assert_eq!(passed["state"], "succeeded");
        assert_eq!(passed["targets"][0]["result"]["maintenance_state"], "succeeded");
        assert_eq!(passed["targets"][0]["result"]["verification"]["state"], "succeeded");
        assert_eq!(*task_ids.lock().unwrap(), vec![json!(task_id)]);
    }

    #[tokio::test]
    async fn hundred_upgrades_are_bounded_and_one_failure_does_not_stop_the_rest() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(Mutex::new(BTreeMap::<String, usize>::new()));
        let operations = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let concurrent = Arc::new(AtomicUsize::new(0));
        let (seen, active, peak, http, parallel) = (calls.clone(), operations.clone(), maximum.clone(), requests.clone(), concurrent.clone());
        let router = Router::new().route("/api/federation/task", post(move |Json(body): Json<Value>| {
            let (seen, active, peak, http, parallel) = (seen.clone(), active.clone(), peak.clone(), http.clone(), parallel.clone());
            async move {
                let id = body["id"].as_str().unwrap().to_string();
                parallel.fetch_max(http.fetch_add(1, SeqCst) + 1, SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                http.fetch_sub(1, SeqCst);
                let mut seen = seen.lock().unwrap();
                let count = seen.entry(id.clone()).or_default();
                *count += 1;
                if *count == 1 {
                    peak.fetch_max(active.fetch_add(1, SeqCst) + 1, SeqCst);
                    Json(json!({"state":"running"}))
                } else {
                    active.fetch_sub(1, SeqCst);
                    Json(json!({"state":if id == "task-0" { "failed" } else { "succeeded" },"error":if id == "task-0" { "fixture install failed" } else { "" }}))
                }
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
        let directory = tempfile::tempdir().unwrap();
        let app = app(directory.path());
        let job_id = id();
        {
            let mut s = app.store.lock().unwrap();
            let targets: Vec<_> = (0..100).map(|i| {
                let remote_id = format!("remote-{i}");
                s.doc.fleet.remotes.push(Remote { id:remote_id.clone(), name:remote_id.clone(), url:format!("http://{address}"),
                    token:"test".into(), seen:now(), error:String::new(), policy_error:String::new(), snapshot:Value::Null });
                json!({"id":remote_id,"task_id":format!("task-{i}"),"state":"pending"})
            }).collect();
            s.doc.fleet.receipts.insert(job_id.clone(), json!({"id":job_id,"action":"upgrade","version":"0.2.44","state":"running","targets":targets}));
        }
        let completed = async {
            for _ in 0..40 { work_batch(&app).await?; }
            Ok::<_, anyhow::Error>(())
        }.await;
        server.abort(); let _ = server.await;
        let _released = std::net::TcpListener::bind(address).unwrap();
        completed.unwrap();
        assert_eq!(maximum.load(SeqCst), 5, "远端运行的升级不能超过 5 台");
        assert!((2..=5).contains(&concurrent.load(SeqCst)), "实际请求必须并发");
        assert_eq!(operations.load(SeqCst), 0);
        let seen = calls.lock().unwrap();
        assert_eq!(seen.len(), 100);
        assert!(seen.values().all(|count| *count == 2), "完成或失败的任务不能重复下发");
        let s = app.store.lock().unwrap();
        let job = &s.doc.fleet.receipts[&job_id];
        assert_eq!(job["state"], "completed");
        assert_eq!(job["targets"][0]["state"], "failed");
        assert_eq!(job["targets"].as_array().unwrap().iter().filter(|t| t["state"] == "succeeded").count(), 99);
    }

    #[tokio::test]
    async fn legacy_resume_keeps_completed_upgrades_and_original_task_ids() {
        let legacy = json!({"state":"failed","error":"组件维护已完成，但整链验证失败：timeout"});
        assert!(maintenance_succeeded(&legacy));
        assert!(!maintenance_succeeded(&json!({"state":"unknown"})));
        let mut job = json!({"state":"paused","targets":[legacy,{"state":"pending"}]});
        finish_batch(&mut job);
        assert_eq!(job["state"], "paused", "旧任务未执行的升级不能自动恢复");
        let directory = tempfile::tempdir().unwrap();
        let app = app(directory.path());
        let job_id = id();
        job["targets"][0]["task_id"] = json!("completed-task");
        job["targets"][1]["task_id"] = json!("pending-task");
        app.store.lock().unwrap().doc.fleet.receipts.insert(job_id.clone(), job);
        let _ = resume_batch(State(app.clone()), Path(job_id.clone())).await.unwrap();
        let s = app.store.lock().unwrap();
        let resumed = &s.doc.fleet.receipts[&job_id];
        assert_eq!(resumed["state"], "running");
        assert_eq!(resumed["targets"][0]["state"], "succeeded");
        assert_eq!(resumed["targets"][0]["task_id"], "completed-task");
        assert_eq!(resumed["targets"][1]["state"], "pending");
        assert_eq!(resumed["targets"][1]["task_id"], "pending-task");
    }

    #[tokio::test]
    async fn policy_failure_keeps_fresh_remote_state_and_controller_clock() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new()
            .route("/api/federation/state", get(|| async {
                Json(json!({"time":now(),"version":"fixture","monitoring":{"override":{"enabled":true}}}))
            }))
            .route("/api/federation/policy", post(|| async {
                (StatusCode::BAD_REQUEST, Json(json!({"error":"fixture policy rejected"})))
            }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
        let directory = tempfile::tempdir().unwrap();
        let app = app(directory.path());
        let remote = Remote {
            id: id(), name: "fixture".into(), url: format!("http://{address}"),
            token: "test".into(), seen: 1, error: "old connection error".into(),
            policy_error: String::new(), snapshot: Value::Null,
        };
        app.store.lock().unwrap().doc.fleet.remotes.push(remote.clone());
        let result = monitor_api::poll_remote(&app, remote, false).await;
        server.abort();
        let _ = server.await;
        result.unwrap();
        let Json(value) = view(State(app)).await;
        assert!(value["server_now"].as_u64().unwrap() > 1);
        assert!(value["remotes"][0]["seen"].as_u64().unwrap() > 1);
        assert_eq!(value["remotes"][0]["snapshot"]["version"], "fixture");
        assert_eq!(value["remotes"][0]["error"], "");
        assert!(value["remotes"][0]["policy_error"].as_str().unwrap().contains("fixture policy rejected"));
    }

    #[tokio::test]
    async fn local_and_remote_state_expose_the_same_versions() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let Json(local) = state(State(app.clone())).await;
        let Json(remote) = remote_state(State(app)).await;
        assert_eq!(local["version"], env!("CARGO_PKG_VERSION"));
        assert!(local["agent_version"].is_null());
        for key in ["version", "agent_version", "agent_seen", "cores", "maintenance", "maintenance_actions"] {
            assert_eq!(local[key], remote[key], "{key}");
        }
    }

    #[tokio::test]
    async fn batch_validates_sources_and_accepts_unsynced_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let remote_id = id();
        app.store.lock().unwrap().doc.fleet.remotes.push(Remote {
            id: remote_id.clone(), name: "test".into(), url: "https://unused.invalid".into(),
            token: String::new(), seen: now(), error: String::new(), policy_error: String::new(),
            snapshot: Value::Null,
        });
        let input = |channel: &str| Batch { id: id(), targets: vec![remote_id.clone()],
            action: "upgrade".into(), version: "0.2.47".into(), xray_channel: channel.into(), congestion_control: String::new(), qdisc: String::new(), lines: BTreeMap::new(), core: String::new(), security_update: false, rollback_safe: false, prerelease: false };
        assert!(batch(State(app.clone()), Json(input("nightly"))).await.is_err());
        let Json(result) = batch(State(app.clone()), Json(input("latest"))).await.unwrap();
        assert_eq!(app.store.lock().unwrap().doc.fleet.receipts[result["id"].as_str().unwrap()]["xray_channel"], "latest");
    }

    #[tokio::test]
    async fn restart_all_persists_task_without_waiting_for_snapshot_cache() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let remote_id = id();
        app.store.lock().unwrap().doc.fleet.remotes.push(Remote {
            id: remote_id.clone(), name: "test".into(), url: "https://unused.invalid".into(),
            token: String::new(), seen: now(), error: String::new(), policy_error: String::new(),
            snapshot: Value::Null,
        });
        let task = id();
        let input = |action: &str| Batch { id: task.clone(), targets: vec![remote_id.clone()],
            action: action.into(), version: String::new(), xray_channel: String::new(), congestion_control: String::new(), qdisc: String::new(), lines: BTreeMap::new(), core: String::new(), security_update: false, rollback_safe: false, prerelease: false };
        let Json(result) = batch(State(app.clone()), Json(input("restart-all"))).await.unwrap();
        let _ = batch(State(app.clone()), Json(input("restart-all"))).await.unwrap();
        assert!(batch(State(app.clone()), Json(input("restart-agent"))).await.is_err());
        let store = app.store.lock().unwrap();
        let job = &store.doc.fleet.receipts[result["id"].as_str().unwrap()];
        assert_eq!(job["action"], "restart-all");
        assert_eq!(job["targets"][0]["id"], remote_id);
        assert_eq!(job["targets"][0]["state"], "pending");
    }

    #[tokio::test]
    async fn network_tuning_validates_parameters_and_keeps_identity() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let remote_id = id();
        app.store.lock().unwrap().doc.fleet.remotes.push(Remote {
            id: remote_id.clone(), name: "test".into(), url: "https://unused.invalid".into(),
            token: String::new(), seen: now(), error: String::new(), policy_error: String::new(),
            snapshot: Value::Null,
        });
        let task = id();
        let input = |qdisc: &str| Batch { id: task.clone(), targets: vec![remote_id.clone(), "local".into()],
            action: "network-tune".into(), version: String::new(), xray_channel: String::new(),
            congestion_control: "bbr".into(), qdisc: qdisc.into(), lines: BTreeMap::new(), core: String::new(), security_update: false, rollback_safe: false, prerelease: false };
        assert!(batch(State(app.clone()), Json(input("fq;id"))).await.is_err());
        let _ = batch(State(app.clone()), Json(input("fq"))).await.unwrap();
        let _ = batch(State(app.clone()), Json(input("fq"))).await.unwrap();
        assert!(batch(State(app.clone()), Json(input("cake"))).await.is_err());
        let store = app.store.lock().unwrap();
        assert_eq!(store.doc.fleet.receipts[&task]["congestion_control"], "bbr");
        assert_eq!(store.doc.fleet.receipts[&task]["qdisc"], "fq");
        assert_eq!(store.doc.fleet.receipts[&task]["targets"][1]["id"], "local");
        drop(store);
        app.store.lock().unwrap().doc.fleet.receipts.clear();
        let mut local = input("fq");
        local.targets = vec!["local".into()];
        local.action = "restart-all".into();
        local.congestion_control.clear();
        local.qdisc.clear();
        assert!(batch(State(app.clone()), Json(local)).await.is_err());
        let mut local = input("fq");
        local.targets = vec!["local".into()];
        let _ = batch(State(app.clone()), Json(local)).await.unwrap();
        assert!(recheck_batch(State(app.clone()), Path((task.clone(), "local".into()))).await.is_err());
        app.store.lock().unwrap().doc.fleet.receipts.get_mut(&task).unwrap()["targets"][0] =
            json!({"id":"local","state":"succeeded","result":{"verification":{"state":"succeeded"}}});
        verify_batches(&app).await.unwrap();
        assert_eq!(app.store.lock().unwrap().doc.fleet.receipts[&task]["targets"][0]["result"]["verification"]["state"], "succeeded");
    }

    #[tokio::test]
    async fn member_guard_blocks_tunnels_and_revocation_keeps_admin_session() {
        use axum::body::{Body, to_bytes};
        use hyper::service::Service;
        let directory = tempfile::tempdir().unwrap();
        let app = app(directory.path());
        let member_id = id();
        let actor = Actor { id: member_id.clone(), name: "财务成员".into(), role: Role::Finance };
        app.store.lock().unwrap().doc.operator_members.push(OperatorMember { id: member_id.clone(), name: actor.name.clone(),
            role: actor.role, token_hash: digest("member-key"), created_at: now(), revoked_at: 0 });
        app.sessions.lock().unwrap().insert(digest("member-session"), Session { expires: now() + 600, actor: actor.clone(), delegated_by: None });
        app.sessions.lock().unwrap().insert(digest("admin-session"), Session { expires: now() + 600, actor: Actor::admin(), delegated_by: None });
        let router = Router::new()
            .route("/api/state", get(state_view))
            .route("/api/customers", post(|Extension(actor): Extension<Actor>| async move { Json(json!(actor)) }))
            .route("/api/future-sensitive", get(|| async { "must not reach" }))
            .route("/api/fleet/{id}/forward", post(|| async { "must not reach" }))
            .route("/api/fleet/{id}/login", post(|| async { "must not reach" }))
            .route("/api/federation/ticket", post(|| async { "must not reach" }))
            .route("/api/federation/login", post(exchange))
            .route("/api/security/members/{id}/revoke", post(security_api::revoke_member))
            .layer(middleware::from_fn_with_state(app.clone(), guard))
            .with_state(app.clone());
        let service = hyper_util::service::TowerToHyperService::new(router);
        let request = |method: &str, path: &str, session: &str, body: Value| Request::builder().method(method).uri(path)
            .header("host", "panel.test").header("origin", "https://panel.test")
            .header("content-type", "application/json").header("x-chain-request", "1")
            .header("cookie", format!("chain_session={session}")).header("x-chain-actor", "administrator")
            .body(Body::from(body.to_string())).unwrap();
        for (method, path) in [
            ("GET", "/api/future-sensitive".into()),
            ("POST", format!("/api/fleet/{member_id}/forward")),
            ("POST", format!("/api/fleet/{member_id}/login")),
            ("POST", "/api/federation/ticket".into()),
        ] {
            let response = service.call(request(method, &path, "member-session", json!({}))).await.unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        }
        let response = service.call(request("POST", "/api/federation/login", "member-session", json!({"ticket":"invalid"}))).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = service.call(request("POST", "/api/customers", "member-session", json!({"actor":"administrator"}))).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(body["id"], member_id);
        assert_eq!(body["role"], "finance");
        let audit = app.store.lock().unwrap().doc.operator_audit.last().unwrap().clone();
        assert_eq!(audit.actor, actor);
        assert_eq!(audit.response_status, Some(200));

        let response = service.call(request("POST", &format!("/api/security/members/{member_id}/revoke"), "admin-session", json!({"token":"test"}))).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!app.sessions.lock().unwrap().contains_key(&digest("member-session")));
        assert!(app.sessions.lock().unwrap().contains_key(&digest("admin-session")));
        assert_eq!(service.call(request("GET", "/api/state", "member-session", json!({}))).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(service.call(request("GET", "/api/state", "admin-session", json!({}))).await.unwrap().status(), StatusCode::OK);
        app.store.lock().unwrap().conn.execute_batch("CREATE TRIGGER fail_audit BEFORE INSERT ON operator_audit_log BEGIN SELECT RAISE(ABORT,'audit failed'); END").unwrap();
        let completed = service.call(request("POST", "/api/customers", "admin-session", json!({}))).await.unwrap();
        assert_eq!(completed.status(), StatusCode::OK);
        assert!(completed.headers().contains_key("x-chain-audit-error"));
        let body: Value = serde_json::from_slice(&to_bytes(completed.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(body["role"], "admin");
    }

    #[tokio::test]
    async fn customer_query_tokens_do_not_authenticate_backend() {
        use axum::body::Body;
        use hyper::service::Service;
        let directory = tempfile::tempdir().unwrap();
        let app = app(directory.path());
        app.store.lock().unwrap().doc.customer_query_tokens.insert("plan:fixture".into(), digest("customer-query-token"));
        let response = login(State(app.clone()), HeaderMap::new(), None, Json(Login { token: "customer-query-token".into(), code: String::new() })).await.unwrap_err();
        assert_eq!(response.0, StatusCode::UNAUTHORIZED);
        assert!(app.sessions.lock().unwrap().is_empty());
        let router = Router::new().route("/api/state", get(state_view))
            .layer(middleware::from_fn_with_state(app.clone(), guard)).with_state(app);
        let service = hyper_util::service::TowerToHyperService::new(router);
        let request = Request::builder().uri("/api/state")
            .header("cookie", "chain_session=customer-query-token")
            .header("authorization", "Bearer customer-query-token")
            .body(Body::empty()).unwrap();
        assert_eq!(service.call(request).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn batch3_revoke_invalidates_sessions_even_when_exchange_is_still_issuing() {
        use axum::body::Body;
        use hyper::service::Service;
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let member = Actor { id: id(), name: "成员".into(), role: Role::Viewer };
        {
            let mut store = app.store.lock().unwrap();
            store.doc.fleet.controller_hash = digest("first-controller");
            store.doc.operator_members.push(OperatorMember { id: member.id.clone(), name: member.name.clone(),
                role: member.role, token_hash: digest("member"), created_at: now(), revoked_at: 0 });
        }
        app.sessions.lock().unwrap().insert(digest("old-member"), Session { expires: now()+60, actor: member, delegated_by: None });
        let router = Router::new().route("/api/federation/login", post(exchange))
            .route("/api/security/members", get(security_api::members))
            .layer(middleware::from_fn_with_state(app.clone(), guard)).with_state(app.clone());
        let service = hyper_util::service::TowerToHyperService::new(router);
        let first = ticket(State(app.clone())).await.unwrap().0;
        let login = Request::post("/api/federation/login").header("cookie", "chain_session=old-member")
            .header("x-chain-request", "1").header("content-type", "application/json")
            .body(Body::from(first.to_string())).unwrap();
        let issued = service.call(login).await.unwrap();
        assert_eq!(issued.status(), StatusCode::OK);
        let check = |res: &Response| Request::get("/api/security/members")
            .header("cookie", res.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap()).body(Body::empty()).unwrap();
        assert_eq!(service.call(check(&issued)).await.unwrap().status(), StatusCode::OK);
        assert!(!app.sessions.lock().unwrap().contains_key(&digest("old-member")));

        let second: Ticket = serde_json::from_value(ticket(State(app.clone())).await.unwrap().0).unwrap();
        let hash = digest(&second.ticket);
        // Hold issuance after ticket consumption, then revoke before the session can be inserted.
        let held = app.sessions.lock().unwrap();
        let pending = tokio::spawn(exchange(State(app.clone()), HeaderMap::new(), None, Json(second)));
        tokio::time::timeout(Duration::from_secs(2), async {
            while app.tickets.lock().unwrap().contains_key(&hash) { tokio::task::yield_now().await; }
        }).await.unwrap();
        let mut revoking = tokio::spawn(revoke(State(app.clone())));
        let revoked = tokio::time::timeout(Duration::from_secs(2), &mut revoking).await;
        drop(held);
        assert_eq!(revoked.unwrap().unwrap().unwrap().0["ok"], true);
        let late = pending.await.unwrap().unwrap();
        for res in [&issued, &late] {
            assert_eq!(service.call(check(res)).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        }
        app.store.lock().unwrap().doc.fleet.controller_hash = digest("second-controller");
        assert_eq!(service.call(check(&late)).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn batch3_fleet_snapshot_redacts_private_keys_and_full_ticket_pool_returns_429() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let mut doc = rental_public::tests::document();
        doc.fleet.controller_hash = digest("controller");
        doc.lines[0].access.tls.key = "fixture-tls-key".into();
        doc.lines[0].access.reality = Some(serde_json::from_value(json!({"target":"example.com:443","server_name":"example.com",
            "credentials":{"private_key":"fixture-reality-key","public_key":"public","short_id":"ab"}})).unwrap());
        app.store.lock().unwrap().doc = doc;
        let remote = remote_state(State(app.clone())).await.0;
        assert!(!remote.to_string().contains("fixture-tls-key") && !remote.to_string().contains("fixture-reality-key"));
        assert_eq!(remote["lines"][0]["access"]["reality"]["credentials"]["public_key"], "public");
        assert_eq!(app.store.lock().unwrap().doc.lines[0].access.tls.key, "fixture-tls-key");
        for _ in 0..100 { assert!(ticket(State(app.clone())).await.is_ok()); }
        assert_eq!(ticket(State(app)).await.unwrap_err().into_response().status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn batch3_member_logins_cannot_evict_an_admin() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let role = Role::Viewer;
        app.store.lock().unwrap().doc.operator_members.push(OperatorMember { id: id(), name: "成员".into(),
            role, token_hash: digest("member"), created_at: now(), revoked_at: 0 });
        let mut admin = Session { expires: now()+60, actor: Actor::admin(), delegated_by: None };
        app.sessions.lock().unwrap().insert("online-admin".into(), admin.clone());
        for _ in 0..105 {
            assert_eq!(login(State(app.clone()), HeaderMap::new(), None, Json(Login {token:"member".into(), code:String::new()}))
                .await.unwrap().status(), StatusCode::OK);
        }
        {
            let mut sessions = app.sessions.lock().unwrap();
            assert_eq!(sessions.len(), 100);
            assert!(sessions.contains_key("online-admin"));
            admin.expires += 10;
            sessions.values_mut().for_each(|s| *s = admin.clone());
        }
        assert_eq!(login(State(app.clone()), HeaderMap::new(), None, Json(Login {token:"member".into(), code:String::new()}))
            .await.unwrap_err().0, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(app.sessions.lock().unwrap().len(), 100);
    }

    #[tokio::test]
    async fn machine_auth_is_scoped_and_keeps_origin_checks() {
        use axum::body::Body;
        use hyper::service::Service;
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        app.store.lock().unwrap().doc.fleet.controller_hash = digest("machine-token");
        let router = Router::new()
            .route("/api/lines", post(|| async { "ok" }))
            .route("/api/security/token", post(|| async { "must not reach" }))
            .layer(middleware::from_fn_with_state(app.clone(), guard));
        let service = hyper_util::service::TowerToHyperService::new(router);
        for (path, host, token, marker, origin, expected) in [
            (
                "/api/lines",
                "panel.test",
                "machine-token",
                true,
                "https://panel.test",
                StatusCode::OK,
            ),
            (
                "/api/lines",
                "PANEL.TEST:443",
                "machine-token",
                true,
                "https://panel.test",
                StatusCode::OK,
            ),
            (
                "/api/lines",
                "panel.test",
                "wrong",
                true,
                "https://panel.test",
                StatusCode::UNAUTHORIZED,
            ),
            (
                "/api/security/token",
                "panel.test",
                "machine-token",
                true,
                "https://panel.test",
                StatusCode::UNAUTHORIZED,
            ),
            (
                "/api/lines",
                "panel.test",
                "machine-token",
                false,
                "https://panel.test",
                StatusCode::FORBIDDEN,
            ),
            (
                "/api/lines",
                "panel.test",
                "machine-token",
                true,
                "https://other.test",
                StatusCode::FORBIDDEN,
            ),
        ] {
            let mut request = Request::builder()
                .method("POST")
                .uri(path)
                .header("host", host)
                .header("origin", origin)
                .header("authorization", format!("Bearer {token}"));
            if marker {
                request = request.header("x-chain-request", "1");
            }
            let response = service
                .call(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{path} {host} {origin}");
        }
    }
    #[tokio::test]
    async fn invitation_and_ticket_are_single_use_and_unbinding_revokes_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        let code = invite(State(app.clone())).await.unwrap().0["code"]
            .as_str()
            .unwrap()
            .to_string();
        let _ = pair(
            State(app.clone()),
            HeaderMap::new(),
            None,
            Json(Pair {
                code: code.clone(),
                name: "controller".into(),
                controller_id: id(),
            }),
        )
        .await
        .unwrap();
        assert!(
            pair(
                State(app.clone()),
                HeaderMap::new(),
                None,
                Json(Pair {
                    code,
                    name: "another".into(),
                    controller_id: id()
                })
            )
            .await
            .is_err()
        );
        let value = ticket(State(app.clone())).await.unwrap().0["ticket"]
            .as_str()
            .unwrap()
            .to_string();
        let response = exchange(
            State(app.clone()),
            HeaderMap::new(),
            None,
            Json(Ticket {
                ticket: value.clone(),
            }),
        )
        .await
        .unwrap();
        assert!(
            response.headers()["set-cookie"]
                .to_str()
                .unwrap()
                .contains("HttpOnly; SameSite=Strict")
        );
        assert!(
            exchange(State(app.clone()), HeaderMap::new(), None, Json(Ticket { ticket: value }))
                .await
                .is_err()
        );
        assert_eq!(app.sessions.lock().unwrap().len(), 1);
        let pending = ticket(State(app.clone())).await.unwrap().0["ticket"]
            .as_str()
            .unwrap()
            .to_string();
        app.sessions
            .lock()
            .unwrap()
            .insert("independent-session".into(), Session { expires: now() + 600, actor: Actor::admin(), delegated_by: None });
        let _ = revoke(State(app.clone())).await.unwrap();
        assert_eq!(app.sessions.lock().unwrap().values().filter(|s| s.actor(&[], "", now()).is_some()).count(), 1);
        assert!(
            app.sessions
                .lock()
                .unwrap()
                .contains_key("independent-session")
        );
        assert!(
            exchange(State(app.clone()), HeaderMap::new(), None, Json(Ticket { ticket: pending }))
                .await
                .is_err()
        );
        assert!(
            app.store
                .lock()
                .unwrap()
                .doc
                .fleet
                .controller_hash
                .is_empty()
        );
    }
    #[tokio::test]
    async fn expired_invitation_and_ticket_cannot_authenticate() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path());
        {
            let mut s = app.store.lock().unwrap();
            s.doc.fleet.invitation_hash = digest("expired");
            s.doc.fleet.invitation_expires = now() - 1;
        }
        assert!(
            pair(
                State(app.clone()),
                HeaderMap::new(),
                None,
                Json(Pair {
                    code: "expired".into(),
                    name: "controller".into(),
                    controller_id: id()
                })
            )
            .await
            .is_err()
        );
        app.store.lock().unwrap().doc.fleet.controller_hash = digest("owner");
        app.tickets
            .lock()
            .unwrap()
            .insert(digest("ticket"), (now() - 1, digest("owner")));
        assert!(
            exchange(
                State(app.clone()),
                HeaderMap::new(),
                None,
                Json(Ticket {
                    ticket: "ticket".into()
                })
            )
            .await
            .is_err()
        );
    }
}
