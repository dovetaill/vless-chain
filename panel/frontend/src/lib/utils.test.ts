import assert from "node:assert/strict";
import test from "node:test";
import { requestId, safeStorage } from "./utils";

test("浏览器拒绝访问 localStorage 时仍可在本标签页恢复请求", () => {
  const previous = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    get() { throw new DOMException("Storage denied", "SecurityError"); },
  });
  try {
    const key = "private-mode-order";
    assert.equal(safeStorage.getItem(key), null);
    safeStorage.setItem(key, "same-request");
    assert.equal(safeStorage.getItem(key), "same-request");
    safeStorage.removeItem(key);
    assert.equal(safeStorage.getItem(key), null);
  } finally {
    if (previous) Object.defineProperty(globalThis, "localStorage", previous);
    else Reflect.deleteProperty(globalThis, "localStorage");
  }
});

test("不支持 randomUUID 时仍生成不同的 UUIDv4", () => {
  const source = globalThis.crypto;
  const previous = Object.getOwnPropertyDescriptor(globalThis, "crypto");
  Object.defineProperty(globalThis, "crypto", {
    configurable: true, value: { getRandomValues: source.getRandomValues.bind(source) },
  });
  try {
    const first = requestId(), second = requestId();
    assert.match(first, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
    assert.notEqual(first, second);
  } finally {
    if (previous) Object.defineProperty(globalThis, "crypto", previous);
    else Reflect.deleteProperty(globalThis, "crypto");
  }
});
