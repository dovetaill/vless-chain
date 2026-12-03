import type { ClientIp, Line, PaymentAdjustment, PublicLine, RentalStatus, SyncStatus } from "../types";
import { beijingTime, money, terms } from "../lib/business";
import { Progress } from "./ui/progress";
import { Badge } from "./ui/badge";
import { Popover, PopoverContent, PopoverTrigger } from "./ui/popover";
import { bytes, Status } from "./shared";

export const rentalStatusNames: Record<RentalStatus, string> = {
  draft: "未应用",
  not_started: "待收款开通",
  awaiting_first_use: "待首连激活",
  disabled: "手动停用",
  expired: "已到期",
  quota_exhausted: "额度用尽",
  offline: "服务器离线",
  active: "运行中",
};

export const syncStatusNames: Record<SyncStatus, string> = {
  unpublished: "尚未应用",
  pending: "等待同步",
  error: "同步异常",
  synced: "已同步",
};

export function adjustmentRights(change: PaymentAdjustment, lines: Line[]) {
  if (!change.disable_line) return "未调整权益";
  const ids = change.affected_line_ids;
  const synced = ids?.length && ids.every(id =>
    lines.some(line => line.id === id && line.enabled === false && line.sync_status === "synced"),
  );
  return synced ? "关联代理当前已同步停用" : "已提交停用请求，当前状态见代理列表";
}

export function RentalStatusBadge({ status }: { status: RentalStatus }) {
  return (
    <Status
      tone={
        status === "active"
          ? "good"
          : status === "expired" || status === "quota_exhausted"
            ? "bad"
            : status === "offline" || status === "not_started" || status === "awaiting_first_use"
              ? "warn"
              : "muted"
      }
    >
      {rentalStatusNames[status]}
    </Status>
  );
}

export function SyncLabel({ status }: { status: SyncStatus }) {
  return (
    <span
      className={`text-[11px] font-medium ${
        status === "error"
          ? "text-destructive"
          : status === "pending"
            ? "text-amber-600 dark:text-amber-400"
            : "text-muted-foreground"
      }`}
    >
      {syncStatusNames[status]}
    </span>
  );
}

export function RentalUsage({ line }: { line: Line | PublicLine }) {
  const quota =
    line.limits.monthly_gib == null ? null : line.limits.monthly_gib * 1024 ** 3;
  const used = line.traffic
    ? (line.traffic.charged ?? line.traffic.upload + line.traffic.download)
    : null;
  const unlimited = line.customer_plan_id ? "共享套餐额度" : "不限量";
  const pct =
    quota != null && quota > 0 && used != null
      ? Math.min(100, (used / quota) * 100)
      : 0;
  const detailTitle = `实际 ↑${bytes(line.traffic?.upload || 0)} · ↓${bytes(line.traffic?.download || 0)} · 倍率 ×${line.multiplier || 1}`;

  return (
    <div className="min-w-[136px] max-w-[180px] space-y-1.5 text-xs tabular-nums" title={detailTitle}>
      <div className="flex items-center justify-between gap-2">
        <span className="font-medium text-foreground">
          {used == null ? "待采集" : bytes(used)}
        </span>
        <span className="text-[11px] text-muted-foreground">
          / {quota == null ? unlimited : bytes(quota)}
        </span>
      </div>
      {quota != null && used != null && (
        <Progress
          value={pct}
          indicatorClassName={
            pct >= 90 ? "bg-destructive" : pct >= 75 ? "bg-amber-500" : "bg-primary"
          }
          aria-label={`已用 ${bytes(used)}，额度 ${bytes(quota)}`}
        />
      )}
      <div className="flex items-center justify-between gap-1.5 text-[11px] text-muted-foreground">
        <span>
          {quota == null
            ? `↑${bytes(line.traffic?.upload || 0)} ↓${bytes(line.traffic?.download || 0)}`
            : used == null
              ? "等待上报"
              : `余 ${bytes(Math.max(0, quota - used))}`}
        </span>
        {(line.multiplier || 1) !== 1 && (
          <Badge variant="secondary" appearance="light" size="xs">
            ×{line.multiplier}
          </Badge>
        )}
      </div>
    </div>
  );
}

export function ClientIpList({ clients, now }: { clients: ClientIp[]; now: number }) {
  return (
    <ul className="max-h-56 space-y-2 overflow-y-auto text-xs">
      {clients.map((client) => (
        <li key={`${client.ip}/${Boolean(client.exempt)}`} className="flex flex-wrap items-baseline justify-between gap-x-3">
          <span className="flex items-center gap-1.5"><code className="break-all text-foreground">{client.ip}</code>
            {client.exempt && <Badge variant="secondary" appearance="light" size="xs">豁免</Badge>}
          </span>
          <span className="whitespace-nowrap text-muted-foreground">
            {client.connections} 连接 · {Math.max(0, now - client.last_seen)} 秒前
          </span>
        </li>
      ))}
    </ul>
  );
}

export function RentalSpeed({
  line,
  now,
}: {
  line: Line | PublicLine;
  now: number;
}) {
  const fresh =
    line.traffic &&
    now - line.traffic.sampled_at <= 30 &&
    !["offline", "draft"].includes(
      "status" in line ? line.status : line.rental_status,
    );
  const clients = line.traffic?.client_ips;
  const count = line.traffic?.client_ip_count || clients?.length || 0;
  return (
    <div className="space-y-0.5 whitespace-nowrap text-xs tabular-nums">
      <p className="font-medium text-foreground">
        ↓ {fresh ? `${bytes(line.traffic!.download_bps)}/s` : "—"}
      </p>
      <p className="text-[11px] text-muted-foreground">
        ↑ {fresh ? `${bytes(line.traffic!.upload_bps)}/s` : "—"}
        {fresh ? ` · ${line.traffic!.connections} 连接` : ""}
        {"rental_status" in line && fresh && count > 0 && (
          clients?.length ? <Popover>
            <PopoverTrigger asChild>
              <button type="button" className="ml-1 cursor-pointer rounded px-1 font-medium text-primary hover:bg-accent"
                aria-label={`查看 ${count} 个在线客户端 IP`}>· {count} IP</button>
            </PopoverTrigger>
            <PopoverContent className="w-80 max-w-[90vw] space-y-3 p-3">
              <h4 className="text-sm font-semibold">在线客户端 IP · {count}</h4>
              <ClientIpList clients={clients} now={now} />
            </PopoverContent>
          </Popover> : <span> · {count} IP</span>
        )}
      </p>
      {!!line.traffic?.last_active_at && <p className="text-[11px] text-muted-foreground">最近活跃 {beijingTime(line.traffic.last_active_at)}</p>}
    </div>
  );
}

export function RentalPrices({ line }: { line: Line | PublicLine }) {
  const configured = terms.filter((term) => line.rental?.prices[term.id] != null);
  if (!configured.length) {
    return <span className="text-xs text-muted-foreground">未设报价</span>;
  }
  return (
    <div className="space-y-0.5 whitespace-nowrap text-xs tabular-nums">
      {configured.map((term) => (
        <p key={term.id} className="text-foreground">
          <span className="text-muted-foreground">{term.name}</span>{" "}
          {money(line.rental?.prices[term.id])}
        </p>
      ))}
    </div>
  );
}

export function RentalDates({ line }: { line: Line | PublicLine }) {
  const pendingDuration = line.rental?.pending_days
    ? `${line.rental.pending_days} 天`
    : line.rental?.pending_months
      ? `${line.rental.pending_months} 个月`
      : "";
  return (
    <div className="space-y-0.5 text-xs tabular-nums">
      <p className="font-medium text-foreground">
        {!line.rental || line.rental.permanent
          ? "无限期"
          : line.rental.awaiting_first_use
            ? `首次连接后计期${pendingDuration ? `（${pendingDuration}）` : ""}`
            : line.rental.expires_at
              ? beijingTime(line.rental.expires_at)
              : "尚未开通"}
      </p>
      {line.limits.quota_cycle === "one_time" ? <p className="text-[11px] text-muted-foreground">一次性额度（不按月重置）</p> : line.rental?.next_reset_at ? (
        <p className="text-[11px] text-muted-foreground">
          重置 {beijingTime(line.rental.next_reset_at)}
        </p>
      ) : null}
    </div>
  );
}
