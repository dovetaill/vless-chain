import { useState } from "react";
import { api, isAmbiguousError } from "../api";
import { requestId } from "../lib/utils";
import type { Line } from "../types";
import type { CoreChoice } from "./core-selector";
import { actions, connected, health, mismatch, type Remote } from "./fleet-state";
import { Modal, Status, errorText } from "./shared";
import { Badge } from "./ui/badge";

export function FleetBatchDialog({ action, targets, chosenLines, version, coreChoice, now, close, submitted }: {
  action: string; targets: Remote[]; chosenLines: { r: Remote; line: Line }[]; version: string;
  coreChoice: CoreChoice; now: number; close: () => void; submitted: (id: string, error?: string) => Promise<void>;
}) {
  const [id] = useState(requestId);
  const isLines = ["enable", "disable"].includes(action);
  const lineMap: Record<string, string[]> = {};
  if (isLines)
    for (const { r, line } of chosenLines)
      (lineMap[r.id] ||= []).push(line.id);
  const blocked = targets.filter(
    (r) =>
      !connected(r, now) ||
      (!isLines && !r.snapshot?.maintenance) ||
      (action === "restart-all" &&
        !r.snapshot?.maintenance_actions?.includes(action)) ||
      (action === "core-upgrade" &&
        !r.snapshot?.maintenance_actions?.includes(action)),
  );

  return (
    <Modal
      wide
      title={`确认${actions[action]}`}
      description={
        action === "core-upgrade"
          ? `并行更新 ${targets.length} 台 VPS 的 ${coreChoice.core.toUpperCase()} 内核至 ${version}（最多 10 台并发，UUID / 密钥与原链接保持不变）。${
              coreChoice.security_update && !coreChoice.rollback_safe
                ? "若切换失败且无法安全回退，将隔离代理内核并保留 Agent 心跳。"
                : "切换异常时自动尝试安全回退。"
            }`
          : `对以下 ${targets.length} 台 VPS${
              isLines ? `（共 ${chosenLines.length} 条代理）` : ""
            } 执行${actions[action]}${
              action === "upgrade"
                ? `（目标 v${version}，保留已独立指定的内核版本）`
                : ""
            }。最多 5 台并发滚动执行，单台异常不会阻塞其余机器。`
      }
      submit={
        blocked.length === targets.length ||
        (action === "upgrade" && !version)
          ? undefined
          : "确认执行"
      }
      close={close}
      action={async () => {
        let uncertain: string | undefined;
        try {
          await api("/fleet/batch", "POST", {
            id,
            targets: targets.map((r) => r.id),
            action,
            version,
            ...(action === "core-upgrade" ? coreChoice : {}),
            lines: lineMap,
          }, AbortSignal.timeout(30_000));
        } catch (e) {
          if (!isAmbiguousError(e)) throw e;
          uncertain = errorText(e);
        }
        close();
        await submitted(id, uncertain);
      }}
    >
      <div className="flex flex-wrap items-center gap-2 text-xs">
        <Badge variant="primary" appearance="light" size="sm">
          已选 {targets.length} 台 VPS
        </Badge>
        {isLines && (
          <Badge variant="info" appearance="light" size="sm">
            共 {chosenLines.length} 条代理
          </Badge>
        )}
        {version && ["upgrade", "core-upgrade"].includes(action) && (
          <Badge variant="secondary" appearance="light" size="sm">
            目标 {action === "core-upgrade" ? `${coreChoice.core.toUpperCase()} ${version}` : `v${version}`}
          </Badge>
        )}
        {blocked.length > 0 && (
          <Badge variant="warning" appearance="light" size="sm">
            {blocked.length} 台存在前置限制
          </Badge>
        )}
      </div>

      <div className="max-h-72 overflow-y-auto rounded-lg border border-border">
        <table className="data-table">
          <thead>
            <tr>
              <th>目标 VPS</th>
              <th>在线状态</th>
              <th>
                {isLines
                  ? "涉及代理"
                  : action === "upgrade"
                    ? "版本对比"
                    : action === "core-upgrade"
                      ? "目标内核"
                      : "当前组件"}
              </th>
            </tr>
          </thead>
          <tbody>
            {targets.map((r) => {
              const statusLabel = health(r, now);
              const panelVer = r.snapshot?.version || "未知";
              const agentVer = r.snapshot?.agent_version || "未知";
              const alreadyLatest =
                action === "upgrade" &&
                !!version &&
                panelVer === version &&
                agentVer === version;
              const hostLines = isLines
                ? chosenLines
                    .filter((v) => v.r.id === r.id)
                    .map((v) => v.line.name)
                : [];
              return (
                <tr key={r.id}>
                  <td>
                    <strong className="font-semibold text-foreground">
                      {r.name}
                    </strong>
                    <p className="mono mt-0.5 text-[11px] text-muted-foreground break-all">
                      {r.url}
                    </p>
                  </td>
                  <td className="whitespace-nowrap">
                    <Status tone={statusLabel === "在线" ? "good" : "warn"}>
                      {statusLabel}
                    </Status>
                  </td>
                  <td>
                    {isLines ? (
                      <p className="text-xs leading-relaxed text-muted-foreground">
                        {hostLines.join("、")}
                      </p>
                    ) : action === "upgrade" ? (
                      <div className="flex flex-wrap items-center gap-1.5 text-xs tabular-nums">
                        <span className="text-muted-foreground">
                          {panelVer}
                          {mismatch(r) ? ` (Agent ${agentVer})` : ""}
                        </span>
                        <span className="text-muted-foreground">→</span>
                        <span className="font-semibold text-foreground">
                          {version || "待获取"}
                        </span>
                        {alreadyLatest && (
                          <Badge variant="success" appearance="light" size="xs">
                            已是最新
                          </Badge>
                        )}
                      </div>
                    ) : action === "core-upgrade" ? (
                      <span className="mono text-xs font-medium">
                        {coreChoice.core.toUpperCase()} {version}
                      </span>
                    ) : (
                      <span className="text-xs text-muted-foreground tabular-nums">
                        面板 {panelVer} · Agent {agentVer}
                      </span>
                    )}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>

      {blocked.length > 0 && (
        <p
          role="alert"
          className="rounded-lg border border-amber-500/30 bg-amber-500/10 p-3 text-xs leading-relaxed text-amber-800 dark:text-amber-300"
        >
          {blocked.length < targets.length
            ? "以下 VPS 将独立记录处理结果，其余继续执行："
            : "无法执行："}
          {blocked
            .map(
              (r) =>
                `${r.name}（${
                  !connected(r, now)
                    ? "失联或数据过期"
                    : !r.snapshot?.maintenance
                      ? "尚未安装维护组件"
                      : action === "core-upgrade"
                        ? "请先更新维护组件以支持独立内核升级"
                        : "请先升级以支持整套重启"
                }）`,
            )
            .join("、")}
          。
        </p>
      )}
    </Modal>
  );
}
