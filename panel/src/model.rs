use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use x25519_dalek::{PublicKey, StaticSecret};

pub fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}
pub fn log_level() -> String {
    let level = std::env::var("CHAIN_XRAY_LOG_LEVEL").unwrap_or_else(|_| "warning".into());
    if matches!(
        level.as_str(),
        "none" | "error" | "warning" | "info" | "debug"
    ) {
        level
    } else {
        "warning".into()
    }
}
pub fn secret() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Reality {
    pub target: String,
    pub server_name: String,
    pub private_key: String,
    pub public_key: String,
    pub short_id: String,
}
impl Reality {
    pub fn new(target: String, server_name: String) -> Self {
        let private = StaticSecret::random_from_rng(rand::rngs::OsRng);
        Self {
            target,
            server_name,
            private_key: URL_SAFE_NO_PAD.encode(private.to_bytes()),
            public_key: URL_SAFE_NO_PAD.encode(PublicKey::from(&private).as_bytes()),
            short_id: secret()[..16].into(),
        }
    }
    pub fn public_key(private: &str) -> anyhow::Result<String> {
        let bytes: [u8; 32] = URL_SAFE_NO_PAD
            .decode(private)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("X25519 私钥长度无效"))?;
        Ok(URL_SAFE_NO_PAD.encode(PublicKey::from(&StaticSecret::from(bytes)).as_bytes()))
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub name: String,
    pub host: String,
    pub reality: Reality,
    pub token_hash: String,
    #[serde(default)]
    pub seen: u64,
    #[serde(default)]
    pub report: Report,
    #[serde(default)]
    pub desired: Option<Desired>,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Report {
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub applied: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub traffic: BTreeMap<String, Traffic>,
    #[serde(default)]
    pub system: Value,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Desired {
    pub revision: String,
    pub config: Value,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct External {
    pub id: String,
    pub name: String,
    pub url: String,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ExitStrategy {
    #[default]
    Failover,
    UrlTest,
}

pub fn default_exit_check_url() -> String {
    "https://cp.cloudflare.com/generate_204".into()
}
pub fn default_exit_interval() -> u32 {
    180
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct ExitGroup {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub strategy: ExitStrategy,
    pub external_ids: Vec<String>,
    #[serde(default = "default_exit_check_url")]
    pub check_url: String,
    #[serde(default = "default_exit_interval")]
    pub interval_secs: u32,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Vless,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    #[default]
    Vless,
    Http,
    Socks,
    Shadowsocks,
    Trojan,
    Vmess,
    Hysteria2,
    Tuic,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
pub struct Tls {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cert_domain: String,
    #[serde(default)]
    pub cert: String,
    #[serde(default)]
    pub key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub challenge: String,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
pub struct Access {
    #[serde(default)]
    pub transport: Transport,
    #[serde(default)]
    pub reality: Option<RealityTarget>,
    #[serde(default)]
    pub shared_port: bool,
    #[serde(default)]
    pub fallback: String,
    #[serde(default)]
    pub host: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub publish_host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_port: Option<u16>,
    #[serde(default)]
    pub protocol: Protocol,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub tls: Tls,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct Transport {
    #[serde(default = "default_network")]
    pub network: String,
    #[serde(default = "default_path")]
    pub path: String,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_mode")]
    pub mode: String,
}
impl Default for Transport {
    fn default() -> Self {
        Self {
            network: default_network(),
            path: default_path(),
            host: String::new(),
            mode: default_mode(),
        }
    }
}
fn default_path() -> String {
    "/".into()
}
fn default_mode() -> String {
    "auto".into()
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct RealityTarget {
    pub target: String,
    pub server_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<RealityCredentials>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_fallback_upload: Option<RealityFallbackLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_fallback_download: Option<RealityFallbackLimit>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct RealityCredentials {
    pub private_key: String,
    pub public_key: String,
    pub short_id: String,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct RealityFallbackLimit {
    pub after_bytes: u64,
    pub bytes_per_sec: u64,
    pub burst_bytes_per_sec: u64,
}
impl Access {
    pub fn tls_websocket_capable(&self) -> bool {
        matches!(self.protocol, Protocol::Vless | Protocol::Trojan | Protocol::Vmess)
            && matches!(self.tls.mode.as_str(), "auto" | "manual")
    }

    pub fn shared_port_capable(&self) -> bool {
        self.protocol == Protocol::Vless || self.tls_websocket_capable()
    }

    pub fn reality_credentials<'a>(&'a self, node: &'a Node) -> (&'a str, &'a str, &'a str) {
        match self.reality.as_ref().and_then(|r| r.credentials.as_ref()) {
            Some(keys) => (&keys.private_key, &keys.public_key, &keys.short_id),
            None => (
                &node.reality.private_key,
                &node.reality.public_key,
                &node.reality.short_id,
            ),
        }
    }

    pub fn server_name<'a>(&'a self, node: &'a Node) -> &'a str {
        if matches!(self.tls.mode.as_str(), "auto" | "manual") {
            if self.tls.domain.is_empty() {
                &node.host
            } else {
                &self.tls.domain
            }
        } else {
            self.reality
                .as_ref()
                .map(|r| r.server_name.as_str())
                .unwrap_or(&node.reality.server_name)
        }
    }
}

#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum QuotaCycle {
    #[default]
    Monthly,
    OneTime,
}

impl QuotaCycle {
    fn is_monthly(&self) -> bool { *self == Self::Monthly }
}

fn is_zero_u64(value: &u64) -> bool { *value == 0 }
fn is_zero_u32(value: &u32) -> bool { *value == 0 }
fn is_zero(value: &usize) -> bool { *value == 0 }

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
pub struct Limits {
    #[serde(default)]
    pub upload_mbps: Option<f64>,
    #[serde(default)]
    pub download_mbps: Option<f64>,
    #[serde(default)]
    pub monthly_gib: Option<f64>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub quota_reset_at: u64,
    #[serde(default, skip_serializing_if = "QuotaCycle::is_monthly")]
    pub quota_cycle: QuotaCycle,
}

// Older forms omit the cycle on rate edits. Only an explicit choice switches it.
#[derive(Deserialize)]
pub struct LimitsInput {
    quota_cycle: Option<QuotaCycle>,
    #[serde(flatten)]
    values: Limits,
}

impl LimitsInput {
    pub fn apply_to(&self, previous: &Limits) -> Limits {
        let mut next = self.values.clone();
        next.quota_cycle = self.quota_cycle.unwrap_or(previous.quota_cycle);
        if next.quota_reset_at == 0 {
            if next.quota_cycle == previous.quota_cycle {
                next.quota_reset_at = previous.quota_reset_at;
            } else if next.quota_cycle == QuotaCycle::OneTime {
                next.quota_reset_at = now().max(previous.quota_reset_at.saturating_add(1));
            }
        }
        next
    }
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct ClientIp {
    pub ip: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exempt: bool,
    pub last_seen: u64,
    #[serde(default)]
    pub connections: u64,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
pub struct Traffic {
    #[serde(default)]
    pub charged: Option<u64>,
    #[serde(default)]
    pub cycle_start: u64,
    #[serde(default)]
    pub cycle_end: u64,
    pub epoch: String,
    pub month: String,
    pub upload: u64,
    pub download: u64,
    pub total_upload: u64,
    pub total_download: u64,
    pub upload_bps: f64,
    pub download_bps: f64,
    pub connections: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub client_ips: Vec<ClientIp>,
    #[serde(default)]
    pub client_ip_count: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub exempt_client_ip_count: usize,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub last_active_at: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub activated_nonce: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub activated_at: u64,
    pub sampled_at: u64,
    pub blocked: bool,
    #[serde(default)]
    pub days: BTreeMap<String, [u64; 2]>,
}

impl Traffic {
    pub fn used(&self) -> u64 { self.charged.unwrap_or_else(|| self.upload.saturating_add(self.download)) }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct Hop {
    pub node_id: String,
    pub port: u16,
    pub uuid: String,
}

#[derive(Deserialize)]
struct LineWire {
    id: String,
    name: String,
    #[serde(default)]
    kind: Kind,
    hops: Vec<Hop>,
    #[serde(default)]
    external_id: Option<String>,
    #[serde(default)]
    chain: Vec<String>,
    #[serde(default = "yes")]
    enabled: bool,
    #[serde(default)]
    access: Access,
    #[serde(default)]
    limits: Limits,
}

impl From<LineWire> for Line {
    fn from(raw: LineWire) -> Self {
        let chain = if raw.chain.is_empty() {
            raw.external_id
                .filter(|id| !id.is_empty())
                .into_iter()
                .map(|id| format!("external:{id}"))
                .collect()
        } else {
            raw.chain
        };
        Self {
            id: raw.id,
            name: raw.name,
            kind: raw.kind,
            hops: raw.hops,
            chain,
            enabled: raw.enabled,
            access: raw.access,
            limits: raw.limits,
        }
    }
}

fn deserialize_lines<'de, D>(deserializer: D) -> std::result::Result<Vec<Line>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let items: Vec<Value> = Deserialize::deserialize(deserializer)?;
    items
        .into_iter()
        .filter(|v| {
            v.get("kind")
                .and_then(Value::as_str)
                .is_none_or(|k| k == "vless")
        })
        .map(|v| serde_json::from_value(v).map_err(serde::de::Error::custom))
        .collect()
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
#[serde(from = "LineWire")]
pub struct Line {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    pub hops: Vec<Hop>,
    #[serde(default)]
    pub chain: Vec<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub access: Access,
    #[serde(default)]
    pub limits: Limits,
}

impl Line {
    pub fn proxy_chain(&self) -> &[String] {
        &self.chain
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct StoredPasskey {
    pub id: String,
    pub name: String,
    pub created: u64,
    pub credential: webauthn_rs::prelude::Passkey,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Security {
    #[serde(default)]
    pub totp_secret: String,
    #[serde(default)]
    pub totp_step: u64,
    #[serde(default)]
    pub recovery_hashes: Vec<String>,
    #[serde(default)]
    pub origin: String,
    #[serde(default)]
    pub passkeys: Vec<StoredPasskey>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OperatorMember {
    pub id: String,
    pub name: String,
    pub role: crate::security::Role,
    pub token_hash: String,
    pub created_at: u64,
    #[serde(default)]
    pub revoked_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OperatorAudit {
    pub id: String,
    pub at: u64,
    pub actor: crate::security::Actor,
    pub method: String,
    pub path: String,
    pub target: Option<String>,
    pub response_status: Option<u16>,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
pub struct SubscriptionPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_devices: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_ua: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_ua: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct SubscriptionClient {
    pub key: String,
    pub ip: String,
    pub user_agent: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub device: String,
    pub first_seen: u64,
    pub last_seen: u64,
    pub pulls: u64,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct SubscriptionRejection {
    pub at: u64,
    pub ip: String,
    pub user_agent: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub device: String,
    pub reason: String,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
pub struct Subscription {
    pub id: String,
    pub name: String,
    pub token_hash: String,
    #[serde(default)]
    pub line_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_routing_profile_id")]
    pub routing_profile_id: Option<String>,
    pub created: u64,
    #[serde(default)]
    pub policy: SubscriptionPolicy,
    #[serde(default)]
    pub clients: Vec<SubscriptionClient>,
    #[serde(default)]
    pub rejected: Vec<SubscriptionRejection>,
}
pub fn normalize_routing_profile_id(id: String) -> Option<String> {
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_owned())
}
fn deserialize_routing_profile_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(d)?.and_then(normalize_routing_profile_id))
}

#[cfg(test)]
#[test]
fn subscription_deserializes_missing_members_and_blank_profile() {
    let mut value = serde_json::json!({"id":"s","name":"sub","token_hash":"hash","created":1});
    for profile in [Value::Null, serde_json::json!(" \t ")] {
        value["routing_profile_id"] = profile;
        let s: Subscription = serde_json::from_value(value.clone()).unwrap();
        assert!(s.line_ids.is_empty() && s.external_ids.is_empty() && s.routing_profile_id.is_none());
        let stored = serde_json::to_value(s).unwrap();
        assert_eq!(stored["line_ids"], serde_json::json!([]));
        assert!(stored.get("external_ids").is_none() && stored.get("routing_profile_id").is_none());
    }
}

fn default_network() -> String {
    "tcp".into()
}
fn yes() -> bool {
    true
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Event {
    pub at: u64,
    pub message: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Job {
    #[serde(default)]
    pub actor: Option<crate::security::Actor>,
    #[serde(default)]
    pub legacy_configs: Vec<LegacyConfig>,
    pub id: String,
    pub state: String,
    pub started: u64,
    pub events: Vec<Event>,
    pub before: BTreeMap<String, Option<Desired>>,
    pub target: BTreeMap<String, Desired>,
    pub order: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_lines")]
    pub lines: Vec<Line>,
    pub nodes: Vec<Node>,
    pub externals: Vec<External>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exit_groups: Vec<ExitGroup>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PendingImport {
    pub id: String,
    pub name: String,
    pub reason: String,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct LegacyConfig {
    pub id: String,
    pub node_id: String,
    pub name: String,
    pub config: Value,
    #[serde(default)]
    pub asset_dir: String,
    #[serde(default)]
    pub source_inbounds: Vec<Value>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum AutomationScope {
    #[serde(rename = "state:read")]
    StateRead,
    #[serde(rename = "lines:write")]
    LinesWrite,
    #[serde(rename = "subscriptions:write")]
    SubscriptionsWrite,
    #[serde(rename = "rentals:write")]
    RentalsWrite,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct AutomationToken {
    pub id: String,
    pub name: String,
    pub token_hash: String,
    pub scopes: Vec<AutomationScope>,
    #[serde(default)]
    pub expires_at: u64,
    pub created_at: u64,
    #[serde(default)]
    pub revoked_at: u64,
    #[serde(default)]
    pub last_used_at: u64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Document {
    #[serde(default)]
    pub operator_members: Vec<OperatorMember>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automation_tokens: Vec<AutomationToken>,
    #[serde(default)]
    pub operator_audit: Vec<OperatorAudit>,
    #[serde(default)]
    pub resources: crate::resources::State,
    #[serde(default)]
    pub rule_sources: Vec<crate::rules::Source>,
    #[serde(default)]
    pub access_policies: BTreeMap<String, crate::rules::Policy>,
    #[serde(default)]
    pub legacy_configs: Vec<LegacyConfig>,
    #[serde(default)]
    pub applied_legacy_configs: Vec<LegacyConfig>,
    #[serde(default)]
    pub monitoring: crate::management::Monitoring,
    #[serde(default)]
    pub fleet: crate::management::Fleet,
    #[serde(default)]
    pub pending_imports: Vec<PendingImport>,
    #[serde(default)]
    pub customers: Vec<Customer>,
    #[serde(default)]
    pub customer_plans: Vec<crate::plans::Plan>,
    #[serde(default)]
    pub customer_ledgers: BTreeMap<String, crate::resources::Ledger>,
    #[serde(default)]
    pub customer_query_tokens: BTreeMap<String, String>,
    #[serde(default)]
    pub rentals: BTreeMap<String, Rental>,
    #[serde(default)]
    pub payments: Vec<Payment>,
    #[serde(default)]
    pub rental_orders: Vec<RentalOrder>,
    #[serde(default)]
    pub payment_adjustments: Vec<PaymentAdjustment>,
    #[serde(default)]
    pub renewal_contact: String,
    pub nodes: Vec<Node>,
    pub externals: Vec<External>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exit_groups: Vec<ExitGroup>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub applied_exit_groups: Vec<ExitGroup>,
    #[serde(default, deserialize_with = "deserialize_lines")]
    pub lines: Vec<Line>,
    #[serde(default, deserialize_with = "deserialize_lines")]
    pub applied_lines: Vec<Line>,
    pub applied_nodes: Vec<Node>,
    pub applied_externals: Vec<External>,
    pub checks: BTreeMap<String, Value>,
    pub jobs: Vec<Job>,
    #[serde(default)]
    pub security: Security,
    #[serde(default)]
    pub subscriptions: Vec<Subscription>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Customer {
    pub id: String,
    pub name: String,
    pub contact: String,
    pub notes: String,
}

#[derive(Clone, Default, Serialize, Deserialize, Debug, PartialEq)]
pub struct Prices {
    pub monthly: Option<u64>,
    pub quarterly: Option<u64>,
    pub yearly: Option<u64>,
}
impl Prices {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            [self.monthly, self.quarterly, self.yearly]
                .into_iter()
                .flatten()
                .all(|v| v <= crate::rental::MAX_PRICE),
            "报价超出有效金额范围"
        );
        Ok(())
    }
}

#[derive(Clone, Default, Serialize, Deserialize, Debug)]
pub struct Rental {
    pub customer_id: String,
    pub prices: Prices,
    pub started_at: u64,
    pub expires_at: u64,
    pub paid_months: u32,
    pub query_token_hash: String,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub pending_days: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub pending_months: u32,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub activation_nonce: u64,
}
impl Rental {
    pub fn policy(&self) -> LeasePolicy {
        LeasePolicy {
            cycle_anchor: self.started_at,
            expires_at: self.expires_at,
            pending_days: self.pending_days,
            pending_months: self.pending_months,
            activation_nonce: self.activation_nonce,
        }
    }
    pub fn awaiting_first_use(&self) -> bool {
        self.started_at == 0 && self.activation_nonce > 0 && (self.pending_days > 0 || self.pending_months > 0)
    }
}

#[derive(Clone, Default, Serialize, Deserialize, Debug, PartialEq)]
pub struct LeasePolicy {
    pub cycle_anchor: u64,
    pub expires_at: u64,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub pending_days: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub pending_months: u32,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub activation_nonce: u64,
}
impl LeasePolicy {
    pub fn awaiting_first_use(&self) -> bool {
        self.cycle_anchor == 0 && self.activation_nonce > 0 && (self.pending_days > 0 || self.pending_months > 0)
    }
    pub fn try_resolved(&self, activated_nonce: u64, activated_at: u64) -> anyhow::Result<Self> {
        if self.awaiting_first_use() && activated_nonce == self.activation_nonce && activated_at > 0 {
            let expires_at = if self.pending_days > 0 {
                activated_at
                    .checked_add(u64::from(self.pending_days).saturating_mul(86400))
                    .ok_or_else(|| anyhow::anyhow!("激活租期超出有效日期范围"))?
            } else {
                crate::rental::add_months(activated_at, self.pending_months)?
            };
            Ok(Self {
                cycle_anchor: activated_at,
                expires_at,
                pending_days: 0,
                pending_months: 0,
                activation_nonce: self.activation_nonce,
            })
        } else {
            Ok(self.clone())
        }
    }
    pub fn resolved(&self, activated_nonce: u64, activated_at: u64) -> Self {
        self.try_resolved(activated_nonce, activated_at)
            .unwrap_or_else(|_| self.clone())
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Payment {
    pub id: String,
    pub request_id: String,
    pub request_hash: String,
    pub line_id: String,
    pub customer_id: String,
    pub line_name: String,
    pub customer_name: String,
    pub term: String,
    pub months: u32,
    pub amount_fen: u64,
    pub created: u64,
    pub previous_expires_at: u64,
    pub expires_at: u64,
    pub note: String,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct RentalOrderItem {
    pub line_id: String,
    pub customer_id: String,
    pub line_name: String,
    pub customer_name: String,
    pub quoted_fen: u64,
    pub amount_fen: u64,
    pub started_at: u64,
    pub expires_at: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub activation_nonce: u64,
}

fn is_false_bool(value: &bool) -> bool { !*value }

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct RentalOrder {
    pub id: String,
    pub request_id: String,
    pub request_hash: String,
    pub created: u64,
    pub confirmed_at: u64,
    pub cancelled_at: u64,
    pub term: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_days: Option<u32>,
    #[serde(default, skip_serializing_if = "is_false_bool")]
    pub activate_on_first_use: bool,
    pub amounts: BTreeMap<String, u64>,
    pub note: String,
    pub items: Vec<RentalOrderItem>,
    #[serde(default)]
    pub created_by: Option<crate::security::Actor>,
    #[serde(default)]
    pub confirmed_by: Option<crate::security::Actor>,
    #[serde(default)]
    pub cancelled_by: Option<crate::security::Actor>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct PaymentAdjustment {
    pub id: String,
    pub payment_id: String,
    pub request_id: String,
    pub request_hash: String,
    pub kind: String,
    pub delta_fen: i64,
    pub created: u64,
    pub note: String,
    pub disable_line: bool,
    #[serde(default)]
    pub affected_line_ids: Vec<String>,
    #[serde(default)]
    pub operator: Option<crate::security::Actor>,
}
impl Document {
    pub fn applied_view(&self) -> Self {
        Self {
            nodes: self.applied_nodes.clone(),
            lines: self.applied_lines.clone(),
            externals: self.applied_externals.clone(),
            exit_groups: self.applied_exit_groups.clone(),
            legacy_configs: self.applied_legacy_configs.clone(),
            resources: crate::resources::State {
                resources: self.resources.resources.clone(),
                ..Default::default()
            },
            customer_plans: self.customer_plans.clone(),
            rentals: self.rentals.clone(),
            access_policies: self.access_policies.clone(),
            rule_sources: self.rule_sources.clone(),
            ..Default::default()
        }
    }

    pub fn busy(&self) -> bool {
        self.jobs
            .iter()
            .any(|j| matches!(j.state.as_str(), "publishing" | "rolling_back"))
    }
}
