use super::*;

fn applied(doc: &Document) -> Document {
    Document {
        nodes: doc.applied_nodes.clone(),
        lines: doc.applied_lines.clone(),
        externals: doc.applied_externals.clone(),
        ..Default::default()
    }
}
pub async fn export(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let doc = applied(&app.store.lock().unwrap().doc);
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
    line_ids: Vec<String>,
    #[serde(default)]
    policy: SubscriptionPolicy,
}

#[derive(Deserialize)]
pub struct SubscriptionSettings {
    name: String,
    policy: SubscriptionPolicy,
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

impl SubscriptionSettings {
    fn normalize(&mut self) -> Result<()> {
        ensure!(!self.name.trim().is_empty() && self.name.len() <= 120, "订阅名称无效");
        normalize_policy(&mut self.policy)
    }
}

pub async fn subscribe(
    State(app): State<App>,
    Json(input): Json<SubscriptionInput>,
) -> ApiResult<Json<Value>> {
    let mut settings = SubscriptionSettings { name: input.name, policy: input.policy };
    settings.normalize()?;
    ensure!(!input.line_ids.is_empty(), "请至少选择一条代理线路");
    let token = secret();
    let subscription = Subscription {
        id: id(),
        name: settings.name,
        token_hash: digest(&token),
        line_ids: input.line_ids,
        created: now(),
        policy: settings.policy,
        clients: Vec::new(),
        rejected: Vec::new(),
    };
    edit(&app, |d| {
        ensure!(d.subscriptions.len() < 100, "最多创建 100 个订阅");
        ensure!(
            subscription
                .line_ids
                .iter()
                .all(|id| d.lines.iter().any(|l| l.id == *id && l.kind == Kind::Vless)),
            "订阅引用了不存在的代理线路"
        );
        d.subscriptions.push(subscription.clone());
        Ok(())
    })?;
    Ok(Json(
        json!({"id":subscription.id,"path":format!("/subscription/{token}")}),
    ))
}

fn subscription_mut<'a>(doc: &'a mut Document, id: &str) -> Result<&'a mut Subscription> {
    doc.subscriptions.iter_mut().find(|s| s.id == id).context("订阅不存在或已撤销")
}

pub async fn update_subscription(
    State(app): State<App>, Path(id): Path<String>, Json(mut settings): Json<SubscriptionSettings>,
) -> ApiResult<Json<Value>> {
    settings.normalize()?;
    edit(&app, |doc| {
        let s = subscription_mut(doc, &id)?;
        s.name = settings.name;
        s.policy = settings.policy;
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}

pub async fn reset_subscription_clients(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    edit(&app, |doc| {
        let s = subscription_mut(doc, &id)?;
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

pub async fn subscription(State(app): State<App>, Path(token): Path<String>, request: Request) -> ApiResult<Response> {
    let at = now();
    let peer = client_ip_from_request(&request).to_canonical();
    rental_public::count_request(&PULLS, peer, at, 60, "订阅拉取")?;
    let token_hash = digest(&token);
    let mut store = app.store.lock().unwrap();
    let index = store.doc.subscriptions.iter().position(|s| equal(&s.token_hash, &token_hash))
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "订阅不存在或已撤销"))?;
    let s = &store.doc.subscriptions[index];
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
        None => format!("ip-ua:{ip}|{}", user_agent.to_ascii_lowercase()),
        Some(hash) => format!("hwid:{hash}"),
    };
    let ua = user_agent.to_lowercase();
    let matches = |keywords: &[String]| keywords.iter().any(|word| ua.contains(&word.to_lowercase()));
    let policy = &s.policy;
    let active = |c: &SubscriptionClient| c.key.starts_with("hwid:") || at.saturating_sub(c.last_seen) < 7 * 86400;
    let recent = s.clients.iter().position(|c| c.key == key);
    let already_active = recent.is_some_and(|i| active(&s.clients[i]));
    let denied = if policy.expires_at.is_some_and(|exp| at >= exp) {
        Some(("订阅已过期", "此订阅链接已过期"))
    } else if matches(&policy.blocked_ua) {
        Some(("禁止的客户端或浏览器", "当前客户端或浏览器被禁止拉取此订阅"))
    } else if !policy.allowed_ua.is_empty() && !matches(&policy.allowed_ua) {
        Some(("非允许的客户端", "请使用允许的代理客户端更新订阅"))
    } else if !already_active && policy.max_devices.is_some_and(|limit|
        s.clients.iter().filter(|c| active(c)).count() >= limit) {
        Some(("超出设备数量上限", "订阅绑定设备数量已达上限"))
    } else {
        None
    };

    let mut next = s.clone();
    let result = if let Some((reason, message)) = denied {
        next.rejected.insert(0, SubscriptionRejection { at, ip, user_agent, device, reason: reason.into() });
        next.rejected.truncate(16);
        Err(error(StatusCode::FORBIDDEN, message))
    } else {
        let doc = applied(&store.doc);
        let lines = doc.lines.iter().filter(|l| s.line_ids.contains(&l.id) && l.enabled).cloned().collect::<Vec<_>>();
        let yaml = chain_panel::access::mihomo(&lines, &doc)?;
        let (first_seen, pulls) = recent
            .map(|i| {
                let c = next.clients.remove(i);
                (c.first_seen, c.pulls)
            })
            .unwrap_or((at, 0));
        next.clients.insert(0, SubscriptionClient {
            key, ip, user_agent, device, first_seen, last_seen: at, pulls: pulls.saturating_add(1),
        });
        next.clients.sort_by_key(|c| std::cmp::Reverse(c.last_seen));
        let cap = policy.max_devices.unwrap_or(32).max(32);
        let mut idx = 0usize;
        next.clients.retain(|c| {
            idx += 1;
            idx <= 32 || (policy.max_devices.is_some() && active(c))
        });
        next.clients.truncate(cap);
        Ok(yaml)
    };
    let previous = std::mem::replace(&mut store.doc.subscriptions[index], next);
    if let Err(e) = store.save() {
        store.doc.subscriptions[index] = previous;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, &format!("保存订阅拉取记录失败: {e:#}")));
    }
    let mut response = result?.into_response();
    response.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("application/yaml; charset=utf-8"),
    );
    response.headers_mut().insert(
        "content-disposition",
        HeaderValue::from_static("attachment; filename=chain-panel.yaml"),
    );
    Ok(response)
}
pub fn alerts(doc: &Document) -> Vec<Value> {
    let mut alerts = vec![];
    let at = now();
    for node in &doc.nodes {
        if node.report.system["certificate"]["ok"] == false {
            alerts.push(json!({"id":format!("cert-{}",node.id),"level":"error","message":format!("{}：证书续期失败，请检查域名、80 端口和 Agent 日志",node.name)}));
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
        let input = serde_json::from_value(json!({"name":"测试订阅","line_ids":["one"]})).unwrap();
        let Json(result) = subscribe(State(app.clone()), Json(input)).await.unwrap();
        let token = result["path"].as_str().unwrap().strip_prefix("/subscription/").unwrap().to_owned();
        (app, result["id"].as_str().unwrap().to_owned(), token)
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
            let view = &snapshot(&store.doc)["subscriptions"][0];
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
            assert_eq!(c.key, "ip-ua:198.51.100.11|clash/mihomo");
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
            let body: String = store.conn.query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0)).unwrap();
            store.doc = serde_json::from_str(&body).unwrap();
            let s = &store.doc.subscriptions[0];
            assert_eq!(s.clients.len(), 33);
            assert_eq!(snapshot(&store.doc)["subscriptions"][0]["clients"].as_array().unwrap().len(), 32);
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
            let saved: String = store.conn.query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0)).unwrap();
            assert_eq!(serde_json::from_str::<Document>(&saved).unwrap().subscriptions[0], before);
        }
        app.store.lock().unwrap().doc.applied_lines.clear();
        assert!(pull(&app, &token, peer, "Mihomo", "a").await.unwrap_err().1.contains("没有已应用且启用的代理线路"));
        assert_eq!(app.store.lock().unwrap().doc.subscriptions[0], before);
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
        node.report.traffic.insert("line".into(), Traffic { upload: 1, charged: Some(gib), ..Default::default() });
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
