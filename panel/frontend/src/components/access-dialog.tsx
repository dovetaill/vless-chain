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
import type { Line, PanelState, External, SubscriptionPolicy } from "../types";

const keywords = (text: string) => text.split(/[,，]/).map((word) => word.trim()).filter(Boolean);

export function subscriptionPolicy(data: FormData): SubscriptionPolicy {
  const policy: SubscriptionPolicy = {};
  const limit = number(data, "max_devices");
  const expiry = field(data, "expires_at");
  if (limit !== null) policy.max_devices = limit;
  if (expiry) {
    const ts = Math.floor(new Date(expiry).getTime() / 1000);
    if (Number.isFinite(ts) && ts > 0) policy.expires_at = ts;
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

export function SubscriptionFields({ name, policy }: { name: string; policy?: SubscriptionPolicy }) {
  const expiry = policy?.expires_at ? new Date(policy.expires_at * 1000) : null;
  const localExpiry = expiry && Number.isFinite(expiry.getTime())
    ? new Date(expiry.getTime() - expiry.getTimezoneOffset() * 60_000).toISOString().slice(0, 19) : "";
  return (
    <>
      <Field label="订阅名称">
        <Input name="subscription_name" defaultValue={name} required maxLength={120} />
      </Field>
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

export function SubscriptionRecords({ subscription }: { subscription: PanelState["subscriptions"][number] }) {
  const { clients = [], rejected = [] } = subscription;
  return (
    <details className="text-xs">
      <summary className="cursor-pointer text-muted-foreground">最近拉取客户端 {clients.length} · 拦截记录 {rejected.length}</summary>
      <ul className="mt-2 max-h-64 space-y-2.5 overflow-y-auto break-words">
        {clients.map((client) => (
          <li key={client.key}>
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
  state,
  close,
  request = api,
  remote = false,
}: {
  line?: Line;
  external?: External;
  state: PanelState;
  close: () => void;
  request?: typeof api;
  remote?: boolean;
}) {
  const [tab, setTab] = useState("qr");
  const [subscription, setSubscription] = useState("");
  const localLine =
    line && !remote && !new URLSearchParams(location.search).has("remote");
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
      title={external ? "外部代理配置" : "分享代理"}
      description={external?.name || line?.name}
      close={close}
      submit={tab === "subscription" && !subscription ? "创建订阅链接" : undefined}
      action={
        tab === "subscription" && !subscription && localLine
          ? async (data) => {
              const policy = subscriptionPolicy(data);
              const result = await request<{ path: string }>(
                "/subscriptions",
                "POST",
                {
                  name: field(data, "subscription_name"),
                  line_ids: [line.id],
                  ...(Object.keys(policy).length ? { policy } : {}),
                },
              );
              setSubscription(new URL(result.path, location.origin).href);
            }
          : undefined
      }
    >
      {line && <PathView line={line} state={state} />}

      <div className="flex flex-wrap gap-1 rounded-lg bg-muted p-1">
        {[
          ["qr", "链接 / 二维码"],
          ["node", "Mihomo 节点"],
          ...(localLine ? [["subscription", "订阅链接"]] : []),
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
      </div>

      {error && (
        <p role="alert" className="text-xs text-destructive">
          {error}
        </p>
      )}

      {!value && !error && <p className="muted">正在读取已生效配置…</p>}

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

      {tab === "subscription" && localLine && (
        <div className="space-y-3.5">
          <p className="muted">
            生成包含此线路的 Mihomo 完整配置订阅地址；如泄露可在「设置」中随时撤销。
          </p>
          {subscription ? (
            <>
              <Field label="订阅地址">
                <textarea
                  className="textarea mono"
                  readOnly
                  rows={3}
                  value={subscription}
                />
              </Field>
              <CopyButton value={subscription} label="复制订阅链接" />
            </>
          ) : (
            <SubscriptionFields name={line.name} />
          )}
          {state.subscriptions.filter((s) => s.line_ids.includes(line.id)).map((s) => (
            <div key={s.id} className="space-y-1.5 rounded-lg border border-border p-3">
              <p className="text-xs font-medium">{s.name}</p>
              <SubscriptionRecords subscription={s} />
            </div>
          ))}
        </div>
      )}
    </Modal>
  );
}
