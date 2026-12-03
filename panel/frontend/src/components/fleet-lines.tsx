import { useRef, useState } from "react";
import { remoteApi } from "../api";
import { requestId } from "../lib/utils";
import { LineEditor } from "./line-editor";
import { errorText, Modal, Status, bytes, protocolNames, stamp } from "./shared";
import {
  Activity,
  CheckCircle2,
  Copy,
  FileText,
  Gauge,
  MoreHorizontal,
  Pencil,
  Power,
  Server,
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
import type { AccessPolicy, Line, PanelState, Source } from "../types";
import type { FleetView } from "./use-fleet";


export function FleetLineList({ view }: { view: FleetView }) {
  const {
    data, busy, run, openLine, chosenLines, setSelectedLines, selectedLines, slice, filteredLines, batch,
    setModal, close, refresh, exportLines, now, toggle, recheck, probeFeedback, lineAction,
    prepareApply, remove, markPending,
  } = view;
  function resetQuota(targets: typeof chosenLines) {
    setModal(<FleetLineBatch targets={targets} action="reset_quota" close={close} saved={refresh} />);
  }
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
        <Button size="sm" variant="outline" disabled={busy || !chosenLines.length}
          onClick={() => resetQuota(chosenLines)}>重置当期流量</Button>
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
                    {!!t?.last_active_at && <p className="text-[11px] text-muted-foreground">最近活跃 {stamp(t.last_active_at)}</p>}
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
                              void run(() => openLine(r, line, true))
                            }
                          >
                            <Copy />
                            同机克隆
                          </DropdownMenuItem>
                          {(data?.remotes.filter((item) => item.id !== r.id).length ?? 0) > 0 && (
                            <DropdownMenuItem
                              onSelect={() =>
                                setModal(
                                  <FleetCrossCloneDialog
                                    source={{ r, line }}
                                    remotes={(data?.remotes || []).filter((item) => item.id !== r.id)}
                                    now={now}
                                    close={close}
                                    saved={async (changedRemotes) => {
                                      changedRemotes.forEach(markPending);
                                      await refresh();
                                    }}
                                  />,
                                )
                              }
                            >
                              <Server />
                              克隆到其他 VPS…
                            </DropdownMenuItem>
                          )}
                          <DropdownMenuSeparator />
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
                          <DropdownMenuItem onSelect={() => resetQuota([{ r, line }])}>重置当期流量</DropdownMenuItem>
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
      cloneFrom={editor.cloneFrom}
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

type RemoteItem = NonNullable<FleetView["data"]>["remotes"][number];

function FleetCrossCloneDialog({
  source,
  remotes,
  now,
  close,
  saved,
}: {
  source: { r: RemoteItem; line: Line };
  remotes: RemoteItem[];
  now: number;
  close: () => void;
  saved: (changed: RemoteItem[]) => Promise<void>;
}) {
  const onlineRemotes = remotes.filter((item) => connected(item, now));
  const [targets, setTargets] = useState<string[]>(() => onlineRemotes.map((item) => item.id));
  const [results, setResults] = useState<{ name: string; ok: boolean; detail: string }[] | null>(null);
  const batchReqId = useRef(requestId());
  const line = source.line;
  const manualTlsBlocked = line.access.tls.mode === "manual";

  return (
    <Modal
      wide
      title={`跨节点克隆代理 · ${line.name}`}
      description={`源节点：${source.r.name} · 协议：${protocolNames[line.access.protocol]}。在所选目标 VPS 上幂等创建待应用副本（自动生成独立 UUID / 密码与可用端口，剥离客户租约与节点私有链式引用）。`}
      submit={results?.every((r) => r.ok) ? undefined : manualTlsBlocked ? undefined : `克隆至所选 VPS (${targets.length})`}
      close={close}
      action={async () => {
        if (!targets.length) throw new Error("请至少选择一台目标 VPS。");
        const sourceReq = remoteApi(source.r.id);
        const [sourceState, sourcePolicy, sourceRules] = await Promise.all([
          source.r.snapshot ? Promise.resolve(source.r.snapshot) : sourceReq<PanelState>("/state"),
          sourceReq<AccessPolicy>(`/access/${encodeURIComponent(line.id)}`),
          sourceReq<Source[]>("/rules"),
        ]);
        const chosen = remotes.filter((item) => targets.includes(item.id));
        const rows: { name: string; ok: boolean; detail: string }[] = [];
        const succeeded: RemoteItem[] = [];
        for (const target of chosen) {
          try {
            const req = remoteApi(target.id);
            const state = await req<PanelState>("/state");
            const localNode = state.local_node_id
              ? state.nodes.find((n) => n.id === state.local_node_id)
              : undefined;
            if (!localNode) throw new Error("目标 VPS 尚未绑定本机 Agent 节点（local_node_id 为空），拒绝猜测节点");
            const supportsIdempotent = Boolean(
              localNode.report.system && "dns_cloudflare_ready" in localNode.report.system,
            );
            const host = localNode.host || new URL(target.url).hostname.replace(/^\[|\]$/g, "");
            const domainHost = Boolean(host) && !/^(?:\d{1,3}\.){3}\d{1,3}$/.test(host) && !host.includes(":");
            const tlsMode = line.access.tls.mode;
            const tlsDomain =
              tlsMode === "auto"
                ? (domainHost ? host : line.access.tls.domain)
                : "";
            if (tlsMode === "auto" && !tlsDomain) {
              throw new Error(`源线路启用了自动 TLS，但目标地址 ${host} 为纯 IP 且无可用证书域名，拒绝降级为无 TLS`);
            }
            const missingDeps: string[] = [];
            const mappedChain: string[] = [];
            for (const hop of line.chain) {
              if (hop.startsWith("external:")) {
                const srcExt = sourceState.externals.find((e) => `external:${e.id}` === hop);
                const dstExt = srcExt && state.externals.find((e) => e.name === srcExt.name);
                if (dstExt) mappedChain.push(`external:${dstExt.id}`);
                else missingDeps.push(`外部落地「${srcExt?.name || hop}」`);
              } else {
                missingDeps.push(`本机专属出口引用「${hop}」`);
              }
            }
            const targetRules = sourcePolicy.sources.length ? await req<Source[]>("/rules") : [];
            const mappedSources: string[] = [];
            for (const srcRuleId of sourcePolicy.sources) {
              const srcRule = sourceRules.find((r) => r.id === srcRuleId);
              const dstRule =
                targetRules.find((r) => r.id === srcRuleId) ||
                (srcRule && targetRules.find((r) => r.name === srcRule.name && r.url === srcRule.url));
              if (dstRule) mappedSources.push(dstRule.id);
              else missingDeps.push(`规则源「${srcRule?.name || srcRuleId}」`);
            }
            const safeEnabled = missingDeps.length === 0 ? line.enabled : false;
            const reality =
              line.access.protocol === "vless" && tlsMode === "off"
                ? {
                    target: line.access.reality?.target || localNode.target || "www.microsoft.com:443",
                    server_name: line.access.reality?.server_name || localNode.server_name || "www.microsoft.com",
                  }
                : null;
            const created = await req<Line>("/lines", "POST", {
              ...(supportsIdempotent ? { request_id: `${batchReqId.current}:${target.id}` } : {}),
              name: line.name,
              kind: "vless",
              enabled: safeEnabled,
              hops: [{ node_id: localNode.id, port: line.access.shared_port ? 443 : null }],
              chain: missingDeps.length === 0 ? mappedChain : [],
              access: {
                protocol: line.access.protocol,
                transport: line.access.transport,
                shared_port: line.access.shared_port,
                fallback: tlsMode !== "off" ? line.access.fallback : "",
                host: domainHost ? host : line.access.host || host,
                method: line.access.method,
                username: line.access.username,
                password: "",
                reality,
                tls: {
                  mode: tlsMode,
                  domain: tlsDomain,
                  cert: "",
                  key: "",
                  ...(tlsMode === "auto" && line.access.tls.challenge ? { challenge: line.access.tls.challenge } : {}),
                  ...(tlsMode === "auto" && line.access.tls.cert_domain ? { cert_domain: line.access.tls.cert_domain } : {}),
                },
              },
              limits: {
                upload_mbps: line.limits.upload_mbps,
                download_mbps: line.limits.download_mbps,
                monthly_gib: line.limits.monthly_gib,
                quota_cycle: line.limits.quota_cycle,
              },
            });
            const hasPolicy =
              sourcePolicy.restricted ||
              sourcePolicy.denied_ports.length > 0 ||
              sourcePolicy.udp !== "allow" ||
              sourcePolicy.max_connections != null ||
              sourcePolicy.max_client_ips != null ||
              (sourcePolicy.exempt_client_ips?.length ?? 0) > 0;
            if (hasPolicy) {
              await req(`/access/${encodeURIComponent(created.id)}`, "POST", {
                ...sourcePolicy,
                sources: mappedSources,
                restricted: sourcePolicy.restricted && (mappedSources.length > 0 || sourcePolicy.domains.length > 0),
              });
            }
            succeeded.push(target);
            const depNote = missingDeps.length
              ? `；因目标缺少 ${missingDeps.join("、")}，已自动保存为「停用草稿」，补齐依赖前不会放宽出网`
              : "";
            const legacyNote = !supportsIdempotent ? "（目标为旧版面板，请勿对超时请求盲目重发）" : "";
            rows.push({
              name: target.name,
              ok: true,
              detail: `已保存草稿（端口 ${created.hops[0]?.port}）${depNote}${legacyNote}`,
            });
          } catch (err) {
            rows.push({ name: target.name, ok: false, detail: errorText(err) });
          }
        }
        setResults(rows);
        if (succeeded.length) await saved(succeeded);
      }}
    >
      {manualTlsBlocked ? (
        <p role="alert" className="rounded-lg border border-amber-500/30 bg-amber-500/10 p-3.5 text-xs text-foreground">
          源线路使用手动粘贴的 PEM 私钥证书（远端快照不传输私钥明文）。请在目标 VPS 单独创建或改用域名自动证书后再跨节点克隆。
        </p>
      ) : (
        <>
          {line.chain.length > 0 && (
            <p className="rounded-lg border border-border bg-muted/30 p-3 text-xs text-muted-foreground">
              提示：源线路包含本机专属链式落地引用，跨节点副本默认改为「直接出网」，保存后可在各目标 VPS 按需绑定当地外部节点。
            </p>
          )}
          <div className="max-h-60 space-y-2 overflow-y-auto rounded-xl border border-border bg-muted/20 p-3">
            {remotes.map((item) => {
              const online = connected(item, now);
              return (
                <label key={item.id} className="flex items-center justify-between gap-2 rounded-lg border border-border/70 bg-card px-3 py-2 text-xs">
                  <span className="flex items-center gap-2 font-medium text-foreground">
                    <input
                      type="checkbox"
                      disabled={!online}
                      checked={targets.includes(item.id)}
                      onChange={(e) =>
                        setTargets((old) => (e.target.checked ? [...old, item.id] : old.filter((id) => id !== item.id)))
                      }
                    />
                    {item.name}
                  </span>
                  <Badge variant={online ? "success" : "secondary"} appearance="light" size="xs">
                    {online ? "在线" : "离线"}
                  </Badge>
                </label>
              );
            })}
          </div>
          {results && (
            <ul className="space-y-1.5 rounded-xl border border-border bg-card p-3.5 text-xs">
              {results.map((r) => (
                <li key={r.name} className={r.ok ? "text-foreground" : "text-destructive"}>
                  <strong>{r.name}</strong>：{r.detail}
                </li>
              ))}
            </ul>
          )}
        </>
      )}
    </Modal>
  );
}
