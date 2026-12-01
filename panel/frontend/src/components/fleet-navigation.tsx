import { Globe, LayoutDashboard, Network, RefreshCw, Server, Settings2, Wrench } from "lucide-react";
import { Button } from "./ui/button";
import { InfoTip } from "./shared";
import type { FleetView, Tab } from "./use-fleet";

const tabs: [Tab, string][] = [
  ["overview", "总览"],
  ["vps", "VPS"],
  ["lines", "所有代理"],
  ["externals", "外部代理"],
  ["tasks", "维护任务"],
  ["settings", "总控设置"],
];

const tabIcons = {
  overview: LayoutDashboard,
  vps: Server,
  lines: Network,
  externals: Globe,
  tasks: Wrench,
  settings: Settings2,
};

export function FleetNavigation({ view }: { view: FleetView }) {
  const {
    busy, run, refresh, connectionError, pendingApply, remotes, prepareApply, error, message, tab,
    navigate, running, data,
  } = view;
  return (
    <>
      <header className="fleet-heading">
        <div className="flex items-center gap-2">
          <h1>多机总控</h1>
          <InfoTip>
            远端节点每 30 秒上报一次，总控界面每 5 秒同步；超过 90 秒未更新的采样不会计入实时速率。
          </InfoTip>
        </div>
        <Button
          variant="outline"
          disabled={busy}
          onClick={() => void run(() => refresh())}
        >
          <RefreshCw aria-hidden="true" />
          刷新总控
        </Button>
      </header>

      {connectionError && (
        <p
          role="alert"
          className="rounded-lg border border-destructive/25 bg-destructive/10 px-4 py-3 text-xs font-medium text-destructive"
        >
          总控连接中断：{connectionError}
          。下方展示最近一次同步快照，超时速率已自动隐藏。
        </p>
      )}

      {pendingApply
        .filter((id) => remotes.some((r) => r.id === id))
        .map((id) => (
          <div
            key={id}
            className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-amber-500/30 bg-amber-500/10 px-4 py-3 text-xs"
          >
            <span className="font-medium text-foreground">
              {remotes.find((r) => r.id === id)!.name}：配置已保存，尚未应用
            </span>
            <Button
              size="sm"
              variant="outline"
              disabled={busy}
              onClick={() =>
                void run(() => prepareApply(remotes.find((r) => r.id === id)!))
              }
            >
              继续应用
            </Button>
          </div>
        ))}

      {error && (
        <p
          role="alert"
          className="rounded-lg border border-destructive/25 bg-destructive/10 px-4 py-3 text-xs font-medium text-destructive"
        >
          {error}
        </p>
      )}

      {message && (
        <p
          role="status"
          className="rounded-lg border border-border bg-card px-4 py-3 text-xs text-foreground"
        >
          {message}
        </p>
      )}

      <nav aria-label="总控功能" className="fleet-navigation">
        {tabs.map(([id, label]) => {
          const Icon = tabIcons[id];
          return (
            <Button
              key={id}
              variant="ghost"
              aria-current={tab === id ? "page" : undefined}
              onClick={() => navigate(id)}
            >
              <Icon aria-hidden="true" />
              {label}
            </Button>
          );
        })}
      </nav>

      {running.length > 0 && (
        <div className="fleet-running-strip">
          <span className="font-medium text-foreground">
            {running.filter((t) => t.state === "running").length} 个任务执行中 ·{" "}
            {running.filter((t) => t.state !== "running").length} 个待处理
          </span>
          <Button size="sm" variant="outline" onClick={() => navigate("tasks")}>
            查看任务
          </Button>
        </div>
      )}

      {!data && (
        <p className="text-xs text-muted-foreground">正在加载总控数据…</p>
      )}
    </>
  );
}
