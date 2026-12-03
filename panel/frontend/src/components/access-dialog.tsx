import { useEffect, useState } from "react";
import QRCode from "qrcode";
import { Download } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Modal,
  CopyButton,
  PathView,
  download,
  errorText,
  Field,
  field,
  number,
  stamp,
} from "./shared";
import { api } from "../api";
import type { Line, PanelState, External, RoutingProfile, SubscriptionPolicy } from "../types";

const keywords = (text: string) => text.split(/[,，]/).map((word) => word.trim()).filter(Boolean);

export function subscriptionPolicy(data: FormData): SubscriptionPolicy {
  const policy: SubscriptionPolicy = {};
  const limit = number(data, "max_devices");
  const expiry = field(data, "expires_at");
  if (limit !== null) policy.max_devices = limit;
  if (expiry) {
    const ts = Math.floor(new Date(expiry).getTime() / 1000);
    if (!Number.isFinite(ts) || ts <= 0) throw new Error("请填写有效的订阅到期时间。");
    policy.expires_at = ts;
  }
  for (const key of ["allowed_ua", "blocked_ua"] as const) {
    const words = keywords(field(data, key));
    if (words.length) policy[key] = words;
  }
  return policy;
}

function UaField({ name, label, presets, values }: {
  name: string; label: string; presets: string[]; values?: string[];
}) {
  const [text, setText] = useState(values?.join(", ") || "");
  const words = keywords(text);
  return (
    <div className="space-y-2">
      <Field label={label}>
        <Input name={name} value={text} onChange={(e) => setText(e.target.value)} placeholder="多个关键词用逗号分隔" />
      </Field>
      <div className="flex flex-wrap gap-1.5">
        {presets.map((preset) => {
          const selected = words.some((word) => word.toLowerCase() === preset);
          return (
            <label key={preset} className={`cursor-pointer rounded-md border px-2 py-1 text-xs focus-within:ring-2 ${selected ? "border-primary bg-primary/10 text-primary" : "border-border text-muted-foreground"}`}>
              <input className="sr-only" type="checkbox" checked={selected}
                onChange={() => setText((selected ? words.filter((word) => word.toLowerCase() !== preset) : [...words, preset]).join(", "))} />
              {preset}
            </label>
          );
        })}
      </div>
    </div>
  );
}

export function subscriptionSettings(data: FormData) {
  return {
    name: field(data, "subscription_name"), policy: subscriptionPolicy(data),
    line_ids: data.getAll("line_ids").map(String), external_ids: data.getAll("external_ids").map(String),
    ...(data.has("routing_profile_id") && { routing_profile_id: field(data, "routing_profile_id") }),
  };
}

function SubscriptionMembers({ label, name, members, selected }: {
  label: string; name: string; members: { id: string; name: string }[]; selected: string[];
}) {
  const [ids, setIds] = useState(() => [...new Set(selected)].filter(id => members.some(m => m.id === id)));
  const order = new Map(ids.map((id, i) => [id, i]));
  const rows = [...members].sort((a, b) => (order.get(a.id) ?? ids.length) - (order.get(b.id) ?? ids.length));
  function move(index: number, by: number) {
    const next = [...ids];
    [next[index], next[index + by]] = [next[index + by], next[index]];
    setIds(next);
  }
  return <fieldset className="space-y-1 text-sm">
    <legend>{label}</legend>
    <div className="max-h-48 overflow-auto">
      {rows.map(member => {
        const index = order.get(member.id);
        return <div className="flex items-center gap-2 py-1" key={member.id}>
          <label className="flex min-w-0 flex-1 items-center gap-2">
            <input type="checkbox" name={name} value={member.id} checked={index !== undefined}
              onChange={e => setIds(e.target.checked ? [...ids, member.id] : ids.filter(id => id !== member.id))} />
            <span className="truncate">{member.name}</span>
          </label>
          {index !== undefined && <>
            <Button type="button" size="sm" variant="ghost" aria-label={`上移 ${member.name}`}
              disabled={index === 0} onClick={() => move(index, -1)}>上移</Button>
            <Button type="button" size="sm" variant="ghost" aria-label={`下移 ${member.name}`}
              disabled={index === ids.length - 1} onClick={() => move(index, 1)}>下移</Button>
          </>}
        </div>;
      })}
    </div>
  </fieldset>;
}

export async function loadRoutingProfiles(signal?: AbortSignal) {
  const profiles = await api<RoutingProfile[]>("/routing/profiles", "GET", undefined, signal);
  if (!Array.isArray(profiles)) throw new Error("面板返回的分流模板列表格式无效。");
  return profiles;
}

export function useRoutingProfiles(enabled = true) {
  const [profiles, setProfiles] = useState<RoutingProfile[]>();
  const [error, setError] = useState("");
  useEffect(() => {
    if (!enabled) return;
    const controller = new AbortController();
    loadRoutingProfiles(controller.signal)
      .then((items) => { if (!controller.signal.aborted) { setProfiles(items); setError(""); } })
      .catch((e) => { if (!controller.signal.aborted) setError(errorText(e)); });
    return () => controller.abort();
  }, [enabled]);
  return { profiles, error };
}

export function SubscriptionFields({ name, policy, lines, selected, externals = [], selectedExternals = [], profileId }: {
  name: string; policy?: SubscriptionPolicy; lines: Line[]; selected: string[];
  externals?: External[]; selectedExternals?: string[]; profileId?: string | null;
}) {
  const { profiles, error } = useRoutingProfiles();
  const [template, setTemplate] = useState(profileId ?? "");
  const expiry = policy?.expires_at ? new Date(policy.expires_at * 1000) : null;
  const localExpiry = expiry && Number.isFinite(expiry.getTime())
    ? new Date(expiry.getTime() - expiry.getTimezoneOffset() * 60_000).toISOString().slice(0, 19) : "";
  return (
    <>
      <Field label="订阅名称">
        <Input name="subscription_name" defaultValue={name} required maxLength={120} />
      </Field>
      <Field label="分流规则模板">
        <select className="select" name="routing_profile_id" value={template} disabled={!profiles}
          onChange={(e) => setTemplate(e.target.value)}>
          <option value="">经典基础模板（仅局域网直连 + 节点选择）</option>
          {template && !profiles?.some((p) => p.id === template) && <option value={template}>{template}</option>}
          {profiles?.map((p) => <option key={p.id} value={p.id}>{p.name}</option>)}
        </select>
      </Field>
      {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
      {lines.length > 0 && <SubscriptionMembers label="关联线路" name="line_ids" members={lines} selected={selected} />}
      {externals.length > 0 && <SubscriptionMembers label="关联外部代理" name="external_ids" members={externals} selected={selectedExternals} />}
      <div className="grid gap-3.5 sm:grid-cols-2">
        <Field label="设备数量上限">
          <Input name="max_devices" type="number" min={1} max={200} defaultValue={policy?.max_devices} placeholder="留空不限" />
        </Field>
        <Field label="订阅到期时间" hint="使用本地时间，留空不过期。">
          <Input name="expires_at" type="datetime-local" step={1} defaultValue={localExpiry} />
        </Field>
      </div>
      <UaField name="allowed_ua" label="允许的客户端 UA 关键词" values={policy?.allowed_ua}
        presets={["clash", "mihomo", "shadowrocket", "sing-box", "stash"]} />
      <UaField name="blocked_ua" label="屏蔽的 UA 关键词" values={policy?.blocked_ua} presets={["mozilla/"]} />
    </>
  );
}

function SubscriptionLinks({ url }: { url: string }) {
  return <div className="space-y-2">
    <p className="muted">请保存本次签发的订阅链接</p>
    <textarea className="textarea mono" readOnly aria-label="订阅地址" rows={2} value={url} />
    <div className="flex flex-wrap gap-2">
      <CopyButton value={url} label="复制自适应链接" />
      {["mihomo", "uri", "singbox"].map((format) => <CopyButton key={format} value={`${url}?format=${format}`} label={`复制 ${format}`} />)}
    </div>
  </div>;
}

export function SubscriptionRecords({ subscription, saved, onEdit }: {
  subscription: PanelState["subscriptions"][number]; saved?: () => Promise<void>; onEdit: () => void;
}) {
  const [link, setLink] = useState("");
  const [error, setError] = useState("");
  const [pending, setPending] = useState(false);
  const update = async (key?: string) => {
    if (!window.confirm(key ? "解绑这台设备？" : "重签后旧订阅链接立即失效，继续？")) return;
    setPending(true);
    setError("");
    try {
      const path = `/subscriptions/${subscription.id}`;
      if (key !== undefined) await api(`${path}/unbind-client`, "POST", { key });
      else {
        const result = await api<{ path: string }>(`${path}/rotate`, "POST");
        setLink(new URL(result.path, location.origin).href);
      }
      await saved?.();
    } catch (e) { setError(errorText(e)); }
    finally { setPending(false); }
  };
  const { clients = [], rejected = [] } = subscription;
  return (
    <div className="space-y-2">
    <div className="flex gap-2">
      <Button type="button" size="sm" variant="outline" onClick={onEdit}>编辑成员与限制</Button>
      <Button type="button" size="sm" variant="outline" disabled={pending} onClick={() => void update()}>重签链接</Button>
    </div>
    {link && <SubscriptionLinks url={link} />}
    {error && <p role="alert" className="text-destructive">{error}</p>}
    <details className="text-xs">
      <summary className="cursor-pointer text-muted-foreground">最近拉取客户端 {clients.length}
        {subscription.active_client_count != null && ` · 有效绑定 ${subscription.active_client_count}`}
        {subscription.total_client_count != null && ` · 总绑定 ${subscription.total_client_count}`} · 拦截记录 {rejected.length}</summary>
      <ul className="mt-2 max-h-64 space-y-2.5 overflow-y-auto break-words">
        {clients.map((client) => (
          <li key={client.key}>
            <Button type="button" className="float-right" size="sm" variant="ghost" disabled={pending} onClick={() => void update(client.key)}>解绑</Button>
            <p>{client.user_agent || "未提供 UA"}{client.device && ` · ${client.device}`}</p>
            <p className="text-muted-foreground"><code>{client.ip}</code> · 拉取 {client.pulls} 次 · {stamp(client.last_seen)}</p>
          </li>
        ))}
        {rejected.map((entry, i) => (
          <li key={i}>
            <p><span className="font-medium text-destructive">{entry.reason}</span> · {entry.user_agent || "未提供 UA"}</p>
            <p className="text-muted-foreground"><code>{entry.ip}</code> · {stamp(entry.at)}</p>
          </li>
        ))}
      </ul>
    </details>
    </div>
  );
}

export function QR({ value }: { value: string }) {
  const [url, setUrl] = useState("");
  const [error, setError] = useState("");
  useEffect(() => {
    let alive = true;
    setUrl("");
    setError("");
    if (!value) {
      setError("暂无可生成二维码的链接内容。");
      return;
    }
    void QRCode.toDataURL(value, {
      width: 232,
      margin: 2,
      errorCorrectionLevel: "M",
    })
      .then((url) => {
        if (alive) setUrl(url);
      })
      .catch((e) => {
        if (alive)
          setError(
            value.length > 2000
              ? "链接过长，请直接复制下方文本或下载配置。"
              : `无法生成二维码（${errorText(e)}），请直接复制下方文本或下载配置。`,
          );
      });
    return () => {
      alive = false;
    };
  }, [value]);
  return url ? (
    <div className="mx-auto w-fit rounded-xl border border-border bg-white p-2.5 shadow-2xs">
      <img src={url} width={220} height={220} alt="接入二维码" className="block rounded-lg" />
    </div>
  ) : (
    <p className="muted py-6 text-center">{error || "正在生成二维码…"}</p>
  );
}

export function AccessDialog({
  line,
  external,
  selected,
  selectedExternals,
  state,
  close,
  saved,
  request = api,
  remote = false,
}: {
  line?: Line;
  external?: External;
  selected?: string[];
  selectedExternals?: string[];
  state: PanelState;
  close: () => void;
  saved?: () => Promise<void>;
  request?: typeof api;
  remote?: boolean;
}) {
  const batch = Boolean(selected || selectedExternals);
  const [tab, setTab] = useState(batch ? "subscription" : "qr");
  const [subscription, setSubscription] = useState("");
  const [editId, setEditId] = useState("");
  const editing = state.subscriptions.find((s) => s.id === editId);
  const canSubscribe = Boolean(line || external || selected || selectedExternals)
    && !remote && !new URLSearchParams(location.search).has("remote");
  const [value, setValue] = useState<{
    share: string;
    node: string;
  } | null>(null);
  const [error, setError] = useState("");

  useEffect(() => {
    if (!line && !external) return;
    let alive = true;
    void request<{ share: string; node: string }>(
      external
        ? `/externals/${external.id}/export`
        : `/lines/${line!.id}/export`,
    )
      .then((v) => {
        if (alive) setValue(v);
      })
      .catch((e) => {
        if (alive) setError(errorText(e));
      });
    return () => {
      alive = false;
    };
  }, [line?.id, external?.id, request]);

  return (
    <Modal
      title={batch ? "创建合并订阅" : external ? "外部代理配置" : "分享代理"}
      description={external?.name || line?.name}
      close={close}
      submit={tab === "subscription" && !subscription && canSubscribe ? editing ? "保存订阅" : "创建订阅链接" : undefined}
      action={
        tab === "subscription" && !subscription && canSubscribe
          ? async (data) => {
              const settings = subscriptionSettings(data);
              if (editing) {
                await request(`/subscriptions/${editing.id}`, "PUT", settings);
                setEditId("");
              } else {
                const result = await request<{ path: string }>("/subscriptions", "POST", settings);
                setSubscription(new URL(result.path, location.origin).href);
              }
              await saved?.();
            }
          : undefined
      }
    >
      {line && <PathView line={line} state={state} />}

      {!batch && <div className="flex flex-wrap gap-1 rounded-lg bg-muted p-1">
        {[
          ["qr", "链接 / 二维码"],
          ["node", "Mihomo 节点"],
          ...(canSubscribe ? [["subscription", "订阅链接"]] : []),
        ].map(([id, label]) => (
          <button
            type="button"
            key={id}
            className={`flex-1 cursor-pointer rounded-md px-3 py-1.5 text-xs font-medium transition-colors ${
              tab === id
                ? "bg-card text-foreground shadow-2xs"
                : "text-muted-foreground hover:text-foreground"
            }`}
            onClick={() => setTab(id)}
          >
            {label}
          </button>
        ))}
      </div>}

      {error && (
        <p role="alert" className="text-xs text-destructive">
          {error}
        </p>
      )}

      {!batch && !value && !error && tab !== "subscription" && <p className="muted">正在读取已生效配置…</p>}

      {value && tab === "qr" && (
        <div className="space-y-3.5">
          <QR value={value.share} />
          <textarea
            className="textarea mono"
            readOnly
            aria-label="分享链接"
            rows={3}
            value={value.share}
          />
          <CopyButton value={value.share} label="复制分享链接" />
        </div>
      )}

      {value && tab === "node" && (
        <div className="space-y-3.5">
          <p className="muted">
            这是单节点片段，不是完整客户端配置。请合并到客户端配置的 proxies 列表中。
          </p>
          <textarea
            className="textarea mono"
            readOnly
            aria-label="Mihomo 节点配置"
            rows={6}
            value={value.node}
          />
          <div className="flex flex-wrap gap-2">
            <CopyButton value={value.node} label="复制节点配置" />
            <Button
              type="button"
              variant="outline"
              onClick={() => download("proxy.yaml", value.node)}
            >
              <Download />
              下载
            </Button>
          </div>
        </div>
      )}

      {tab === "subscription" && canSubscribe && (
        <div className="space-y-3.5">
          {subscription ? <SubscriptionLinks url={subscription} /> : (
            <SubscriptionFields key={editId} lines={state.lines} selected={editing?.line_ids ?? selected ?? (line ? [line.id] : [])}
              externals={state.externals} selectedExternals={editing?.external_ids ?? selectedExternals ?? (external ? [external.id] : [])}
              name={editing?.name ?? line?.name ?? external?.name ?? "合并订阅"} policy={editing?.policy} profileId={editing?.routing_profile_id} />
          )}
          {!subscription && !batch && state.subscriptions.filter((s) =>
            (line && s.line_ids.includes(line.id)) || (external && s.external_ids?.includes(external.id))).map((s) => (
            <div key={s.id} className="space-y-1.5 rounded-lg border border-border p-3">
              <p className="text-xs font-medium">{s.name}</p>
              <SubscriptionRecords subscription={s} saved={saved} onEdit={() => setEditId(s.id)} />
            </div>
          ))}
        </div>
      )}
    </Modal>
  );
}
