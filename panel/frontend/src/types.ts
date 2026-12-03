export interface ClientIp {
  ip: string;
  exempt?: boolean;
  last_seen: number;
  connections: number;
}
export interface Traffic {
  charged?: number | null;
  upload: number;
  download: number;
  upload_bps: number;
  download_bps: number;
  connections: number;
  client_ips?: ClientIp[];
  client_ip_count?: number;
  exempt_client_ip_count?: number;
  last_active_at?: number;
  sampled_at: number;
  blocked: boolean;
  days: Record<string, [number, number]>;
}
export interface CountryTag {
  code: string | null;
  name: string;
  flag: string;
  source: "manual" | "geoip" | "name" | "unknown";
}
export interface NodeInfo {
  country?: CountryTag;
  id: string;
  name: string;
  host: string;
  target: string;
  server_name: string;
  seen: number;
  online: boolean;
  desired_revision?: string | null;
  report: {
    running: boolean;
    applied: boolean;
    error: string;
    revision: string;
    traffic: Record<string, Traffic>;
    system: {
      memory_total?: number;
      memory_used?: number;
      network_rx?: number;
      network_tx?: number;
      sampled_at?: number;
      cpu_percent?: number | null;
      disk_total?: number;
      disk_used?: number;
      network_rx_bps?: number | null;
      network_tx_bps?: number | null;
      dns_cloudflare_ready?: boolean;
    } | null;
  };
}
export interface External {
  country?: CountryTag;
  id: string;
  name: string;
  url: string;
}
export type ExitStrategy = "failover" | "url_test";
export interface ExitGroup {
  id: string;
  name: string;
  strategy: ExitStrategy;
  external_ids: string[];
  check_url: string;
  interval_secs: number;
}
export interface Hop {
  node_id: string;
  port: number;
  uuid?: string;
}
export type Protocol = "vless" | "http" | "socks" | "shadowsocks" | "trojan" | "vmess" | "hysteria2" | "tuic";
export interface TLS {
  mode: string;
  domain: string;
  cert_domain?: string;
  cert: string;
  key: string;
  challenge?: string;
}
export type RealityFallbackLimit = { afterBytes: number; bytesPerSec: number; burstBytesPerSec: number };

export interface Access {
  transport: { network: "tcp" | "xhttp" | "ws"; path: string; host: string; mode: string };
  reality: { target: string; server_name: string; credentials?: { private_key: string; public_key: string; short_id: string }; limit_fallback_upload?: RealityFallbackLimit; limit_fallback_download?: RealityFallbackLimit } | null;
  shared_port: boolean;
  fallback: string;
  host: string;
  publish_host?: string;
  publish_port?: number | null;
  protocol: Protocol;
  username: string;
  password: string;
  method: string;
  tls: TLS;
}
export interface Limits {
  quota_cycle?: "monthly" | "one_time";
  quota_reset_at?: number;
  upload_mbps: number | null;
  download_mbps: number | null;
  monthly_gib: number | null;
}
export type Term = "monthly" | "quarterly" | "yearly";
export type Prices = Record<Term, number | null>;
export type RentalStatus = "draft" | "not_started" | "awaiting_first_use" | "disabled" | "expired" | "quota_exhausted" | "offline" | "active";
export type SyncStatus = "unpublished" | "pending" | "error" | "synced";
export interface Customer {
  id: string;
  name: string;
  contact: string;
  notes: string;
}
export interface Rental {
  customer_id: string;
  prices: Prices;
  started_at: number;
  expires_at: number;
  next_reset_at: number;
  query_link_exists: boolean;
  permanent: boolean;
  awaiting_first_use?: boolean;
  pending_days?: number;
  pending_months?: number;
}
export interface Payment {
  id: string;
  request_id: string;
  line_id: string;
  customer_id: string;
  line_name: string;
  customer_name: string;
  term: string;
  months: number;
  amount_fen: number;
  created: number;
  previous_expires_at: number;
  expires_at: number;
  note: string;
}
export interface Operator {
  id: string;
  name: string;
  role: "admin" | "ops" | "finance" | "viewer";
}
export type AutomationScope = "state:read" | "lines:write" | "subscriptions:write" | "rentals:write";
export interface AutomationToken {
  id: string;
  name: string;
  scopes: AutomationScope[];
  expires_at: number;
  created_at: number;
  revoked_at: number;
  last_used_at: number;
}
export interface SecurityAudit {
  sessions: { id: string; name: string; role: Operator["role"]; expires_at: number; current: boolean; delegated: boolean }[];
  events: { id: string; at: number; actor: Operator; method: string; path: string; target: string | null; response_status: number | null }[];
}
export interface RentalOrder {
  id: string;
  request_id: string;
  created: number;
  confirmed_at: number;
  cancelled_at: number;
  term: string;
  custom_days?: number | null;
  activate_on_first_use?: boolean;
  note: string;
  created_by?: Operator | null;
  confirmed_by?: Operator | null;
  cancelled_by?: Operator | null;
  items: { line_id: string; customer_id: string; line_name: string; customer_name: string; quoted_fen: number; amount_fen: number; started_at: number; expires_at: number }[];
}
export interface PaymentAdjustment {
  id: string;
  payment_id: string;
  request_id: string;
  kind: "refund" | "correction";
  delta_fen: number;
  created: number;
  note: string;
  disable_line: boolean;
  affected_line_ids?: string[];
  operator?: Operator | null;
}
export interface Line {
  country?: CountryTag;
  plan_eligible?: boolean;
  customer_plan_id?: string | null;
  multiplier?: number;
  id: string;
  name: string;
  kind: "vless";
  hops: Hop[];
  enabled: boolean;
  published: boolean;
  chain: string[];
  share: string | null;
  access: Access;
  limits: Limits;
  traffic: Traffic | null;
  rental: Rental | null;
  rental_status: RentalStatus;
  sync_status: SyncStatus;
}
export interface CustomerPlan {
  id: string;
  name: string;
  customer_id: string;
  monthly_gib: number;
  allocations: { node_id: string; node_name: string; granted: number; used: number; reserved: number }[];
  members: { id: string; name: string; line_ids: string[]; monthly_gib: number | null; usage: { used: number; reserved: number }; query_link_exists?: boolean }[];
  usage: { used: number; reserved: number };
  rental: Rental | null;
}
export interface Check {
  ok: boolean;
  latency_ms?: number;
  detail: string;
  checked_at: number;
  outbound?: { ok: boolean; detail: string };
}
export interface Job {
  id: string;
  state: string;
  started: number;
  events: { at: number; message: string }[];
}
export interface Security {
  totp_enabled: boolean;
  recovery_remaining: number;
  origin: string;
  passkeys: { id: string; name: string; created: number }[];
}
export interface SubscriptionPolicy {
  max_devices?: number;
  expires_at?: number;
  allowed_ua?: string[];
  blocked_ua?: string[];
}
export interface SubscriptionClient {
  key: string;
  ip: string;
  user_agent: string;
  device?: string;
  first_seen: number;
  last_seen: number;
  pulls: number;
}
export interface SubscriptionRejection {
  at: number;
  ip: string;
  user_agent: string;
  device?: string;
  reason: string;
}
export interface PanelState {
  countries_error?: string | null;
  resources?: Resource[];
  version?: string;
  agent_version?: string | null;
  agent_seen?: number | null;
  maintenance?: boolean;
  maintenance_actions?: string[];
  cores?: { xray?: string; mihomo?: string; xray_channel?: string; xray_prerelease?: boolean } | null;
  core_maintenance?: { supported: boolean; versions: Record<string, string>; recommended: Record<string, string>;
    blocked?: { core: string } | null; pending?: string | null };
  legacy_configs?: { id: string; node_id: string; name: string; enabled: boolean; published: boolean; pending_delete?: boolean; ports: (number | string)[] }[];
  pending_imports?: { id: string; name: string; reason: string }[];
  local_node_id: string | null;
  nodes: NodeInfo[];
  externals: External[];
  exit_groups?: ExitGroup[];
  lines: Line[];
  checks: Record<string, Check>;
  jobs: Job[];
  busy: boolean;
  time: number;
  subscriptions: {
    id: string;
    name: string;
    line_ids: string[];
    external_ids?: string[];
    routing_profile_id?: string | null;
    created: number;
    policy?: SubscriptionPolicy;
    active_client_count?: number;
    total_client_count?: number;
    clients?: SubscriptionClient[];
    rejected?: SubscriptionRejection[];
  }[];
  security: Security;
  alerts: { id: string; level: string; message: string }[];
  customers: Customer[];
  payments: Payment[];
  viewer?: Operator;
  rental_orders: RentalOrder[];
  payment_adjustments: PaymentAdjustment[];
  customer_plans?: CustomerPlan[];
  renewal_contact: string;
}
export interface PublicLine {
  customer_plan_id?: string | null;
  multiplier?: number;
  id: string;
  name: string;
  status: RentalStatus;
  sync_status: SyncStatus;
  traffic: Traffic | null;
  limits: Limits;
  rental: Pick<Rental, "prices" | "started_at" | "expires_at" | "next_reset_at" | "permanent" | "awaiting_first_use" | "pending_days" | "pending_months">;
}
export interface PublicLookup {
  customer_plans?: { id: string; name: string; monthly_gib: number; usage: { used: number; reserved: number }; members: { id: string; name: string; monthly_gib: number | null; usage: { used: number; reserved: number } }[] }[];
  lines: PublicLine[];
  unmatched: string[];
  renewal_contact: string;
  time: number;
}
export interface Preview {
  message: string;
  affected_lines: string[];
  affected_line_ids: string[];
  affected_legacy_configs?: string[];
  nodes: { id: string; name: string; online: boolean; ports: number[] }[];
}

export interface Resource { id:string; name:string; members:string[]; monthly_gib:number|null; mbps:number|null; reset_day:number; reset_hour:number; timezone:string; }
export interface Source { id:string; name:string; category:string; url:string; auto_apply:boolean; checked_at:number; applied_at:number; error:string; active:{count:number;excluded_count:number;excluded:string[]}|null; pending:{count:number;excluded_count:number;excluded:string[]}|null; added:number|null; removed:number|null; }
export interface AccessPolicy { restricted:boolean; sources:string[]; domains:string[]; denied_ports:number[]; udp:string; udp_ports:number[]; max_connections:number|null; max_client_ips?:number|null; exempt_client_ips?:string[]; }

export interface RoutingProfile {
  id: string;
  name: string;
  mode: "Minimal" | "Complex";
  delivery_mode: "HybridProviders" | "SingleFileInline";
  region_group_type: "url-test" | "select" | "fallback";
  base_routing: "Whitelist" | "GfwOnly";
  enabled_module_ids: string[];
  enabled_services: string[];
  custom_rules: string[];
  auto_test_group: boolean;
  sticky_claude: boolean;
  sticky_openai: boolean;
  sticky_google_ai: boolean;
  ai_cn_direct: boolean;
  ai_global_proxy: boolean;
  clash_rule_patches: boolean;
  adblock_reject: boolean;
  apple_icloud_direct: boolean;
  block_overseas_quic: boolean;
  enable_geodata_rules: boolean;
  dns_enabled: boolean;
  sniffer_enabled: boolean;
  ipv6: boolean;
  allow_lan: boolean;
}
export interface RoutingModule {
  id: string;
  name: string;
  description: string;
  stage: "stage1_intranet" | "stage2_direct_keep" | "stage3_block_patch" | "stage4_ai" | "stage5_service";
  platform: "all" | "desktop_only";
  default_enabled: boolean;
  fake_ip_filter: string[];
  local_proxies: Record<string, unknown>[];
  allow_rules: string[];
  rules: string[];
  when_disabled_allow_rules: string[];
}
export interface RoutingPreview {
  yaml: string;
  group_names: string[];
  rule_count: number;
  provider_count: number;
  warnings: string[];
  match_result: { index: number; rule: string; target: string } | null;
}
export interface RoutingSource {
  set_id: string;
  name: string;
  behavior: "classical" | "domain" | "ipcidr";
  url: string;
}
export interface RoutingSources {
  settings: { auto_sync: boolean; interval_hours: number; mirror: "github" | "jsdelivr"; custom_sources: RoutingSource[] };
  active_snapshot_id: string | null;
  last_sync_at: number;
  syncing: boolean;
  sources: (RoutingSource & { category: string; count: number; checked_at: number; updated_at: number; last_error: string | null; sha256: string | null })[];
}
