import assert from "node:assert/strict";
import { endpoint, expiringSoon, lineEndpoint, lowQuota, matchesLine, parseExternalSummary, parseMoney, recentDays } from "./business";
import type { Line, PanelState } from "../types";
import test from "node:test";

test("金额、租期与代理检索", () => {
  assert.equal(parseMoney("0"), 0);
  assert.equal(parseMoney("12.01"), 1201);
  assert.equal(parseMoney(" 9.9 "), 990);
  assert.equal(parseMoney(""), null);
  for (const input of ["-1", "1.001", "1e2", "Infinity", "9007199254740991"]) {
    assert.throws(() => parseMoney(input));
  }
  const days = recentDays(Date.parse("2026-01-01T16:00:00Z") / 1000, { "2026-01-02": [2, 3] });
  assert.equal(days.length, 30);
  assert.equal(days[0].date, "2025-12-04");
  assert.deepEqual(days.at(-1), { date: "2026-01-02", upload: 2, download: 3 });

  const line = {
    name: "东京代理", hops: [{ node_id: "node", port: 443 }],
    access: { host: "proxy.example", password: "secret", tls: { domain: "" } },
    rental: { customer_id: "customer", expires_at: 100 + 7 * 86400 },
    limits: { monthly_gib: 1 }, traffic: { upload: 0, download: 1024 ** 3 * 0.9 },
  } as Line;
  const state = { customers: [{ id: "customer", name: "客户甲" }], nodes: [{ id: "node", name: "Tokyo", host: "192.0.2.1" }] } as PanelState;
  assert.equal(matchesLine(line, state, " 客户甲 TOKYO 443 "), true);
  assert.equal(matchesLine(line, state, "proxy.example"), true);
  assert.equal(matchesLine(line, state, "192.0.2.1"), true);
  assert.equal(matchesLine(line, state, "secret"), false);
  assert.equal(matchesLine(line, state, "不存在"), false);
  assert.equal(matchesLine({ ...line, access: { protocol: "vless" } } as Line, state, "Tokyo 443"), true, "成员脱敏代理不需要 TLS 或凭据字段即可搜索");
  assert.equal(expiringSoon(line, 100), true);
  assert.equal(expiringSoon(line, line.rental!.expires_at), false);
  assert.equal(lowQuota(line), true);
  assert.equal(lowQuota({ ...line, traffic: null }), false);
  assert.equal(lowQuota({ ...line, limits: { ...line.limits, monthly_gib: null } }), false);

  // Charged quota uses the multiplier; raw transfer totals remain unchanged.
  assert.equal(lowQuota({...line, traffic:{...line.traffic!, upload:1, download:1, charged:1024 ** 3}}),true);
  assert.equal(lowQuota({...line, traffic:{...line.traffic!, upload:1024 ** 3, download:0, charged:0}}),false);

  // Endpoint and external summary formatting never leak credentials or raw payloads.
  assert.equal(endpoint("192.0.2.1", 443), "192.0.2.1:443");
  assert.equal(endpoint("2001:db8::1", 443), "[2001:db8::1]:443");
  assert.equal(endpoint("[2001:db8::1]", 443), "[2001:db8::1]:443");
  assert.equal(matchesLine(line, state, "vps-hk.example 443", "HK-VPS https://vps-hk.example:8443"), true);
  assert.equal(matchesLine(line, state, "proxy.example:443"), true);
  const viaNode = { ...line, access: { ...line.access, host: "" } };
  assert.equal(lineEndpoint(viaNode, state.nodes), "192.0.2.1:443");
  assert.equal(lineEndpoint(viaNode, []), "端口 443");
  assert.equal(lineEndpoint({ ...viaNode, hops: [] }, []), "—");
  for (const mode of ["auto", "manual"]) {
    const legacy = { ...viaNode, access: { ...viaNode.access, tls: { ...line.access.tls, mode, domain: "tls.example" } } };
    assert.equal(lineEndpoint(legacy, state.nodes), "tls.example:443");
    assert.equal(matchesLine(legacy, state, "tls.example:443"), true);
  }
  const ipv6 = { ...line, access: { ...line.access, host: "2001:db8::1" } };
  assert.equal(matchesLine(ipv6, state, "[2001:db8::1]:443"), true);
  assert.equal(matchesLine(ipv6, state, "[2001:db8::1]:8443"), false);
  const published = { ...line, hops: [{ ...line.hops[0], port: 21457 }], access: { ...line.access, publish_host: "2001:db8::10", publish_port: 8443 } };
  assert.equal(lineEndpoint(published, state.nodes), "[2001:db8::10]:8443");
  assert.equal(matchesLine(published, state, "[2001:db8::10]:8443 proxy.example 21457"), true);
  assert.equal(lineEndpoint({ ...published, access: { ...published.access, publish_port: null } }, []), "[2001:db8::10]:21457");

  const vmessB64 = Buffer.from(JSON.stringify({ add: "198.51.100.55", port: "8443", id: "secret-vmess-uuid" })).toString("base64url");
  assert.deepEqual(parseExternalSummary(`vmess://${vmessB64}#节点备注`), { protocol: "VMESS", target: "198.51.100.55:8443" });
  const wgB64 = Buffer.from(JSON.stringify({
    type: "wireguard",
    "private-key": "secret-wg-priv",
    peers: [{ server: "198.51.100.66", port: 51820 }, { server: "2001:db8::66", port: 51821 }],
  })).toString("base64url");
  assert.deepEqual(parseExternalSummary(`mihomo://${wgB64}`), {
    protocol: "WIREGUARD",
    target: "198.51.100.66:51820、[2001:db8::66]:51821",
  });
  const ssrB64 = Buffer.from("198.51.100.88:8389:origin:aes-256-cfb:plain:cGFzcw/?obfsparam=").toString("base64url");
  assert.deepEqual(parseExternalSummary(`ssr://${ssrB64}#SSR节点`), {
    protocol: "SSR",
    target: "198.51.100.88:8389",
  });
  const ssB64 = Buffer.from("aes-256-gcm:secret-ss-pass@198.51.100.77:8388").toString("base64");
  assert.deepEqual(parseExternalSummary(`ss://${ssB64}?plugin=obfs-local#tag`), {
    protocol: "SS",
    target: "198.51.100.77:8388",
  });
  assert.deepEqual(parseExternalSummary(`ss://${ssB64}/?plugin=obfs-local#tag`), {
    protocol: "SS",
    target: "198.51.100.77:8388",
  });
  assert.deepEqual(parseExternalSummary("vmess://!!!corrupted-secret-payload!!!"), {
    protocol: "VMESS",
    target: "地址未知",
  });
});
