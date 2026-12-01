import assert from "node:assert/strict";
import { api, ApiError, isAmbiguousError } from "./api";
import test from "node:test";

test("只对网络、不可读响应、服务端或限流超时错误按原请求核对", () => {
  for (const status of [400, 401, 403, 404, 409, 422]) {
    assert.equal(isAmbiguousError(new ApiError("业务拒绝", status)), false);
  }
  for (const status of [408, 429, 500, 502, 503, 504]) {
    assert.equal(isAmbiguousError(new ApiError("稍后查询", status)), true);
  }
  assert.equal(isAmbiguousError(new TypeError("Failed to fetch")), true);
  assert.equal(isAmbiguousError(new DOMException("Timeout", "TimeoutError")), true);
});

test("解析失败保留 HTTP 状态并标记为不可读", async () => {
  const original = globalThis.fetch;
  const location = Object.getOwnPropertyDescriptor(globalThis, "location");
  Object.defineProperty(globalThis, "location", { configurable: true, value: { search: "" } });
  try {
    for (const status of [200, 403, 408, 429, 502]) {
      globalThis.fetch = async () => new Response("<html>gateway</html>", { status });
      await assert.rejects(api("/state"), (e) =>
        e instanceof ApiError && e.status === status && e.unreadable && isAmbiguousError(e));
    }
  } finally {
    globalThis.fetch = original;
    if (location) Object.defineProperty(globalThis, "location", location);
    else Reflect.deleteProperty(globalThis, "location");
  }
});
