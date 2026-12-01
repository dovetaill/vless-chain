import { useState } from "react";
import { ShieldCheck, Wrench } from "lucide-react";
import { api, remoteApi } from "../api";
import { decideCore } from "./fleet-decisions";
import { Diagnostics } from "./diagnostics";
import { Button } from "./ui/button";
import { Progress } from "./ui/progress";
import { Card, CardContent, CardHeader, CardTitle } from "./ui/card";
import { Pagination, Modal, Status, stamp } from "./shared";
import {
  PAGE_SIZE,
  actions,
  statuses,
  verificationFailed,
  verificationDetail,
  maintenanceSucceeded,
  taskStatus,
} from "./fleet-state";
import type { FleetView } from "./use-fleet";


export function FleetTasks({ view }: { view: FleetView }) {
  const {
    showTaskHistory, setShowTaskHistory, setPage, slice, visibleTasks, setTaskId, busy, archiveTask, lookup,
    currentPage,
  } = view;
  return (
    <Card className="fleet-tasks">
      {lookup && <div className="flex flex-wrap items-center gap-2 p-3 text-xs">
        <span>待核对任务：{lookup.id}</span>
        <Button variant="outline" size="sm" onClick={() => setTaskId(lookup.id)}>查询原任务</Button>
      </div>}
      <CardHeader>
        <CardTitle>维护任务</CardTitle>
        <label className="flex items-center gap-2 text-xs font-medium text-muted-foreground">
          <input
            type="checkbox"
            checked={showTaskHistory}
            onChange={(e) => {
              setShowTaskHistory(e.target.checked);
              setPage(1);
            }}
          />
          显示历史任务
        </label>
      </CardHeader>
      <CardContent>
        {slice(visibleTasks).map((t) => (
          <div key={t.id} className="fleet-task-row">
            <div className="min-w-0 flex-1">
              <div className="fleet-task-title">
                <span className="fleet-task-icon">
                  <Wrench aria-hidden="true" />
                </span>
                <strong className="font-semibold text-foreground">
                  {actions[t.action] || t.action}
                </strong>
                <Status
                  tone={
                    t.state === "succeeded"
                      ? taskStatus(t) === "成功"
                        ? "good"
                        : "warn"
                      : ["paused", "failed", "completed"].includes(t.state)
                        ? "warn"
                        : "muted"
                  }
                >
                  {taskStatus(t)}
                </Status>
                {t.archived && <Status>已归档</Status>}
              </div>
              <p className="text-xs text-muted-foreground tabular-nums">
                {stamp(t.at || 0)} · {t.targets.length} 台 VPS · 维护完成{" "}
                {t.targets.filter(maintenanceSucceeded).length} 台 ·
                验证未通过 {t.targets.filter(verificationFailed).length} 台
              </p>
            </div>
            <div className="flex shrink-0 items-center gap-2">
              <Button
                size="sm"
                variant="outline"
                onClick={() => setTaskId(t.id)}
              >
                查看任务
              </Button>
              {!t.archived && t.state !== "running" && (
                <Button
                  size="sm"
                  variant="ghost"
                  disabled={busy}
                  onClick={() => archiveTask(t)}
                >
                  移入历史
                </Button>
              )}
            </div>
          </div>
        ))}
        {!visibleTasks.length && (
          <div className="fleet-empty">
            <ShieldCheck aria-hidden="true" />
            <p>暂无待处理维护任务</p>
            <span>已完成或归档的记录可勾选「显示历史任务」查看。</span>
          </div>
        )}
      </CardContent>
      <Pagination pageSize={PAGE_SIZE} showPageSize
        total={visibleTasks.length}
        page={currentPage}
        change={setPage}
      />
    </Card>
  );
}

export function FleetTaskDetail({ view }: { view: FleetView }) {
  const [decisionNotice, setDecisionNotice] = useState("");
  const {
    setTaskId, error, activeTask, remotes, busy, run, setMessage, refresh, setModal,
    setSelectedLines, navigate, setSelected, setIncludeLocal, archiveTask, lookup, setLookup, taskId, connectionError,
  } = view;
  if (!taskId) return null;
  return (
    <Modal drawer title="批量任务进度" close={() => setTaskId(undefined)}>
      {decisionNotice && <p role="status" className="text-xs text-muted-foreground">{decisionNotice}</p>}
      {error && (
        <p
          role="alert"
          className="rounded-lg border border-destructive/25 bg-destructive/10 p-3 text-xs text-destructive"
        >
          {error}
        </p>
      )}
      {activeTask ? (
        <>
          <div className="space-y-2.5 rounded-xl border border-border bg-muted/25 p-4">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h3 className="text-sm font-semibold text-foreground">
                {actions[activeTask.action] || activeTask.action}
              </h3>
              <div className="flex items-center gap-1.5">
                <Status
                  tone={
                    activeTask.state === "succeeded"
                      ? taskStatus(activeTask) === "成功"
                        ? "good"
                        : "warn"
                      : ["paused", "failed", "completed"].includes(
                            activeTask.state,
                          )
                        ? "warn"
                        : "muted"
                  }
                >
                  {taskStatus(activeTask)}
                </Status>
                {activeTask.archived && <Status>已归档</Status>}
              </div>
            </div>
            {activeTask.version && (
              <p className="text-xs text-muted-foreground">
                目标版本 <strong className="text-foreground">{activeTask.version}</strong>
              </p>
            )}
            <Progress
              value={
                activeTask.targets.length
                  ? (activeTask.targets.filter((t) =>
                      activeTask.action === "core-upgrade"
                        ? t.state === "succeeded"
                        : maintenanceSucceeded(t),
                    ).length /
                      activeTask.targets.length) *
                    100
                  : 0
              }
              className="h-1.5"
            />
            <p className="text-xs text-muted-foreground tabular-nums">
              维护完成{" "}
              {
                activeTask.targets.filter((t) =>
                  activeTask.action === "core-upgrade"
                    ? t.state === "succeeded"
                    : maintenanceSucceeded(t),
                ).length
              }{" "}
              / {activeTask.targets.length}
              {` · 验证未通过 ${activeTask.targets.filter(verificationFailed).length}`}
              {` · 操作失败 ${activeTask.targets.filter((t) => t.state === "failed" && !verificationFailed(t)).length}`}
            </p>
          </div>

          <div className="space-y-3">
            {activeTask.targets.map((t) => {
              const remote = remotes.find((r) => r.id === t.id);
              const verifyFailed = verificationFailed(t);
              const verifyPending =
                t.id !== "local" &&
                maintenanceSucceeded(t) &&
                t.result?.verification?.state === "pending";
              const maintenanceDone =
                activeTask.action === "core-upgrade"
                  ? t.state === "succeeded"
                  : maintenanceSucceeded(t);
              const issue = verifyFailed
                ? verificationDetail(t) || t.result?.error
                : t.error || t.result?.error;
              const targetName =
                t.id === "local" ? "本机（主控）" : remote?.name || t.id;
              return (
                <section
                  key={t.id}
                  className="min-w-0 space-y-3 rounded-xl border border-border bg-card p-4"
                  aria-label={`VPS 任务：${targetName}`}
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <h4 className="break-all text-sm font-semibold text-foreground">
                      {targetName}
                    </h4>
                    <Status
                      tone={
                        verifyFailed || verifyPending
                          ? "warn"
                          : t.state === "failed"
                            ? "bad"
                            : t.state === "succeeded"
                              ? "good"
                              : "muted"
                      }
                    >
                      {verifyFailed
                        ? activeTask.action === "core-upgrade"
                          ? t.auto_verify
                            ? "此 VPS 验收未通过"
                            : "连接未通过 · 后续已暂停"
                          : activeTask.archived
                            ? "维护完成 · 验证未通过"
                            : "维护完成 · 自动复查中"
                        : verifyPending
                          ? "维护完成 · 等待连接验证"
                          : statuses[t.state] || t.state}
                    </Status>
                  </div>

                  <div className="grid gap-2 rounded-lg bg-muted/30 p-3 text-xs sm:grid-cols-2">
                    <p>
                      组件维护：
                      <span
                        className={
                          maintenanceDone
                            ? "font-medium text-emerald-600 dark:text-emerald-400"
                            : ""
                        }
                      >
                        {maintenanceDone
                          ? "已完成"
                          : statuses[t.result?.maintenance_state || t.state] ||
                            t.state}
                      </span>
                    </p>
                    <p>
                      后续验证：
                      {t.id === "local"
                        ? "请查看本机网络设置结果"
                        : verifyFailed
                          ? "未通过"
                          : t.result?.verification?.state === "succeeded"
                            ? "已通过"
                            : activeTask.action === "core-upgrade"
                              ? t.result?.verification?.state === "manual"
                                ? "需人工核对"
                                : "等待原链接验证"
                              : "等待自动验证"}
                    </p>
                  </div>

                  {t.result?.after && (
                    <div className="flex flex-wrap gap-x-4 gap-y-1 text-xs text-muted-foreground">
                      {Object.entries(t.result.after).map(([k, value]) => (
                        <span key={k}>
                          {(
                            {
                              panel: "控制台",
                              agent: "Agent",
                              chainctl: "管理命令",
                            } as Record<string, string>
                          )[k] || k}{" "}
                          <strong className="text-foreground">{value}</strong>
                        </span>
                      ))}
                    </div>
                  )}

                  {t.result?.network && (
                    <div className="space-y-1 text-xs text-muted-foreground">
                      <p>
                        系统默认：{t.result.network.after.congestion_control} +{" "}
                        {t.result.network.after.qdisc}
                      </p>
                      <p>
                        网卡实际队列：
                        {t.result.network.after.interfaces
                          .map((q) => `${q.dev} / ${q.parent}: ${q.kind}`)
                          .join("；") || "未知"}
                      </p>
                      <p>
                        {t.result.network.after.warning ||
                          "未重启服务器或服务；现有连接与监听器不会自动切换 TCP 算法。"}
                      </p>
                    </div>
                  )}

                  {remote &&
                    activeTask.action === "core-upgrade" &&
                    t.state === "awaiting_verification" &&
                    t.auto_verify &&
                    t.result?.verification?.state !== "manual" && (
                      <p className="text-xs text-muted-foreground">
                        自动验收中 ·{" "}
                        {t.result?.verification?.detail || "等待原任务回执"}
                      </p>
                    )}

                  {remote &&
                    activeTask.action === "core-upgrade" &&
                    t.state === "awaiting_verification" &&
                    (!t.auto_verify ||
                      t.result?.verification?.state === "manual") && (
                      <div className="space-y-2">
                        <p className="text-xs">
                          {t.result?.verification?.detail ||
                            "请用原链接确认实际连接、旧客户端及需要的 UDP 功能。"}
                        </p>
                        <div className="flex flex-wrap gap-2">
                          {(["core-confirm", "core-reject"] as const).map(
                            (action) => (
                              <Button
                                key={action}
                                size="sm"
                                variant={
                                  action === "core-confirm"
                                    ? "primary"
                                    : "outline"
                                }
                                disabled={busy}
                                onClick={() => {
                                  if (
                                    window.confirm(
                                      action === "core-confirm"
                                        ? "确认已使用升级前的原链接完成实际传输验证？"
                                        : "将这台 VPS 的链接验收记为失败？Agent 和现有服务继续运行。",
                                    )
                                  )
                                    void run(async () => {
                                      setDecisionNotice("");
                                      const result = await decideCore(remote.id, t.task_id!, action, activeTask.core);
                                      if (result) setDecisionNotice(`${remote.name}：${result}`);
                                      await refresh();
                                    });
                                }}
                              >
                                {action === "core-confirm"
                                  ? "原链接已验证，继续"
                                  : "报告链接验证失败"}
                              </Button>
                            ),
                          )}
                        </div>
                      </div>
                    )}

                  {issue ? (
                    <div className="rounded-lg border border-amber-500/30 bg-amber-500/10 p-3 text-xs leading-relaxed text-amber-800 dark:text-amber-200">
                      <p className="font-semibold">
                        {verifyFailed
                          ? activeTask.action === "core-upgrade"
                            ? t.auto_verify
                              ? "此 VPS 内核验证失败"
                              : "内核验证失败，批次已暂停"
                            : "组件维护成功，后续连接检查未通过"
                          : "操作未完成"}
                      </p>
                      <p className="mt-1 whitespace-pre-wrap break-words">
                        {issue}
                      </p>
                      {verifyFailed &&
                        !activeTask.archived &&
                        activeTask.action !== "core-upgrade" && (
                          <p className="mt-2">
                            系统会自动复查连接，不会重复升级，也不阻塞其他 VPS。
                            {t.result?.verification?.retry_at
                              ? `下次复查：${stamp(t.result.verification.retry_at)}`
                              : ""}
                          </p>
                        )}
                    </div>
                  ) : (
                    (t.result?.verification?.state === "succeeded"
                      ? t.result.verification.detail
                      : t.result?.detail) && (
                      <p className="whitespace-pre-wrap break-words text-xs text-muted-foreground">
                        {t.result?.verification?.state === "succeeded"
                          ? t.result.verification.detail
                          : t.result?.detail}
                      </p>
                    )
                  )}

                  <div className="flex flex-wrap gap-2">
                    {remote &&
                      maintenanceDone &&
                      !["enable", "disable", "core-upgrade"].includes(
                        activeTask.action,
                      ) &&
                      !activeTask.archived && (
                        <Button
                          type="button"
                          size="sm"
                          variant="outline"
                          disabled={busy || verifyPending}
                          onClick={() =>
                            void run(async () => {
                              await api(
                                `/fleet/batch/${activeTask.id}/verify/${t.id}`,
                                "POST",
                                {},
                              );
                              await refresh();
                            })
                          }
                        >
                          {verifyPending ? "等待连接复查" : "立即复查连接"}
                        </Button>
                      )}
                    {remote && (
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        onClick={() => {
                          const returnTask = activeTask.id;
                          setTaskId(undefined);
                          setModal(
                            <Diagnostics
                              nodes={remote.snapshot?.nodes || []}
                              request={remoteApi(remote.id)}
                              close={() => {
                                setModal(null);
                                setTaskId(returnTask);
                              }}
                            />,
                          );
                        }}
                      >
                        查看此 VPS 日志
                      </Button>
                    )}
                  </div>
                </section>
              );
            })}
          </div>

          {!activeTask.archived &&
            ["paused", "completed"].includes(activeTask.state) && (
              <div className="space-y-1.5 rounded-xl border border-amber-500/30 bg-amber-500/10 p-4 text-xs leading-relaxed text-amber-800 dark:text-amber-200">
                <p className="font-semibold">
                  {activeTask.state === "paused"
                    ? activeTask.targets.some((t) => t.auto_verify)
                      ? "部分 VPS 等待验收结果"
                      : "批次已暂停，未执行的 VPS 仍等待继续"
                    : "维护已结束，请查看各 VPS 的独立结果"}
                </p>
                <p>
                  {activeTask.targets.some(verificationFailed)
                    ? "已完成的维护不会重做，连接会自动复查；继续任务只处理未完成的 VPS。"
                    : activeTask.targets.some((t) => t.state === "failed")
                      ? "先排查失败原因。核对原任务不会重新执行已失败操作；确需重试时选择失败对象新建任务。"
                      : "操作结果尚未确认。请先核对原任务，确认成功后继续后续 VPS。"}
                </p>
                <p>
                  等待执行：
                  {activeTask.targets
                    .filter((t) => t.state === "pending")
                    .map(
                      (t) =>
                        remotes.find((r) => r.id === t.id)?.name || t.id,
                    )
                    .join("、") || "无"}
                </p>
              </div>
            )}

          {activeTask.archived && (
            <p className="rounded-lg border border-border bg-muted/25 p-3 text-xs text-muted-foreground">
              此任务已忽略并归档，保留原始结果，不再继续后续 VPS。归档不代表线路问题已修复。
            </p>
          )}

          <div className="flex flex-wrap gap-2">
            {!activeTask.archived &&
              ["paused", "completed"].includes(activeTask.state) &&
              activeTask.targets.some(
                (t) => t.state === "failed" && !verificationFailed(t),
              ) && (
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  onClick={() => {
                    const ids = activeTask.targets
                      .filter(
                        (t) =>
                          ["failed", "pending"].includes(t.state) &&
                          (t.auto_verify || !verificationFailed(t)),
                      )
                      .map((t) => t.id);
                    if (["enable", "disable"].includes(activeTask.action)) {
                      setSelectedLines(
                        ids.flatMap((id) =>
                          (activeTask.lines?.[id] || []).map(
                            (line) => `${id}:${line}`,
                          ),
                        ),
                      );
                      navigate("lines");
                    } else {
                      setSelected(ids.filter((id) => id !== "local"));
                      if (activeTask.action === "network-tune")
                        setIncludeLocal(ids.includes("local"));
                      navigate("vps");
                    }
                    setTaskId(undefined);
                    setMessage(
                      "已选择失败及未执行对象。请核对选择范围，再提交新任务；未知结果不会自动重试。",
                    );
                  }}
                >
                  选择失败及未执行对象
                </Button>
              )}

            {!activeTask.archived &&
              ["paused", "completed"].includes(activeTask.state) && (
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  disabled={busy}
                  onClick={() =>
                    void run(async () => {
                      await api(
                        `/fleet/batch/${activeTask.id}/resume`,
                        "POST",
                        {},
                      );
                      await refresh();
                    })
                  }
                >
                  {activeTask.targets.some((t) => t.state === "pending")
                    ? "继续未执行任务"
                    : "重新核对原任务结果"}
                </Button>
              )}

            {!activeTask.archived && activeTask.state !== "running" && (
              <Button
                type="button"
                size="sm"
                variant="ghost"
                disabled={busy}
                onClick={() => archiveTask(activeTask)}
              >
                忽略并归档
              </Button>
            )}
          </div>
        </>
      ) : (
        <p className="text-xs text-muted-foreground">
          {lookup?.id === taskId
            ? Date.now() - lookup.since >= 600_000
              ? "暂未查到原任务记录，提交结果仍待核对。"
              : "连接中断，正在按原任务 ID 查询结果"
            : "任务已提交，正在等待同步结果；关闭后可在维护任务中继续查看。"}
          <br />任务 ID: {taskId}
          {lookup?.id === taskId && <>
            <br />{connectionError || lookup.error}
            <Button type="button" size="sm" variant="outline" onClick={() => {
              setLookup({ ...lookup, since: Date.now() });
              void run(() => refresh());
            }}>继续查询</Button>
          </>}
        </p>
      )}
    </Modal>
  );
}
