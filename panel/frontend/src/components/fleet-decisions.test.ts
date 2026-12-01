import assert from "node:assert/strict";
import test from "node:test";
import { decideCore } from "./fleet-decisions";

test("内核确认丢失回包后重查延迟回执，只提交一次决策", async () => {
  const originalFetch = globalThis.fetch;
  const location = Object.getOwnPropertyDescriptor(globalThis, "location");
  Object.defineProperty(globalThis, "location", { configurable: true, value: { search: "" } });
  let submissions = 0, queries = 0, decisionId = "";
  globalThis.fetch = async (_url, init) => {
    const { body } = JSON.parse(String(init?.body));
    if (body.action === "core-confirm") {
      submissions++;
      decisionId = body.id;
      return new Response("<html>gateway timeout</html>", { status: 504 });
    }
    assert.equal(body.action, "status");
    if (body.id === "original") return Response.json({ id: body.id, state: "awaiting_verification" });
    assert.equal(body.id, decisionId);
    return Response.json({ id: body.id, state: ++queries === 1 ? "not_found" : "succeeded" });
  };
  try {
    await decideCore("test-vps", "original", "core-confirm", "xray");
    assert.equal(submissions, 1);
    assert.equal(queries, 2);
  } finally {
    globalThis.fetch = originalFetch;
    if (location) Object.defineProperty(globalThis, "location", location);
    else Reflect.deleteProperty(globalThis, "location");
  }
});
