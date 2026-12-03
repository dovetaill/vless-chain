use super::*;
use chain_panel::security::{self, Challenge};
use webauthn_rs::prelude::*;

pub fn summary(s: &Security) -> Value {
    json!({"totp_enabled":!s.totp_secret.is_empty(),"recovery_remaining":s.recovery_hashes.len(),"origin":s.origin,
        "passkeys":s.passkeys.iter().map(|v|json!({"id":v.id,"name":v.name,"created":v.created})).collect::<Vec<_>>()})
}

fn member_view(member: &OperatorMember) -> Value {
    json!({"id":member.id,"name":member.name,"role":member.role,"created_at":member.created_at,"revoked_at":member.revoked_at})
}
pub async fn members(State(app): State<App>) -> Json<Value> {
    Json(json!({"members":app.store.lock().unwrap().doc.operator_members.iter().map(member_view).collect::<Vec<_>>()}))
}
#[derive(Deserialize)]
pub struct MemberInput {
    #[serde(flatten)]
    proof: Proof,
    name: String,
    role: Role,
}
pub async fn create_member(State(app): State<App>, headers: HeaderMap, Json(input): Json<MemberInput>) -> ApiResult<Json<Value>> {
    let name = input.name.trim();
    ensure!(!name.is_empty() && name.len() <= 120 && !name.chars().any(char::is_control), "成员名称须为 1–120 字节且不能含控制字符");
    ensure!(input.role != Role::Admin, "不能创建第二个内置管理员，请选择运维、财务或只读成员");
    let token = secret();
    let member = OperatorMember { id: id(), name: name.into(), role: input.role, token_hash: digest(&token), created_at: now(), revoked_at: 0 };
    reauthenticate_edit(&app, &headers, &input.proof, |doc| {
        doc.operator_members.push(member.clone());
        Ok(())
    })?;
    Ok(Json(json!({"member":member_view(&member),"token":token})))
}
pub async fn revoke_member(State(app): State<App>, headers: HeaderMap, Path(id): Path<String>, Json(proof): Json<Proof>) -> ApiResult<Json<Value>> {
    reauthenticate_edit(&app, &headers, &proof, |doc| {
        let member = doc.operator_members.iter_mut().find(|m| m.id == id).context("成员不存在")?;
        if member.revoked_at == 0 { member.revoked_at = now(); }
        member.token_hash.clear();
        Ok(())
    })?;
    app.sessions.lock().unwrap().retain(|_, session| session.actor.id != id);
    Ok(Json(json!({"ok":true})))
}

fn automation_token_view(token: &AutomationToken) -> Value {
    json!({
        "id": token.id,
        "name": token.name,
        "scopes": token.scopes,
        "expires_at": token.expires_at,
        "created_at": token.created_at,
        "revoked_at": token.revoked_at,
        "last_used_at": token.last_used_at,
    })
}

pub async fn automation_tokens(State(app): State<App>) -> Json<Value> {
    let store = app.store.lock().unwrap();
    Json(json!({
        "tokens": store.doc.automation_tokens.iter().map(automation_token_view).collect::<Vec<_>>()
    }))
}

#[derive(Deserialize)]
pub struct AutomationTokenInput {
    #[serde(flatten)]
    proof: Proof,
    name: String,
    scopes: Vec<AutomationScope>,
    #[serde(default)]
    expires_in_days: Option<u32>,
}

pub async fn create_automation_token(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<AutomationTokenInput>,
) -> ApiResult<Json<Value>> {
    let name = input.name.trim();
    ensure!(
        !name.is_empty() && name.len() <= 80 && !name.chars().any(char::is_control),
        "令牌名称须为 1–80 字节且不含控制字符"
    );
    let mut scopes = input.scopes;
    scopes.sort();
    scopes.dedup();
    ensure!(!scopes.is_empty(), "请至少选择一项 API 作用域");
    let at = now();
    let expires_at = match input.expires_in_days {
        Some(0) | None => 0,
        Some(days) => {
            ensure!((1..=3650).contains(&days), "令牌有效期须为 1–3650 天，或设为长期有效");
            at.saturating_add(u64::from(days) * 86_400)
        }
    };
    let raw = format!("cat_{}", secret());
    let record = AutomationToken {
        id: id(),
        name: name.to_owned(),
        token_hash: digest(&raw),
        scopes,
        expires_at,
        created_at: at,
        revoked_at: 0,
        last_used_at: 0,
    };
    reauthenticate_edit(&app, &headers, &input.proof, |doc| {
        ensure!(
            doc.automation_tokens.iter().filter(|t| t.active(at)).count() < 50,
            "有效自动化令牌数量已达上限（50 个），请先吊销不再使用的令牌"
        );
        doc.automation_tokens.push(record.clone());
        Ok(())
    })?;
    Ok(Json(json!({"record": automation_token_view(&record), "token": raw})))
}

pub async fn revoke_automation_token(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(proof): Json<Proof>,
) -> ApiResult<Json<Value>> {
    reauthenticate_edit(&app, &headers, &proof, |doc| {
        let item = doc.automation_tokens.iter_mut().find(|t| t.id == id).context("自动化令牌不存在")?;
        if item.revoked_at == 0 {
            item.revoked_at = now();
        }
        item.token_hash.clear();
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
pub async fn audit(State(app): State<App>, headers: HeaderMap) -> Json<Value> {
    let current = digest(&cookie(&headers));
    let store = app.store.lock().unwrap();
    let at = now();
    let mut sessions: Vec<_> = app.sessions.lock().unwrap().iter().filter_map(|(key, s)| {
        let actor = s.actor(&store.doc.operator_members, &store.doc.fleet.controller_hash, at)?;
        Some(json!({"id":digest(key),"role":actor.role,"name":actor.name,"expires_at":s.expires,
            "current":key == &current,"delegated":s.delegated_by.is_some()}))
    }).collect();
    sessions.sort_by_cached_key(|s| (std::cmp::Reverse(s["expires_at"].as_u64()), s["id"].to_string()));
    Json(json!({"events":store.doc.operator_audit.iter().rev().take(100).collect::<Vec<_>>(),"sessions":sessions}))
}

pub async fn kick_session(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let mut sessions = app.sessions.lock().unwrap();
    let key = sessions.keys().find(|k| digest(k) == id).cloned()
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "会话不存在或已退出"))?;
    sessions.remove(&key);
    Ok(Json(json!({"ok":true})))
}
pub async fn options(State(app): State<App>) -> Json<Value> {
    let s = &app.store.lock().unwrap().doc.security;
    Json(json!({"totp":!s.totp_secret.is_empty(),"passkey":!s.passkeys.is_empty()}))
}
#[derive(Deserialize)]
pub struct Proof {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub code: String,
}
fn session_bucket(headers: &HeaderMap) -> String {
    format!("reauth:{}", digest(&cookie(headers)))
}
fn reauthenticate_edit<T>(
    app: &App,
    headers: &HeaderMap,
    proof: &Proof,
    f: impl FnOnce(&mut Document) -> Result<T>,
) -> ApiResult<T> {
    let bucket = session_bucket(headers);
    app.auth.check_rate_limit(&bucket)?;
    if !equal(&digest(&proof.token), &app.admin_hash.lock().unwrap()) {
        app.auth.record_failure(&bucket);
        return Err(error(StatusCode::UNAUTHORIZED, "当前管理员密钥不正确"));
    }
    edit(app, |doc| {
        security::second_factor(&mut doc.security, &proof.code)
            .inspect_err(|_| app.auth.record_failure(&bucket))?;
        f(doc)
    })
}
#[derive(Deserialize)]
pub struct Rotate {
    #[serde(flatten)]
    proof: Proof,
    #[serde(default)]
    new_token: String,
}
pub async fn rotate(State(app): State<App>, headers: HeaderMap, Json(input): Json<Rotate>) -> ApiResult<Json<Value>> {
    let token = if input.new_token.is_empty() {
        secret()
    } else {
        input.new_token
    };
    if token.len() < 32 || token.len() > 512 || token.trim() != token {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "管理员密钥须为 32–512 字符，且两端无空白",
        ));
    }
    reauthenticate_edit(&app, &headers, &input.proof, |_| Ok(()))?;
    atomic_write(&app.token_file, token.as_bytes())?;
    *app.admin_hash.lock().unwrap() = digest(&token);
    app.sessions.lock().unwrap().clear();
    app.auth.challenges.lock().unwrap().clear();
    app.auth.enroll.lock().unwrap().clear();
    Ok(Json(
        json!({"token":token,"message":"旧密钥和全部登录会话已失效，请保存新密钥并重新登录"}),
    ))
}
pub async fn totp_start(
    State(app): State<App>,
    headers: HeaderMap,
    Json(proof): Json<Proof>,
) -> ApiResult<Json<Value>> {
    let (secret, url) = security::new_totp()?;
    reauthenticate_edit(&app, &headers, &proof, |doc| {
        if !doc.security.totp_secret.is_empty() {
            anyhow::bail!("请先关闭已有 TOTP 再重新绑定");
        }
        Ok(())
    })?;
    app.auth
        .enroll
        .lock()
        .unwrap()
        .retain(|_, (_, expires)| *expires > now());
    app.auth
        .enroll
        .lock()
        .unwrap()
        .insert(digest(&cookie(&headers)), (secret.clone(), now() + 300));
    Ok(Json(json!({"secret":secret,"url":url})))
}
#[derive(Deserialize)]
pub struct Code {
    code: String,
}
pub async fn totp_finish(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Code>,
) -> ApiResult<Json<Value>> {
    let session = digest(&cookie(&headers));
    let bucket = format!("totp:{session}");
    app.auth.check_rate_limit(&bucket)?;
    let (secret, expiry) = app
        .auth
        .enroll
        .lock()
        .unwrap()
        .get(&session)
        .cloned()
        .ok_or_else(|| error(StatusCode::BAD_REQUEST, "请重新开始绑定"))?;
    if expiry <= now() {
        return Err(error(StatusCode::BAD_REQUEST, "绑定请求已过期"));
    }
    let mut setup = Security {
        totp_secret: secret,
        ..Default::default()
    };
    if let Err(e) = security::second_factor(&mut setup, &input.code) {
        app.auth.record_failure(&bucket);
        return Err(e.into());
    }
    let codes: Vec<String> = (0..10).map(|_| secret_code()).collect();
    setup.recovery_hashes = codes.iter().map(|s| digest(s)).collect();
    {
        let mut store = app.store.lock().unwrap();
        ensure!(
            store.doc.security.totp_secret.is_empty(),
            "TOTP 已启用，请重新登录"
        );
        let mut next = store.doc.clone();
        next.security.totp_secret = setup.totp_secret;
        next.security.totp_step = setup.totp_step;
        next.security.recovery_hashes = setup.recovery_hashes;
        store.commit(next)?;
    }
    app.auth.enroll.lock().unwrap().remove(&session);
    app.sessions.lock().unwrap().retain(|k, _| k == &session);
    Ok(Json(json!({"recovery_codes":codes})))
}
fn secret_code() -> String {
    let s = secret();
    format!("{}-{}-{}", &s[..6], &s[6..12], &s[12..18])
}
pub async fn totp_disable(
    State(app): State<App>,
    headers: HeaderMap,
    Json(proof): Json<Proof>,
) -> ApiResult<Json<Value>> {
    reauthenticate_edit(&app, &headers, &proof, |doc| {
        doc.security.totp_secret.clear();
        doc.security.recovery_hashes.clear();
        doc.security.totp_step = 0;
        Ok(())
    })?;
    app.sessions.lock().unwrap().clear();
    Ok(Json(json!({"ok":true})))
}
#[derive(Deserialize)]
pub struct RegisterInput {
    #[serde(flatten)]
    proof: Proof,
    name: String,
    origin: String,
}
pub async fn register_start(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<RegisterInput>,
) -> ApiResult<Json<Value>> {
    ensure!(
        !input.name.trim().is_empty() && input.name.len() <= 120,
        "请输入 Passkey 名称"
    );
    let (engine, origin) = security::engine(&input.origin)?;
    let user = uuid::Uuid::from_u128(0x6ad1249f0f034f88a4a7069b7f5466a1);
    let challenge = secret();
    let session = digest(&cookie(&headers));
    let name = input.name;
    let options = reauthenticate_edit(&app, &headers, &input.proof, |doc| {
        let s = &doc.security;
        ensure!(
            s.passkeys.is_empty() || s.origin == origin,
            "已有 Passkey 绑定其他域名，请先删除旧凭据再更改域名"
        );
        let excluded: Vec<_> = s.passkeys.iter().map(|p| p.credential.cred_id().clone()).collect();
        let (options, state) = engine
            .start_passkey_registration(user, "administrator", "Chain Panel 管理员", Some(excluded))
            .map_err(anyhow::Error::from)?;
        app.auth.insert(
            challenge.clone(),
            Challenge::Register {
                state,
                session,
                origin,
                name,
                expires: now() + 300,
            },
        )?;
        Ok(options)
    }).inspect_err(|_| {
        app.auth.challenges.lock().unwrap().remove(&challenge);
    })?;
    Ok(Json(json!({"challenge_id":challenge,"options":options})))
}
#[derive(Deserialize)]
pub struct CredentialInput {
    challenge_id: String,
    credential: Value,
}
pub async fn register_finish(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<CredentialInput>,
) -> ApiResult<Json<Value>> {
    let Challenge::Register {
        state,
        session,
        origin,
        name,
        ..
    } = app.auth.take(&input.challenge_id)?
    else {
        return Err(error(StatusCode::BAD_REQUEST, "验证类型不匹配"));
    };
    ensure!(
        equal(&session, &digest(&cookie(&headers))),
        "注册会话不匹配"
    );
    let credential: RegisterPublicKeyCredential = serde_json::from_value(input.credential)?;
    let (engine, _) = security::engine(&origin)?;
    let passkey = engine
        .finish_passkey_registration(&credential, &state)
        .map_err(anyhow::Error::from)?;
    let mut store = app.store.lock().unwrap();
    ensure!(
        store.doc.security.passkeys.len() < 20,
        "最多保存 20 个 Passkey"
    );
    ensure!(
        store.doc.security.passkeys.is_empty() || store.doc.security.origin == origin,
        "认证域名已变化，请重新开始"
    );
    let mut next = store.doc.clone();
    next.security.origin = origin;
    next.security.passkeys.push(StoredPasskey {
        id: id(),
        name,
        created: now(),
        credential: passkey,
    });
    store.commit(next)?;
    Ok(Json(json!({"ok":true})))
}
pub async fn login_start(State(app): State<App>, request: Request) -> ApiResult<Json<Value>> {
    let ip = client_ip_from_request(&request);
    app.auth.rate_limit(&format!("passkey:{ip}"))?;
    let (origin, keys) = {
        let store = app.store.lock().unwrap();
        let s = &store.doc.security;
        (
            s.origin.clone(),
            s.passkeys.iter().map(|p| p.credential.clone()).collect::<Vec<_>>(),
        )
    };
    ensure!(!keys.is_empty(), "尚未绑定 Passkey");
    let (engine, _) = security::engine(&origin)?;
    let (options, state) = engine
        .start_passkey_authentication(&keys)
        .map_err(anyhow::Error::from)?;
    let challenge = secret();
    app.auth.insert(
        challenge.clone(),
        Challenge::Login {
            state,
            origin,
            expires: now() + 120,
        },
    )?;
    Ok(Json(json!({"challenge_id":challenge,"options":options})))
}
pub async fn login_finish(
    State(app): State<App>,
    headers: HeaderMap,
    connect: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Json(input): Json<CredentialInput>,
) -> ApiResult<Response> {
    let peer_ip = client_ip(&headers, connect.map(|Extension(c)| c.0.ip()));
    let Challenge::Login { state, origin, .. } = app.auth.take(&input.challenge_id)? else {
        return Err(error(StatusCode::BAD_REQUEST, "验证类型不匹配"));
    };
    let credential: PublicKeyCredential = serde_json::from_value(input.credential)?;
    let (engine, _) = security::engine(&origin)?;
    let result = engine
        .finish_passkey_authentication(&credential, &state)
        .map_err(anyhow::Error::from)?;
    {
        let mut store = app.store.lock().unwrap();
        ensure!(
            store.doc.security.origin == origin,
            "认证配置已变化，请重新登录"
        );
        let mut matched = false;
        let mut next = store.doc.clone();
        for entry in &mut next.security.passkeys {
            if entry.credential.update_credential(&result).is_some() {
                matched = true;
            }
        }
        ensure!(matched, "该 Passkey 已被撤销");
        if next.monitoring.channels.login_alert {
            next.monitoring.notice(format!("安全通知：管理员通过 Passkey 登录后台（来源 IP：{peer_ip}）"), now());
        }
        store.commit(next)?;
    }
    member_session_response(&app, Actor::admin(), None)
}
#[derive(Deserialize)]
pub struct Remove {
    #[serde(flatten)]
    proof: Proof,
    id: String,
}
pub async fn remove_passkey(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Remove>,
) -> ApiResult<Json<Value>> {
    reauthenticate_edit(&app, &headers, &input.proof, |doc| {
        doc.security.passkeys.retain(|v| v.id != input.id);
        Ok(())
    })?;
    let session = digest(&cookie(&headers));
    app.sessions.lock().unwrap().retain(|k, _| k == &session);
    app.auth.challenges.lock().unwrap().clear();
    Ok(Json(json!({"ok":true})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn batch5_active_sessions_filter_and_revoke_one_login() {
        let root = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(root.path());
        let owner = digest("controller-key");
        app.store.lock().unwrap().doc.fleet.controller_hash = owner.clone();
        let response = member_session_response(&app, Actor::admin(), None).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("cookie", response.headers()["set-cookie"].clone());
        let delegated = member_session_response(&app, Actor::admin(), Some(owner)).unwrap();
        let mut other = HeaderMap::new();
        other.insert("cookie", delegated.headers()["set-cookie"].clone());
        app.sessions.lock().unwrap().insert("expired".into(), Session {expires:now(),actor:Actor::admin(),delegated_by:None});
        record_operator_audit(&app, Actor::admin(), "POST".into(), "/api/test".into(), None, 200).unwrap();
        let Json(view) = audit(State(app.clone()), headers.clone()).await;
        assert_eq!(view["events"][0]["path"], "/api/test");
        let sessions = view["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 2);
        let target = sessions.iter().find(|s| s["delegated"] == true).unwrap();
        assert_eq!(target["current"], false);
        assert!(sessions.iter().any(|s| s["current"] == true && s["delegated"] == false));
        assert!(!view.to_string().contains(&cookie(&headers)));
        let Json(_) = kick_session(State(app.clone()), Path(target["id"].as_str().unwrap().into())).await.unwrap();
        let remaining = app.sessions.lock().unwrap();
        assert!(!remaining.contains_key(&digest(&cookie(&other))));
        assert!(remaining.contains_key(&digest(&cookie(&headers))));
        for role in [Role::Ops, Role::Finance, Role::Viewer] {
            assert!(!role.allows("GET", "/api/security/audit"));
            assert!(!role.allows("DELETE", "/api/security/sessions/test"));
        }
    }

    #[tokio::test]
    async fn batch3_full_failure_and_challenge_pools_allow_admin_password_passkey_and_reauth() {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as b64};
        use openssl::{bn::BigNumContext, ec::{EcGroup, EcKey, PointConversionForm}, ecdsa::EcdsaSig, nid::Nid, sha::sha256};
        let dir = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(dir.path());
        for _ in 0..30 { app.auth.record_failure("login:192.0.2.7"); }
        for n in 0..4100 {
            app.auth.record_failure(&format!("login:{}", std::net::Ipv4Addr::from(0x0a000000 + n)));
        }
        let peer = |ip: &str| Some(Extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((ip.parse::<std::net::IpAddr>().unwrap(), 80)))));
        let proof = || Json(Login { token: "test".into(), code: String::new() });
        assert_eq!(login(State(app.clone()), HeaderMap::new(), peer("192.0.2.7"), proof()).await.unwrap_err().0, StatusCode::TOO_MANY_REQUESTS);
        let password = login(State(app.clone()), HeaderMap::new(), peer("192.0.2.8"), proof()).await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("cookie", password.headers()["set-cookie"].clone());
        reauthenticate_edit(&app, &headers, &Proof { token:"test".into(), code:String::new() }, |_| Ok(())).unwrap();

        let domain = "panel.example.com";
        let origin = format!("https://{domain}");
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        let key = EcKey::generate(&group).unwrap();
        let point = key.public_key().to_bytes(&group, PointConversionForm::UNCOMPRESSED, &mut BigNumContext::new().unwrap()).unwrap();
        let cred_id = b64.encode(b"fixture");
        let passkey: Passkey = serde_json::from_value(json!({"cred":{
            "cred_id":cred_id,"cred":{"type_":"ES256","key":{"EC_EC2":{"curve":"SECP256R1","x":b64.encode(&point[1..33]),"y":b64.encode(&point[33..])}}},
            "counter":0,"user_verified":true,"backup_eligible":false,"backup_state":false,"registration_policy":"required",
            "extensions":{},"attestation":{"data":"None","metadata":"None"},"attestation_format":"none"}})).unwrap();
        let (engine, _) = security::engine(&origin).unwrap();
        let (_, auth) = engine.start_passkey_authentication(std::slice::from_ref(&passkey)).unwrap();
        let (_, registration) = engine.start_passkey_registration(Uuid::new_v4(), "admin", "Admin", None).unwrap();
        app.auth.insert("registration".into(), Challenge::Register { state:registration, session:"s".into(),
            origin:origin.clone(), name:"pending".into(), expires:now()+30 }).unwrap();
        for i in 0..100 {
            app.auth.insert(i.to_string(), Challenge::Login { state:auth.clone(), origin:origin.clone(),
                expires:now()+if i == 0 {60} else {300} }).unwrap();
        }
        {
            let mut store = app.store.lock().unwrap();
            store.doc.security.origin = origin.clone();
            store.doc.security.passkeys.push(StoredPasskey { id:id(), name:"fixture".into(), created:now(), credential:passkey });
        }
        let start = login_start(State(app.clone()), Request::new(axum::body::Body::empty())).await.unwrap().0;
        {
            let pending = app.auth.challenges.lock().unwrap();
            assert_eq!(pending.len(), 101);
            assert!(!pending.contains_key("0") && pending.contains_key("registration"));
        }
        let client = json!({"type":"webauthn.get","origin":origin,"challenge":start["options"]["publicKey"]["challenge"]}).to_string();
        let mut auth_data = sha256(domain.as_bytes()).to_vec();
        auth_data.extend([5, 0, 0, 0, 1]);
        let mut signed = auth_data.clone();
        signed.extend(sha256(client.as_bytes()));
        let signature = EcdsaSig::sign(&sha256(&signed), &key).unwrap().to_der().unwrap();
        let assertion = json!({"id":cred_id,"rawId":cred_id,"type":"public-key",
            "response":{"authenticatorData":b64.encode(auth_data),"clientDataJSON":b64.encode(client),"signature":b64.encode(signature)}});
        let response = login_finish(State(app.clone()), HeaderMap::new(), None, Json(CredentialInput {challenge_id:start["challenge_id"].as_str().unwrap().into(), credential:assertion})).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(app.sessions.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn batch3_sqlite_busy_keeps_recovery_codes_and_totp_enrollment_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(dir.path());
        let (secret, _) = security::new_totp().unwrap();
        {
            let mut store = app.store.lock().unwrap();
            store.conn = open_panel_database(&dir.path().join("panel.db")).unwrap();
            store.conn.busy_timeout(Duration::ZERO).unwrap();
            store.doc.security.totp_secret = secret.clone();
            store.doc.security.recovery_hashes = vec![digest("one-use")];
            store.save().unwrap();
        }
        let writer = Connection::open(dir.path().join("panel.db")).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let proof = || Json(Login { token:"test".into(), code:"one-use".into() });
        let err = login(State(app.clone()), HeaderMap::new(), None, proof()).await.unwrap_err();
        assert!(err.1.contains("locked"), "{err:?}");
        let auth = Proof { token:"test".into(), code:"one-use".into() };
        assert!(reauthenticate_edit(&app, &HeaderMap::new(), &auth, |_| Ok(())).unwrap_err().1.contains("locked"));
        let register = RegisterInput {proof:auth, name:"new".into(), origin:"https://panel.example.com".into()};
        assert!(register_start(State(app.clone()), HeaderMap::new(), Json(register)).await.unwrap_err().1.contains("locked"));
        assert!(app.auth.challenges.lock().unwrap().is_empty());
        assert_eq!(app.store.lock().unwrap().doc.security.recovery_hashes, [digest("one-use")]);
        assert!(app.sessions.lock().unwrap().is_empty());
        writer.execute_batch("ROLLBACK").unwrap();
        assert_eq!(login(State(app.clone()), HeaderMap::new(), None, proof()).await.unwrap().status(), StatusCode::OK);
        assert_eq!(login(State(app.clone()), HeaderMap::new(), None, proof()).await.unwrap_err().0, StatusCode::UNAUTHORIZED);
        {
            let mut store = app.store.lock().unwrap();
            store.doc.security = Security::default();
            store.save().unwrap();
        }
        app.auth.enroll.lock().unwrap().insert(digest(""), (secret.clone(), now()+300));
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let code = || Json(Code {code:security::totp(&secret).unwrap().generate_current().unwrap()});
        assert!(totp_finish(State(app.clone()), HeaderMap::new(), code()).await.unwrap_err().1.contains("locked"));
        assert!(app.store.lock().unwrap().doc.security.totp_secret.is_empty());
        writer.execute_batch("ROLLBACK").unwrap();
        assert_eq!(totp_finish(State(app.clone()), HeaderMap::new(), code()).await.unwrap().0["recovery_codes"].as_array().unwrap().len(), 10);
    }

    #[tokio::test]
    async fn second_factor_is_checked_before_disabling_totp_or_rotating_token() {
        let dir = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(dir.path());
        let original_token = "test".to_string();
        std::fs::write(&app.token_file, &original_token).unwrap();
        let (secret_key, _) = security::new_totp().unwrap();
        {
            let mut store = app.store.lock().unwrap();
            store.doc.security.totp_secret = secret_key.clone();
            store.save().unwrap();
        }
        let headers = HeaderMap::new();
        let bad_proof = Proof { token: original_token.clone(), code: String::new() };
        assert!(totp_disable(State(app.clone()), headers.clone(), Json(bad_proof)).await.is_err());
        assert_eq!(app.store.lock().unwrap().doc.security.totp_secret, secret_key);

        let bad_rotate = Rotate {
            proof: Proof { token: original_token.clone(), code: "000000".into() },
            new_token: "n".repeat(40),
        };
        assert!(rotate(State(app.clone()), headers, Json(bad_rotate)).await.is_err());
        assert_eq!(std::fs::read_to_string(&app.token_file).unwrap(), original_token);
    }

    #[tokio::test]
    async fn automation_tokens_enforce_scopes_expiry_audit_idempotency_and_login_alerts() {
        use axum::body::{Body, to_bytes};
        use hyper::service::Service;

        let dir = tempfile::tempdir().unwrap();
        let app = fleet_api::tests::app(dir.path());
        {
            let mut store = app.store.lock().unwrap();
            store.doc.monitoring.channels.login_alert = true;
            store.doc.nodes.push(serde_json::from_value(json!({
                "id": "node-a",
                "name": "主节点",
                "host": "node-a.example.com",
                "token_hash": "secret-node-hash",
                "reality": Reality::new("www.microsoft.com:443".into(), "www.microsoft.com".into()),
                "seen": now(),
                "report": { "running": true, "applied": true, "system": {
                    "ws_inbound_version": 1,
                    "client_ip_limit_version": 2,
                    "quota_cycle_version": 1,
                    "first_use_rental_version": 1,
                    "dns_cloudflare_version": 1,
                    "dns_cloudflare_ready": false
                }}
            })).unwrap());
            store.save().unwrap();
        }

        // 1. Login alerts: failed login throttles via milestone, successful login records notice
        assert!(login(State(app.clone()), HeaderMap::new(), None, Json(Login { token: "wrong".into(), code: String::new() })).await.is_err());
        assert!(login(State(app.clone()), HeaderMap::new(), None, Json(Login { token: "wrong".into(), code: String::new() })).await.is_err());
        crate::flush_login_notices(&app).unwrap();
        assert_eq!(app.store.lock().unwrap().doc.monitoring.notices.len(), 1, "同一 IP 15 分钟内重复失败只记 1 条提醒");
        assert_eq!(login(State(app.clone()), HeaderMap::new(), None, Json(Login { token: "test".into(), code: String::new() })).await.unwrap().status(), StatusCode::OK);
        crate::flush_login_notices(&app).unwrap();
        assert_eq!(app.store.lock().unwrap().doc.monitoring.notices.len(), 2);

        // 2. Create state:read-only token, subscriptions-only token, and lines:write token
        let Json(read_created) = create_automation_token(
            State(app.clone()),
            HeaderMap::new(),
            Json(AutomationTokenInput {
                proof: Proof { token: "test".into(), code: String::new() },
                name: "监控只读".into(),
                scopes: vec![AutomationScope::StateRead],
                expires_in_days: Some(30),
            }),
        ).await.unwrap();
        let read_tok = read_created["token"].as_str().unwrap().to_owned();
        assert!(read_tok.starts_with("cat_"));

        let Json(sub_created) = create_automation_token(
            State(app.clone()),
            HeaderMap::new(),
            Json(AutomationTokenInput {
                proof: Proof { token: "test".into(), code: String::new() },
                name: "仅订阅".into(),
                scopes: vec![AutomationScope::SubscriptionsWrite],
                expires_in_days: Some(7),
            }),
        ).await.unwrap();
        let sub_tok = sub_created["token"].as_str().unwrap().to_owned();

        let Json(lines_created) = create_automation_token(
            State(app.clone()),
            HeaderMap::new(),
            Json(AutomationTokenInput {
                proof: Proof { token: "test".into(), code: String::new() },
                name: "线路自动化".into(),
                scopes: vec![AutomationScope::StateRead, AutomationScope::LinesWrite],
                expires_in_days: Some(7),
            }),
        ).await.unwrap();
        let lines_tok = lines_created["token"].as_str().unwrap().to_owned();
        let lines_tok_id = lines_created["record"]["id"].as_str().unwrap().to_owned();

        let router = Router::new()
            .route("/api/state", get(state_view))
            .route("/api/lines", post(save_line))
            .route("/api/lines/operate", post(rental_api::operate_route))
            .route("/api/security/rotate", post(rotate))
            .route("/api/fleet/invite", post(|| async { "must not reach" }))
            .layer(middleware::from_fn_with_state(app.clone(), guard))
            .with_state(app.clone());
        let service = hyper_util::service::TowerToHyperService::new(router);
        let bearer_req = |method: &str, path: &str, token: &str, body: Value| {
            Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {token}"))
                .header("x-chain-request", "1")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };

        // Subscriptions-only token without state:read CANNOT GET /api/state
        assert_eq!(service.call(bearer_req("GET", "/api/state", &sub_tok, json!({}))).await.unwrap().status(), StatusCode::FORBIDDEN);

        // Read-only token can GET /api/state (redacted!) but cannot POST /api/lines
        let resp = service.call(bearer_req("GET", "/api/state", &read_tok, json!({}))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let state_body: Value = serde_json::from_slice(&to_bytes(resp.into_body(), 262_144).await.unwrap()).unwrap();
        assert_eq!(state_body["viewer"]["role"], "ops");
        assert_eq!(service.call(bearer_req("POST", "/api/lines", &read_tok, json!({}))).await.unwrap().status(), StatusCode::FORBIDDEN);

        // lines:write token can POST /api/lines idempotently via request_id, rejects conflicting request_id, and cannot set unlimited without rentals:write
        let line_payload = json!({
            "request_id": "auto-order-001",
            "name": "API 幂等线路",
            "hops": [{"node_id": "node-a", "port": 23456}],
            "access": {
                "protocol": "vless",
                "reality": {"target": "www.microsoft.com:443", "server_name": "www.microsoft.com"}
            }
        });
        let resp1 = service.call(bearer_req("POST", "/api/lines", &lines_tok, line_payload.clone())).await.unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        let line1: Value = serde_json::from_slice(&to_bytes(resp1.into_body(), 65536).await.unwrap()).unwrap();
        let resp2 = service.call(bearer_req("POST", "/api/lines", &lines_tok, line_payload)).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let line2: Value = serde_json::from_slice(&to_bytes(resp2.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(line1["id"], line2["id"], "相同 request_id 重试必须幂等返回同一条线路");
        let conflicting = json!({
            "request_id": "auto-order-001",
            "name": "篡改名称",
            "hops": [{"node_id": "node-a", "port": 23456}],
            "access": {
                "protocol": "vless",
                "reality": {"target": "www.microsoft.com:443", "server_name": "www.microsoft.com"}
            }
        });
        assert_eq!(service.call(bearer_req("POST", "/api/lines", &lines_tok, conflicting)).await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(
            service.call(bearer_req("POST", "/api/lines/operate", &lines_tok, json!({"line_ids":[line1["id"]],"action":"unlimited"}))).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(app.store.lock().unwrap().doc.lines.len(), 1);
        assert!(app.store.lock().unwrap().doc.operator_audit.iter().any(|a| a.actor.id == format!("token:{lines_tok_id}") && a.path == "/api/lines"));
        assert_eq!(service.call(bearer_req("POST", "/api/security/rotate", &lines_tok, json!({}))).await.unwrap().status(), StatusCode::FORBIDDEN);

        // DNS-01 preflight gate blocks node without cloudflare.ini
        let dns_payload = json!({
            "name": "DNS01 线路",
            "hops": [{"node_id": "node-a", "port": 23457}],
            "access": {
                "protocol": "trojan",
                "tls": {"mode": "auto", "domain": "cdn.example.com", "challenge": "dns-cloudflare"}
            }
        });
        let dns_resp = service.call(bearer_req("POST", "/api/lines", &lines_tok, dns_payload)).await.unwrap();
        assert_eq!(dns_resp.status(), StatusCode::BAD_REQUEST);

        // Revoking token immediately rejects subsequent requests with 401
        let _ = revoke_automation_token(
            State(app.clone()),
            HeaderMap::new(),
            Path(lines_tok_id),
            Json(Proof { token: "test".into(), code: String::new() }),
        ).await.unwrap();
        assert_eq!(service.call(bearer_req("GET", "/api/state", &lines_tok, json!({}))).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }
}
