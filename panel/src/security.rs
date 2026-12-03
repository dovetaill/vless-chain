use crate::model::{Security, now};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Mutex};
use subtle::ConstantTimeEq;
use totp_rs::{Algorithm, Secret, TOTP};
use webauthn_rs::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role { Admin, Ops, Finance, Viewer }

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Actor {
    pub id: String,
    pub name: String,
    pub role: Role,
}
impl Actor {
    pub fn admin() -> Self {
        Self { id: "administrator".into(), name: "内置管理员".into(), role: Role::Admin }
    }
}

#[derive(Clone, Debug)]
pub struct Session {
    pub expires: u64,
    pub actor: Actor,
    pub delegated_by: Option<String>,
}
impl Session {
    pub fn actor(&self, members: &[crate::model::OperatorMember], controller_hash: &str, at: u64) -> Option<Actor> {
        if self.expires <= at { return None; }
        if let Some(owner) = &self.delegated_by {
            return (!controller_hash.is_empty() && equal(owner, controller_hash)).then(|| self.actor.clone());
        }
        if self.actor.role == Role::Admin { return Some(self.actor.clone()); }
        members.iter().find(|m| m.id == self.actor.id && m.revoked_at == 0 && m.role != Role::Admin)
            .map(|m| Actor { id: m.id.clone(), name: m.name.clone(), role: m.role })
    }
}

impl Role {
    pub fn allows(self, method: &str, path: &str) -> bool {
        if self == Self::Admin { return true; }
        if path.contains('%') || path.contains("..") { return false; }
        let parts: Vec<_> = path.strip_prefix('/').unwrap_or(path).split('/').collect();
        match (method, parts.as_slice()) {
            ("GET", ["api", "state"]) | ("POST", ["api", "logout"]) => true,
            ("GET" | "POST", ["api", "monitoring"]) => self == Self::Ops,
            ("POST", ["api", "monitoring", "test"] | ["api", "preview" | "publish"]) => self == Self::Ops,
            ("GET", ["api", "fleet", "release", _]) => self == Self::Ops,
            ("GET", ["api", "fleet", "cores", "xray" | "mihomo"]) => self == Self::Ops,
            ("GET" | "POST", ["api", "federation", "task"]) => self == Self::Ops,
            ("POST", ["api", "diagnostics", id, "logs"]) => self == Self::Ops && (*id == "panel" || uuid::Uuid::parse_str(id).is_ok()),
            ("POST", ["api", "diagnostics", id, "reality" | "reality-candidates" | "path"] | ["api", "lines", id, "probe"]) => self == Self::Ops && uuid::Uuid::parse_str(id).is_ok(),
            ("GET" | "POST", ["api", "customer-plans"]) => self == Self::Finance,
            ("POST", ["api", "customer-plans", id, "query-link"]) => self == Self::Finance && uuid::Uuid::parse_str(id).is_ok(),
            ("POST", ["api", "customer-plans", id, "members", member, "query-link"]) => self == Self::Finance && uuid::Uuid::parse_str(id).is_ok() && uuid::Uuid::parse_str(member).is_ok(),
            ("POST", ["api", "customers"] | ["api", "rentals", "renew" | "contact" | "orders" | "adjustments"]) => self == Self::Finance,
            ("GET", ["api", "rentals", "orders" | "adjustments", "by-request", id]) => self == Self::Finance && !id.is_empty(),
            ("DELETE", ["api", "customers" | "customer-plans", id]) | ("POST", ["api", "rentals", id] | ["api", "rentals", id, "query-link"] | ["api", "rentals", "orders", id, "confirm" | "cancel"]) => self == Self::Finance && uuid::Uuid::parse_str(id).is_ok(),
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AutomationScopes(pub Vec<crate::model::AutomationScope>);

impl crate::model::AutomationToken {
    pub fn active(&self, at: u64) -> bool {
        self.revoked_at == 0 && (self.expires_at == 0 || self.expires_at > at)
    }

    pub fn actor(&self) -> Actor {
        use crate::model::AutomationScope::*;
        let role = if self.scopes.contains(&LinesWrite) {
            Role::Admin
        } else if self.scopes.contains(&RentalsWrite) {
            Role::Finance
        } else {
            Role::Ops
        };
        Actor {
            id: format!("token:{}", self.id),
            name: format!("API 令牌 · {}", self.name),
            role,
        }
    }

    pub fn allows(&self, method: &str, path: &str, at: u64) -> bool {
        use crate::model::AutomationScope::*;
        if !self.active(at) || path.contains('%') || path.contains("..") {
            return false;
        }
        let has = |scope: crate::model::AutomationScope| self.scopes.contains(&scope);
        let parts: Vec<_> = path.strip_prefix('/').unwrap_or(path).split('/').collect();
        match (method, parts.as_slice()) {
            ("GET", ["api", "state"]) => has(StateRead),
            ("POST", ["api", "lines" | "preview" | "publish"])
            | ("POST", ["api", "lines", "clone" | "batch" | "operate"])
            | ("GET" | "POST", ["api", "externals"])
            | ("POST", ["api", "externals", "batch"])
            | ("POST", ["api", "exit-groups"]) => has(LinesWrite),
            ("GET", ["api", "lines" | "externals", id, "export"])
            | ("POST", ["api", "lines", id, "probe"])
            | ("DELETE", ["api", "lines", id])
            | ("POST" | "DELETE", ["api", "externals" | "exit-groups", id])
            | ("GET" | "POST", ["api", "access", id])
            | ("POST", ["api", "access", id, "reset"]) => has(LinesWrite) && !id.is_empty(),
            ("POST", ["api", "subscriptions"])
            | ("GET", ["api", "routing", "profiles"]) => has(SubscriptionsWrite),
            ("PUT" | "DELETE", ["api", "subscriptions", id])
            | ("POST", ["api", "subscriptions", id, "reset"]) => has(SubscriptionsWrite) && !id.is_empty(),
            ("GET" | "POST", ["api", "customer-plans"])
            | ("POST", ["api", "customers"])
            | ("POST", ["api", "rentals", "renew" | "contact" | "orders" | "adjustments"]) => has(RentalsWrite),
            ("GET", ["api", "rentals", "orders" | "adjustments", "by-request", id]) => has(RentalsWrite) && !id.is_empty(),
            ("DELETE", ["api", "customers" | "customer-plans", id])
            | ("POST", ["api", "rentals", id]
                | ["api", "rentals", id, "query-link"]
                | ["api", "rentals", "orders", id, "confirm" | "cancel"]) => has(RentalsWrite) && !id.is_empty(),
            _ => false,
        }
    }
}

fn fields(value: &serde_json::Value, names: &[&str]) -> serde_json::Value {
    serde_json::Value::Object(names.iter().filter_map(|key| value.get(*key).map(|v| ((*key).into(), v.clone()))).collect())
}

fn redact_client_ips(traffic: &mut serde_json::Value) {
    if let Some(row) = traffic.as_object_mut() {
        row.remove("client_ips");
        row.remove("exempt_client_ip_count");
    }
}

pub fn state_for(value: serde_json::Value, actor: &Actor) -> serde_json::Value {
    use serde_json::{Value, json};
    if actor.role == Role::Admin {
        let mut value = value;
        value["viewer"] = json!(actor);
        return value;
    }
    let mut out = fields(&value, &["busy", "time", "version", "agent_version", "agent_seen", "cores", "core_maintenance", "local_node_id"]);
    if actor.role == Role::Ops && let Some(message) = value["compile_error"].as_str() {
        out["compile_error"] = json!(crate::diagnostics::redact(message));
    }
    out["viewer"] = json!(actor);
    out["maintenance"] = json!(actor.role == Role::Ops && value["maintenance"] == true);
    out["maintenance_actions"] = if actor.role == Role::Ops { value["maintenance_actions"].clone() } else { json!([]) };
    out["nodes"] = json!(value["nodes"].as_array().into_iter().flatten().map(|node| {
        let mut n = fields(node, &["id", "name", "seen", "online", "desired_revision"]);
        n["host"] = if actor.role == Role::Ops { node["host"].clone() } else { json!("") };
        n["target"] = json!(""); n["server_name"] = json!("");
        n["report"] = fields(&node["report"], &["running", "applied", "revision", "traffic"]);
        if actor.role != Role::Ops && let Some(rows) = n["report"]["traffic"].as_object_mut() {
            rows.values_mut().for_each(redact_client_ips);
        }
        let raw_err = node["report"]["error"].as_str().unwrap_or("");
        n["report"]["error"] = json!(if raw_err.is_empty() {
            String::new()
        } else if actor.role == Role::Ops {
            crate::diagnostics::redact(raw_err)
        } else {
            "节点运行异常，请联系管理员".into()
        });
        n["report"]["system"] = fields(&node["report"]["system"], &["memory_total", "memory_used", "load_1m", "network_rx", "network_tx", "sampled_at", "cpu_percent", "disk_total", "disk_used", "network_rx_bps", "network_tx_bps", "agent_version"]);
        n
    }).collect::<Vec<_>>());
    out["lines"] = json!(value["lines"].as_array().into_iter().flatten().map(|line| {
        let mut l = fields(line, &["id", "name", "kind", "enabled", "published", "limits", "traffic", "rental_status", "sync_status", "multiplier"]);
        if actor.role != Role::Ops {
            redact_client_ips(&mut l["traffic"]);
        }
        l["hops"] = json!(line["hops"].as_array().into_iter().flatten().map(|h| fields(h, &["node_id", "port"])).collect::<Vec<_>>());
        l["access"] = json!(crate::model::Access::default());
        l["access"]["protocol"] = line["access"]["protocol"].clone();
        l["share"] = Value::Null; l["chain"] = json!([]);
        l["rental"] = if actor.role == Role::Finance { fields(&line["rental"], &["customer_id", "prices", "started_at", "expires_at", "next_reset_at", "query_link_exists", "permanent", "awaiting_first_use", "pending_days", "pending_months"]) } else { Value::Null };
        if line["rental"].is_null() { l["rental"] = Value::Null; }
        if actor.role == Role::Finance {
            l["customer_plan_id"] = line["customer_plan_id"].clone();
            l["plan_eligible"] = line["plan_eligible"].clone();
        }
        l
    }).collect::<Vec<_>>());
    for key in ["externals", "exit_groups", "legacy_configs", "pending_imports", "subscriptions", "resources"] { out[key] = json!([]); }
    out["alerts"] = if actor.role == Role::Ops {
        json!(value["alerts"].as_array().into_iter().flatten().map(|a| {
            let mut item = fields(a, &["id", "level"]);
            item["message"] = json!(crate::diagnostics::redact(a["message"].as_str().unwrap_or("")));
            item
        }).collect::<Vec<_>>())
    } else {
        json!([])
    };
    out["checks"] = if actor.role == Role::Ops {
        Value::Object(value["checks"].as_object().into_iter().flatten().map(|(k, v)| {
            let mut item = fields(v, &["ok", "checked_at", "stage"]);
            if let Some(detail) = v["detail"].as_str() {
                item["detail"] = json!(crate::diagnostics::redact(detail));
            }
            (k.clone(), item)
        }).collect())
    } else {
        json!({})
    };
    out["jobs"] = json!(value["jobs"].as_array().into_iter().flatten().map(|job| {
        let mut j = fields(job, &["id", "state", "started", "actor"]);
        j["events"] = if actor.role == Role::Ops {
            json!(job["events"].as_array().into_iter().flatten().map(|ev| {
                json!({
                    "at": ev["at"],
                    "message": crate::diagnostics::redact(ev["message"].as_str().unwrap_or("")),
                })
            }).collect::<Vec<_>>())
        } else {
            json!([])
        };
        j
    }).collect::<Vec<_>>());
    out["security"] = json!({"totp_enabled":false,"recovery_remaining":0,"origin":"","passkeys":[]});
    for key in ["customers", "payments", "rental_orders", "payment_adjustments", "customer_plans"] {
        out[key] = if actor.role == Role::Finance { value.get(key).cloned().unwrap_or(json!([])) } else { json!([]) };
    }
    out["renewal_contact"] = if actor.role == Role::Finance { value["renewal_contact"].clone() } else { json!("") };
    out
}

pub fn state_for_automation(
    value: serde_json::Value,
    actor: &Actor,
    scopes: &[crate::model::AutomationScope],
) -> serde_json::Value {
    use crate::model::AutomationScope::*;
    use serde_json::{Value, json};
    let has = |s: crate::model::AutomationScope| scopes.contains(&s);
    let base_actor = Actor {
        id: actor.id.clone(),
        name: actor.name.clone(),
        role: if has(RentalsWrite) { Role::Finance } else { Role::Ops },
    };
    let mut out = state_for(value.clone(), &base_actor);
    out["viewer"] = json!(actor);
    if has(LinesWrite) {
        out["lines"] = json!(value["lines"].as_array().into_iter().flatten().map(|line| {
            let mut l = line.clone();
            l["access"]["tls"]["key"] = json!("");
            if l["access"]["reality"]["credentials"].is_object() {
                l["access"]["reality"]["credentials"]["private_key"] = json!("");
            }
            if !has(RentalsWrite) {
                l["rental"] = Value::Null;
            }
            l
        }).collect::<Vec<_>>());
        out["externals"] = value["externals"].clone();
        if let Some(groups) = value.get("exit_groups") {
            out["exit_groups"] = groups.clone();
        }
    }
    if has(SubscriptionsWrite) {
        out["subscriptions"] = value["subscriptions"].clone();
    }
    out
}

pub fn digest(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}
pub fn equal(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}
pub fn totp(secret: &str) -> Result<TOTP> {
    Ok(TOTP::new(
        Algorithm::SHA1,
        6,
        1,
        30,
        Secret::Encoded(secret.into()).to_bytes()?,
        Some("Chain Panel".into()),
        "administrator".into(),
    )?)
}
pub fn new_totp() -> Result<(String, String)> {
    let secret = Secret::generate_secret().to_encoded().to_string();
    Ok((secret.clone(), totp(&secret)?.get_url()))
}
pub fn second_factor(security: &mut Security, code: &str) -> Result<()> {
    if security.totp_secret.is_empty() {
        return Ok(());
    }
    let t = totp(&security.totp_secret)?;
    let step = now() / 30;
    if let Some(valid) = [step.saturating_sub(1), step, step + 1]
        .into_iter()
        .find(|s| *s > security.totp_step && equal(&t.generate(*s * 30), code))
    {
        security.totp_step = valid;
        return Ok(());
    }
    let hash = digest(code.trim());
    if let Some(index) = security
        .recovery_hashes
        .iter()
        .position(|v| equal(v, &hash))
    {
        security.recovery_hashes.remove(index);
        return Ok(());
    }
    anyhow::bail!("请输入未使用的动态验证码或恢复码")
}
pub fn engine(origin: &str) -> Result<(Webauthn, String)> {
    let url = url::Url::parse(origin).context("请输入完整 HTTPS 控制台地址")?;
    let host = url.host_str().context("控制台地址缺少域名")?;
    ensure!(
        url.scheme() == "https" || host == "localhost" && url.scheme() == "http",
        "Passkey 需要 HTTPS 域名（本机 localhost 除外）"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && matches!(url.path(), "" | "/"),
        "Passkey 地址不得含路径、认证信息或查询"
    );
    ensure!(
        matches!(url.host(), Some(url::Host::Domain(_))),
        "Passkey 请使用稳定的域名"
    );
    let normalized = url.origin().ascii_serialization();
    Ok((
        WebauthnBuilder::new(host, &url)?
            .rp_name("Chain Panel")
            .build()?,
        normalized,
    ))
}
pub enum Challenge {
    Register {
        state: PasskeyRegistration,
        session: String,
        origin: String,
        name: String,
        expires: u64,
    },
    Login {
        state: PasskeyAuthentication,
        origin: String,
        expires: u64,
    },
}
impl Challenge {
    pub fn expires(&self) -> u64 {
        match self {
            Self::Register { expires, .. } | Self::Login { expires, .. } => *expires,
        }
    }
    fn is_register(&self) -> bool {
        matches!(self, Self::Register { .. })
    }
}
#[derive(Default)]
pub struct AuthState {
    pub challenges: Mutex<HashMap<String, Challenge>>,
    pub enroll: Mutex<HashMap<String, (String, u64)>>,
    pub login_notices: Mutex<Vec<(Option<String>, String, u64)>>,
    failures: Mutex<HashMap<String, Vec<u64>>>,
    reauth_failures: Mutex<HashMap<String, Vec<u64>>>,
}
impl AuthState {
    fn failure_buckets(&self, bucket: &str) -> &Mutex<HashMap<String, Vec<u64>>> {
        if bucket.starts_with("reauth:") { &self.reauth_failures } else { &self.failures }
    }
    pub fn check_rate_limit(&self, bucket: &str) -> Result<()> {
        let at = now();
        let mut map = self.failure_buckets(bucket).lock().unwrap();
        if let Some(recent) = map.get_mut(bucket) {
            recent.retain(|t| at.saturating_sub(*t) < 60);
            if recent.len() >= 30 {
                return Err(anyhow::anyhow!("验证尝试过于频繁，请一分钟后重试").context(axum::http::StatusCode::TOO_MANY_REQUESTS));
            }
        }
        Ok(())
    }
    pub fn record_failure(&self, bucket: &str) {
        let at = now();
        let mut map = self.failure_buckets(bucket).lock().unwrap();
        if map.len() >= 4096 && !map.contains_key(bucket) {
            map.retain(|_, list| {
                list.retain(|t| at.saturating_sub(*t) < 60);
                !list.is_empty()
            });
            if map.len() >= 4096
                && let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, list)| (list.len(), list.last().copied()))
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.entry(bucket.into()).or_default().push(at);
    }
    pub fn rate_limit(&self, bucket: &str) -> Result<()> {
        self.check_rate_limit(bucket)?;
        self.record_failure(bucket);
        Ok(())
    }
    pub fn insert(&self, id: String, challenge: Challenge) -> Result<()> {
        let at = now();
        let mut pending = self.challenges.lock().unwrap();
        pending.retain(|_, v| v.expires() > at);
        let is_reg = challenge.is_register();
        let count = pending.values().filter(|v| v.is_register() == is_reg).count();
        if is_reg && count >= 32 {
            return Err(anyhow::anyhow!("验证请求过多，请稍后重试").context(axum::http::StatusCode::TOO_MANY_REQUESTS));
        }
        if !is_reg && count >= 100 {
            let oldest = pending.iter().filter(|(_, c)| !c.is_register())
                .min_by_key(|(_, c)| c.expires()).unwrap().0.clone();
            pending.remove(&oldest);
        }
        pending.insert(id, challenge);
        Ok(())
    }
    pub fn take(&self, id: &str) -> Result<Challenge> {
        let c = self
            .challenges
            .lock()
            .unwrap()
            .remove(id)
            .context("验证已使用或不存在，请重新开始")?;
        ensure!(c.expires() > now(), "验证已过期，请重新开始");
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn member_roles_default_deny_and_cannot_use_admin_tunnels() {
        let id = uuid::Uuid::new_v4();
        for role in [Role::Ops, Role::Finance, Role::Viewer] {
            assert!(role.allows("GET", "/api/state"));
            assert!(role.allows("POST", "/api/logout"));
            for (method, path) in [
                ("GET", "/api/new-sensitive-feature".into()),
                ("GET", "/api/security/members".into()),
                ("GET", "/api/federation/document".into()),
                ("POST", "/api/security/token".into()),
                ("POST", "/api/federation/ticket".into()),
                ("POST", format!("/api/fleet/{id}/forward")),
                ("POST", format!("/api/fleet/{id}/login")),
                ("POST", "/api/lines/operate".into()),
                ("POST", "/api/lines".into()),
                ("GET", "/api/%73tate".into()),
                ("GET", "/api/../state".into()),
            ] { assert!(!role.allows(method, &path), "{role:?} {method} {path}"); }
        }
        assert!(Role::Ops.allows("POST", "/api/publish"));
        assert!(Role::Ops.allows("POST", "/api/federation/task"));
        assert!(!Role::Ops.allows("POST", "/api/rentals/renew"));
        assert!(Role::Finance.allows("POST", &format!("/api/rentals/orders/{id}/confirm")));
        assert!(Role::Finance.allows("POST", "/api/rentals/adjustments"));
        assert!(Role::Finance.allows("GET", "/api/customer-plans"));
        for path in [format!("/api/customer-plans/{id}/query-link"), format!("/api/customer-plans/{id}/members/{id}/query-link")] {
            assert!(Role::Finance.allows("POST", &path));
            assert!(!Role::Ops.allows("POST", &path));
            assert!(!Role::Viewer.allows("POST", &path));
        }
        assert!(!Role::Finance.allows("POST", "/api/publish"));
        assert!(!Role::Viewer.allows("POST", "/api/monitoring"));
    }

    #[test]
    fn member_revocation_and_removal_invalidate_existing_sessions() {
        let actor = Actor { id: "member".into(), name: "财务".into(), role: Role::Finance };
        let session = Session { actor: actor.clone(), expires: 1000, delegated_by: None };
        let mut members = vec![crate::model::OperatorMember { id: actor.id.clone(), name: actor.name.clone(), role: actor.role,
            token_hash: digest("fixture-token"), created_at: 1, revoked_at: 0 }];
        assert_eq!(session.actor(&members, "", 100), Some(actor));
        assert!(session.actor(&members, "", 1000).is_none());
        members[0].revoked_at = 100;
        assert!(session.actor(&members, "", 100).is_none());
        assert!(session.actor(&[], "", 100).is_none());
        let admin = Session { actor: Actor::admin(), expires: 1000, delegated_by: None };
        assert_eq!(admin.actor(&members, "", 100), Some(Actor::admin()));
    }

    #[test]
    fn client_addresses_are_only_visible_to_admin_and_ops() {
        use serde_json::json;
        let traffic = json!({"connections":4,"client_ip_count":1,"exempt_client_ip_count":1,"client_ips":[{"ip":"203.0.113.78","connections":4,"last_seen":10,"exempt":true}]});
        let raw = json!({"nodes":[{"report":{"traffic":{"line":traffic}}}],"lines":[{"traffic":traffic}]});
        for role in [Role::Admin, Role::Ops, Role::Finance, Role::Viewer] {
            let view = state_for(raw.clone(), &Actor { role, ..Actor::admin() });
            for row in [&view["nodes"][0]["report"]["traffic"]["line"], &view["lines"][0]["traffic"]] {
                assert_eq!(row["connections"], 4);
                assert_eq!(row["client_ip_count"], 1);
                assert_eq!(row.get("client_ips").is_some(), matches!(role, Role::Admin | Role::Ops));
                assert_eq!(row.get("exempt_client_ip_count").is_some(), matches!(role, Role::Admin | Role::Ops));
            }
            assert_eq!(view.to_string().contains("203.0.113.78"), matches!(role, Role::Admin | Role::Ops));
        }
    }

    #[test]
    fn finance_state_excludes_credentials_and_other_members_cannot_read_billing() {
        use serde_json::json;
        let raw = json!({"nodes":[{"id":"node","host":"192.0.2.1","target":"secret-marker","report":{
            "error":"连接超时 vless://secret-marker@192.0.2.1:443","running":true,"traffic":{},"system":{"private_key":"secret-marker","cpu_percent":10}}}],
            "lines":[{"id":"line","name":"线路","hops":[{"node_id":"node","port":443,"uuid":"secret-marker"}],
                "share":"secret-marker","access":{"protocol":"vless","password":"secret-marker","tls":{"key":"secret-marker"}},
                "chain":["secret-marker"],"rental":{"customer_id":"customer","prices":{"monthly":2000},"query_token_hash":"secret-marker"},
                "customer_plan_id":"plan","plan_eligible":false}],
            "customers":[{"id":"customer","name":"客户","contact":"private-contact"}],"payments":[{"amount_fen":2000}],
            "externals":[{"url":"secret-marker"}],"subscriptions":[{"token":"secret-marker"}],"legacy_configs":[{"config":"secret-marker"}],
            "alerts":[{"id":"node-1","level":"error","message":"启动失败 password=secret-marker"}],
            "security":{"totp_secret":"secret-marker"},"jobs":[{"id":"job","state":"failed","events":[{"at":1,"message":"下发失败 token=secret-marker"}]}],
            "checks":{"line":{"ok":false,"checked_at":1,"detail":"探测失败 vless://secret-marker@192.0.2.1:443"}},"unknown_future_secret":"secret-marker","customer_query_tokens":{"plan":"secret-marker"},"customer_plans":[{"id":"plan"}]});
        for role in [Role::Ops, Role::Finance, Role::Viewer] {
            let actor = Actor { id: "member".into(), name: "成员".into(), role };
            let view = state_for(raw.clone(), &actor);
            assert!(!view.to_string().contains("secret-marker"), "{role:?}");
            assert_eq!(view["viewer"]["role"], json!(role));
            if role == Role::Ops {
                assert!(view["nodes"][0]["report"]["error"].as_str().unwrap().contains("连接超时"));
                assert!(view["checks"]["line"]["detail"].as_str().unwrap().contains("探测失败"));
                assert!(view["jobs"][0]["events"][0]["message"].as_str().unwrap().contains("下发失败"));
                assert!(view["alerts"][0]["message"].as_str().unwrap().contains("启动失败"));
            } else {
                assert_eq!(view["checks"], json!({}));
                assert_eq!(view["jobs"][0]["events"], json!([]));
                assert_eq!(view["alerts"], json!([]));
            }
            if role == Role::Finance {
                assert_eq!(view["customers"][0]["contact"], "private-contact");
                assert_eq!(view["payments"][0]["amount_fen"], 2000);
                assert_eq!(view["lines"][0]["customer_plan_id"], "plan");
                assert_eq!(view["lines"][0]["plan_eligible"], false);
            } else {
                assert_eq!(view["customers"], json!([]));
                assert_eq!(view["payments"], json!([]));
                assert_eq!(view["customer_plans"], json!([]));
                assert!(view["lines"][0]["rental"].is_null());
            }
        }
        assert!(state_for(raw, &Actor::admin()).to_string().contains("secret-marker"), "管理员保留原视图");
        let doc: crate::model::Document = serde_json::from_value(json!({"nodes":[],"externals":[],"lines":[],"applied_lines":[],"applied_nodes":[],"applied_externals":[],"checks":{},"jobs":[]})).unwrap();
        assert!(doc.operator_members.is_empty());
        assert!(doc.operator_audit.is_empty());
    }

    #[test]
    fn totp_and_recovery_codes_cannot_be_replayed() {
        let (secret, _) = new_totp().unwrap();
        let code = totp(&secret).unwrap().generate_current().unwrap();
        let mut s = Security {
            totp_secret: secret,
            recovery_hashes: vec![digest("one-use")],
            ..Default::default()
        };
        second_factor(&mut s, &code).unwrap();
        assert!(second_factor(&mut s, &code).is_err());
        second_factor(&mut s, "one-use").unwrap();
        assert!(second_factor(&mut s, "one-use").is_err());
    }
    #[test]
    fn passkeys_require_stable_secure_origins() {
        assert!(engine("https://panel.example.com").is_ok());
        assert!(engine("http://panel.example.com").is_err());
        assert!(engine("https://192.0.2.1").is_err());
        assert!(engine("https://panel.example.com/path").is_err());
    }
}
