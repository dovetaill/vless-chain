import { ApiError, isAmbiguousError, remoteApi } from "../api";
import { coreDecisionId, forgetFailedDecision } from "./fleet-state";
import { errorText } from "./shared";

type Receipt = { id: string; action?: string; state: string; error?: string };

export async function decideCore(remote: string, task: string, action: "core-confirm" | "core-reject", core?: string) {
  const request = remoteApi(remote);
  const id = coreDecisionId(task, action);
  const status = (id: string) => request<Receipt>("/federation/task", "POST", { action: "status", id }, AbortSignal.timeout(10_000));
  let receipt: Receipt;
  try {
    receipt = await request<Receipt>("/federation/task", "POST", { id, action, task_id: task, core }, AbortSignal.timeout(15_000));
  } catch (error) {
    const ambiguous = isAmbiguousError(error);
    if (!ambiguous && !(error instanceof ApiError && error.status === 409)) throw error;
    let detail = errorText(error);
    const expected = action === "core-confirm" ? "succeeded" : "failed";
    for (let attempt = 0; ; attempt++) {
      if (attempt) await new Promise((resolve) => setTimeout(resolve, 1500));
      try {
        const decision = await status(id);
        if (["queued", "running", "succeeded", "failed"].includes(decision.state)) {
          receipt = decision;
          break;
        }
      } catch (e) { detail = errorText(e); }
      try {
        if ((await status(task)).state === expected) return "原任务已更新。";
      } catch (e) { detail = errorText(e); }
      if (!ambiguous) throw error;
      if (attempt === 3) return `处理结果尚未确认，请继续核对原任务（${task}），决策 ID：${id}。提交：${errorText(error)}；查询：${detail}`;
    }
  }
  if (receipt.state === "failed") {
    forgetFailedDecision({ ...receipt, action }, task);
    throw new Error(receipt.error || "内核处理失败");
  }
  return ["queued", "running"].includes(receipt.state) ? "请求已受理，正在查询原任务。" : "";
}
