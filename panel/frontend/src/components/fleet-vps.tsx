import { CheckCircle2, ExternalLink, FileText, Gauge, Globe, Network, Shield, Sliders } from "lucide-react";
import { api, remoteApi } from "../api";
import { Diagnostics } from "./diagnostics";
import { CoreSelector, initialCoreChoice } from "./core-selector";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import { CopyButton, SystemResources, Modal, Status, bytes, stamp } from "./shared";
import { actions, connected, health, issues, remoteNow, localNode, metrics, recent } from "./fleet-state";
import { Versions, rate, fleetTable } from "./fleet-display";
import type { FleetView } from "./use-fleet";


export function FleetVpsList({ view }: { view: FleetView }) {
  const {
    chosen, setSelected, selected, slice, filteredVps, maintenanceTab, setMaintenanceTab,
    setCoreChoice, busy, includeLocal, running, networkTuning, releaseLoading, manualVersion,
    release, batch, fetchRelease, setManualVersion, releaseError, coreSession, coreChoice, now,
    toggle, setDetail,
  } = view;
  return (
    <>
      <div className="fleet-selection" aria-label="VPS 批量操作">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <p className="text-xs sm:text-sm">
            <strong className="font-semibold text-foreground">
              已选 {chosen.length} 台 VPS
            </strong>
            <span className="ml-2 text-xs text-muted-foreground">
              跨分页保留选择
            </span>
          </p>
          <div className="flex flex-wrap gap-1">
            <Button
              size="sm"
              variant="ghost"
              onClick={() =>
                setSelected([
                  ...new Set([
                    ...selected,
                    ...slice(filteredVps).map((r) => r.id),
                  ]),
                ])
              }
            >
              选择本页
            </Button>
            <Button
              size="sm"
              variant="ghost"
              onClick={() =>
                setSelected([
                  ...new Set([
                    ...selected,
                    ...filteredVps.map((r) => r.id),
                  ]),
                ])
              }
            >
              选择全部筛选结果
            </Button>
            <Button
              size="sm"
              variant="ghost"
              disabled={!chosen.length}
              onClick={() => setSelected([])}
            >
              清空选择
            </Button>
          </div>
        </div>
        <div className="flex flex-wrap gap-2">
          {[
            ["program", "程序更新"],
            ["core", "代理内核"],
            ["more", "更多维护"],
          ].map(([k, label]) => (
            <Button
              key={k}
              size="sm"
              variant={maintenanceTab === k ? "secondary" : "outline"}
              disabled={!chosen.length}
              aria-expanded={maintenanceTab === k}
              onClick={() => {
                setMaintenanceTab(maintenanceTab === k ? "" : k);
                setCoreChoice(initialCoreChoice);
              }}
            >
              {label}
            </Button>
          ))}
          <Button
            size="sm"
            variant="outline"
            disabled={
              busy ||
              (!chosen.length && !includeLocal) ||
              running.some((t) => t.state === "running")
            }
            onClick={() => networkTuning(chosen)}
          >
            网络设置 / BBR
          </Button>
        </div>

        {chosen.length > 0 && maintenanceTab && (
          <div className="space-y-3.5 rounded-xl border border-border bg-muted/25 p-4">
            {maintenanceTab === "program" && (
              <div className="space-y-2.5">
                <div className="flex flex-wrap items-center gap-2.5">
                  <Button
                    size="sm"
                    disabled={
                      busy ||
                      releaseLoading ||
                      !(manualVersion.trim() || release?.version) ||
                      running.some((t) => t.state === "running")
                    }
                    onClick={() => batch("upgrade")}
                  >
                    批量升级
                  </Button>
                  <Button
                    size="sm"
                    variant="outline"
                    disabled={busy || releaseLoading}
                    onClick={() => void fetchRelease()}
                  >
                    {releaseLoading
                      ? "正在获取最新版本…"
                      : "检查最新版本"}
                  </Button>
                  <Input
                    variant="sm"
                    className="w-44"
                    aria-label="指定升级版本号"
                    placeholder={
                      release ? `默认 ${release.version}` : "手动输入版本（如 0.2.81）"
                    }
                    value={manualVersion}
                    onChange={(e) => setManualVersion(e.target.value)}
                  />
                  <span className="text-xs text-muted-foreground">
                    {release
                      ? `最新正式版 ${release.version}`
                      : "可自动检查版本或直接指定目标正式版"}
                  </span>
                </div>
                {releaseError && (
                  <p role="alert" className="text-xs text-amber-600 dark:text-amber-400">
                    在线查询最新版本失败（{releaseError}）；可直接填写目标正式版本号执行升级。
                  </p>
                )}
              </div>
            )}
            {maintenanceTab === "core" && (
              <>
                <CoreSelector
                  key={coreSession}
                  value={coreChoice}
                  onChange={setCoreChoice}
                  disabled={
                    busy || running.some((t) => t.state === "running")
                  }
                />
                <Button
                  size="sm"
                  disabled={
                    busy ||
                    running.some((t) => t.state === "running") ||
                    !coreChoice.version.trim()
                  }
                  onClick={() => batch("core-upgrade")}
                >
                  并行升级所选 VPS 的 {coreChoice.core}
                </Button>
              </>
            )}
            {maintenanceTab === "more" && (
              <div className="space-y-2.5 text-sm">
                <div className="flex flex-wrap gap-2">
                  {[
                    "restart-all",
                    "restart-panel",
                    "restart-agent",
                  ].map((action) => (
                    <Button
                      key={action}
                      size="sm"
                      variant="outline"
                      disabled={
                        busy ||
                        running.some((t) => t.state === "running")
                      }
                      onClick={() => batch(action)}
                    >
                      {actions[action]}
                    </Button>
                  ))}
                </div>
                <p className="text-xs leading-relaxed text-muted-foreground">
                  最多 5 台并发滚动执行，单台异常不阻塞其余机器；远端需已部署 systemd 维护服务。
                  {release
                    ? ` 发行包组件：面板 / Agent ${release.version} · Xray ${release.xray || "未知"} · Mihomo ${release.mihomo || "未知"}`
                    : ""}
                </p>
              </div>
            )}
          </div>
        )}
      </div>

      {fleetTable(
        "VPS 列表",
        <table className="data-table [&_td]:align-top">
          <thead>
            <tr>
              <th>VPS</th>
              <th>状态</th>
              <th>网卡速率</th>
              <th>周期用量</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            {slice(filteredVps).map((r) => {
              const m = metrics([r], now);
              return (
                <tr key={r.id}>
                  <td data-label="VPS">
                    <label className="flex items-center gap-2 font-semibold text-foreground">
                      <input
                        type="checkbox"
                        aria-label={`选择 VPS ${r.name}`}
                        checked={selected.includes(r.id)}
                        onChange={() =>
                          toggle(r.id, selected, setSelected)
                        }
                      />
                      <span>{r.name}</span>
                    </label>
                    <div className="ml-6 mt-1 space-y-0.5 text-xs text-muted-foreground">
                      <p className="mono max-w-56 break-all text-[11px]">
                        {r.url}
                      </p>
                      <Versions remote={r} />
                    </div>
                  </td>
                  <td data-label="状态" className="fleet-status-cell align-top">
                    <Status
                      tone={
                        health(r, now) === "在线" ? "good" : "warn"
                      }
                    >
                      {health(r, now)}
                    </Status>
                    {issues(r, now)[0]?.detail && (
                      <p className="mt-1.5 max-w-sm text-xs leading-relaxed text-muted-foreground">
                        {issues(r, now)[0]?.detail}
                      </p>
                    )}
                    <p className="mt-1 text-[11px] text-muted-foreground tabular-nums">
                      最近同步 {stamp(r.seen)}
                    </p>
                  </td>
                  <td
                    data-label="网卡速率"
                    className="whitespace-nowrap tabular-nums text-xs"
                  >
                    <span className="text-foreground">
                      ↓ {rate(m.rx, m.hosts > 0)}
                    </span>
                    <br />
                    <span className="text-muted-foreground">
                      ↑ {rate(m.tx, m.hosts > 0)}
                    </span>
                  </td>
                  <td data-label="周期用量" className="tabular-nums">
                    <span className="font-medium text-foreground">
                      {m.usage ? bytes(m.used) : "—"}
                    </span>
                    <p className="mt-0.5 text-[11px] text-muted-foreground">
                      {m.lines} 条代理累计
                    </p>
                  </td>
                  <td data-label="操作">
                    <Button
                      size="sm"
                      variant="outline"
                      onClick={() => setDetail(r.id)}
                    >
                      查看 VPS
                    </Button>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>,
      )}
    </>
  );
}

export function FleetVpsDetail({ view }: { view: FleetView }) {
  const {
    activeDetail, setDetail, now, busy, recheck, probeFeedback, navigate, setModal, networkTuning,
    run, prepareApply, jump, setMessage, refresh,
  } = view;
  if (!activeDetail) return null;
  return (
    <Modal
      drawer
      title={`VPS · ${activeDetail.name}`}
      close={() => setDetail(undefined)}
    >
      <div className="space-y-3 rounded-xl border border-border bg-muted/25 p-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <Status
            tone={health(activeDetail, now) === "在线" ? "good" : "warn"}
          >
            {health(activeDetail, now)}
          </Status>
          <CopyButton
            size="sm"
            value={activeDetail.url}
            label="复制面板地址"
          />
        </div>
        <p className="mono break-all text-xs text-foreground">
          {activeDetail.url}
        </p>
        <Versions remote={activeDetail} />
        <div className="grid gap-2 border-t border-border pt-2.5 text-[11px] text-muted-foreground sm:grid-cols-2">
          <span className="tabular-nums">
            最近同步：{stamp(activeDetail.seen)}
          </span>
          <span className="tabular-nums">
            Agent 上报：{stamp(activeDetail.snapshot?.agent_seen || 0)}
          </span>
        </div>
      </div>

      {issues(activeDetail, now).length > 0 && (
        <div className="space-y-3 rounded-xl border border-amber-500/30 bg-amber-500/10 p-4">
          {issues(activeDetail, now).map((issue, i) => (
            <div key={i}>
              <p className="text-xs font-semibold text-foreground">
                {issue.title}
              </p>
              <p className="mt-1 break-words text-xs leading-relaxed text-muted-foreground">
                {issue.detail}
              </p>
              {issue.evidence && (
                <details className="details details-compact mt-2.5">
                  <summary>自动检测详情</summary>
                  <p className="mt-2.5 whitespace-pre-wrap break-words text-xs leading-relaxed text-muted-foreground">
                    {issue.evidence}
                  </p>
                </details>
              )}
              {issue.probeLineId && (
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  className="mt-2"
                  disabled={busy}
                  onClick={() =>
                    void recheck(activeDetail, issue.probeLineId!)
                  }
                >
                  立即复查
                </Button>
              )}
            </div>
          ))}
        </div>
      )}

      {probeFeedback?.key.startsWith(`${activeDetail.id}:`) && (
        <p
          role="status"
          className="rounded-lg border border-border bg-muted/25 px-3 py-2 text-xs"
        >
          {probeFeedback.text}
        </p>
      )}

      {(() => {
        const n = localNode(activeDetail);
        if (!n) return null;
        const s = n.report.system ?? {},
          valid =
            connected(activeDetail, now) &&
            n.online &&
            recent(n.seen, remoteNow(activeDetail, now)) &&
            recent(s.sampled_at, remoteNow(activeDetail, now));
        return (
          <div className="space-y-3 rounded-xl border border-border bg-card p-4">
            <div className="flex items-center justify-between gap-2">
              <h4 className="text-xs font-semibold text-foreground">
                系统资源状态
              </h4>
              <span className="text-[11px] text-muted-foreground tabular-nums">
                采样 {stamp(s.sampled_at || 0)}
                {!valid && " · 已过期或未知"}
              </span>
            </div>
            <SystemResources system={s} fresh={valid} inline />
              {n.report.error && (
                <p
                  role="alert"
                  className="rounded-lg border border-destructive/25 bg-destructive/10 p-2.5 text-xs text-destructive sm:col-span-3"
                >
                  {n.report.error}
                </p>
              )}
          </div>
        );
      })()}

      <div className="space-y-2.5">
        <h4 className="text-xs font-semibold text-muted-foreground">
          快捷运维与管理
        </h4>
        <div className="grid gap-2 sm:grid-cols-2">
          <Button
            type="button"
            className="justify-start"
            onClick={() => navigate("lines", activeDetail.id)}
          >
            <Network />
            管理代理
          </Button>
          <Button
            type="button"
            variant="outline"
            className="justify-start"
            onClick={() => navigate("externals", activeDetail.id)}
          >
            <Globe />
            管理外部代理
          </Button>
          <Button
            type="button"
            variant="outline"
            className="justify-start"
            onClick={() => {
              const remote = activeDetail;
              setDetail(undefined);
              setModal(
                <Diagnostics
                  nodes={remote.snapshot?.nodes || []}
                  request={remoteApi(remote.id)}
                  close={() => setModal(null)}
                />,
              );
            }}
          >
            <FileText />
            日志与诊断
          </Button>
          {(["resources", "rules"] as const).map((page) => (
            <Button key={page} asChild variant="outline" className="justify-start">
              <a href={`/admin?remote=${encodeURIComponent(activeDetail.id)}#${page}`}>
                {page === "resources" ? <Gauge /> : <Shield />}
                {page === "resources" ? "资源额度" : "网站规则"}
              </a>
            </Button>
          ))}
          <Button
            type="button"
            variant="outline"
            className="justify-start"
            disabled={busy}
            onClick={() => networkTuning([activeDetail])}
          >
            <Sliders />
            网络算法 / BBR
          </Button>
          <Button
            type="button"
            variant="outline"
            className="justify-start"
            disabled={busy}
            onClick={() =>
              void run(async () => {
                await prepareApply(activeDetail);
                setDetail(undefined);
              })
            }
          >
            <CheckCircle2 />
            预览并应用配置
          </Button>
          <Button
            type="button"
            variant="outline"
            className="justify-start"
            disabled={busy}
            onClick={() => void run(() => jump(activeDetail))}
          >
            <ExternalLink />
            免密进入面板
          </Button>
        </div>
      </div>

      <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-destructive/25 bg-destructive/5 p-4">
        <div className="space-y-0.5">
          <p className="text-xs font-semibold text-foreground">
            解除总控纳管
          </p>
          <p className="text-[11px] text-muted-foreground">
            仅移除管理绑定与授权，不会停止或卸载远端正在运行的代理。
          </p>
        </div>
        <Button
          type="button"
          variant="outline"
          className="border-destructive/40 text-destructive hover:bg-destructive/10 hover:text-destructive"
          disabled={busy}
          onClick={() => {
            if (
              window.confirm(
                `从总控移除 ${activeDetail.name}？会尝试撤销远端授权；远端不可达时仍移除本地记录，但无法确认远端授权及已有免密会话已失效。此操作不会卸载或停止远端代理。`,
              )
            )
              void run(async () => {
                const result = await api<{
                  remote_revoked?: boolean;
                  warning?: string;
                }>(`/fleet/${activeDetail.id}`, "DELETE");
                setMessage(
                  result.remote_revoked
                    ? `${activeDetail.name}：已从总控移除，远端授权已撤销。`
                    : `${activeDetail.name}：已从总控移除；远端授权及已有免密会话的撤销尚未确认。如远端仍在使用，请在该面板解除总控绑定。${result.warning ? `原因：${result.warning}` : ""}`,
                );
                setDetail(undefined);
                await refresh();
              });
          }}
        >
          从总控移除
        </Button>
      </div>
    </Modal>
  );
}
