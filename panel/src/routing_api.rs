use super::*;
use chain_panel::client_routing::{
    compiler::{self, CompileInput, Compiled, MatchQuery, RoutingProfile, RuleLibrary, Snapshot},
    valid_id,
};
use sha2::{Digest, Sha256};

fn profiles(conn: &Connection) -> Result<Vec<RoutingProfile>> {
    routing_read(conn, "profiles")
}

pub(super) fn check_binding(conn: &Connection, id: Option<&str>) -> Result<()> {
    if let Some(id) = id {
        ensure!(
            profiles(conn)?.iter().any(|p| p.id == id),
            "分流模板 {id} 不存在，请重新绑定分流模板"
        );
    }
    Ok(())
}

async fn list(State(app): State<App>) -> ApiResult<Json<Vec<RoutingProfile>>> {
    Ok(Json(profiles(&app.store.lock().unwrap().conn)?))
}

fn validate_saved_profiles(conn: &Connection, values: &[RoutingProfile]) -> Result<()> {
    let modules: Vec<RoutingModule> = routing_read(conn, "modules")?;
    let sources = routing_sync::catalog(&routing_read(conn, "settings")?);
    let mut ids = BTreeSet::new();
    for p in values {
        compiler::validate_profile(p, &modules, |id| {
            sources.iter().any(|s| s.source.set_id == id)
        })?;
        ensure!(ids.insert(&p.id), "分流模板 id 重复：{}", p.id);
    }
    Ok(())
}

fn check_removals(doc: &Document, removed: &[&str]) -> ApiResult<()> {
    let bound: Vec<_> = doc
        .subscriptions
        .iter()
        .filter(|s| {
            s.routing_profile_id
                .as_ref()
                .is_some_and(|id| removed.contains(&id.as_str()))
        })
        .map(|s| s.name.as_str())
        .collect();
    if !bound.is_empty() {
        return Err(error(
            StatusCode::CONFLICT,
            &format!("分流模板仍被以下订阅绑定：{}", bound.join("、")),
        ));
    }
    ensure!(
        !removed
            .iter()
            .any(|id| matches!(*id, "preset-minimal" | "preset-complex")),
        "内置分流模板不能删除"
    );
    Ok(())
}

async fn save(
    State(app): State<App>,
    input: Result<Json<RoutingProfile>, JsonRejection>,
) -> ApiResult<Json<RoutingProfile>> {
    let Json(mut p) = input.map_err(routing_json_error)?;
    if p.id.is_empty() {
        p.id = id();
    }
    let store = app.store.lock().unwrap();
    validate_saved_profiles(&store.conn, std::slice::from_ref(&p))?;
    let mut all = profiles(&store.conn)?;
    if let Some(slot) = all.iter_mut().find(|old| old.id == p.id) {
        *slot = p.clone();
    } else {
        all.push(p.clone());
    }
    routing_write(&store.conn, "profiles", &all)?;
    Ok(Json(p))
}

async fn remove(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let store = app.store.lock().unwrap();
    let mut all = profiles(&store.conn)?;
    let index = all
        .iter()
        .position(|p| p.id == id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "分流模板不存在"))?;
    all.remove(index);
    check_removals(&store.doc, &[&id])?;
    routing_write(&store.conn, "profiles", &all)?;
    Ok(Json(json!({"id":id})))
}

async fn reset(State(app): State<App>) -> ApiResult<Json<Value>> {
    let store = app.store.lock().unwrap();
    let mut all = profiles(&store.conn)?;
    for preset in compiler::preset_profiles() {
        if let Some(p) = all.iter_mut().find(|p| p.id == preset.id) {
            *p = preset;
        } else {
            all.push(preset);
        }
    }
    routing_write(&store.conn, "profiles", &all)?;
    Ok(Json(json!({"ok":true})))
}

async fn raw(State(app): State<App>) -> ApiResult<Json<Value>> {
    let all = profiles(&app.store.lock().unwrap().conn)?;
    Ok(Json(json!({"content":serde_yaml_ng::to_string(&all)?})))
}

async fn save_raw(
    State(app): State<App>,
    input: Result<Json<ModulesRawUpdate>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(input) = input.map_err(routing_json_error)?;
    let all: Vec<RoutingProfile> = serde_yaml_ng::from_str(&input.content)?;
    let store = app.store.lock().unwrap();
    validate_saved_profiles(&store.conn, &all)?;
    let previous = profiles(&store.conn)?;
    let retained: BTreeSet<_> = all.iter().map(|p| &p.id).collect();
    let removed: Vec<_> = previous
        .iter()
        .filter(|p| !retained.contains(&p.id))
        .map(|p| p.id.as_str())
        .collect();
    check_removals(&store.doc, &removed)?;
    routing_write(&store.conn, "profiles", &all)?;
    Ok(Json(json!({"count":all.len()})))
}

// Publication reclaims the previous immutable directory after committing its ID.
// Retry once against the new generation if reclamation overtook a reader.
fn with_snapshot<T>(
    app: &App,
    status: &SyncStatus,
    read: impl Fn(&SyncStatus) -> Result<T>,
) -> Result<T> {
    match read(status) {
        Ok(value) => Ok(value),
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            let current: SyncStatus = routing_read(&app.store.lock().unwrap().conn, "sync_status")?;
            if status.active_snapshot_id == current.active_snapshot_id {
                Err(err)
            } else {
                read(&current)
            }
        }
        Err(err) => Err(err),
    }
}

pub(super) struct CompileState {
    profile: RoutingProfile,
    countries: CountriesConfig,
    modules: Vec<RoutingModule>,
    settings: RoutingSettings,
    status: SyncStatus,
    country_error: Option<String>,
}

impl CompileState {
    pub(super) fn load(
        store: &mut Store,
        app: &App,
        pid: &str,
        proposed: Option<RoutingProfile>,
    ) -> Result<Self> {
        let profile = match proposed {
            Some(profile) => profile,
            None => profiles(&store.conn)?
                .into_iter()
                .find(|p| p.id == pid)
                .with_context(|| format!("分流模板 {pid} 不存在，请管理员重新绑定分流模板"))?,
        };
        let countries = &mut store.compiled.countries;
        countries
            .refresh(&app.countries_path())
            .context(StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(Self {
            profile,
            countries: countries.config().clone(),
            country_error: countries.error().map(str::to_owned),
            modules: routing_read(&store.conn, "modules")?,
            settings: routing_read(&store.conn, "settings")?,
            status: routing_read(&store.conn, "sync_status")?,
        })
    }
    pub(super) async fn render(
        self,
        app: App,
        doc: Document,
        ids: Vec<String>,
        externals: Vec<External>,
        base: Option<String>,
        query: Option<MatchQuery>,
    ) -> ApiResult<Compiled> {
        tokio::task::spawn_blocking(move || {
            let enabled = doc.lines.iter().filter(|l| l.enabled).map(|l| (&l.id, l));
            let lines: Vec<_> = delivery_api::ordered_members(&ids, enabled).collect();
            let mut compiled = with_snapshot(&app, &self.status, |status| {
                let library =
                    RuleLibrary::open(app.token_file.parent().unwrap(), status, &self.settings)?;
                compiler::compile_profile(
                    &self.profile,
                    CompileInput {
                        doc: &doc,
                        lines: &lines,
                        externals: &externals,
                        modules: &self.modules,
                        countries: &self.countries,
                        library: &library,
                        provider_base_url: base.as_deref(),
                        test_query: query.as_ref(),
                    },
                )
            })?;
            if let Some(e) = self.country_error {
                compiled
                    .warnings
                    .push(format!("地区配置解析失败，使用最近可用的配置：{e}"));
            }
            Ok(compiled)
        })
        .await
        .context(StatusCode::INTERNAL_SERVER_ERROR)?
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preview {
    profile_id: Option<String>,
    profile: Option<RoutingProfile>,
    test_query: Option<MatchQuery>,
    #[serde(default)]
    line_ids: Vec<String>,
    #[serde(default)]
    external_ids: Vec<String>,
}

async fn preview(
    State(app): State<App>,
    input: Result<Json<Preview>, JsonRejection>,
) -> ApiResult<Json<Compiled>> {
    let Json(mut input) = input.map_err(routing_json_error)?;
    if let Some(profile) = &mut input.profile
        && profile.id.is_empty()
    {
        profile.id = "preview".into();
    }
    let demo = input.external_ids.is_empty() && input.line_ids.is_empty();
    let (state, doc, externals, draft) = {
        let mut store = app.store.lock().unwrap();
        let state = CompileState::load(
            &mut store,
            &app,
            input.profile_id.as_deref().unwrap_or("preset-minimal"),
            input.profile,
        )?;
        let current = &store.doc;
        ensure!(
            input
                .line_ids
                .iter()
                .all(|id| current.lines.iter().any(|l| &l.id == id && l.enabled)),
            "所选线路不存在或已停用"
        );
        ensure!(
            input
                .external_ids
                .iter()
                .all(|id| current.externals.iter().any(|e| &e.id == id)),
            "所选外部代理不存在"
        );
        let externals = if demo {
            vec![External {
                id: "preview".into(),
                name: "演示节点".into(),
                url: "https://preview.invalid:443".into(),
            }]
        } else {
            delivery_api::ordered_members(
                &input.external_ids,
                current.externals.iter().map(|e| (&e.id, e)),
            )
            .cloned()
            .collect()
        };
        let draft = input.line_ids.iter().any(|id| {
            !current
                .applied_lines
                .iter()
                .any(|l| &l.id == id && l.enabled)
        });
        let doc = if draft {
            current.clone()
        } else {
            current.applied_view()
        };
        (state, doc, externals, draft)
    };
    let mut out = state
        .render(app, doc, input.line_ids, externals, None, input.test_query)
        .await?;
    if demo {
        out.warnings
            .push("当前未选择节点，已使用演示节点生成策略组预览".into());
    }
    if draft {
        out.warnings.push(
            "所选线路含待发布配置，本次预览使用草稿。主订阅仅交付已应用且启用的线路。".into(),
        );
    }
    Ok(Json(out))
}

pub(super) fn derived_token(token_hash: &str) -> String {
    digest(&format!("ruleset-v1:{token_hash}"))
}

fn public_base(configured: Option<&str>, request: &Request) -> Option<String> {
    if let Some(url) = configured
        .and_then(|s| url::Url::parse(s.trim()).ok())
        .filter(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.has_host()
                && u.username().is_empty()
                && u.password().is_none()
                && u.query().is_none()
                && u.fragment().is_none()
        })
    {
        return Some(url.as_str().trim_end_matches('/').into());
    }
    let local = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .is_some_and(|peer| peer.0.ip().to_canonical().is_loopback());
    let header = |name| request.headers().get(name)?.to_str().ok();
    let forwarded = |name| {
        local
            .then(|| header(name))?
            .and_then(|v| v.split(',').next())
            .map(str::trim)
    };
    let scheme = forwarded("x-forwarded-proto")
        .filter(|s| matches!(*s, "http" | "https"))
        .or(request.uri().scheme_str())
        .unwrap_or("http");
    let authority = |s: &str| {
        let auth = s.parse::<axum::http::uri::Authority>().ok()?;
        if s.contains('@') || auth.host().is_empty() {
            return None;
        }
        let url = url::Url::parse(&format!("{scheme}://{auth}")).ok()?;
        Some(url.origin().ascii_serialization())
    };
    forwarded("x-forwarded-host")
        .and_then(authority)
        .or_else(|| header("host").and_then(authority))
        .or_else(|| {
            request
                .uri()
                .authority()
                .and_then(|a| authority(a.as_str()))
        })
}

pub(super) fn request_base(request: &Request) -> Option<String> {
    public_base(std::env::var_os("CHAIN_PUBLIC_URL").as_deref().and_then(std::ffi::OsStr::to_str), request)
}

pub(super) fn provider_base(request: &Request, token_hash: &str) -> Option<String> {
    request_base(request)
        .map(|base| format!("{base}/ruleset/{}", derived_token(token_hash)))
}

static RULESET_PULLS: rental_public::RequestCounts = Mutex::new(BTreeMap::new());

async fn ruleset(
    State(app): State<App>,
    Path((token, file)): Path<(String, String)>,
    request: Request,
) -> ApiResult<Response> {
    let at = now();
    rental_public::count_request(
        &RULESET_PULLS,
        client_ip_from_request(&request),
        at,
        600,
        "规则集拉取",
    )?;
    let missing = || error(StatusCode::NOT_FOUND, "规则集不存在或订阅已失效");
    let id = file
        .strip_suffix(".yaml")
        .filter(|id| valid_id(id))
        .ok_or_else(missing)?
        .to_owned();
    let (status, filter_geodata) = {
        let store = app.store.lock().unwrap();
        let sub = store
            .doc
            .subscriptions
            .iter()
            .find(|s| {
                equal(&derived_token(&s.token_hash), &token)
                    && s.policy.expires_at.is_none_or(|exp| at < exp)
            })
            .ok_or_else(missing)?;
        let filter_geodata = if let Some(pid) = sub
            .routing_profile_id
            .as_deref()
            .filter(|_| compiler::is_service_set(&id))
        {
            profiles(&store.conn)?
                .iter()
                .any(|p| p.id == pid && !p.enable_geodata_rules)
        } else {
            false
        };
        (routing_read(&store.conn, "sync_status")?, filter_geodata)
    };
    let (bytes, tag) = tokio::task::spawn_blocking(move || -> Result<_> {
        let bytes = with_snapshot(&app, &status, |s| {
            let snapshot = Snapshot::open(app.token_file.parent().unwrap(), s)?;
            snapshot.content(&id)?.context(StatusCode::NOT_FOUND)
        })?;
        let bytes = if filter_geodata {
            compiler::without_provider_geodata(bytes)?
        } else {
            bytes
        };
        let tag = format!("\"{:x}\"", Sha256::digest(&bytes));
        Ok((bytes, tag))
    })
    .await
    .context(StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|e| ApiError::from_error(e, StatusCode::INTERNAL_SERVER_ERROR))?;
    let cached = request
        .headers()
        .get_all("if-none-match")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .any(|s| s == "*" || s.strip_prefix("W/").unwrap_or(s) == tag);
    let mut response = if cached {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        bytes.into_response()
    };
    response.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("application/yaml; charset=utf-8"),
    );
    response.headers_mut().insert(
        "cache-control",
        HeaderValue::from_static("private, no-cache"),
    );
    response.headers_mut().insert(
        "etag",
        HeaderValue::from_str(&tag).context("规则集 ETag 无效")?,
    );
    Ok(response)
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/routing/profiles", get(list).post(save))
        .route("/api/routing/profiles/{id}", delete(remove))
        .route("/api/routing/profiles/reset-presets", post(reset))
        .route("/api/routing/profiles/raw", get(raw).put(save_raw))
        .route("/api/routing/preview", post(preview))
        .route("/ruleset/{derived_token}/{file}", get(ruleset))
}

#[cfg(test)]
mod client_routing_tests {
    use super::*;
    use axum::body::{Body, Bytes, to_bytes};
    use hyper::service::Service;
    use hyper_util::service::TowerToHyperService;

    async fn call(
        router: &Router,
        method: &str,
        path: &str,
        json: Option<Value>,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Bytes) {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "panel.example:8080")
            .header("content-type", "application/json")
            .header("x-chain-request", "1")
            .extension(axum::extract::ConnectInfo(
                "192.0.2.191:3041".parse::<std::net::SocketAddr>().unwrap(),
            ));
        for &(k, v) in headers {
            builder = builder.header(k, v);
        }
        let req = builder
            .body(json.map_or_else(Body::empty, |v| Body::from(v.to_string())))
            .unwrap();
        let (parts, body) = TowerToHyperService::new(router.clone())
            .call(req)
            .await
            .unwrap()
            .into_parts();
        (
            parts.status,
            parts.headers,
            to_bytes(body, 1024 * 1024).await.unwrap(),
        )
    }
    const ADMIN: &[(&str, &str)] = &[("cookie", "chain_session=batch4")];
    async fn api(
        router: &Router,
        method: &str,
        path: &str,
        input: Option<Value>,
        status: StatusCode,
    ) -> Value {
        let (actual, _, bytes) = call(router, method, path, input, ADMIN).await;
        assert_eq!(
            actual,
            status,
            "{method} {path}: {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn profiles_delivery_providers_and_revocation_share_the_real_router() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = fleet_api::tests::app(dir.path());
        app.sessions.lock().unwrap().insert(
            digest("batch4"),
            Session {
                actor: Actor::admin(),
                expires: now() + 300,
                delegated_by: None,
            },
        );
        let snap = dir.path().join("client-routing/snapshots/batch4");
        std::fs::create_dir_all(&snap)?;
        let content = "payload: ['+.snapshot.example']\n";
        std::fs::write(snap.join("ls-private.yaml"), content)?;
        let games: Vec<_> = (0..301)
            .map(|n| format!("DOMAIN,game{n}.example"))
            .chain(["IP-ASN,64496,no-resolve".into()])
            .collect();
        let games_yaml = serde_yaml_ng::to_string(&json!({"payload":games}))?;
        std::fs::write(snap.join("svc-games.yaml"), &games_yaml)?;
        {
            let mut store = app.store.lock().unwrap();
            store.doc = rental_public::tests::document();
            routing_write(
                &store.conn,
                "sync_status",
                &SyncStatus {
                    active_snapshot_id: Some("batch4".into()),
                    ..Default::default()
                },
            )?;
        }
        let router = routing_routes(Default::default())
            .route("/api/subscriptions", post(delivery_api::subscribe))
            .route(
                "/api/subscriptions/{id}",
                post(delivery_api::update_subscription),
            )
            .route(
                "/api/subscriptions/{id}/rotate",
                post(delivery_api::rotate_subscription),
            )
            .route("/subscription/{token}", get(delivery_api::subscription))
            .layer(middleware::from_fn_with_state(app.clone(), guard))
            .with_state(app.clone());
        let ok = StatusCode::OK;
        let bad = StatusCode::BAD_REQUEST;
        let list = "/api/routing/profiles";
        let raw = "/api/routing/profiles/raw";
        assert_eq!(
            call(&router, "GET", list, None, &[]).await.0,
            StatusCode::UNAUTHORIZED
        );
        let defaults = api(&router, "GET", list, None, ok).await;
        let mut p = defaults[1].clone();
        p["id"] = json!("customer");
        p["name"] = json!("客户模板");
        api(&router, "POST", list, Some(p.clone()), ok).await;
        let edited = api(&router, "GET", raw, None, ok).await;
        let yaml = edited["content"].as_str().unwrap();
        assert_eq!(
            api(&router, "PUT", raw, Some(json!({"content":yaml})), ok).await["count"],
            3
        );
        api(&router, "PUT", raw, Some(json!({"content":"- id: ["})), bad).await;
        api(
            &router,
            "DELETE",
            "/api/routing/profiles/preset-minimal",
            None,
            bad,
        )
        .await;
        for invalid in [
            "MATCH,DIRECT",
            "DOMAIN,corp.example,不存在",
            "RULE-SET,typo,DIRECT",
        ] {
            p["custom_rules"] = json!([invalid]);
            api(&router, "POST", list, Some(p.clone()), bad).await;
        }
        let no_nodes = api(
            &router,
            "POST",
            "/api/routing/preview",
            Some(json!({"profile_id":"customer"})),
            ok,
        )
        .await;
        assert!(
            no_nodes["warnings"]
                .as_array()
                .unwrap()
                .contains(&json!("当前未选择节点，已使用演示节点生成策略组预览"))
        );
        let preview = api(
            &router,
            "POST",
            "/api/routing/preview",
            Some(json!({"profile_id":"customer","line_ids":["one"],
            "test_query":{"domain":"snapshot.example"}})),
            ok,
        )
        .await;
        assert_eq!(
            preview["match_result"]["rule"],
            "RULE-SET,ls-private,DIRECT"
        );
        let mut input = json!({"name":"客户甲","line_ids":["one"],"routing_profile_id":"absent","policy":{"max_devices":1,"allowed_ua":["mihomo"]}});
        api(
            &router,
            "POST",
            "/api/subscriptions",
            Some(input.clone()),
            bad,
        )
        .await;
        input["routing_profile_id"] = json!("customer");
        let sub = api(
            &router,
            "POST",
            "/api/subscriptions",
            Some(input.clone()),
            ok,
        )
        .await;
        let sub_path = format!("/api/subscriptions/{}", sub["id"].as_str().unwrap());
        input["routing_profile_id"] = json!("absent");
        api(&router, "POST", &sub_path, Some(input.clone()), bad).await;
        for response in [
            api(
                &router,
                "DELETE",
                "/api/routing/profiles/customer",
                None,
                StatusCode::CONFLICT,
            )
            .await,
            api(
                &router,
                "PUT",
                raw,
                Some(json!({"content":serde_yaml_ng::to_string(&defaults)?})),
                StatusCode::CONFLICT,
            )
            .await,
        ] {
            assert!(response["error"].as_str().unwrap().contains("客户甲"));
        }
        api(
            &router,
            "POST",
            "/api/routing/profiles/reset-presets",
            Some(json!({})),
            ok,
        )
        .await;
        let path = sub["path"].as_str().unwrap();
        let ua = &[("user-agent", "Mihomo"), ("x-hwid", "original")];
        let (status, headers, body) = call(&router, "GET", path, None, ua).await;
        assert_eq!(status, ok);
        assert_eq!(headers["cache-control"], "no-store");
        let cfg: Value = serde_yaml_ng::from_slice(&body)?;
        let preview_cfg: Value = serde_yaml_ng::from_str(preview["yaml"].as_str().unwrap())?;
        for key in ["proxies", "proxy-groups", "dns", "sniffer"] {
            assert_eq!(cfg[key], preview_cfg[key]);
        }
        // Standalone downloads have no signed URL, so GeoData-filtered service sets are
        // inlined directly as standard rules (never emitting Mihomo-only `type: inline`),
        // while subscription delivery serves the filtered HTTP rule-provider.
        assert!(preview_cfg["rule-providers"].get("svc-games").is_none());
        assert!(
            preview_cfg["rules"]
                .as_array()
                .unwrap()
                .contains(&json!("DOMAIN,game300.example,🎮 游戏平台"))
        );
        assert!(!preview["yaml"].as_str().unwrap().contains("IP-ASN"));
        let hosted = &cfg["rule-providers"]["svc-games"];
        assert_eq!(hosted["type"], "http");
        let games_url = url::Url::parse(hosted["url"].as_str().unwrap())?;
        let (status, headers, bytes) = call(&router, "GET", games_url.path(), None, &[]).await;
        assert_eq!(status, ok);
        assert_eq!(
            serde_yaml_ng::from_slice::<Value>(&bytes)?["payload"]
                .as_array()
                .unwrap()
                .len(),
            301
        );
        let filtered_tag = headers["etag"].to_str()?.to_owned();
        assert_eq!(filtered_tag, format!("\"{:x}\"", Sha256::digest(&bytes)));
        let mut enabled = p.clone();
        enabled["custom_rules"] = json!([]);
        enabled["enable_geodata_rules"] = json!(true);
        api(&router, "POST", list, Some(enabled), ok).await;
        let (status, headers, bytes) = call(
            &router,
            "GET",
            games_url.path(),
            None,
            &[("if-none-match", &filtered_tag)],
        )
        .await;
        assert_eq!(status, ok);
        assert_ne!(headers["etag"].to_str()?, filtered_tag);
        assert_eq!(bytes.as_ref(), games_yaml.as_bytes());
        let url = url::Url::parse(cfg["rule-providers"]["ls-private"]["url"].as_str().unwrap())?;
        let hash = digest(path.strip_prefix("/subscription/").unwrap());
        let provider = format!("/ruleset/{}/ls-private.yaml", derived_token(&hash));
        assert!(url.path().ends_with(&provider));
        let bindings = || {
            app.store.lock().unwrap().doc.subscriptions[0]
                .clients
                .clone()
        };
        let before = bindings();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].pulls, 1);
        let tag = format!("\"{:x}\"", Sha256::digest(content.as_bytes()));
        let alternate = format!("\"old\", {tag}");
        for i in 0..20 {
            let conditional = match i % 4 {
                0 => "",
                1 => tag.as_str(),
                2 => alternate.as_str(),
                _ => "*",
            };
            let (status, headers, body) = call(
                &router,
                "GET",
                &provider,
                None,
                &[
                    ("if-none-match", conditional),
                    ("x-hwid", "another"),
                    ("user-agent", "Browser"),
                ],
            )
            .await;
            assert_eq!(headers["etag"], tag.as_str());
            assert_eq!(headers["cache-control"], "private, no-cache");
            if conditional.is_empty() {
                assert_eq!(status, ok);
                assert_eq!(body.as_ref(), content.as_bytes());
            } else {
                assert_eq!(status, StatusCode::NOT_MODIFIED);
                assert!(body.is_empty());
            }
        }
        assert_eq!(bindings(), before);
        assert!(
            app.store.lock().unwrap().doc.subscriptions[0]
                .rejected
                .is_empty()
        );
        assert_eq!(
            call(
                &router,
                "GET",
                &provider.replace("ls-private", "ls-lancidr"),
                None,
                &[]
            )
            .await
            .0,
            ok
        );
        for invalid in [
            provider.replace("ls-private", "Bad-ID"),
            provider.replace(".yaml", ".yml"),
            provider.replace(&derived_token(&hash), "wrong"),
        ] {
            assert_eq!(
                call(&router, "GET", &invalid, None, &[]).await.0,
                StatusCode::NOT_FOUND
            );
        }
        // Earlier releases permitted arbitrary bindings. Only the affected format requires repair.
        app.store.lock().unwrap().doc.subscriptions[0].routing_profile_id =
            Some("legacy-missing".into());
        let (status, _, body) = call(&router, "GET", path, None, ua).await;
        assert_eq!(status, bad);
        assert!(String::from_utf8_lossy(&body).contains("重新绑定"));
        for format in ["links", "uri", "singbox"] {
            let (status, headers, _) =
                call(&router, "GET", &format!("{path}?format={format}"), None, ua).await;
            assert_eq!(status, ok);
            assert!(
                headers["content-type"]
                    .to_str()?
                    .starts_with(if format == "singbox" {
                        "application/json"
                    } else {
                        "text/plain"
                    })
            );
        }
        api(
            &router,
            "POST",
            &format!("{sub_path}/rotate"),
            Some(json!({})),
            ok,
        )
        .await;
        assert_eq!(
            call(&router, "GET", &provider, None, &[("if-none-match", "*")])
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        let current = {
            let s = app.store.lock().unwrap();
            derived_token(&s.doc.subscriptions[0].token_hash)
        };
        assert_eq!(
            call(
                &router,
                "GET",
                &format!("/ruleset/{current}/ls-private.yaml"),
                None,
                &[]
            )
            .await
            .0,
            ok
        );
        input["routing_profile_id"] = json!("customer");
        input["policy"]["expires_at"] = json!(now());
        api(&router, "POST", &sub_path, Some(input), ok).await;
        assert_eq!(
            call(
                &router,
                "GET",
                &format!("/ruleset/{current}/ls-private.yaml"),
                None,
                &[]
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        Ok(())
    }

    #[tokio::test]
    async fn ruleset_bucket_is_separate_and_normalizes_mapped_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(dir.path());
        let key = "192.0.2.239".parse().unwrap();
        RULESET_PULLS.lock().unwrap().insert(key, (now(), 599));
        let request = |peer: &str| {
            Request::builder()
                .extension(axum::extract::ConnectInfo(std::net::SocketAddr::new(
                    peer.parse().unwrap(),
                    12,
                )))
                .body(Body::empty())
                .unwrap()
        };
        for (peer, status) in [
            ("::ffff:192.0.2.239", StatusCode::NOT_FOUND),
            ("192.0.2.239", StatusCode::TOO_MANY_REQUESTS),
        ] {
            let err = ruleset(
                State(app.clone()),
                Path(("unknown".into(), "ls-private.yaml".into())),
                request(peer),
            )
            .await
            .unwrap_err();
            assert_eq!(err.0, status);
        }
        let err =
            delivery_api::subscription(State(app), Path("unknown".into()), request("192.0.2.239"))
                .await
                .unwrap_err();
        assert_eq!(err.0, StatusCode::NOT_FOUND);
        RULESET_PULLS.lock().unwrap().remove(&key);
    }

    #[test]
    fn snapshot_read_recovers_when_publication_reclaims_the_old_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = fleet_api::tests::app(dir.path());
        let new_dir = dir.path().join("client-routing/snapshots/new");
        std::fs::create_dir_all(&new_dir)?;
        let bytes = b"payload: ['+.new.example']\n";
        std::fs::write(new_dir.join("ls-private.yaml"), bytes)?;
        let old = SyncStatus {
            active_snapshot_id: Some("reclaimed".into()),
            ..Default::default()
        };
        let current = SyncStatus {
            active_snapshot_id: Some("new".into()),
            ..Default::default()
        };
        routing_write(&app.store.lock().unwrap().conn, "sync_status", &current)?;
        let read = |s: &SyncStatus| Snapshot::open(dir.path(), s)?.content("ls-private");
        assert_eq!(
            with_snapshot(&app, &old, read)?.as_deref(),
            Some(&bytes[..])
        );
        std::fs::remove_file(new_dir.join("ls-private.yaml"))?;
        std::fs::remove_dir(&new_dir)?;
        assert!(with_snapshot(&app, &current, read).is_err());
        Ok(())
    }

    #[test]
    fn provider_origin_accepts_forwarded_authority_only_from_loopback() {
        let req = |peer: &str, forwarded: &str| {
            Request::builder()
                .header("host", "origin.example:8443")
                .header("x-forwarded-host", forwarded)
                .header("x-forwarded-proto", "https")
                .extension(axum::extract::ConnectInfo(
                    peer.parse::<std::net::SocketAddr>().unwrap(),
                ))
                .body(Body::empty())
                .unwrap()
        };
        let local = req("127.0.0.1:12", "public.example:5443");
        assert_eq!(
            public_base(Some("https://example.org/panel/"), &local).as_deref(),
            Some("https://example.org/panel")
        );
        assert_eq!(
            public_base(Some("file:///bad"), &local).as_deref(),
            Some("https://public.example:5443")
        );
        assert_eq!(
            public_base(None, &req("[::ffff:127.0.0.1]:12", "user@bad.example")).as_deref(),
            Some("https://origin.example:8443")
        );
        assert_eq!(
            public_base(None, &req("192.0.2.1:12", "public.example")).as_deref(),
            Some("http://origin.example:8443")
        );
    }
}
