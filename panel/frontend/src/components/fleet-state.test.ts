import assert from "node:assert/strict";
import { coreDecisionId, forgetFailedDecision, connected, health, issues, lineRateValid, lineStatus, metrics, priority, remoteNow, verificationFailed, maintenanceSucceeded, taskNeedsAttention, taskStatus, type Remote, type Task } from "./fleet-state";
import type { Line, PanelState } from "../types";
import test from "node:test";

test("总控状态与远端时钟", () => {
  const now = 1000;
  const remote: Remote = {
    id: "vps", name: "VPS", url: "https://example.test", seen: now, error: "",
    snapshot: {
      time: now, local_node_id: "agent", checks: {}, lines: [],
      nodes: [{ id: "agent", online: true, seen: now, report: {
        running: true, applied: true, error: "",
        system: { sampled_at: now, network_rx_bps: 25, network_tx_bps: 30 },
      } }],
    } as unknown as PanelState,
  };
  assert.equal(health(remote, now), "在线");
  const idle = structuredClone(remote);
  idle.snapshot!.nodes[0].desired_revision = null;
  idle.snapshot!.nodes[0].report.revision = "";
  idle.snapshot!.nodes[0].report.running = false;
  assert.equal(health(idle, now), "在线", "未创建代理且未下发配置的在线 Agent 正常空闲");
  const stopped = structuredClone(idle);
  stopped.snapshot!.nodes[0].desired_revision = "published";
  assert.equal(health(stopped, now), "代理内核未运行", "已下发配置仍须检查内核");
  stopped.snapshot!.nodes[0].desired_revision = "";
  stopped.snapshot!.lines.push({ enabled: true } as Line);
  assert.equal(health(stopped, now), "代理内核未运行", "已有代理不能按空节点处理");
  stopped.snapshot!.lines = [];
  stopped.snapshot!.legacy_configs = [{ id: "legacy", node_id: "agent", name: "旧配置", enabled: true, published: true, ports: [443] }];
  assert.equal(health(stopped, now), "代理内核未运行", "迁移配置也需要内核运行");
  stopped.snapshot!.legacy_configs = [];
  stopped.snapshot!.nodes[0].desired_revision = undefined;
  assert.equal(health(stopped, now), "代理内核未运行", "缺少期望状态的旧快照不能推定空闲");
  idle.snapshot!.nodes[0].report.error = "启动失败";
  assert.equal(health(idle, now), "Agent 执行失败");
  assert.equal(health({ ...remote, seen: now - 100 }, now), "同步数据过期");
  assert.equal(health({ ...remote, error: "HTTP 401" }, now), "同步失败");
  assert.match(issues({ ...remote, error: "HTTP 401" }, now)[0].detail, /HTTP 401/);
  assert.equal(health({ ...remote, snapshot: null }, now), "等待首次同步");
  const skewed = structuredClone(remote);
  skewed.snapshot!.time += 360;
  skewed.snapshot!.nodes[0].seen += 360;
  skewed.snapshot!.nodes[0].report.system!.sampled_at! += 360;
  assert.equal(connected(skewed, now), true);
  assert.equal(health(skewed, now), "机器时钟不一致");
  assert.equal(remoteNow(skewed, now + 10), 1370);
  assert.equal(metrics([skewed], now).hosts, 1);
  assert.equal(metrics([skewed], now + 100).hosts, 0);
  const line = { enabled: true, sync_status: "synced", rental_status: "active", traffic: {
    sampled_at: 1360, upload: 100, download: 50, upload_bps: 2, download_bps: 3,
  } } as Line;
  skewed.snapshot!.lines.push(line);
  assert.equal(metrics([skewed], now).sampled, 1);
  assert.equal(metrics([skewed], now + 100).sampled, 0);
  assert.equal(metrics([skewed], now + 100).used, 150);
  assert.equal(lineStatus(skewed, line, now + 100), "状态未知");
  assert.equal(lineStatus(skewed, line, now), "已启用");
  const blocked = { ...line, traffic: { ...line.traffic!, blocked: true } };
  assert.equal(lineStatus(skewed, { ...blocked, enabled: false, rental_status: "disabled" }, now), "已停用");
  assert.equal(lineStatus(skewed, { ...blocked, rental_status: "expired" }, now), "已到期");
  assert.equal(lineStatus(skewed, { ...blocked, rental_status: "quota_exhausted" }, now), "额度耗尽");
  assert.equal(lineStatus(skewed, blocked, now), "传输已阻断", "账本等其他阻断不能推定为额度耗尽或显示已启用");
  const warning = structuredClone(remote);
  warning.snapshot!.monitoring = { conditions: { "ntp:agent": { active: true, message: "自动时间同步未启用" } } };
  assert.equal(health(warning, now), "自动校时未启用");
  assert.equal(connected(warning, now), true);
  assert.match(issues(warning, now)[0].detail, /日志与诊断/);
  warning.policy_error = "HTTP 500";
  assert.equal(health(warning, now), "监控策略同步失败");
  assert.equal(connected(warning, now), true);
  warning.snapshot!.nodes[0].report.applied = false;
  assert.ok(issues(warning, now).some((issue) => issue.title === "配置尚未应用"));
  warning.snapshot!.nodes[0].online = false;
  assert.ok(issues(warning, now).some((issue) => issue.title === "Agent 上报中断"));
  assert.equal(issues({ ...remote, snapshot: { ...remote.snapshot!, time: 0 } }, now).length, 0);
  const probeWarning = structuredClone(remote);
  probeWarning.snapshot!.monitoring = {
    effective: { enabled: true, interval: 300, recoveries: 2 },
    conditions: { "probe:local:line": { active: true, message: "REALITY：本机入口 127.0.0.1:20000 · SNI example.com 未通过", good: 0 } },
    checks: { "probe:local:line": { ok: false, checked_at: now, detail: "Connection reset by peer\n自动分段检查：出口通过", outbound: { ok: true, detail: "HTTP 200" } } },
  };
  assert.equal(health(probeWarning, now), "入口检测异常，出口正常");
  assert.equal(connected(probeWarning, now), true);
  assert.match(issues(probeWarning, now)[0].detail, /20000.*SNI example.com/);
  assert.match(issues(probeWarning, now)[0].detail, /自动复查.*300 秒/);
  assert.match(issues(probeWarning, now)[0].evidence!, /Connection reset by peer/);
  assert.equal(issues(probeWarning, now)[0].probeLineId, "line");
  probeWarning.snapshot!.monitoring.conditions["probe:local:line"].active = false;
  assert.equal(health(probeWarning, now), "连接检测待确认", "首次检测失败不能显示为在线且无异常");
  assert.match(issues(probeWarning, now)[0].detail, /尚未达到连续失败告警阈值/);
  probeWarning.snapshot!.monitoring.conditions["probe:local:line"].active = true;
  probeWarning.snapshot!.monitoring.checks!["probe:local:line"] = { ok: true, checked_at: now + 300, detail: "HTTP 200" };
  probeWarning.snapshot!.monitoring.conditions["probe:local:line"].good = 1;
  assert.equal(health(probeWarning, now), "入口恢复确认中");
  assert.match(issues(probeWarning, now)[0].detail, /1\/2/);
  probeWarning.snapshot!.monitoring.effective!.enabled = false;
  assert.equal(health(probeWarning, now), "历史连接检测结果");
  assert.match(issues(probeWarning, now)[0].detail, /不会自动复查/);
  assert.doesNotMatch(issues(probeWarning, now)[0].detail, /正在自动确认恢复|系统会自动复查|检测间隔/);
  probeWarning.snapshot!.monitoring.effective!.enabled = true;
  probeWarning.snapshot!.monitoring.conditions["probe:local:line"].active = false;
  assert.equal(health(probeWarning, now), "在线");
  assert.equal(lineRateValid(skewed, line, now), true);
  assert.equal(lineRateValid(skewed, line, now + 100), false);
  assert.equal(priority({ ...remote, seen: now - 100 }, now), 0);
  const agentOffline = structuredClone(remote);
  agentOffline.snapshot!.nodes[0].online = false;
  assert.equal(priority(agentOffline, now), 1);
  assert.equal(priority(stopped, now), 2);
  const versionMismatch = structuredClone(remote);
  versionMismatch.snapshot!.version = "0.2.81";
  versionMismatch.snapshot!.agent_version = "0.2.80";
  assert.equal(priority(versionMismatch, now), 3);
  assert.equal(priority(remote, now), 4);

  assert.equal(verificationFailed({id:"vps", state:"failed", result:{maintenance_state:"succeeded", verification:{state:"failed", detail:"probe failed"}}}), true);
  assert.equal(verificationFailed({id:"vps", state:"failed", error:"组件维护已完成，但整链验证失败：旧版本连接超时"}), true);
  assert.equal(maintenanceSucceeded({id:"vps", state:"failed", error:"组件维护已完成，但整链验证失败：旧版本连接超时"}), true);
  assert.equal(verificationFailed({id:"vps", state:"failed", error:"安装失败"}), false);
  assert.equal(verificationFailed({id:"vps", state:"succeeded", result:{verification:{state:"succeeded"}}}), false);
  const maintained: Task = {id:"task", action:"upgrade", state:"succeeded", targets:[{id:"vps", state:"succeeded", result:{maintenance_state:"succeeded", verification:{state:"failed"}}}]};
  assert.equal(maintenanceSucceeded(maintained.targets[0]), true);
  assert.equal(taskNeedsAttention(maintained), true);
  assert.equal(taskStatus(maintained), "维护完成 · 连接待确认");
  maintained.targets[0].result!.verification!.state = "pending";
  assert.equal(taskStatus(maintained), "维护完成 · 连接待确认");
  maintained.targets[0].result!.verification!.state = "succeeded";
  assert.equal(taskStatus(maintained), "成功");
  assert.equal(taskNeedsAttention(maintained), false, "验证恢复后自动移入历史");
  maintained.state = "completed";
  assert.equal(taskNeedsAttention(maintained), true);
  maintained.archived = true;
  assert.equal(taskNeedsAttention(maintained), false, "归档不再占用待处理列表");
});


test("并发 VPS 的内核决策按原任务及动作隔离，旧回执不会移除新键", () => {
  const tasks = Array.from({ length: 10 }, (_, i) => `original-${i}`);
  const ids = tasks.map((task) => coreDecisionId(task, "core-confirm"));
  assert.equal(new Set(ids).size, 10);
  const rejected = coreDecisionId(tasks[0], "core-reject");
  assert.notEqual(rejected, ids[0]);
  tasks.forEach((task, i) => assert.equal(coreDecisionId(task, "core-confirm"), ids[i]));
  const failed = { id: ids[0], state: "failed", action: "core-confirm", task_id: tasks[0] };
  forgetFailedDecision({ ...failed, state: "running" });
  assert.equal(coreDecisionId(tasks[0], "core-confirm"), ids[0]);
  forgetFailedDecision(failed);
  const replacement = coreDecisionId(tasks[0], "core-confirm");
  assert.notEqual(replacement, ids[0]);
  forgetFailedDecision(failed);
  assert.equal(coreDecisionId(tasks[0], "core-confirm"), replacement);
  assert.equal(coreDecisionId(tasks[1], "core-confirm"), ids[1]);
  assert.equal(coreDecisionId(tasks[0], "core-reject"), rejected);
});
