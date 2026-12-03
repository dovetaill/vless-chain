use super::*;
use chain_panel::{resources, rules};

pub fn routes(router: Router<App>) -> Router<App> {
    router
        .route("/api/resources", get(view).post(save_resource))
        .route("/api/resources/{id}", delete(remove_resource))
        .route("/api/resources/groups", post(groups))
        .route("/api/resources/candidates", post(candidates))
        .route("/api/rules", get(rule_view).post(save_source))
        .route("/api/rules/{id}", delete(remove_source))
        .route("/api/rules/{id}/{action}", post(rule_action))
        .route("/api/access/{id}", get(access_view).post(save_access))
        .route("/api/access/{id}/reset", post(reset_client_ips))
        .route("/api/agent/{id}/resources", post(grant))
}
async fn view(State(app): State<App>) -> Json<Value> {
    let s = app.store.lock().unwrap();
    let mut state = s.doc.resources.clone();
    for resource in &state.resources {
        if let Ok((cycle, end)) = resource.cycle(now()) {
            let ledger = state.ledgers.entry(resource.id.clone()).or_default();
            if ledger.cycle != cycle {
                *ledger = resources::Ledger {
                    cycle,
                    end,
                    ..Default::default()
                };
            }
        }
    }
    Json(json!(state))
}
fn validate_members(doc: &Document, r: &resources::Resource) -> Result<()> {
    ensure!(
        r.members.iter().collect::<BTreeSet<_>>().len() == r.members.len(),
        "资源成员有重复"
    );
    for member in &r.members {
        ensure!(
            doc.nodes
                .iter()
                .any(|n| member == &format!("node:{}", n.id))
                || doc
                    .externals
                    .iter()
                    .any(|e| member == &format!("external:{}", e.id)),
            "资源成员不存在"
        );
        ensure!(
            !doc.resources
                .resources
                .iter()
                .any(|other| other.id != r.id && other.members.contains(member)),
            "成员已属于其他组，请先移出原组"
        );
    }
    Ok(())
}
async fn save_resource(
    State(app): State<App>,
    Json(mut r): Json<resources::Resource>,
) -> ApiResult<Json<Value>> {
    r.validate()?;
    edit(&app, |doc| {
        if r.id.is_empty() {
            r.id = id();
        } else {
            ensure!(
                doc.resources.resources.iter().any(|old| old.id == r.id),
                "资源不存在"
            );
        }
        validate_members(doc, &r)?;
        if let Some(old) = doc.resources.resources.iter().find(|old| old.id == r.id) {
            if let Some(limit) = r.monthly_gib {
                let cycle = r.cycle(now())?.0;
                let granted = doc
                    .resources
                    .ledgers
                    .get(&r.id)
                    .filter(|l| l.cycle == cycle)
                    .map(|l| {
                        l.allocations
                            .values()
                            .fold(0u64, |n, a| n.saturating_add(a.granted))
                    })
                    .unwrap_or(0);
                ensure!(
                    (limit * 1073741824.0) as u64 >= granted,
                    "额度不能低于本周期已分配的流量；已分配额度可能仍在离线入口使用"
                );
            }
            if (old.reset_day, old.reset_hour, &old.timezone)
                != (r.reset_day, r.reset_hour, &r.timezone)
            {
                ensure!(
                    doc.resources
                        .ledgers
                        .get(&r.id)
                        .is_none_or(|l| l.allocations.is_empty()),
                    "已有额度分配，不能在本周期修改账期；请在新周期尚未使用时调整"
                );
            }
        }
        doc.resources.resources.retain(|old| old.id != r.id);
        doc.resources.resources.push(r.clone());
        for group in doc.exit_groups.iter().chain(&doc.applied_exit_groups) {
            chain_panel::compiler::validate_exit_group(doc, group)?;
        }
        patch_deployed_specs(doc, DeployedPatch::Sharing)?;
        Ok(())
    })?;
    Ok(Json(json!(r)))
}
async fn remove_resource(
    State(app): State<App>,
    Path(key): Path<String>,
) -> ApiResult<Json<Value>> {
    edit(&app, |doc| {
        let r = doc
            .resources
            .resources
            .iter()
            .find(|r| r.id == key)
            .context("资源不存在")?;
        ensure!(r.members.is_empty(), "请先移出资源成员");
        doc.resources.resources.retain(|r| r.id != key);
        // Keep this cycle's allocations until their leases expire; deleting a group never
        // revokes bytes already issued to an offline entry.
        let at = now();
        doc.resources.ledgers.retain(|id, l| id != &key || l.end > at);
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
#[derive(Deserialize)]
struct Selection {
    #[serde(default)]
    ids: Vec<String>,
}
fn host(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()?
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
}
async fn candidates(State(app): State<App>, Json(input): Json<Selection>) -> Json<Value> {
    let s = app.store.lock().unwrap();
    let doc = &s.doc;
    let mut candidates: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for e in &doc.externals {
        if !input.ids.is_empty() && !input.ids.contains(&e.id) {
            continue;
        }
        if doc
            .resources
            .resources
            .iter()
            .any(|r| r.members.contains(&format!("external:{}", e.id)))
        {
            continue;
        }
        if let Some(h) = host(&e.url) {
            candidates.entry(h).or_default().push(e.id.clone());
        }
    }
    Json(json!(
        candidates
            .into_iter()
            .map(|(h, ids)| {
                let matching: Vec<_> = doc
                    .resources
                    .resources
                    .iter()
                    .filter(|r| {
                        r.members.iter().any(|m| {
                            doc.externals.iter().any(|e| {
                                m == &format!("external:{}", e.id)
                                    && host(&e.url).as_deref() == Some(&h)
                            })
                        })
                    })
                    .map(|r| json!({"id":r.id,"name":r.name}))
                    .collect();
                json!({"host":h,"ids":ids,"matching":matching})
            })
            .collect::<Vec<_>>()
    ))
}
#[derive(Deserialize)]
struct GroupInput {
    ids: Vec<String>,
    group: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    automatic: bool,
}
async fn groups(State(app): State<App>, Json(input): Json<GroupInput>) -> ApiResult<Json<Value>> {
    edit(&app, |doc| {
        ensure!(
            !input.ids.is_empty()
                && input
                    .ids
                    .iter()
                    .all(|id| doc.externals.iter().any(|e| &e.id == id)),
            "请选择已有链接"
        );
        let members: Vec<_> = input
            .ids
            .iter()
            .map(|id| format!("external:{id}"))
            .collect();
        if input.automatic {
            ensure!(
                !doc.resources
                    .resources
                    .iter()
                    .any(|r| r.members.iter().any(|m| members.contains(m))),
                "链接已分组，请刷新后重试"
            );
        }
        let target = if let Some(group) = &input.group {
            ensure!(
                doc.resources.resources.iter().any(|r| &r.id == group),
                "分组不存在"
            );
            Some(group.clone())
        } else if !input.name.trim().is_empty() {
            let r = resources::Resource {
                id: id(),
                name: input.name.clone(),
                ..Default::default()
            };
            r.validate()?;
            let key = r.id.clone();
            doc.resources.resources.push(r);
            Some(key)
        } else {
            None
        };
        for r in &mut doc.resources.resources {
            r.members.retain(|m| !members.contains(m));
            if Some(&r.id) == target.as_ref() {
                r.members.extend(members.clone());
            }
        }
        for group in doc.exit_groups.iter().chain(&doc.applied_exit_groups) {
            chain_panel::compiler::validate_exit_group(doc, group)?;
        }
        patch_deployed_specs(doc, DeployedPatch::Sharing)?;
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
async fn grant(
    State(app): State<App>,
    Path(node): Path<String>,
    headers: HeaderMap,
    Json(input): Json<resources::Request>,
) -> ApiResult<Json<resources::Grant>> {
    let mut s = app.store.lock().unwrap();
    reporting_node(&s.doc, &node, &headers)?;
    Ok(Json(allocate_grant(&mut s, &node, &input, now())?))
}

fn allocate_grant(store: &mut Store, node: &str, input: &resources::Request, at: u64) -> Result<resources::Grant> {
    let key = &input.resource;
    let customer = chain_panel::plans::is_budget(key);
    let before = if customer { &store.doc.customer_ledgers } else { &store.doc.resources.ledgers }.get(key).cloned();
    let notices = store.doc.monitoring.notices.clone();
    let result = resources::allocate(&mut store.doc, node, input, at).and_then(|grant| {
        let tx = store.conn.transaction()?;
        let ledger = if customer { &store.doc.customer_ledgers[key] } else { &store.doc.resources.ledgers[key] };
        write_ledger(&tx, customer, key, ledger)?;
        if store.doc.monitoring.notices.last().map(|n| &n.id) != notices.last().map(|n| &n.id) {
            write_state(&tx, &mut store.doc)?;
        }
        tx.commit()?;
        Ok(grant)
    });
    if result.is_err() {
        let ledgers = if customer { &mut store.doc.customer_ledgers } else { &mut store.doc.resources.ledgers };
        match before {
            Some(ledger) => { ledgers.insert(key.clone(), ledger); }
            None => { ledgers.remove(key); }
        }
        store.doc.monitoring.notices = notices;
    }
    result
}

fn source_summary(s: &rules::Source) -> Value {
    let summary = |r: &rules::Rules| json!({"count":r.exact.len()+r.suffix.len(),"excluded_count":r.excluded_count,"excluded":r.excluded});
    let added = s.pending.as_ref().map(|p| {
        p.exact
            .iter()
            .filter(|d| s.active.as_ref().is_none_or(|a| !a.exact.contains(*d)))
            .count()
            + p.suffix
                .iter()
                .filter(|d| s.active.as_ref().is_none_or(|a| !a.suffix.contains(*d)))
                .count()
    });
    let removed = s.pending.as_ref().map(|p| {
        s.active
            .as_ref()
            .map(|a| a.exact.difference(&p.exact).count() + a.suffix.difference(&p.suffix).count())
            .unwrap_or(0)
    });
    json!({"id":s.id,"name":s.name,"category":s.category,"url":s.url,"auto_apply":s.auto_apply,"checked_at":s.checked_at,"applied_at":s.applied_at,"error":s.error,"active":s.active.as_ref().map(summary),"pending":s.pending.as_ref().map(summary),"added":added,"removed":removed})
}
async fn rule_view(State(app): State<App>) -> Json<Value> {
    let s = app.store.lock().unwrap();
    Json(json!(
        s.doc
            .rule_sources
            .iter()
            .map(source_summary)
            .collect::<Vec<_>>()
    ))
}
#[derive(Deserialize)]
struct SourceInput {
    #[serde(default)]
    id: String,
    name: String,
    url: String,
    #[serde(default)]
    auto_apply: bool,
}
async fn save_source(
    State(app): State<App>,
    Json(input): Json<SourceInput>,
) -> ApiResult<Json<Value>> {
    let key = edit(&app, |doc| {
        ensure!(
            !input.name.trim().is_empty() && input.name.len() <= 120 && input.url.len() <= 2048,
            "名称或 URL 无效"
        );
        let url = url::Url::parse(&input.url)?;
        ensure!(url.scheme() == "https", "规则源须为 HTTPS");
        let key = if input.id.is_empty() {
            id()
        } else {
            input.id.clone()
        };
        if let Some(s) = doc.rule_sources.iter_mut().find(|s| s.id == key) {
            if s.url != input.url {
                s.pending = None;
                s.checked_at = 0;
                s.error.clear();
            }
            s.name = input.name;
            s.url = input.url;
            s.auto_apply = input.auto_apply;
        } else {
            ensure!(input.id.is_empty(), "规则源不存在");
            doc.rule_sources.push(rules::Source {
                id: key.clone(),
                name: input.name,
                url: input.url,
                auto_apply: input.auto_apply,
                category: "自定义".into(),
                ..Default::default()
            });
        }
        Ok(key)
    })?;
    Ok(Json(json!({"id":key})))
}
async fn remove_source(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    edit(&app, |doc| rules::remove_source(doc, &id))?;
    Ok(Json(json!({"ok":true})))
}

async fn update(app: &App, key: &str) -> Result<()> {
    let url = {
        let s = app.store.lock().unwrap();
        s.doc
            .rule_sources
            .iter()
            .find(|s| s.id == key)
            .context("规则源不存在")?
            .url
            .clone()
    };
    let result = if url.is_empty() {
        rules::presets().into_iter().find(|s| s.id == key).and_then(|s| s.pending)
            .context("没有可用的内置规则，请配置 HTTPS 来源")
    } else {
        rules::fetch(&url).await
    };
    edit(app, |doc| {
        let s = doc
            .rule_sources
            .iter_mut()
            .find(|s| s.id == key && s.url == url)
            .context("规则源已改变，请重试")?;
        s.checked_at = now();
        match result {
            Ok(r) => {
                s.pending = Some(r);
                s.error.clear();
            }
            Err(e) => {
                s.error = format!("{e:#}");
                return Ok(());
            }
        }
        if s.auto_apply && !url.is_empty() {
            let active = s.active.clone();
            let pending = s.pending.clone();
            let applied_at = s.applied_at;
            s.active = s.pending.take();
            s.applied_at = now();
            if let Err(e) = patch_deployed_specs(doc, DeployedPatch::Sharing) {
                let s = doc.rule_sources.iter_mut().find(|s| s.id == key).unwrap();
                s.active = active;
                s.pending = pending;
                s.applied_at = applied_at;
                s.error = format!("下载成功，自动应用失败：{e:#}");
            }
        }
        Ok(())
    })
    .map_err(|e| anyhow::anyhow!("{}", e.1))?;
    Ok(())
}
async fn rule_action(
    State(app): State<App>,
    Path((key, action)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    match action.as_str() {
        "update" => update(&app, &key).await?,
        "apply" => {
            edit(&app, |doc| {
                let s = doc
                    .rule_sources
                    .iter_mut()
                    .find(|s| s.id == key)
                    .context("规则源不存在")?;
                s.active = Some(s.pending.take().context("没有待应用版本")?);
                s.applied_at = now();
                s.error.clear();
                patch_deployed_specs(doc, DeployedPatch::Sharing)
            })?;
        }
        _ => return Err(error(StatusCode::BAD_REQUEST, "操作无效")),
    }
    Ok(Json(json!({"ok":true})))
}
async fn access_view(State(app): State<App>, Path(key): Path<String>) -> Json<Value> {
    let s = app.store.lock().unwrap();
    Json(json!(
        s.doc.access_policies.get(&key).cloned().unwrap_or_default()
    ))
}
async fn reset_client_ips(State(app): State<App>, Path(key): Path<String>) -> ApiResult<Json<Value>> {
    let node_id = {
        let store = app.store.lock().unwrap();
        let line = store.doc.applied_lines.iter().find(|l| l.id == key).context("代理尚未发布")?;
        line.hops.first().context("线路没有入口")?.node_id.clone()
    };
    Ok(Json(diagnostics_api::dispatch(&app, &node_id, json!({"operation":"reset-client-ips","line_id":key}), 15).await?))
}

async fn save_access(
    State(app): State<App>,
    Path(key): Path<String>,
    Json(mut policy): Json<rules::Policy>,
) -> ApiResult<Json<Value>> {
    edit(&app, |doc| {
        ensure!(
            doc.lines
                .iter()
                .any(|l| l.id == key),
            "代理不存在"
        );
        if policy.max_client_ips.is_some() || !policy.exempt_client_ips.is_empty() {
            for line in doc.lines.iter().chain(&doc.applied_lines).filter(|l| l.id == key) {
                let hop = line.hops.first().context("线路没有入口")?;
                let node = doc.nodes.iter().find(|n| n.id == hop.node_id).context("入口节点不存在")?;
                require_entry_agent(node, false, policy.max_client_ips.is_some(), !policy.exempt_client_ips.is_empty(), false)?;
            }
        }
        policy.domains = policy
            .domains
            .iter()
            .map(|d| rules::domain(d))
            .collect::<Result<Vec<_>>>()?;
        doc.access_policies.insert(key.clone(), policy);
        let compiled = rules::compile(doc, &key)?;
        doc.access_policies.get_mut(&key).unwrap().exempt_client_ips.clone_from(&compiled.policy.exempt_client_ips);
        patch_deployed_specs(doc, DeployedPatch::Access(&key, &compiled))
    })?;
    Ok(Json(json!({"ok":true})))
}
pub async fn run(app: App, stop: tokio_util::sync::CancellationToken) {
    loop {
        let ids = {
            let s = app.store.lock().unwrap();
            s.doc
                .rule_sources
                .iter()
                .filter(|s| !s.url.is_empty() && now().saturating_sub(s.checked_at) >= 86400)
                .map(|s| s.id.clone())
                .collect::<Vec<_>>()
        };
        for key in ids {
            tokio::select! {
                _ = stop.cancelled() => return,
                res = update(&app, &key) => {
                    if let Err(e) = res {
                        eprintln!("自动更新规则源 {key} 失败：{e:#}");
                    }
                }
            }
        }
        tokio::select! {_=stop.cancelled()=>return,_=tokio::time::sleep(Duration::from_secs(60))=>{}}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn custom_rule_source_deletion_requires_detachment_and_preserves_presets() {
        let dir = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(dir.path());
        let Json(saved) = save_source(State(app.clone()), Json(SourceInput {
            id: String::new(), name: "自定义".into(), url: "https://rules.example/list".into(), auto_apply: false,
        })).await.unwrap();
        let id = saved["id"].as_str().unwrap().to_owned();
        {
            let mut store = app.store.lock().unwrap();
            store.doc.rule_sources.extend(rules::presets());
            let line: Line = serde_json::from_value(json!({"id":"line","name":"线路","hops":[]})).unwrap();
            store.doc.applied_lines.push(line);
            store.doc.access_policies.entry("line".into()).or_default().sources.push(id.clone());
            store.doc.access_policies.entry("removed".into()).or_default().sources.push(id.clone());
        }
        let remove = |id: &str| remove_source(State(app.clone()), Path(id.to_string()));
        for preset in ["preset-netflix", "ai-openai"] {
            assert!(remove(preset).await.unwrap_err().1.contains("内置预设"));
        }
        assert!(remove(&id).await.unwrap_err().1.contains("先解除引用"));
        {
            let mut store = app.store.lock().unwrap();
            store.doc.lines = std::mem::take(&mut store.doc.applied_lines);
        }
        assert!(remove(&id).await.unwrap_err().1.contains("先解除引用"));
        app.store.lock().unwrap().doc.access_policies.get_mut("line").unwrap().sources.clear();
        assert_eq!(remove(&id).await.unwrap().0["ok"], true);
        assert!(remove(&id).await.unwrap_err().1.contains("不存在"));
        assert_eq!(app.store.lock().unwrap().doc.rule_sources.len(), rules::presets().len());
        assert!(app.store.lock().unwrap().doc.access_policies["removed"].sources.is_empty());
    }

    #[tokio::test]
    async fn client_ip_limit_save_and_publish_check_the_online_entry_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(tmp.path());
        let line = {
            let mut store = app.store.lock().unwrap();
            let doc = &mut store.doc;
            doc.nodes.push(Node {
                id: "entry".into(), name: "入口节点".into(), host: "entry.example".into(),
                reality: Reality::new("cover.example:443".into(), "cover.example".into()),
                token_hash: String::new(), seen: now(), report: Report::default(), desired: None,
            });
            doc.nodes[0].report.system = json!({"gateway_version":2});
            put_line(doc, serde_json::from_value(json!({"name":"proxy","kind":"vless",
                "hops":[{"node_id":"entry","port":20001}],
                "access":{"reality":{"target":"cover.example:443","server_name":"cover.example"}}})).unwrap()).unwrap()
        };
        let limited = rules::Policy { max_client_ips: Some(1), ..Default::default() };
        let save = || save_access(State(app.clone()), Path(line.id.clone()), Json(limited.clone()));
        assert!(save().await.unwrap_err().1.contains("先升级节点 入口节点"));
        assert!(app.store.lock().unwrap().doc.access_policies.is_empty());
        app.store.lock().unwrap().doc.nodes[0].seen = now() - 60;
        assert!(save().await.is_ok());
        app.store.lock().unwrap().doc.nodes[0].seen = now();
        let actor = Actor { id:"admin".into(), name:"管理员".into(), role:Role::Admin };
        assert!(publish(State(app.clone()), Extension(actor)).await.unwrap_err().1.contains("先升级节点 入口节点"));
        assert!(app.store.lock().unwrap().doc.jobs.is_empty());
        app.store.lock().unwrap().doc.nodes[0].report.system["client_ip_limit_version"] = json!(1);
        assert!(save().await.is_ok());
        let with_exemption = rules::Policy {exempt_client_ips:vec!["198.51.100.42/24".into()], ..limited};
        let save_exemption = || save_access(State(app.clone()), Path(line.id.clone()), Json(with_exemption.clone()));
        assert!(save_exemption().await.unwrap_err().1.contains("请先升级节点 入口节点 的 Agent"));
        app.store.lock().unwrap().doc.nodes[0].report.system["client_ip_limit_version"] = json!(2);
        assert!(save_exemption().await.is_ok());
        let mut store = app.store.lock().unwrap();
        assert_eq!(store.doc.access_policies[&line.id].exempt_client_ips, ["198.51.100.0/24"]);
        let input = json!({"id":line.id, "name":"websocket", "hops":line.hops,
            "access":{"transport":{"network":"ws"},"tls":{"mode":"auto","domain":"cover.example"}}});
        assert!(put_line(&mut store.doc, serde_json::from_value(input.clone()).unwrap()).err().unwrap().to_string().contains("请先升级节点 入口节点 的 Agent"));
        store.doc.nodes[0].report.system["ws_inbound_version"] = json!(1);
        put_line(&mut store.doc, serde_json::from_value(input).unwrap()).unwrap();
        let cfg = compile(&store.doc).unwrap();
        let entry = &mut store.doc.nodes[0];
        require_config_agent(entry, &cfg[&entry.id]).unwrap();
        entry.report.system["ws_inbound_version"] = json!(0);
        assert!(require_config_agent(entry, &cfg[&entry.id]).unwrap_err().to_string().contains("WebSocket"));
        entry.seen = now() - 15;
        require_config_agent(entry, &cfg[&entry.id]).unwrap();
    }

    #[test]
    fn schedule_updates_deployed_access_policy_idempotently() {
        let mut doc = Document::default();
        doc.applied_lines.push(serde_json::from_value(json!({
            "id":"line", "name":"线路", "kind":"vless",
            "hops":[{"node_id":"node", "port":20001, "uuid":"test"}]
        })).unwrap());
        doc.nodes.push(serde_json::from_value(json!({
            "id":"node", "name":"入口", "host":"127.0.0.1", "token_hash":"test",
            "reality":{"target":"", "server_name":"", "private_key":"", "public_key":"", "short_id":""},
            "desired":{"revision":"old", "config":{"_chain":[{"id":"line"}]}}
        })).unwrap());
        let limit = rules::MAX_PROXY_CONNECTIONS;
        doc.access_policies.entry("line".into()).or_default().max_connections = Some(limit);
        patch_deployed_specs(&mut doc, DeployedPatch::Sharing).unwrap();
        let desired = doc.nodes[0].desired.as_ref().unwrap();
        assert_eq!(desired.config["_chain"][0]["access_policy"]["policy"]["max_connections"], limit);
        let revision = desired.revision.clone();
        assert_ne!(revision, "old");
        patch_deployed_specs(&mut doc, DeployedPatch::Sharing).unwrap();
        assert_eq!(doc.nodes[0].desired.as_ref().unwrap().revision, revision);
    }

    #[test]
    fn failed_grant_save_restores_customer_resource_ledgers_and_notices() {
        let at = 1_800_000_000;
        let amount = 1024 * 1024;
        let plan = chain_panel::plans::Plan { id: id(), name: "客户套餐".into(), customer_id: "customer".into(), monthly_gib: 1.0 / 1024.0,
            members: vec![chain_panel::plans::Member { id: id(), name: "成员".into(), line_ids: vec!["line".into()], monthly_gib: Some(1.0 / 1024.0) }] };
        let keys = vec![plan.key(), chain_panel::plans::member_key(&plan, &plan.members[0]), "infrastructure".into()];
        let mut doc = Document::default();
        doc.rentals.insert(plan.key(), Rental { customer_id: plan.customer_id.clone(), started_at: at - 1, expires_at: at + 100, ..Default::default() });
        doc.customer_plans.push(plan);
        doc.resources.resources.push(resources::Resource { id: keys[2].clone(), name: "供应资源".into(), monthly_gib: Some(1.0 / 1024.0), ..Default::default() });
        doc.nodes.push(serde_json::from_value(json!({"id":"node","name":"入口","host":"192.0.2.1","token_hash":"test",
            "reality":{"target":"","server_name":"","private_key":"","public_key":"","short_id":""},
            "desired":{"revision":"r","config":{"_chain":[{"resource_ids":keys}]}}})).unwrap());
        doc.monitoring.notice("已有告警".into(), at - 1);

        for resource in keys {
            let conn = open_panel_database(std::path::Path::new(":memory:")).unwrap();
            let mut store = Store { conn, doc: doc.clone(), compiled: Default::default() };
            store.save().unwrap();
            let before = serde_json::to_value(&store.doc).unwrap();
            let request: resources::Request = serde_json::from_value(json!({"resource":resource,"epoch":id(),"cycle":0,"used":0,"want":amount})).unwrap();
            store.conn.execute_batch("PRAGMA query_only=ON").unwrap();
            let error = allocate_grant(&mut store, "node", &request, at).err().expect("SQLite write must fail");
            assert!(matches!(error.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::SqliteFailure(code, _)) if code.code == rusqlite::ErrorCode::ReadOnly), "{error:#}");
            assert_eq!(serde_json::to_value(&store.doc).unwrap(), before, "{resource}: failed grants must leave no reservation or alert");
            let saved: String = store.conn.query_row("SELECT body FROM state WHERE id=1", [], |row| row.get(0)).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), before);

            store.conn.execute_batch("PRAGMA query_only=OFF").unwrap();
            store.save().unwrap();
            let saved: String = store.conn.query_row("SELECT body FROM state WHERE id=1", [], |row| row.get(0)).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), before, "later saves must not persist a failed grant");
            store.conn.execute_batch("CREATE TRIGGER deny_notice BEFORE UPDATE ON state BEGIN SELECT RAISE(ABORT,'notice write failed'); END").unwrap();
            assert!(allocate_grant(&mut store, "node", &request, at).is_err());
            assert_eq!(serde_json::to_value(load_document(&store.conn).unwrap()).unwrap(), before);
            assert_eq!(serde_json::to_value(&store.doc).unwrap(), before);
            store.conn.execute_batch("DROP TRIGGER deny_notice").unwrap();
            let grant = allocate_grant(&mut store, "node", &request, at).unwrap();
            assert_eq!(grant.cap, amount);
            assert_eq!(store.doc.monitoring.notices.len(), doc.monitoring.notices.len() + 3);
            let ledgers = if chain_panel::plans::is_budget(&resource) { &store.doc.customer_ledgers } else { &store.doc.resources.ledgers };
            assert_eq!(ledgers[&resource].allocations.values().map(|a| a.granted).sum::<u64>(), amount);
            store.conn.execute_batch("CREATE TRIGGER protect_config BEFORE UPDATE ON state BEGIN SELECT RAISE(ABORT,'ordinary grant wrote config'); END").unwrap();
            let mut report = request;
            report.cycle = grant.cycle;
            report.used = 13;
            allocate_grant(&mut store, "node", &report, at+1).unwrap();
            let saved = load_document(&store.conn).unwrap();
            let ledger = if chain_panel::plans::is_budget(&resource) { &saved.customer_ledgers[&resource] } else { &saved.resources.ledgers[&resource] };
            assert_eq!(ledger.allocations.values().map(|a| a.used).sum::<u64>(), 13);
            assert_eq!(saved.monitoring.notices.len(), doc.monitoring.notices.len()+3);
        }
    }
}
