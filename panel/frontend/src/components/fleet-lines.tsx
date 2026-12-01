import { remoteApi } from "../api";
import { LineEditor } from "./line-editor";
import { errorText, Status, bytes, stamp } from "./shared";
import {
  Activity,
  CheckCircle2,
  FileText,
  Gauge,
  MoreHorizontal,
  Pencil,
  Power,
  Share2,
  Shield,
  Trash2,
} from "lucide-react";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "./ui/dropdown-menu";
import { FleetLineBatch } from "./fleet-line-batch";
import { Button } from "./ui/button";
import { Badge } from "./ui/badge";
import { actions, connected, latestCheck, lineRateValid, lineStatus } from "./fleet-state";
import { rate, lineStatusTone, fleetTable, lineKey } from "./fleet-display";
import type { FleetView } from "./use-fleet";


export function FleetLineList({ view }: { view: FleetView }) {
  const {
    busy, run, openLine, chosenLines, setSelectedLines, selectedLines, slice, filteredLines, batch,
    setModal, close, refresh, exportLines, now, toggle, recheck, probeFeedback, lineAction,
    prepareApply, remove,
  } = view;
  return (
    <>
      <div className="sticky top-0 z-10 flex flex-wrap items-center gap-2 border-b border-border bg-card px-5 py-3">
        <span className="mr-1 text-xs font-medium text-foreground">
          已选 {chosenLines.length} 条代理 /{" "}
          {new Set(chosenLines.map((v) => v.r.id)).size} 台
          VPS（含隐藏项）
        </span>
        <Button
          size="sm"
          variant="outline"
          onClick={() =>
            setSelectedLines([
              ...new Set([
                ...selectedLines,
                ...slice(filteredLines).map((v) => lineKey(v.r, v.line)),
              ]),
            ])
          }
        >
          选择本页
        </Button>
        <Button
          size="sm"
          variant="outline"
          onClick={() =>
            setSelectedLines([
              ...new Set([
                ...selectedLines,
                ...filteredLines.map((v) => lineKey(v.r, v.line)),
              ]),
            ])
          }
        >
          选择全部筛选结果
        </Button>
        <Button
          size="sm"
          variant="ghost"
          disabled={!chosenLines.length}
          onClick={() => setSelectedLines([])}
        >
          清空选择
        </Button>
        {["enable", "disable"].map((action) => (
          <Button
            key={action}
            size="sm"
            variant="outline"
            disabled={busy || !chosenLines.length}
            onClick={() => batch(action)}
          >
            {actions[action]}
          </Button>
        ))}
        <Button
          size="sm"
          variant="outline"
          disabled={busy || !chosenLines.length}
          onClick={() =>
            setModal(
              <FleetLineBatch
                targets={chosenLines}
                action="limits"
                close={close}
                saved={async () => {
                  await refresh();
                  setSelectedLines([]);
                }}
              />,
            )
          }
        >
          额度 / 限速
        </Button>
        <Button
          size="sm"
          variant="outline"
          disabled={busy || !chosenLines.length}
          onClick={exportLines}
        >
          导出
        </Button>
        <Button
          size="sm"
          variant="outline"
          disabled={
            busy ||
            !chosenLines.length ||
            chosenLines.some(
              (t) => t.line.customer_plan_id && t.line.enabled,
            )
          }
          onClick={() =>
            setModal(
              <FleetLineBatch
                targets={chosenLines}
                action="delete"
                close={close}
                saved={async () => {
                  await refresh();
                  setSelectedLines([]);
                }}
              />,
            )
          }
        >
          删除
        </Button>
        {chosenLines.some(
          (t) => t.line.customer_plan_id && t.line.enabled,
        ) && (
          <span className="text-xs text-muted-foreground">
            启用中的套餐线路请先停用后再删除。
          </span>
        )}
      </div>

      {fleetTable(
        "代理列表",
        <table className="data-table">
          <thead>
            <tr>
              <th>选择 / 代理</th>
              <th>VPS</th>
              <th>状态</th>
              <th>代理速率 / 周期用量</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            {slice(filteredLines).map(({ r, line }) => {
              const t = line.traffic,
                valid = lineRateValid(r, line, now);
              const statusText = lineStatus(r, line, now);
              return (
                <tr key={lineKey(r, line)}>
                  <td data-label="代理">
                    <label className="flex items-center gap-2 font-medium text-foreground">
                      <input
                        type="checkbox"
                        aria-label={`选择代理 ${r.name} / ${line.name}`}
                        checked={selectedLines.includes(lineKey(r, line))}
                        onChange={() =>
                          toggle(
                            lineKey(r, line),
                            selectedLines,
                            setSelectedLines,
                          )
                        }
                      />
                      <span>{line.name}</span>
                    </label>
                  </td>
                  <td data-label="所属 VPS" className="text-xs font-medium">
                    {r.name}
                  </td>
                  <td data-label="状态 / 探测" className="fleet-status-cell">
                    <Status tone={lineStatusTone(statusText)}>
                      {statusText}
                    </Status>
                    <p className="mt-1 text-[11px] text-muted-foreground tabular-nums">
                      {latestCheck(r, line)
                        ? `最近探测 ${stamp(latestCheck(r, line)!.checked_at)}`
                        : "尚无探测记录"}
                    </p>
                    {latestCheck(r, line) && (
                      <details className="details-inline mt-1.5">
                        <summary>
                          探测结果详情
                        </summary>
                        <p className="mt-1.5 max-w-64 whitespace-normal break-words rounded-md border border-border/70 bg-muted/35 px-2.5 py-2 text-xs leading-relaxed text-muted-foreground">
                          {latestCheck(r, line)!.ok ? "通过" : "失败"} ·{" "}
                          {latestCheck(r, line)!.latency_ms != null
                            ? `${latestCheck(r, line)!.latency_ms} ms · `
                            : ""}
                          {latestCheck(r, line)!.detail}
                        </p>
                      </details>
                    )}
                    {line.enabled && line.sync_status === "synced" && (
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        className="mt-2"
                        disabled={
                          busy ||
                          !connected(r, now) ||
                          line.rental_status !== "active"
                        }
                        onClick={() => void recheck(r, line.id)}
                      >
                        立即复查
                      </Button>
                    )}
                    {probeFeedback?.key === lineKey(r, line) && (
                      <p role="status" className="mt-1.5 text-xs text-muted-foreground">
                        {probeFeedback.text}
                      </p>
                    )}
                  </td>
                  <td
                    data-label="速率 / 用量"
                    className="whitespace-nowrap tabular-nums text-xs"
                  >
                    <span className="font-medium text-foreground">
                      ↓ {rate(t?.download_bps || 0, valid)} / ↑{" "}
                      {rate(t?.upload_bps || 0, valid)}
                    </span>
                    <p className="mt-0.5 text-[11px] text-muted-foreground">
                      {t ? bytes(t.upload + t.download) : "尚无用量"} ·{" "}
                      {line.limits.monthly_gib
                        ? `额度 ${line.limits.monthly_gib} GiB`
                        : "不限量"}
                    </p>
                    <p className="text-[11px] text-muted-foreground">
                      采样 {stamp(t?.sampled_at || 0)}
                      {!valid && " · 无有效速率"}
                    </p>
                  </td>
                  <td data-label="操作">
                    <div className="flex items-center gap-1.5">
                      <Button
                        size="sm"
                        variant="outline"
                        disabled={busy}
                        onClick={() =>
                          void run(() => openLine(r, line))
                        }
                      >
                        编辑
                      </Button>
                      <DropdownMenu>
                        <DropdownMenuTrigger asChild>
                          <Button
                            variant="ghost"
                            size="sm"
                            mode="icon"
                            aria-label={`${r.name} / ${line.name} 更多操作`}
                            disabled={busy}
                          >
                            <MoreHorizontal className="size-4" />
                          </Button>
                        </DropdownMenuTrigger>
                        <DropdownMenuContent
                          align="end"
                          collisionPadding={8}
                          className="min-w-50"
                        >
                          <DropdownMenuItem
                            onSelect={() =>
                              void run(() =>
                                lineAction(r, line, "toggle"),
                              )
                            }
                          >
                            <Power />
                            {line.enabled
                              ? "手动停用"
                              : "解除手动停用"}
                          </DropdownMenuItem>
                          <DropdownMenuItem
                            onSelect={() =>
                              void run(() =>
                                lineAction(r, line, "limits"),
                              )
                            }
                          >
                            <Gauge />
                            调整额度 / 限速
                          </DropdownMenuItem>
                          <DropdownMenuItem
                            disabled={!line.published || !line.enabled}
                            onSelect={() =>
                              void run(() =>
                                lineAction(r, line, "share"),
                              )
                            }
                          >
                            <Share2 />
                            分享配置
                          </DropdownMenuItem>
                          <DropdownMenuItem
                            onSelect={() =>
                              void run(() =>
                                lineAction(r, line, "access"),
                              )
                            }
                          >
                            <Shield />
                            网站 / 端口 / 连接限制
                          </DropdownMenuItem>
                          <DropdownMenuSeparator />
                          <DropdownMenuItem
                            disabled={!line.published || !line.enabled}
                            onSelect={() =>
                              void run(() =>
                                lineAction(r, line, "probe"),
                              )
                            }
                          >
                            <Activity />
                            检查连接
                          </DropdownMenuItem>
                          <DropdownMenuItem
                            onSelect={() =>
                              void run(() =>
                                lineAction(r, line, "diagnostics"),
                              )
                            }
                          >
                            <FileText />
                            日志与诊断
                          </DropdownMenuItem>
                          <DropdownMenuItem
                            onSelect={() =>
                              void run(() => prepareApply(r))
                            }
                          >
                            <CheckCircle2 />
                            应用配置修改
                          </DropdownMenuItem>
                          {(!line.customer_plan_id || !line.enabled) && (
                            <>
                              <DropdownMenuSeparator />
                              <DropdownMenuItem
                                variant="destructive"
                                onSelect={() => remove(r, line)}
                              >
                                <Trash2 />
                                删除代理
                              </DropdownMenuItem>
                            </>
                          )}
                        </DropdownMenuContent>
                      </DropdownMenu>
                    </div>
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

export function FleetExternals({ view }: { view: FleetView }) {
  const {
    busy, run, openExternal, slice, now, remove, externals,
  } = view;
  return (
    <>
      {fleetTable(
        "外部代理列表",
        <table className="data-table">
          <thead>
            <tr>
              <th>名称</th>
              <th>协议 / 地址</th>
              <th>所属 VPS</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            {slice(externals).map(({ r, external: e, protocol, target }) => (
              <tr key={`${r.id}:${e.id}`}>
                <td data-label="外部代理" className="font-medium">
                  {e.name}
                </td>
                <td data-label="协议 / 地址">
                  <div className="flex flex-wrap items-center gap-2">
                    <Badge variant="primary" appearance="light" size="sm">
                      {protocol}
                    </Badge>
                    <span className="mono break-all text-xs text-muted-foreground">
                      {target}
                    </span>
                  </div>
                </td>
                <td data-label="所属 VPS">
                  <span className="text-xs font-medium">{r.name}</span>
                  {!connected(r, now) && (
                    <p className="text-[11px] text-muted-foreground">
                      数据可能已过期
                    </p>
                  )}
                </td>
                <td data-label="操作">
                  <div className="flex gap-1.5">
                    <Button
                      size="sm"
                      variant="outline"
                      disabled={busy}
                      onClick={() => void run(() => openExternal(r, e))}
                    >
                      <Pencil />
                      编辑
                    </Button>
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={busy}
                      onClick={() => remove(r, undefined, e)}
                    >
                      删除
                    </Button>
                  </div>
                </td>
              </tr>
            ))}
          </tbody>
        </table>,
      )}
    </>
  );
}

export function FleetLineEditor({ view }: { view: FleetView }) {
  const {
    prepareApply, editor, setEditor, markPending, setMessage, freshState, setError,
  } = view;
  if (!editor) return null;
  return (
    <LineEditor
      line={editor.line}
      state={editor.state}
      remoteName={editor.remote.name}
      defaultHost={new URL(editor.remote.url).hostname.replace(
        /^\[|\]$/g,
        "",
      )}
      request={remoteApi(editor.remote.id)}
      close={() => setEditor(undefined)}
      ensureLocalServer={async () => {
        const node = editor.state.nodes.find(
          (n) => n.id === editor.state.local_node_id,
        );
        if (!node?.online)
          throw new Error("远端 Agent 尚未在线，请先修复服务。");
        return node;
      }}
      saved={async () => {
        const r = editor.remote;
        setEditor(undefined);
        markPending(r);
        setMessage(`${r.name}：配置已保存，尚未应用。`);
        try {
          await freshState(r);
          await prepareApply(r);
        } catch (e) {
          setError(
            `配置已保存，但读取应用预览失败：${errorText(e)}。请在 VPS 详情中继续应用。`,
          );
        }
      }}
    />
  );
}
