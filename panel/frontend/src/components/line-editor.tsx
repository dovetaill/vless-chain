import { useId, useState } from "react";
import { Plus, X, Sparkles, ShieldCheck } from "lucide-react";
import { Input } from "./ui/input";
import { Button } from "./ui/button";
import { Badge } from "./ui/badge";
import {
  Field,
  InfoTip,
  Modal,
  field,
  number,
  protocolNames,
  errorText,
} from "./shared";
import { api } from "../api";
import { QuotaCycleField } from "./rental-editor";
import type { Line, PanelState, Protocol, NodeInfo, External } from "../types";

type RealityCandidate = {
  name: string;
  target: string;
  server_name: string;
  detail: string;
};

function connectionHost(value: string) {
  const text = value.trim();
  if (/^https?:\/\//i.test(text)) {
    try {
      return new URL(text).hostname.replace(/^\[|\]$/g, "");
    } catch {
      return text;
    }
  }
  return text;
}

function supportsSharedPort(protocol: Protocol, tls: string) {
  return protocol === "vless" || (["trojan", "vmess"].includes(protocol) && tls !== "off");
}

function cloneName(source: string) {
  const suffix = " · 副本";
  const encoder = new TextEncoder();
  let name = "";
  for (const char of source) {
    const candidate = name + char + suffix;
    if (candidate.length > 80 || encoder.encode(candidate).length > 120) break;
    name += char;
  }
  return name + suffix;
}

export function LineEditor({
  line,
  cloneFrom,
  state,
  initialChain,
  pendingImport,
  close,
  saved,
  ensureLocalServer,
  importExternal,
  request = api,
  remoteName,
  defaultHost = location.hostname.replace(/^\[|\]$/g, ""),
}: {
  line?: Line;
  cloneFrom?: Line;
  state: PanelState;
  initialChain?: string[];
  pendingImport?: { id: string; name: string };
  close: () => void;
  ensureLocalServer: (host: string) => Promise<NodeInfo>;
  importExternal?: (done: (external?: External) => void) => void;
  saved: (lines: Line[], apply?: boolean) => Promise<void>;
  request?: typeof api;
  remoteName?: string;
  defaultHost?: string;
}) {
  const local = state.nodes.find((n) => n.id === state.local_node_id);
  const source = line ?? cloneFrom;
  const existing = state.nodes.find((n) => n.id === source?.hops[0]?.node_id);
  const schemeId = useId();
  const initialHost = source ? source.access.host || source.access.tls.domain || existing?.host || "" : defaultHost;
  const [host, setHost] = useState(initialHost);
  const [publishHost, setPublishHost] = useState(source?.access.publish_host ?? "");
  const address = connectionHost(host);
  const [chain, setChain] = useState<string[]>(
    source?.chain?.length ? source.chain : initialChain || [],
  );
  const domain =
    Boolean(address) &&
    !/[\s:/?#@]/.test(address) &&
    !/^[\d.]+$/.test(address) &&
    !address.includes(":");
  // Walk reverse references once: a dependent of the edited line cannot be its exit.
  const dependents = new Map<string, string[]>();
  for (const item of state.lines) {
    for (const hop of item.chain || []) {
      if (!hop.startsWith("line:")) continue;
      const parent = hop.slice(5);
      const list = dependents.get(parent) || [];
      list.push(item.id);
      dependents.set(parent, list);
    }
  }
  const excluded = new Set<string>();
  const pending = line ? [line.id] : [];
  while (pending.length) {
    const id = pending.pop()!;
    if (excluded.has(id)) continue;
    excluded.add(id);
    pending.push(...(dependents.get(id) || []));
  }
  const choices = [
    ...(state.exit_groups || []).map((g) => ({
      id: `exit_group:${g.id}`,
      name: `${g.name}（${g.strategy === "url_test" ? "自动测速组" : "主备落地组"}）`,
    })),
    ...state.externals.map((e) => ({ id: `external:${e.id}`, name: e.name })),
    ...state.lines
      .filter((l) => !excluded.has(l.id) && !l.customer_plan_id && l.enabled && l.published)
      .map((l) => ({ id: `line:${l.id}`, name: `${l.name}（本机代理）` })),
  ];
  const terminalLocked = Boolean(chain.length && chain[chain.length - 1]?.startsWith("exit_group:"));
  const available = choices.find((c) => !chain.includes(c.id));
  const [protocol, setProtocol] = useState<Protocol>(
    source?.access.protocol || "vless",
  );
  const [certificate, setCertificate] = useState(
    source?.access.tls.mode ||
      (cloneFrom || protocol === "vless"
        ? "off"
        : ["trojan", "hysteria2", "tuic"].includes(protocol)
          ? domain
            ? "auto"
            : "manual"
          : domain
            ? "auto"
            : "off"),
  );
  const [method, setMethod] = useState(
    source?.access.method || "2022-blake3-aes-128-gcm",
  );
  const usesUuid = ["vless", "vmess", "tuic"].includes(protocol);
  const supportsTls = [
    "vless",
    "trojan",
    "http",
    "vmess",
    "hysteria2",
    "tuic",
  ].includes(protocol);
  const tls = supportsTls ? certificate : "off";
  const showTls =
    supportsTls && (protocol !== "vless" || certificate !== "off");
  const [batch, setBatch] = useState(false);
  const [combinations, setCombinations] = useState(["tcp-reality"]);
  const [transport, setTransport] = useState(
    source?.access.transport?.network || "tcp",
  );
  const [realityTarget, setRealityTarget] = useState(
    source ? source.access.reality?.target || existing?.target || "" : "",
  );
  const [sni, setSni] = useState(
    source ? source.access.reality?.server_name || existing?.server_name || "" : "",
  );
  const [manualDomain, setManualDomain] = useState(source?.access.tls.domain || "");
  const [tlsChallenge, setTlsChallenge] = useState(source?.access.tls.challenge || "");
  const [certDomain, setCertDomain] = useState(source?.access.tls.cert_domain || "");
  const reuseSourceKey = cloneFrom?.access.tls.mode === "manual" && !cloneFrom.access.tls.key;
  const separateTlsDomain = cloneFrom && ["auto", "manual"].includes(cloneFrom.access.tls.mode)
    && cloneFrom.access.tls.domain !== initialHost;
  const tlsDomain = domain && !separateTlsDomain ? address : manualDomain.trim();
  const [port, setPort] = useState(String(line?.hops[0]?.port || ""));
  const [certOpen, setCertOpen] = useState(protocol === "vless");
  const [shared, setShared] = useState(line?.access.shared_port || false);
  const [checking, setChecking] = useState(false);
  const [check, setCheck] = useState("");
  const [recommending, setRecommending] = useState(false);
  const [candidates, setCandidates] = useState<RealityCandidate[]>([]);
  const [recommendation, setRecommendation] = useState("");
  const [buttonChanges, setButtonChanges] = useState(false);

  const usesReality =
    protocol === "vless" &&
    (batch ? combinations.some((c) => c.endsWith("reality")) : tls === "off");
  const usesTls =
    protocol === "vless" &&
    (batch ? combinations.some((c) => c.endsWith("tls")) : tls !== "off");
  const usesXhttp =
    protocol === "vless" &&
    (batch ? combinations.some((c) => c.startsWith("xhttp")) : transport === "xhttp");
  const sharedCapable = supportsSharedPort(protocol, tls);
  const usesWs = batch ? combinations.includes("ws-tls") : transport === "ws";

  const names: Record<string, string> = {
    "tcp-reality": "REALITY + Vision",
    "tcp-tls": "TLS + Vision",
    "xhttp-reality": "REALITY + XHTTP",
    "xhttp-tls": "TLS + XHTTP",
    "ws-tls": "TLS + WebSocket (CDN)",
  };
  const combination = `${transport}-${certificate === "off" ? "reality" : "tls"}`;
  const selected = batch ? combinations : [combination];
  const batchError = !batch
    ? ""
    : !combinations.length
      ? "请选择至少一种连接方案。"
      : shared &&
          (combinations.filter((c) => c.endsWith("tls")).length > 1 ||
            combinations.filter((c) => c.endsWith("reality")).length > 1)
        ? "相同 SNI 只能分流到一条线路，请选择一种传输或使用独立端口。"
        : shared && usesReality && usesTls && sni.trim() &&
            sni.trim().toLowerCase() === tlsDomain.toLowerCase()
          ? "统一 443 入口的 REALITY SNI 与 TLS 证书域名不能相同。"
        : !shared && combinations.filter((c) => c.endsWith("reality")).length > 1
          ? "两种 REALITY 方案都默认使用 443，不能同批创建。请保留一种，另一种单独创建并指定不同端口。"
          : "";

  function changeHost(value: string) {
    setHost(value);
    const next = connectionHost(value);
    const bareIp = /^(?:\d{1,3}\.){3}\d{1,3}$/.test(next) ||
      (next.includes(":") && /^\[?[0-9a-f:.]+\]?$/i.test(next));
    if (bareIp && certificate === "auto" && (usesTls || protocol !== "vless" && supportsTls)) {
      setCertificate("manual");
      setCertOpen(true);
    }
  }

  function selectCombination(value: string) {
    if (value.endsWith("tls")) setCertOpen(true);
    setTransport(value.startsWith("ws") ? "ws" : value.startsWith("xhttp") ? "xhttp" : "tcp");
    setCertificate(
      value.endsWith("reality")
        ? "off"
        : certificate === "manual" || !domain
          ? "manual"
          : "auto",
    );
  }

  return (
    <Modal
      wide
      drawer={!!remoteName}
      dirty={buttonChanges}
      title={`${line ? "编辑代理" : cloneFrom ? "克隆代理" : "新建代理"}${remoteName ? ` · ${remoteName}` : ""}`}
      description={
        remoteName
          ? `远端节点：${remoteName}（保存后预览并同步）`
          : "配置入口协议与出网路径，保存后生成客户端连接信息。"
      }
      submit={
        remoteName
          ? "保存并预览"
          : line
            ? "保存并应用"
            : batch
              ? "创建所选组合"
              : "创建代理"
      }
      secondarySubmit={
        !line && !remoteName ? { name: "draft", label: "仅保存草稿" } : undefined
      }
      close={close}
      action={async (data) => {
        if (checking || recommending)
          throw new Error("目标检测尚未完成，请稍候。");
        if (!address || /[\s/?#@]/.test(address))
          throw new Error("请输入有效的本机 IP、域名或完整的 HTTP/HTTPS 地址。");
        if (batchError) throw new Error(batchError);
        const tlsMode = certificate === "manual" ? "manual" : "auto";
        if ((batch ? usesTls && tlsMode === "auto" : tls === "auto") && !domain && !(separateTlsDomain && tlsDomain))
          throw new Error(
            "自动申请证书需要解析到本机的域名；使用 IP 地址请改选「手动粘贴 PEM 证书」。",
          );
        if (usesReality && (!realityTarget.trim() || !sni.trim()))
          throw new Error("请选择检测通过的推荐，或填写 REALITY 目标与 SNI。");
        if (["trojan", "hysteria2", "tuic"].includes(protocol) && tls === "off")
          throw new Error(
            `${protocolNames[protocol]} 需要启用 TLS（域名自动签发或手动粘贴 PEM 证书）。`,
          );
        if (chain.some((id) => !id)) throw new Error("请选择链式代理的落地。");
        const node = source ? existing : await ensureLocalServer(address);
        if (!node) throw new Error("本机记录不存在，请先修复本机设置。");
        const changedProtocol = line && line.access.protocol !== protocol;
        const uuid = usesUuid ? field(data, "uuid") : "";
        const credential = uuid ? { uuid } : {};
        const payload = {
          pending_import_id: pendingImport?.id,
          id: line?.id,
          copy_policy_from: cloneFrom?.id,
          kind: "vless" as const,
          name:
            field(data, "name").trim() ||
            `${protocolNames[protocol]} ${address}`.slice(0, 80),
          enabled: line ? line.enabled : data.has("enabled"),
          hops: source
            ? source.hops.map((h, i) => ({
                node_id: h.node_id,
                port: i === 0 ? (shared ? 443 : number(data, "port")) : line ? h.port : null,
                ...(i === 0 ? credential : {}),
              }))
            : [
                {
                  node_id: node.id,
                  port: shared ? 443 : batch ? null : number(data, "port"),
                  ...credential,
                },
              ],
          chain,
          access: {
            transport: {
              network: transport,
              path: field(data, "xhttp_path") || "/",
              host: field(data, "xhttp_host"),
              mode: field(data, "xhttp_mode") || "auto",
            },
            reality: usesReality
              ? {
                  ...line?.access.reality,
                  target: realityTarget.trim(),
                  server_name: sni.trim(),
                }
              : null,
            shared_port: sharedCapable && shared,
            fallback: usesTls && transport === "tcp" ? field(data, "fallback") : "",
            host: cloneFrom && address === initialHost ? cloneFrom.access.host : address,
            publish_host: field(data, "publish_host"),
            publish_port: number(data, "publish_port"),
            protocol,
            username: field(data, "username") || line?.access.username || "",
            password:
              String(data.get("password") || "") ||
              (changedProtocol ? "" : line?.access.password || ""),
            method: protocol === "shadowsocks" ? method : "",
            tls: {
              mode: supportsTls ? tls : "off",
              domain: tls !== "off" ? tlsDomain : "",
              cert: tls === "manual" ? field(data, "cert") : "",
              key: tls === "manual" ? field(data, "key") : "",
              ...(tls === "auto" && tlsChallenge ? { challenge: tlsChallenge } : {}),
              ...(tls === "auto" && tlsChallenge === "dns-cloudflare" && certDomain.trim()
                ? { cert_domain: certDomain.trim() }
                : {}),
            },
          },
          limits: line
            ? undefined
            : {
                upload_mbps: number(data, "upload"),
                download_mbps: number(data, "download"),
                monthly_gib: number(data, "quota"),
                quota_cycle: field(data, "quota_cycle"),
              },
        };
        if (batch) {
          const rows = combinations.map((combination) => {
            const [network, security] = combination.split("-");
            return {
              ...payload,
              name: `${payload.name} · ${names[combination]}`,
              access: {
                ...payload.access,
                transport: { ...payload.access.transport, network },
                reality:
                  security === "reality"
                    ? { target: realityTarget.trim(), server_name: sni.trim() }
                    : null,
                tls:
                  security === "tls"
                    ? {
                        mode: tlsMode,
                        domain: tlsDomain,
                        cert: tlsMode === "manual" ? field(data, "cert") : "",
                        key: tlsMode === "manual" ? field(data, "key") : "",
                        ...(tlsMode === "auto" && tlsChallenge ? { challenge: tlsChallenge } : {}),
                        ...(tlsMode === "auto" && tlsChallenge === "dns-cloudflare" && certDomain.trim()
                          ? { cert_domain: certDomain.trim() }
                          : {}),
                      }
                    : { mode: "off", domain: "", cert: "", key: "" },
                fallback:
                  security === "tls" && network === "tcp"
                    ? field(data, "fallback")
                    : "",
              },
            };
          });
          await saved(
            await request<Line[]>("/lines/batch", "POST", rows),
            !data.has("draft"),
          );
        } else {
          await saved(
            [await request<Line>(cloneFrom ? "/lines/clone" : "/lines", "POST", payload)],
            !data.has("draft"),
          );
        }
      }}
    >
      <div className="grid gap-4 sm:grid-cols-2">
        <Field label="名称">
          <Input
            name="name"
            defaultValue={cloneFrom ? cloneName(cloneFrom.name) : line?.name || pendingImport?.name}
            placeholder="留空自动按协议与地址命名"
            maxLength={80}
          />
        </Field>
        <Field label="协议">
          <select
            className="select"
            value={protocol}
            onChange={(e) => {
              const next = e.target.value as Protocol;
              setProtocol(next);
              setBatch(false);
              const nextTls = next === "vless"
                  ? "off"
                  : ["trojan", "hysteria2", "tuic"].includes(next)
                    ? domain
                      ? "auto"
                      : "manual"
                    : domain
                      ? "auto"
                      : "off";
              setCertificate(nextTls);
              if (!supportsSharedPort(next, nextTls)) setShared(false);
              const keepTransport = transport === "xhttp" ? next === "vless"
                : transport !== "ws" || (nextTls !== "off" && supportsSharedPort(next, nextTls));
              if (!keepTransport) setTransport("tcp");
            }}
          >
            {Object.entries(protocolNames).map(([id, label]) => (
              <option key={id} value={id}>
                {id === "vless" ? "VLESS" : label}
              </option>
            ))}
          </select>
        </Field>
      </div>

      {protocol === "vless" && (
        <section className="space-y-3.5 rounded-xl border border-border bg-muted/20 p-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-xs font-semibold text-foreground">
              VLESS 传输与安全方案
            </span>
            {!source && !pendingImport && (
              <div className="flex flex-wrap items-center gap-3 text-xs">
                <label className="flex cursor-pointer items-center gap-1.5">
                  <input
                    type="radio"
                    name="creation_mode"
                    checked={!batch}
                    onChange={() => {
                      selectCombination(combinations[0] || combination);
                      setBatch(false);
                    }}
                  />
                  单个创建
                </label>
                <label className="flex cursor-pointer items-center gap-1.5">
                  <input
                    type="radio"
                    name="creation_mode"
                    checked={batch}
                    onChange={() => {
                      setCombinations([combination]);
                      setBatch(true);
                    }}
                  />
                  批量创建不同方案
                </label>
              </div>
            )}
          </div>

          <div className="grid gap-2.5 sm:grid-cols-2">
            {Object.entries(names).map(([value, name]) => {
              const active = selected.includes(value);
              return (
                <label
                  key={value}
                  className={`flex cursor-pointer items-start gap-2.5 rounded-lg border p-3 transition-colors focus-within:ring-2 focus-within:ring-ring ${
                    active
                      ? "border-primary bg-primary/8"
                      : "border-border bg-card hover:bg-accent/50"
                  }`}
                >
                  <input
                    type={batch ? "checkbox" : "radio"}
                    name="connection_scheme"
                    aria-label={name}
                    aria-describedby={`${schemeId}-${value}`}
                    className="mt-0.5"
                    checked={active}
                    onChange={(e) => {
                      if (!batch) selectCombination(value);
                      else {
                        setCombinations((old) =>
                          e.target.checked
                            ? [...old, value]
                            : old.filter((v) => v !== value),
                        );
                        if (
                          e.target.checked &&
                          value.endsWith("tls") &&
                          certificate === "off"
                        ) {
                          setCertificate(domain ? "auto" : "manual");
                          setCertOpen(true);
                        }
                      }
                    }}
                  />
                  <span className="min-w-0">
                    <span className="block text-xs font-semibold text-foreground">
                      {name}
                    </span>
                    <span
                      id={`${schemeId}-${value}`}
                      className="mt-0.5 block text-[11px] leading-relaxed text-muted-foreground"
                    >
                      {value.endsWith("reality")
                        ? "免证书伪装，需指定目标站点"
                        : "需自备域名，支持自动签发证书"}
                      {" · "}
                      {value.startsWith("ws") ? "WebSocket 传输" : value.startsWith("xhttp") ? "XHTTP 传输" : "TCP 传输"}
                    </span>
                  </span>
                </label>
              );
            })}
          </div>

          <p role="status" className="text-xs text-muted-foreground">
            {line
              ? `当前方案：VLESS · ${names[combination]}`
              : selected.length
                ? `将创建 ${selected.length} 个代理：${selected
                    .map((value) => `VLESS · ${names[value]}`)
                    .join("、")}`
                : "请选择至少一种连接方案。"}
          </p>
          {batchError && (
            <p role="alert" className="text-xs font-medium text-destructive">
              {batchError}
            </p>
          )}
        </section>
      )}

      <Field
        label="本机 IP 或域名"
        hint={
          usesReality && !usesTls
            ? "使用 REALITY，无需证书；填写域名时需解析到本机。"
            : showTls
              ? "域名需解析到本机，并放行 TCP 80 和监听端口。"
              : ["trojan", "hysteria2", "tuic"].includes(protocol)
                ? "填写解析到本机的域名以自动申请证书。"
                : "客户端连接此地址接入。"
        }
      >
        <Input
          value={host}
          onChange={(e) => changeHost(e.target.value)}
          onBlur={() => setHost(address)}
          onPaste={(e) => {
            const text = e.clipboardData.getData("text");
            if (/^https?:\/\//i.test(text.trim())) {
              e.preventDefault();
              changeHost(connectionHost(text));
              setButtonChanges(true);
            }
          }}
          required
          placeholder="域名、IP 或粘贴 http(s):// 地址"
        />
      </Field>

      <details className="details">
        <summary>
          {shared ? "监听端口 · 统一 443" : !batch && port ? `监听端口 · ${port}` : usesReality && !cloneFrom ? "监听端口 · REALITY 默认 443" : "监听端口 · 自动分配"}
        </summary>
        <div className="mt-3.5 space-y-3.5">
          {sharedCapable && (
            <label className="flex items-center gap-2 text-xs font-medium">
              <input
                type="checkbox"
                checked={shared}
                onChange={(e) => setShared(e.target.checked)}
              />
              使用统一 443 入口（按 SNI 分流）
            </label>
          )}
          {shared ? (
            <p className="muted">
              需先在本机执行 chainctl ingress-enable；可与现有 HTTPS 站点共存。
            </p>
          ) : batch ? (
            <p className="muted">
              REALITY 默认占用 443；同机多条 REALITY 请分开创建并指定独立端口。
            </p>
          ) : (
            <Field
              label="监听端口"
              hint={
                usesReality && !cloneFrom
                  ? "留空默认使用 TCP 443"
                  : ["hysteria2", "tuic"].includes(protocol)
                    ? "留空自动分配，需放行对应 UDP 端口"
                    : "留空自动分配空闲端口"
              }
            >
              <Input
                name="port"
                type="number"
                min={1}
                max={65535}
                value={port}
                onChange={(e) => setPort(e.target.value)}
                placeholder={usesReality && !cloneFrom ? "443" : "自动分配"}
              />
            </Field>
          )}
        </div>
      </details>

      <details className="details" open={Boolean(source?.access.publish_host || line?.access.publish_port)}>
        <summary>公网连接地址与端口覆盖（CDN / NAT 端口映射）</summary>
        <div className="mt-3.5 grid gap-3.5 sm:grid-cols-2">
          <Field label="公网发布地址">
            <Input name="publish_host" value={publishHost} onChange={e => setPublishHost(e.target.value)} placeholder="留空沿用原连接地址" />
          </Field>
          <Field label="公网发布端口">
            <Input name="publish_port" type="number" min={1} max={65535} defaultValue={line?.access.publish_port ?? ""}
              placeholder="留空沿用监听端口" />
          </Field>
        </div>
      </details>

      {usesWs && publishHost.trim() && <p className="muted">普通 CDN 通过 WebSocket 回源时，网关看到的是边缘节点 IP，在线 IP 限制也按该地址计数。</p>}

      {protocol !== "vless" && sharedCapable && (
        <Field label="传输方式">
          <select className="select" value={transport} onChange={e => setTransport(e.target.value === "ws" ? "ws" : "tcp")}>
            <option value="tcp">TCP（默认）</option>
            <option value="ws">WebSocket（CDN 兼容）</option>
          </select>
        </Field>
      )}
      {(usesXhttp || usesWs) && (
        <section className="grid gap-3.5 rounded-xl border border-border bg-muted/20 p-4 sm:grid-cols-3">
          <Field label="传输路径">
            <Input
              name="xhttp_path"
              defaultValue={source?.access.transport?.path || "/"}
              required
            />
          </Field>
          <Field label="传输 Host" tooltip="可填写回源 Host，留空沿用默认值。">
            <Input
              name="xhttp_host"
              defaultValue={source?.access.transport?.host || ""}
              placeholder="可选"
            />
          </Field>
          {usesXhttp && <Field label="XHTTP 模式">
            <select
              name="xhttp_mode"
              className="select"
              defaultValue={source?.access.transport?.mode || "auto"}
            >
              {["auto", "packet-up", "stream-up", "stream-one"].map((mode) => (
                <option key={mode}>{mode}</option>
              ))}
            </select>
          </Field>}
        </section>
      )}

      {usesReality && (
        <section className="space-y-3.5 rounded-xl border border-border bg-muted/20 p-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-1.5">
              <span className="text-xs font-semibold text-foreground">
                REALITY 伪装目标与握手验证
              </span>
              <InfoTip>
                由节点本地实测候选站点的 TLS 1.3、H2 与证书链并排除 CDN 网段；点选候选即可自动填入下方字段。
              </InfoTip>
            </div>
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={checking || recommending || !host.trim()}
              onClick={async () => {
                setRecommending(true);
                setCandidates([]);
                setRecommendation("");
                try {
                  const node =
                    existing || local || (await ensureLocalServer(address));
                  const result = await request<{
                    candidates: RealityCandidate[];
                    checked: number;
                    detail: string;
                  }>(`/diagnostics/${node.id}/reality-candidates`, "POST", {});
                  setCandidates(result.candidates);
                  setRecommendation(
                    `本批检查 ${result.checked} 个官网。${result.detail}`,
                  );
                } catch (e) {
                  setRecommendation(errorText(e));
                } finally {
                  setRecommending(false);
                }
              }}
            >
              <Sparkles />
              {recommending
                ? "正在探测候选…"
                : recommendation
                  ? "换一批推荐"
                  : "检测并推荐目标"}
            </Button>
          </div>

          {recommendation && (
            <p className="muted" role="status">
              {recommendation}
            </p>
          )}

          {candidates.length > 0 && (
            <div
              className="grid gap-2 sm:grid-cols-2"
              role="group"
              aria-label="检测通过的 REALITY 候选"
            >
              {candidates.map((candidate) => (
                <div
                  key={candidate.server_name}
                  className="rounded-lg border border-border bg-card p-2.5"
                >
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    className="max-w-full whitespace-normal break-all text-left"
                    disabled={checking || recommending}
                    onClick={() => {
                      setRealityTarget(candidate.target);
                      setSni(candidate.server_name);
                      setCheck("");
                      setButtonChanges(true);
                    }}
                  >
                    {candidate.server_name}
                  </Button>
                  <p className="mt-1.5 text-[11px] leading-relaxed text-muted-foreground">
                    {candidate.name} · {candidate.detail}
                  </p>
                </div>
              ))}
            </div>
          )}

          <div className="grid gap-3.5 sm:grid-cols-2">
            <Field label="REALITY 目标地址" tooltip="支持 TLS 1.3 与 H2 的目标域名:端口，无需解析到本机。">
              <Input
                value={realityTarget}
                readOnly={checking || recommending}
                onChange={(e) => {
                  setRealityTarget(e.target.value);
                  setCheck("");
                }}
                required
                placeholder="例如 example.edu:443"
              />
            </Field>
            <Field label="REALITY SNI" tooltip="目标站点证书覆盖的域名。">
              <Input
                value={sni}
                readOnly={checking || recommending}
                onChange={(e) => {
                  setSni(e.target.value);
                  setCheck("");
                }}
                required
                placeholder="例如 example.edu"
              />
            </Field>
          </div>

          <div className="flex flex-wrap items-center gap-3">
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={
                checking ||
                recommending ||
                !realityTarget.trim() ||
                !sni.trim()
              }
              onClick={async () => {
                setChecking(true);
                setCheck("");
                try {
                  const result = await request<{
                    ok: boolean;
                    detail: string;
                    latency_ms: number;
                    cdn?: { detail: string };
                    fallback?: { detail: string };
                  }>(
                    `/diagnostics/${
                      (existing || local)?.id ||
                      (await ensureLocalServer(address)).id
                    }/reality`,
                    "POST",
                    { target: realityTarget.trim(), server_name: sni.trim() },
                  );
                  setCheck(
                    `握手${result.ok ? "通过" : "未通过"}：${result.detail}（${result.latency_ms} ms）\nCDN：${result.cdn?.detail || "当前 Agent 未提供 CDN 风险检测"}\nSNI 过滤：${result.fallback?.detail || "当前 Agent 未提供过滤验证，不能判定无盗流风险"}`,
                  );
                } catch (e) {
                  setCheck(errorText(e));
                } finally {
                  setChecking(false);
                }
              }}
            >
              <ShieldCheck />
              {checking ? "正在检测…" : "检测 REALITY 握手与回落风险"}
            </Button>
          </div>
          {check && (
            <p
              className="whitespace-pre-line rounded-lg border border-border bg-card p-3 text-xs leading-relaxed text-muted-foreground"
              role="status"
            >
              {check}
            </p>
          )}
        </section>
      )}

      {showTls && (protocol !== "vless" || usesTls) && (
        <details className="details" open={certOpen} onToggle={(e) => setCertOpen(e.currentTarget.open)}>
          <summary>
            {protocol === "vless"
              ? "TLS 证书设置"
              : `传输安全 · ${
                  tls === "off"
                    ? protocol === "vmess"
                      ? "VMess AEAD"
                      : "未启用 TLS"
                    : "TLS 证书"
                }`}
          </summary>
          <div className="mt-3.5 space-y-3.5">
            <Field
              label="HTTPS / 证书"
              hint={
                tls === "auto"
                  ? "首次下发时自动签发，并在到期前自动续期。"
                  : undefined
              }
            >
              <select
                className="select"
                value={tls}
                onChange={(e) => {
                  setCertificate(e.target.value);
                  if (!supportsSharedPort(protocol, e.target.value)) {
                    setShared(false);
                    setTransport("tcp");
                  }
                }}
              >
                <option value="auto">自动申请与续期证书（需域名）</option>
                <option value="manual">手动粘贴 PEM 证书</option>
                {["vmess", "http"].includes(protocol) && (
                  <option value="off">
                    {protocol === "vmess"
                      ? "VMess AEAD（不启用 TLS）"
                      : "不启用 TLS"}
                  </option>
                )}
              </select>
            </Field>
            {tls === "auto" && (
              <Field
                label="ACME 域名验证方式"
                hint={
                  tlsChallenge === "dns-cloudflare"
                    ? (existing ?? local)?.report.system?.dns_cloudflare_ready
                      ? "当前节点已检测到可读的 cloudflare.ini 凭据，无需占用公网 80 端口。"
                      : "需在目标服务器配置可读的 /etc/chain-agent/cloudflare.ini（或安装时传入 --dns-cloudflare）。"
                    : "默认使用公网 TCP 80 端口完成 HTTP-01 验证。"
                }
              >
                <select
                  className="select"
                  value={tlsChallenge}
                  onChange={(e) => setTlsChallenge(e.target.value)}
                >
                  <option value="">HTTP-01（默认，需公网 TCP 80 端口可达）</option>
                  <option value="dns-cloudflare">Cloudflare DNS-01（免 80 端口，使用服务器 cloudflare.ini）</option>
                </select>
              </Field>
            )}
            {tls === "auto" && tlsChallenge === "dns-cloudflare" && (
              <Field
                label="通配符证书申请域名（可选）"
                hint="留空直接按连接域名签发单域名证书；填写 *.example.com 可签发并复用父级通配符证书。"
              >
                <Input
                  value={certDomain}
                  onChange={(e) => setCertDomain(e.target.value)}
                  placeholder="留空默认单域名，或填写 *.example.com"
                />
              </Field>
            )}
            {(tls === "manual" && !domain || tls !== "off" && separateTlsDomain) && (
              <Field label="证书域名（SNI）">
                <Input value={manualDomain} onChange={(e) => setManualDomain(e.target.value)} />
              </Field>
            )}
            {tls === "manual" && (
              <div className="grid gap-3.5 sm:grid-cols-2">
                <Field label="证书 PEM">
                  <textarea
                    className="textarea mono"
                    name="cert"
                    rows={4}
                    defaultValue={source?.access.tls.cert}
                    required
                  />
                </Field>
                <Field label="私钥 PEM" hint={reuseSourceKey ? "留空由源面板复用这张证书的私钥。" : undefined}>
                  <textarea
                    className="textarea mono"
                    name="key"
                    rows={4}
                    defaultValue={source?.access.tls.key}
                    autoComplete="off"
                    required={!reuseSourceKey}
                  />
                </Field>
              </div>
            )}
          </div>
        </details>
      )}

      {usesTls &&
        (batch ? combinations.includes("tcp-tls") : transport === "tcp") && (
          <Field
            label="TLS 网站回落"
            tooltip="浏览器直接访问该端口时展示的页面。builtin 使用内置伪装页，留空关闭回落。"
          >
            <Input
              name="fallback"
              defaultValue={source?.access.fallback ?? "builtin"}
              placeholder="builtin 或 https://你的站点"
            />
          </Field>
        )}

      <section
        key={protocol}
        className="space-y-3 rounded-xl border border-border bg-muted/20 p-4"
      >
        <div className="flex items-center gap-1.5">
          <h3 className="text-xs font-semibold text-foreground">认证凭据</h3>
          {line && (
            <InfoTip>
              留空保留原凭据；修改 UUID、密码或加密算法后需同步更新客户端配置。
            </InfoTip>
          )}
        </div>
        {protocol === "shadowsocks" && (
          <Field label="Shadowsocks 加密方式">
            <select
              className="select"
              value={method}
              onChange={(e) => setMethod(e.target.value)}
            >
              <option value="2022-blake3-aes-128-gcm">
                2022-blake3-aes-128-gcm（推荐）
              </option>
              <option value="2022-blake3-aes-256-gcm">
                2022-blake3-aes-256-gcm
              </option>
              <option value="aes-128-gcm">aes-128-gcm</option>
              <option value="aes-256-gcm">aes-256-gcm</option>
              <option value="chacha20-ietf-poly1305">
                chacha20-ietf-poly1305
              </option>
            </select>
          </Field>
        )}
        <div className="grid gap-3.5 sm:grid-cols-2">
          {usesUuid && (
            <Field label="UUID">
              <Input
                name="uuid"
                defaultValue={line?.hops[0]?.uuid}
                autoComplete="off"
                spellCheck={false}
                placeholder={line ? "留空保留原 UUID" : "留空自动生成"}
              />
            </Field>
          )}
          {["http", "socks"].includes(protocol) && (
            <Field label="用户名">
              <Input
                name="username"
                defaultValue={source?.access.username}
                autoComplete="off"
                placeholder="默认 chain"
              />
            </Field>
          )}
          {!["vless", "vmess"].includes(protocol) && (
            <Field
              label="连接密码"
              tooltip={
                protocol === "shadowsocks" && method.startsWith("2022-")
                  ? `此算法需要 ${method === "2022-blake3-aes-128-gcm" ? 16 : 32} 字节 Base64 密钥；留空自动生成或保留。`
                  : undefined
              }
            >
              <Input
                name="password"
                type="password"
                autoComplete="new-password"
                placeholder={line ? "留空保留原密码" : "留空自动生成"}
              />
            </Field>
          )}
        </div>
      </section>

      <section className="space-y-3 rounded-xl border border-border bg-muted/20 p-4">
        <Field
          label="出网方式"
          tooltip="链式出网时，HTTP/HTTPS 出口仅支持 TCP；Hysteria 2 与 TUIC 的前置链路需支持 UDP。"
        >
          <select
            className="select"
            value={chain.length ? "chain" : "direct"}
            onChange={(e) =>
              setChain(
                e.target.value === "direct" ? [] : [available?.id || ""],
              )
            }
          >
            <option value="direct">直接出网</option>
            <option value="chain">链式代理</option>
          </select>
        </Field>

        {chain.map((reference, index) => (
          <div key={index} className="flex items-end gap-2">
            <div className="min-w-0 flex-1">
              <Field label={`落地 ${index + 1}`}>
                <select
                  className="select"
                  value={reference}
                  onChange={(e) =>
                    setChain(
                      chain.map((id, i) => (i === index ? e.target.value : id)),
                    )
                  }
                >
                  <option value="" disabled>
                    选择已有落地节点，或点击下方导入
                  </option>
                  {reference && !choices.some((c) => c.id === reference) && (
                    <option value={reference}>当前节点不可用，请重新选择</option>
                  )}
                  {choices.map((c) => (
                    <option
                      key={c.id}
                      value={c.id}
                      disabled={
                        chain.some((id, i) => i !== index && id === c.id) ||
                        (c.id.startsWith("exit_group:") && index < chain.length - 1)
                      }
                    >
                      {c.name}
                    </option>
                  ))}
                </select>
              </Field>
            </div>
            <Button
              type="button"
              variant="ghost"
              size="icon"
              aria-label={`移除落地 ${index + 1}`}
              onClick={() => {
                setChain(chain.filter((_, i) => i !== index));
                setButtonChanges(true);
              }}
            >
              <X />
            </Button>
          </div>
        ))}

        {chain.length > 0 && (
          <div className="flex flex-wrap items-center gap-2">
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={!available || chain.length >= 8 || terminalLocked}
              onClick={() => {
                if (available && !terminalLocked) {
                  setChain([...chain, available.id]);
                  setButtonChanges(true);
                }
              }}
            >
              <Plus />
              添加下一跳
            </Button>
            {importExternal && (
              <Button
                type="button"
                size="sm"
                variant="outline"
                disabled={chain.filter(Boolean).length >= 8 || terminalLocked}
                onClick={() =>
                  importExternal((e) => {
                    if (e) {
                      setChain((old) => [
                        ...old.filter(Boolean),
                        `external:${e.id}`,
                      ]);
                      setButtonChanges(true);
                    }
                  })
                }
              >
                导入落地代理
              </Button>
            )}
            {terminalLocked && (
              <span className="text-xs text-muted-foreground">高可用落地组仅作为最后一跳出网</span>
            )}
          </div>
        )}

        <p
          aria-label="代理路径"
          className="rounded-lg border border-border/70 bg-card px-3 py-2 text-xs leading-6 text-muted-foreground"
        >
          <span className="inline-block rounded border border-border bg-muted px-1.5 py-0.5 text-[11px] font-medium text-secondary-foreground">
            客户端
          </span>
          {" → "}
          <span className="inline-block rounded border border-blue-500/25 bg-blue-500/12 px-1.5 py-0.5 text-[11px] font-medium text-blue-600 dark:text-blue-300">
            本机
          </span>
          {chain.map((id, i) => (
            <span key={i}>
              {" → "}
              <span className="inline-block rounded border border-violet-500/25 bg-violet-500/12 px-1.5 py-0.5 text-[11px] font-medium text-violet-600 dark:text-violet-300">
                {choices.find((c) => c.id === id)?.name || "待选落地"}
              </span>
            </span>
          ))}
          {" → "}
          <span className="inline-block rounded border border-emerald-500/25 bg-emerald-500/12 px-1.5 py-0.5 text-[11px] font-medium text-emerald-600 dark:text-emerald-300">
            互联网
          </span>
        </p>
      </section>

      {!line && (
        <details className="details">
          <summary>流量额度与带宽上限（可选）</summary>
          <div className="mt-3.5 grid gap-3.5 sm:grid-cols-3">
            <Field label="上传上限 · Mbps">
              <Input
                name="upload"
                defaultValue={cloneFrom?.limits.upload_mbps ?? ""}
                type="number"
                min="0.001"
                step="any"
                placeholder="不限速"
              />
            </Field>
            <Field label="下载上限 · Mbps">
              <Input
                name="download"
                defaultValue={cloneFrom?.limits.download_mbps ?? ""}
                type="number"
                min="0.001"
                step="any"
                placeholder="不限速"
              />
            </Field>
            <Field label="流量额度 · GiB">
              <Input
                name="quota"
                defaultValue={cloneFrom?.limits.monthly_gib ?? ""}
                type="number"
                min="0.001"
                step="any"
                placeholder="不限量"
              />
            </Field>
            <QuotaCycleField initial={source?.limits.quota_cycle} />
          </div>
        </details>
      )}

      {!line && (
        <label className="flex items-center gap-2 text-xs font-medium text-foreground">
          <input type="checkbox" name="enabled" defaultChecked />
          创建后立即启用
        </label>
      )}
    </Modal>
  );
}
