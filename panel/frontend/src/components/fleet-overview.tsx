import { Activity, ArrowDownUp, CheckCircle2, Database, Server } from "lucide-react";
import { remoteApi } from "../api";
import { Diagnostics } from "./diagnostics";
import { useState } from "react";
import { Button } from "./ui/button";
import { Card, CardContent, CardHeader, CardHeading, CardTitle, CardToolbar } from "./ui/card";
import { InfoTip, Status, bytes, stamp } from "./shared";
import { priority, connected, health, issues, lineStatus, mismatch } from "./fleet-state";
import { Versions, rate } from "./fleet-display";
import type { FleetView, Point } from "./use-fleet";

function Trend({ points, now }: { points: Point[]; now: number }) {
  const [selected, setSelected] = useState<number>();
  const active = points.find((p) => p.at === selected) || points.at(-1);
  const largest = Math.max(1, ...points.flatMap((p) => [p.rx || 0, p.tx || 0]));
  const start = now - 600;
  const xPct = (at: number) => Math.max(1, Math.min(99, ((at - start) / 600) * 100));
  const yPct = (val: number) => 94 - Math.min(88, (val / largest) * 88);

  function paths(key: "rx" | "tx") {
    const lines: string[] = [], areas: string[] = [];
    let segment: string[] = [], firstX = 0;
    points.forEach((point, i) => {
      const value = point[key];
      if (value == null) return;
      const x = xPct(point.at);
      if (!segment.length) firstX = x;
      segment.push(`${segment.length ? "L" : "M"} ${x} ${yPct(value)}`);
      if (points[i + 1]?.[key] != null) return;
      if (segment.length > 1) {
        const line = segment.join(" ");
        lines.push(line);
        areas.push(`${line} L ${x} 96 L ${firstX} 96 Z`);
      }
      segment = [];
    });
    return { line: lines.join(" "), area: areas.join(" ") };
  }
  const rx = paths("rx"), tx = paths("tx");

  return (
    <Card className="fleet-trend">
      <CardHeader>
        <CardHeading className="flex items-center gap-1.5 space-y-0">
          <CardTitle>网卡速率 · 最近 10 分钟</CardTitle>
          <InfoTip>
            当前页面会话实时采样；每个采样点记录当时在线且上报有效的 VPS 台数，离线或超时区间留空，不伪造零值。
          </InfoTip>
        </CardHeading>
        <CardToolbar className="gap-3 text-xs text-muted-foreground">
          <span className="inline-flex items-center gap-1.5">
            <span className="size-2 rounded-full bg-blue-500" />
            接收
          </span>
          <span className="inline-flex items-center gap-1.5">
            <span className="size-2 rounded-full bg-emerald-500" />
            发送
          </span>
        </CardToolbar>
      </CardHeader>
      <CardContent>
        <div className="flex justify-between text-[11px] text-muted-foreground tabular-nums">
          <span>峰值上限 {bytes(largest)}/s</span>
          <span>点击采样点查看详情</span>
        </div>
        <div
          className="fleet-chart relative overflow-hidden border"
          aria-label={`网卡速率趋势，共 ${points.length} 个采样点`}
        >
          <div className="pointer-events-none absolute inset-x-0 top-1/4 border-t border-dashed border-border/60" />
          <div className="pointer-events-none absolute inset-x-0 top-1/2 border-t border-dashed border-border/80">
            <span className="ml-2 rounded bg-card/90 px-1.5 py-0.5 text-[10px] text-muted-foreground tabular-nums">
              {bytes(largest / 2)}/s
            </span>
          </div>
          <div className="pointer-events-none absolute inset-x-0 top-3/4 border-t border-dashed border-border/60" />

          <svg
            viewBox="0 0 100 100"
            preserveAspectRatio="none"
            className="pointer-events-none absolute inset-0 h-full w-full"
            aria-hidden="true"
          >
            <defs>
              <linearGradient id="fleetRxFill" x1="0" y1="0" x2="0" y2="1">
                <stop offset="0%" stopColor="#3b82f6" stopOpacity="0.24" />
                <stop offset="100%" stopColor="#3b82f6" stopOpacity="0.01" />
              </linearGradient>
              <linearGradient id="fleetTxFill" x1="0" y1="0" x2="0" y2="1">
                <stop offset="0%" stopColor="#10b981" stopOpacity="0.2" />
                <stop offset="100%" stopColor="#10b981" stopOpacity="0.01" />
              </linearGradient>
            </defs>
            {rx.area && <path d={rx.area} fill="url(#fleetRxFill)" />}
            {tx.area && <path d={tx.area} fill="url(#fleetTxFill)" />}
            {rx.line && (
              <path
                d={rx.line}
                fill="none"
                stroke="#3b82f6"
                strokeWidth="1.4"
                vectorEffect="non-scaling-stroke"
              />
            )}
            {tx.line && (
              <path
                d={tx.line}
                fill="none"
                stroke="#10b981"
                strokeWidth="1.4"
                vectorEffect="non-scaling-stroke"
              />
            )}
          </svg>

          {points.map((p, i) => {
            const isSelected = active?.at === p.at;
            return (
              <button
                type="button"
                key={`${p.at}:${i}`}
                aria-label={`查看采样 ${stamp(p.at)}`}
                onClick={() => setSelected(p.at)}
                className={`group absolute inset-y-0 flex w-3 -translate-x-1/2 items-end justify-center gap-px focus-visible:outline focus-visible:outline-primary ${
                  isSelected ? "bg-primary/10" : "hover:bg-muted/40"
                }`}
                style={{
                  left: `clamp(6px, ${((p.at - start) / 600) * 100}%, calc(100% - 6px))`,
                }}
              >
                {p.rx != null && (
                  <span
                    className="w-1 rounded-t-xs bg-blue-500/85 transition-opacity group-hover:opacity-100"
                    style={{ height: `${Math.max(3, (p.rx / largest) * 90)}%` }}
                  />
                )}
                {p.tx != null && (
                  <span
                    className="w-1 rounded-t-xs bg-emerald-500/85 transition-opacity group-hover:opacity-100"
                    style={{ height: `${Math.max(3, (p.tx / largest) * 90)}%` }}
                  />
                )}
                {p.rx == null && (
                  <span className="mb-1 size-2 rounded-full border border-muted-foreground/60" />
                )}
              </button>
            );
          })}
        </div>
        <div className="flex justify-between text-[11px] text-muted-foreground tabular-nums">
          <span>{stamp(start)}</span>
          <span>现在 · 基线 0 B/s</span>
        </div>
        <div
          role="status"
          className="mt-3 flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border bg-muted/25 px-3 py-2 text-xs tabular-nums"
        >
          {active ? (
            <>
              <span className="text-muted-foreground">
                {stamp(active.at)} · 有效 {active.hosts} 台
              </span>
              <span className="font-medium text-foreground">
                ↓ {rate(active.rx || 0, active.rx != null)} · ↑{" "}
                {rate(active.tx || 0, active.tx != null)}
              </span>
            </>
          ) : (
            <span className="text-muted-foreground">等待采样</span>
          )}
        </div>
        <details className="details mt-3">
          <summary>采样明细（{points.length}）</summary>
          <div className="mt-3.5 max-h-48 overflow-auto rounded-md border border-border">
            <table className="data-table">
              <thead>
                <tr>
                  <th>采样时间</th>
                  <th>有效 VPS</th>
                  <th>接收 / 发送</th>
                </tr>
              </thead>
              <tbody>
                {points
                  .slice()
                  .reverse()
                  .map((p, i) => (
                    <tr key={i}>
                      <td className="tabular-nums text-xs">{stamp(p.at)}</td>
                      <td className="tabular-nums text-xs">{p.hosts} 台</td>
                      <td className="tabular-nums text-xs">
                        {rate(p.rx || 0, p.rx != null)} /{" "}
                        {rate(p.tx || 0, p.tx != null)}
                      </td>
                    </tr>
                  ))}
              </tbody>
            </table>
          </div>
        </details>
      </CardContent>
    </Card>
  );
}

export function FleetOverview({ view }: { view: FleetView }) {
  const {
    remotes, now, stats, allLines, navigate, setFilter, points, setDetail, setModal,
  } = view;
  return (
    <div className="fleet-overview">
      <div className="fleet-metrics">
        {(
          [
            {
              label: "VPS 状态",
              value: `${remotes.filter((r) => connected(r, now)).length} / ${remotes.length} 可同步`,
              detail: `${remotes.filter((r) => health(r, now) !== "在线").length} 台需要关注 · ${remotes.filter(mismatch).length} 台版本不一致`,
              icon: Server,
              tone: "bg-blue-500/12 text-blue-600 dark:text-blue-400",
            },
            {
              label: "VPS 网卡速率",
              value: `↓ ${rate(stats.rx, stats.hosts > 0)}`,
              detail: `↑ ${rate(stats.tx, stats.hosts > 0)} · 有效 ${stats.hosts}/${remotes.length} 台`,
              icon: ArrowDownUp,
              tone: "bg-emerald-500/12 text-emerald-600 dark:text-emerald-400",
            },
            {
              label: "代理业务速率",
              value: `↓ ${rate(stats.download, stats.sampled > 0)}`,
              detail: `↑ ${rate(stats.upload, stats.sampled > 0)} · 有效 ${stats.sampled}/${stats.lines} 条`,
              icon: Activity,
              tone: "bg-indigo-500/12 text-indigo-600 dark:text-indigo-400",
            },
            {
              label: "代理周期用量",
              value: stats.usage ? bytes(stats.used) : "尚未采集",
              detail: `包含 ${stats.usage}/${stats.lines} 条代理最近已知用量`,
              icon: Database,
              tone: "bg-amber-500/12 text-amber-600 dark:text-amber-400",
              tip: "网卡速率包含机器全部进出流量；周期用量为各代理当前计费周期累加（跨机器链路不去重，不代表机房账单）。失联 VPS 仍保留最近一次已知用量。",
            },
          ] as const
        ).map((item) => {
          const Icon = item.icon;
          return (
            <Card key={item.label} className="fleet-metric">
              <CardContent className="p-5">
                <div className="fleet-metric-label">
                  <span className="inline-flex items-center gap-1.5">
                    <span>{item.label}</span>
                    {"tip" in item && item.tip && <InfoTip>{item.tip}</InfoTip>}
                  </span>
                  <span
                    className={`flex size-8 shrink-0 items-center justify-center rounded-lg ${item.tone}`}
                  >
                    <Icon className="size-4" aria-hidden="true" />
                  </span>
                </div>
                <p className="mt-3 mb-1.5 text-xl font-semibold tracking-tight text-foreground tabular-nums sm:text-2xl">
                  {item.value}
                </p>
                <p className="text-xs text-muted-foreground tabular-nums">
                  {item.detail}
                </p>
              </CardContent>
            </Card>
          );
        })}
      </div>

      <div className="fleet-proxy-summary">
        <div className="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
          <span className="font-semibold text-foreground">代理概览</span>
          <span>
            {
              allLines.filter(
                ({ r, line }) =>
                  !["已启用", "已停用", "状态未知"].includes(
                    lineStatus(r, line, now),
                  ),
              ).length
            }{" "}
            条有状态提示
          </span>
          <span>·</span>
          <span>
            {
              allLines.filter(
                ({ r, line }) => lineStatus(r, line, now) === "状态未知",
              ).length
            }{" "}
            条因同步超时状态未知
          </span>
          <span>·</span>
          <span>
            {
              allLines.filter(
                ({ r, line }) => lineStatus(r, line, now) === "已停用",
              ).length
            }{" "}
            条已停用
          </span>
        </div>
        <Button
          size="sm"
          variant="outline"
          onClick={() => {
            navigate("lines");
            setFilter("attention");
          }}
        >
          查看代理状态
        </Button>
      </div>

      <div className="fleet-overview-panels">
        <Trend
          points={points.filter((p) => now - p.at <= 600)}
          now={now}
        />
        <Card className="fleet-attention">
          <CardHeader>
            <CardTitle>需要关注的 VPS</CardTitle>
            <Button
              size="sm"
              variant="outline"
              onClick={() => {
                navigate("vps");
                setFilter("attention");
              }}
            >
              查看全部异常（
              {
                remotes.filter(
                  (r) => health(r, now) !== "在线" || mismatch(r),
                ).length
              }
              ）
            </Button>
          </CardHeader>
          <CardContent
            className="fleet-attention-scroll space-y-3"
            tabIndex={0}
            aria-label="待处理 VPS 列表"
          >
            {remotes
              .filter((r) => health(r, now) !== "在线" || mismatch(r))
              .sort((a, b) => priority(a, now) - priority(b, now))
              .slice(0, 5)
              .map((r) => (
                <div key={r.id} className="fleet-attention-item">
                  <div>
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <p className="text-sm font-semibold text-foreground">
                        {r.name} · {health(r, now)}
                      </p>
                      <Status
                        tone={health(r, now) === "在线" ? "info" : "warn"}
                      >
                        {health(r, now) === "在线" ? "版本差异" : "需关注"}
                      </Status>
                    </div>
                    <div className="mt-1">
                      <Versions remote={r} />
                    </div>
                    <ul className="mt-2 max-w-3xl space-y-1.5">
                      {issues(r, now).map((issue, i) => (
                        <li key={i} className="break-words">
                          {issue.detail}
                          {issue.evidence && (
                            <details className="details details-compact mt-2">
                              <summary>自动检测详情</summary>
                              <p className="mt-2.5 whitespace-pre-wrap break-words text-xs leading-relaxed text-muted-foreground">
                                {issue.evidence}
                              </p>
                            </details>
                          )}
                        </li>
                      ))}
                    </ul>
                    <p className="mt-2 text-[11px] text-muted-foreground tabular-nums">
                      最近同步 {stamp(r.seen)}
                    </p>
                  </div>
                  <div className="flex flex-wrap gap-2">
                    <Button
                      size="sm"
                      variant="outline"
                      onClick={() => setDetail(r.id)}
                    >
                      查看 VPS
                    </Button>
                    <Button
                      size="sm"
                      variant="outline"
                      onClick={() =>
                        setModal(
                          <Diagnostics
                            nodes={r.snapshot?.nodes || []}
                            request={remoteApi(r.id)}
                            close={() => setModal(null)}
                          />,
                        )
                      }
                    >
                      日志与诊断
                    </Button>
                  </div>
                </div>
              ))}
            {!remotes.length ? (
              <div className="flex flex-col items-center justify-center gap-3 py-8 text-center">
                <p className="text-xs text-muted-foreground">尚未接入远端 VPS。</p>
                <Button
                  size="sm"
                  variant="outline"
                  onClick={() => navigate("settings")}
                >
                  接入 VPS
                </Button>
              </div>
            ) : (
              remotes.every(
                (r) => health(r, now) === "在线" && !mismatch(r),
              ) && (
                <div className="flex flex-col items-center justify-center gap-2 py-8 text-center">
                  <span className="flex size-10 items-center justify-center rounded-full bg-emerald-500/12 text-emerald-600 dark:text-emerald-400">
                    <CheckCircle2 className="size-5" />
                  </span>
                  <p className="text-sm font-medium text-foreground">
                    所有 VPS 在线且版本一致
                  </p>
                  <p className="max-w-xs text-xs leading-relaxed text-muted-foreground">
                    当前无心跳或组件版本异常；单条代理的出网连通性以探测结果为准。
                  </p>
                </div>
              )
            )}
          </CardContent>
        </Card>
      </div>
    </div>
  );
}
