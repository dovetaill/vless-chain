import { FleetBatchDialog } from "./fleet-batch";
import { safeStorage, pollWhileVisible } from "../lib/utils";
import { api, remoteApi } from "../api";
import { Diagnostics } from "./diagnostics";
import { NetworkTuning, type NetworkTarget } from "./network-tuning";
import { LimitsDialog } from "./rental-editor";
import { AccessDialog } from "./access-dialog";
import { ProbeEditor } from "./probe-editor";
import { ExportDialog } from "./proxy-list";
import { initialCoreChoice, type CoreChoice } from "./core-selector";
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import type { Check, External, Line, PanelState, Preview } from "../types";
import { matchesLine, parseExternalSummary } from "../lib/business";
import { Input } from "./ui/input";
import { Field, PublishPreview, Modal, errorText, field } from "./shared";
import { defaultPolicy, type Policy } from "./management";
import {
  PAGE_SIZE,
  priority,
  connected,
  health,
  remoteNow,
  lineRateValid,
  lineStatus,
  localNode,
  metrics,
  mismatch,
  recent,
  taskNeedsAttention,
  type Remote,
  type Task,
} from "./fleet-state";
import { lineKey } from "./fleet-display";

const pendingBatchKey = "chain-fleet-pending-batch";

type FleetState = {
  server_now?: number;
  remotes: Remote[];
  controller: string;
  policy: Policy | null;
  tasks: Record<string, Task>;
};

export type Tab = "overview" | "vps" | "lines" | "externals" | "tasks" | "settings";

export type Point = {
  at: number;
  rx: number | null;
  tx: number | null;
  hosts: number;
};

export function useFleet(state: PanelState) {
  const [data, setData] = useState<FleetState>();
  const [error, setError] = useState(""),
    [message, setMessage] = useState("");
  const [busy, setBusy] = useState(false),
    [tab, setTab] = useState<Tab>("overview");
  const [search, setSearch] = useState(""),
    [filter, setFilter] = useState(""),
    [host, setHost] = useState("");
  const [page, setPage] = useState(1);
  const [showTaskHistory, setShowTaskHistory] = useState(false);
  const [sort, setSort] = useState("default");
  const views = useRef<
    Partial<
      Record<
        Tab,
        {
          search: string;
          filter: string;
          host: string;
          page: number;
          sort: string;
        }
      >
    >
  >({});
  const [now, setNow] = useState(() => Date.now() / 1000);
  const serverClock = useRef({
    at: Date.now() / 1000,
    received: performance.now(),
  });
  const controllerNow = () =>
    serverClock.current.at +
    (performance.now() - serverClock.current.received) / 1000;
  const [connectionError, setConnectionError] = useState("");
  const [pendingApply, setPendingApply] = useState<string[]>([]);
  const [selected, setSelected] = useState<string[]>([]),
    [selectedLines, setSelectedLines] = useState<string[]>([]);
  const [includeLocal, setIncludeLocal] = useState(false);
  const [accessTarget, setAccessTarget] = useState<{ remote: string; line: string; request: typeof api }>();
  const [modal, setModal] = useState<ReactNode>(null),
    [detail, setDetail] = useState<string>();
  const [taskId, setTaskId] = useState<string | undefined>(() => safeStorage.getItem(pendingBatchKey) ?? undefined);
  const [lookup, setLookup] = useState(() => {
    const id = safeStorage.getItem(pendingBatchKey);
    return id ? { id, since: Date.now(), error: "" } : undefined;
  });
  const [probeFeedback, setProbeFeedback] = useState<{
    key: string;
    text: string;
  }>();
  const [editor, setEditor] = useState<{
    remote: Remote;
    state: PanelState;
    line?: Line;
    cloneFrom?: Line;
  }>();
  const [release, setRelease] = useState<{
      version: string;
      xray: string;
      mihomo: string;
    }>(),
    [releaseLoading, setReleaseLoading] = useState(false);
  const [maintenanceTab, setMaintenanceTab] = useState("");
  const [coreChoice, setCoreChoice] = useState<CoreChoice>(initialCoreChoice);
  const [coreSession, setCoreSession] = useState(0);
  function resetCoreChoice() {
    setCoreChoice(initialCoreChoice);
    setCoreSession((session) => session + 1);
  }
  const [invite, setInvite] = useState(""),
    [policy, setPolicy] = useState<Policy>(defaultPolicy),
    [override, setOverride] = useState(false);
  const [points, setPoints] = useState<Point[]>([]);
  const lastSample = useRef("");

  const initialized = useRef(false);
  const refresh = useCallback(async (initial = false) => {
    const value = await api<FleetState>("/fleet");
    serverClock.current = {
      at: value.server_now ?? Date.now() / 1000,
      received: performance.now(),
    };
    setNow(serverClock.current.at);
    setConnectionError("");
    setData((old) => ({
      ...value,
      remotes: value.remotes.map((r) => {
        const previous = old?.remotes.find((p) => p.id === r.id);
        return previous && previous.seen > r.seen && !r.error ? previous : r;
      }),
    }));
    if (initial || !initialized.current) {
      initialized.current = true;
      setOverride(!!value.policy);
      setPolicy(value.policy || defaultPolicy);
    }
  }, []);

  useEffect(() => {
    let polling = false;
    const poll = async (initial = false) => {
      if (polling) return;
      polling = true;
      try {
        await refresh(initial);
      } catch (e) {
        setConnectionError(errorText(e));
      } finally {
        polling = false;
      }
    };
    return pollWhileVisible((initial) => {
      setNow(controllerNow());
      void poll(initial);
    }, 5000);
  }, [refresh]);

  const [releaseError, setReleaseError] = useState("");
  const [manualVersion, setManualVersion] = useState("");

  const fetchRelease = useCallback(async () => {
    setReleaseLoading(true);
    setRelease(undefined);
    setReleaseError("");
    try {
      setRelease(await api("/fleet/release/latest"));
    } catch (e) {
      setReleaseError(errorText(e));
    } finally {
      setReleaseLoading(false);
    }
  }, []);

  useEffect(() => {
    if (
      (maintenanceTab === "program" || maintenanceTab === "more") &&
      !release &&
      !releaseLoading &&
      !releaseError
    ) {
      void fetchRelease();
    }
  }, [maintenanceTab, release, releaseLoading, releaseError, fetchRelease]);

  const remotes = data?.remotes || [],
    stats = metrics(remotes, now);
  const accessRemote = remotes.find((r) => r.id === accessTarget?.remote);
  const accessLine = accessRemote?.snapshot?.lines.find((l) => l.id === accessTarget?.line);

  useEffect(() => {
    if (!data) return;
    const m = metrics(data.remotes, now);
    const signature = data.remotes
      .map(
        (r) =>
          `${r.id}:${localNode(r)?.report.system?.sampled_at}:${connected(r, now)}:${recent(localNode(r)?.seen, remoteNow(r, now))}:${recent(localNode(r)?.report.system?.sampled_at, remoteNow(r, now))}`,
      )
      .join("|");
    if (signature === lastSample.current) return;
    lastSample.current = signature;
    setPoints((old) =>
      [
        ...old.filter((p) => now - p.at <= 600),
        {
          at: now,
          rx: m.hosts ? m.rx : null,
          tx: m.hosts ? m.tx : null,
          hosts: m.hosts,
        },
      ].slice(-120),
    );
  }, [data, now]);

  function navigate(next: Tab, remote?: string) {
    views.current[tab] = { search, filter, host, page, sort };
    const previous = views.current[next];
    setTab(next);
    setSearch(remote === undefined ? previous?.search || "" : "");
    setFilter(remote === undefined ? previous?.filter || "" : "");
    setHost(remote ?? previous?.host ?? "");
    setPage(remote === undefined ? previous?.page || 1 : 1);
    setSort(previous?.sort || "default");
    setDetail(undefined);
  }

  async function run(action: () => Promise<void>) {
    setBusy(true);
    setError("");
    try {
      await action();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  }

  function toggle(
    id: string,
    values: string[],
    update: (next: string[]) => void,
  ) {
    update(
      values.includes(id) ? values.filter((v) => v !== id) : [...values, id],
    );
  }

  const allLines = remotes.flatMap((r) =>
    (r.snapshot?.lines || []).map((line) => ({ r, line })),
  );
  const chosen = remotes.filter((r) => selected.includes(r.id));
  const chosenLines = allLines.filter(({ r, line }) =>
    selectedLines.includes(lineKey(r, line)),
  );
  const tasks = Object.values(data?.tasks || {}).sort(
    (a, b) => (b.at || 0) - (a.at || 0),
  );
  const running = tasks.filter(taskNeedsAttention);
  const visibleTasks = showTaskHistory ? tasks : running;
  const matches = (text: string) =>
    text.toLowerCase().includes(search.toLowerCase());

  const filteredVps = remotes.filter(
    (r) =>
      matches(`${r.name} ${r.url}`) &&
      (!filter ||
        (filter === "mismatch"
          ? mismatch(r)
          : filter === "offline"
            ? !connected(r, now)
            : health(r, now) !== "在线" || mismatch(r))),
  );

  const filteredLines = allLines.filter(
    ({ r, line }) =>
      (!host || r.id === host) &&
      matchesLine(
        line,
        {
          customers: [],
          nodes: r.snapshot?.nodes || [],
        },
        search,
        `${r.name} ${r.url}`,
      ) &&
      (!filter ||
        (filter === "disabled"
          ? !line.enabled
          : filter === "enabled"
            ? line.enabled
            : !["已启用", "已停用"].includes(lineStatus(r, line, now)))),
  );

  if (sort === "attention")
    filteredVps.sort((a, b) => priority(a, now) - priority(b, now));
  if (sort === "rate")
    filteredVps.sort((a, b) => {
      const x = metrics([a], now),
        y = metrics([b], now);
      return (y.hosts ? y.rx + y.tx : -1) - (x.hosts ? x.rx + x.tx : -1);
    });
  if (sort === "attention")
    filteredLines.sort(
      (a, b) =>
        Number(["已启用", "已停用"].includes(lineStatus(a.r, a.line, now))) -
        Number(["已启用", "已停用"].includes(lineStatus(b.r, b.line, now))),
    );
  if (sort === "rate")
    filteredLines.sort((a, b) => {
      const speed = (v: typeof a) =>
        v.line.traffic && lineRateValid(v.r, v.line, now)
          ? v.line.traffic.upload_bps + v.line.traffic.download_bps
          : -1;
      return speed(b) - speed(a);
    });

  const externals = remotes
    .flatMap((r) =>
      (r.snapshot?.externals || []).map((external) => ({
        r,
        external,
        ...parseExternalSummary(external.url),
      })),
    )
    .filter(({ r, external, protocol, target }) => {
      if (host && r.id !== host) return false;
      const haystack = `${r.name} ${r.url} ${external.name} ${protocol} ${target}`.toLowerCase();
      return search
        .toLowerCase()
        .trim()
        .split(/\s+/)
        .every((word) => haystack.includes(word));
    });

  const total =
    tab === "vps"
      ? filteredVps.length
      : tab === "lines"
        ? filteredLines.length
        : tab === "externals"
          ? externals.length
          : visibleTasks.length;

  const currentPage = Math.min(page, Math.max(1, Math.ceil(total / PAGE_SIZE)));
  const slice = <T,>(rows: T[]) =>
    rows.slice((currentPage - 1) * PAGE_SIZE, currentPage * PAGE_SIZE);
  const close = () => setModal(null);

  async function freshState(r: Remote) {
    const state = await remoteApi(r.id)<NonNullable<Remote["snapshot"]>>(
      "/state",
    );
    setData(
      (old) =>
        old && {
          ...old,
          remotes: old.remotes.map((item) =>
            item.id === r.id
              ? { ...item, snapshot: state, seen: controllerNow(), error: "" }
              : item,
          ),
        },
    );
    return state;
  }

  async function recheck(r: Remote, lineId: string) {
    const k = `${r.id}:${lineId}`;
    setProbeFeedback({ key: k, text: "正在复查连接…" });
    await run(async () => {
      try {
        const result = await remoteApi(r.id)<Check>(
          `/lines/${lineId}/probe`,
          "POST",
          {
            mode: "http",
            url: r.snapshot?.monitoring?.effective?.url || defaultPolicy.url,
          },
        );
        const state = await freshState(r);
        const condition = state.monitoring?.conditions[`probe:local:${lineId}`];
        setProbeFeedback({
          key: k,
          text: result.ok
            ? `本次连接检测通过。${condition?.active ? (state.monitoring?.effective?.enabled ? `恢复确认 ${condition.good || 0}/${state.monitoring.effective.recoveries}，系统会继续自动复查。` : "自动检测未启用，不会自动复查。") : ""}`
            : `本次连接检测未通过，已更新检测详情；${state.monitoring?.effective?.enabled ? "系统会继续自动复查。" : "自动检测未启用，不会自动复查。"}`,
        });
      } catch (e) {
        setProbeFeedback({ key: k, text: errorText(e) });
        throw e;
      }
    });
  }

  const markPending = (r: Remote) =>
    setPendingApply((old) => [...new Set([...old, r.id])]);

  async function prepareApply(r: Remote) {
    const preview = await remoteApi(r.id)<Preview>("/preview", "POST", {});
    setModal(
      <Modal
        title={`应用修改 · ${r.name}`}
        description="配置已保存，尚未下发。以下代理在重载期间可能短暂重连。"
        submit="确认并应用"
        close={close}
        action={async () => {
          await remoteApi(r.id)("/publish", "POST", {});
          setPendingApply((old) => old.filter((id) => id !== r.id));
          setMessage(`${r.name}：已提交应用，请查看代理的同步状态。`);
          close();
          await freshState(r);
        }}
      >
        <PublishPreview preview={preview} />
      </Modal>,
    );
  }

  async function openLine(r: Remote, line?: Line, clone = false) {
    const state = await freshState(r);
    const current = line && state.lines.find((l) => l.id === line.id);
    if (line && !current) throw new Error("该代理已不存在，请刷新列表。");
    setEditor({
      remote: r,
      state,
      line: clone ? undefined : current,
      cloneFrom: clone ? current : undefined,
    });
    setDetail(undefined);
  }

  async function lineAction(r: Remote, line: Line, action: string) {
    const request = remoteApi(r.id);
    const saved = async () => {
      await freshState(r);
    };
    const needFresh = !r.snapshot || ["toggle", "share", "probe", "access"].includes(action);
    const state = needFresh ? await freshState(r) : r.snapshot!;
    const current = state.lines.find((item) => item.id === line.id) || line;
    if (needFresh && !state.lines.some((item) => item.id === line.id))
      throw new Error("该代理已不存在，请刷新列表。");
    if (action === "toggle") {
      await request("/lines/operate", "POST", {
        line_ids: [current.id],
        action: current.enabled ? "disable" : "enable",
      });
      await saved();
    } else if (action === "limits")
      setModal(
        <LimitsDialog
          lines={[current]}
          request={request}
          close={close}
          saved={saved}
        />,
      );
    else if (action === "access")
      setAccessTarget({ remote: r.id, line: current.id, request });
    else if (action === "share")
      setModal(
        <AccessDialog
          line={current}
          state={state}
          request={request}
          remote
          close={close}
        />,
      );
    else if (action === "probe")
      setModal(
        <ProbeEditor
          line={current}
          state={state}
          request={request}
          close={close}
          saved={saved}
        />,
      );
    else if (action === "diagnostics")
      setModal(
        <Diagnostics
          nodes={state.nodes.filter((n) =>
            current.hops.some((h) => h.node_id === n.id),
          )}
          lineId={current.id}
          request={request}
          close={close}
        />,
      );
  }

  function exportLines() {
    const items = chosenLines.map(({ r, line }) => ({
      r,
      line: { ...line, name: `${r.name} / ${line.name}` },
    }));
    setModal(
      <ExportDialog
        lines={items.map((item) => item.line)}
        requestForLine={(line) =>
          remoteApi(items.find((item) => item.line === line)!.r.id)
        }
        close={close}
      />,
    );
  }

  async function openExternal(r: Remote, external?: External) {
    let current = external;
    if (external) {
      const state = await freshState(r);
      current = state.externals.find((e) => e.id === external.id);
      if (!current) throw new Error("该外部代理已不存在。");
    }
    setDetail(undefined);
    setModal(
      <Modal
        title={`${current ? "编辑" : "导入"}外部代理 · ${r.name}`}
        description={`目标节点：${r.name}。保存后将预览受影响的链式代理。`}
        submit="保存"
        protectChanges
        close={close}
        action={async (values) => {
          await remoteApi(r.id)(
            current ? `/externals/${current.id}` : "/externals",
            "POST",
            { name: field(values, "name"), url: field(values, "url") },
          );
          close();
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
      >
        <Field label="名称">
          <Input name="name" defaultValue={current?.name} maxLength={80} />
        </Field>
        <Field label="分享链接或单节点配置">
          <textarea
            className="textarea mono"
            name="url"
            rows={7}
            defaultValue={current?.url}
            required
          />
        </Field>
      </Modal>,
    );
  }

  function remove(r: Remote, line?: Line, external?: External) {
    setModal(
      <Modal
        title={`确认删除 · ${r.name}`}
        description="删除后无法撤销；同步配置期间可能短暂中断关联连接。"
        submit="确认删除"
        close={close}
        action={async () => {
          if (line)
            await remoteApi(r.id)("/lines/operate", "POST", {
              line_ids: [line.id],
              action: "delete",
            });
          else await remoteApi(r.id)(`/externals/${external!.id}`, "DELETE");
          close();
          setMessage(
            `${r.name}：已删除${line ? "并提交下发" : "，尚未应用"}。`,
          );
          try {
            await freshState(r);
            if (!line) {
              markPending(r);
              await prepareApply(r);
            }
          } catch (e) {
            setError(`删除已完成，但更新状态失败：${errorText(e)}`);
          }
        }}
      >
        <p className="rounded-lg border border-border bg-muted/25 px-3 py-2 text-xs font-medium">
          {line?.name || external?.name}
        </p>
      </Modal>,
    );
  }

  function archiveTask(task: Task) {
    if (
      !window.confirm(
        "移入历史任务？将停止此任务的自动复查，也不会继续未执行的 VPS；原始结果保留，这不代表连接问题已修复。",
      )
    )
      return;
    void run(async () => {
      await api(`/fleet/batch/${task.id}/archive`, "POST", {});
      await refresh();
    });
  }

  function batch(action: string) {
    const isLines = ["enable", "disable"].includes(action),
      targets = isLines
        ? remotes.filter((r) => chosenLines.some((v) => v.r.id === r.id))
        : chosen;
    if (!targets.length) return;
    const version = action === "core-upgrade" ? coreChoice.version.trim() : manualVersion.trim() || release?.version || "";
    setModal(
      <FleetBatchDialog action={action} targets={targets} chosenLines={chosenLines} version={version}
        coreChoice={coreChoice} now={now} submitted={trackBatch} close={() => {
          if (action === "core-upgrade") resetCoreChoice();
          close();
        }} />
    );
  }

  async function trackBatch(id: string, uncertain?: string, showTasks = false) {
    if (uncertain !== undefined) {
      safeStorage.setItem(pendingBatchKey, id);
      setLookup({ id, since: Date.now(), error: uncertain });
    }
    if (uncertain !== undefined || showTasks) navigate("tasks");
    setTaskId(id);
    setMessage(uncertain !== undefined
      ? `连接中断，正在按原任务 ID 查询结果（${id}）：${uncertain}`
      : "任务已提交，可在维护任务中查看各 VPS 的维护和自动验证结果。");
    try { await refresh(); }
    catch (e) { setConnectionError(errorText(e)); }
  }

  function networkTuning(targets: NetworkTarget[]) {
    setDetail(undefined);
    setModal(
      <NetworkTuning
        targets={targets}
        localTarget={{ id: "local", name: "本机（主控）", snapshot: state }}
        initialIncludeLocal={includeLocal}
        close={close}
        submitted={(id, error) => trackBatch(id, error, true)}
      />,
    );
  }

  async function jump(r: Remote) {
    const target = window.open("about:blank", "_blank");
    try {
      const result = await api<{ url: string }>(
        `/fleet/${r.id}/login`,
        "POST",
        {},
      );
      const url = new URL(result.url);
      if (url.protocol !== "https:" && !(import.meta.env.DEV && url.protocol === "http:" && url.hostname === "localhost"))
        throw new Error("远端面板登录地址需要使用 HTTPS。");
      if (target) {
        target.opener = null;
        target.location.href = url.href;
      } else location.assign(url.href);
    } catch (e) {
      target?.close();
      throw e;
    }
  }

  const activeDetail = remotes.find((r) => r.id === detail),
    activeTask = tasks.find((t) => t.id === taskId);

  const foundReceipt = lookup && data?.tasks[lookup.id];
  useEffect(() => {
    if (!lookup || !foundReceipt) return;
    if (safeStorage.getItem(pendingBatchKey) === lookup.id) safeStorage.removeItem(pendingBatchKey);
    setLookup(undefined);
    setMessage(`已按原任务 ID 查询到结果：${lookup.id}`);
  }, [lookup, foundReceipt]);

  return {
    remotes, now, stats, allLines, navigate, setFilter, points, setDetail, setModal, chosen,
    setSelected, selected, slice, filteredVps, maintenanceTab, setMaintenanceTab, setCoreChoice,
    busy, includeLocal, running, networkTuning, releaseLoading, manualVersion, release, batch,
    fetchRelease, setManualVersion, releaseError, coreSession, coreChoice, toggle, tab, total,
    search, setSearch, setPage, sort, setSort, host, setHost, filter, run, openLine, openExternal,
    chosenLines, setSelectedLines, selectedLines, filteredLines, close, refresh, exportLines,
    recheck, probeFeedback, lineAction, prepareApply, remove, externals, currentPage,
    showTaskHistory, setShowTaskHistory, visibleTasks, setTaskId, archiveTask, data, setInvite,
    invite, setMessage, override, policy, setOverride, setPolicy, activeDetail, jump, error,
    activeTask, setIncludeLocal, message, taskId, connectionError, pendingApply, editor, setEditor,
    markPending, freshState, setError, modal, accessTarget, accessLine, accessRemote,
    setAccessTarget, lookup, setLookup,
  };
}

export type FleetView = ReturnType<typeof useFleet>;
