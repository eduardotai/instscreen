import test from "node:test";
import assert from "node:assert/strict";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { Miniflare } from "miniflare";
import { hostAuthToken } from "../src/protocol.js";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

function hex(n) {
  return "ab".repeat(n);
}

async function mf() {
  return new Miniflare({
    modules: true,
    modulesRoot: path.join(ROOT, "src"),
    scriptPath: path.join(ROOT, "src", "index.js"),
    modulesRules: [{ type: "ESModule", include: ["**/*.js"] }],
    compatibilityDate: "2025-09-20",
    durableObjects: {
      ROOM: { className: "Room", useSQLite: true },
      BUDGET: { className: "Budget", useSQLite: true },
    },
    bindings: {
      REALTIME_APP_ID: "",
      REALTIME_APP_SECRET: "",
      BUDGET_GB_LIMIT: "900",
    },
  });
}

test("health is public and reports SFU off when the secret is missing", async () => {
  const m = await mf();
  try {
    const res = await m.dispatchFetch("https://sinal.test/health");
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.equal(body.ok, true);
    assert.equal(body.sfu, false);
    assert.equal(body.budget_ok, true);
  } finally {
    await m.dispose();
  }
});

test("unknown rooms and bad ids are rejected before a DO wakes", async () => {
  const m = await mf();
  try {
    const miss = await m.dispatchFetch("https://sinal.test/nope");
    assert.equal(miss.status, 404);
    const bad = await m.dispatchFetch("https://sinal.test/r/x");
    assert.equal(bad.status, 400);
  } finally {
    await m.dispose();
  }
});

test("Durable Object room authenticates host and rejects unauthorized takeover", async () => {
  const m = await mf();
  try {
    const noAuth = await m.dispatchFetch("https://sinal.test/r/salaTest1?role=host", {
      headers: { Upgrade: "websocket" },
    });
    assert.equal(noAuth.status, 401);

    const hostAuth = await hostAuthToken("salaTest1", "host-secret-key");
    const attackerAuth = await hostAuthToken("salaTest1", "attacker-wrong-key");

    const host = await m.dispatchFetch(
      `https://sinal.test/r/salaTest1?role=host&auth=${hostAuth}`,
      { headers: { Upgrade: "websocket" } },
    );
    assert.equal(host.status, 101);
    const hostWs = host.webSocket;
    hostWs.accept();

    // Unauthorized takeover attempt must fail with 403 and keep the real host connected.
    const takeover = await m.dispatchFetch(
      `https://sinal.test/r/salaTest1?role=host&auth=${attackerAuth}`,
      { headers: { Upgrade: "websocket" } },
    );
    assert.equal(takeover.status, 403);

    const viewer = await m.dispatchFetch(
      "https://sinal.test/r/salaTest1?role=viewer&vid=aabbcc",
      { headers: { Upgrade: "websocket" } },
    );
    assert.equal(viewer.status, 101);
    const viewWs = viewer.webSocket;
    viewWs.accept();

    const blob = hex(40);
    const fromViewer = new Promise((resolve, reject) => {
      const t = setTimeout(() => reject(new Error("host got no offer")), 3000);
      hostWs.addEventListener("message", (ev) => {
        clearTimeout(t);
        resolve(JSON.parse(ev.data));
      });
    });
    viewWs.send(JSON.stringify({ v: "aabbcc", p: blob }));
    const got = await fromViewer;
    assert.equal(got.v, "aabbcc");
    assert.equal(got.p, blob);

    const fromHost = new Promise((resolve, reject) => {
      const t = setTimeout(() => reject(new Error("viewer got no answer")), 3000);
      viewWs.addEventListener("message", (ev) => {
        clearTimeout(t);
        resolve(JSON.parse(ev.data));
      });
    });
    const reply = hex(48);
    hostWs.send(JSON.stringify({ v: "aabbcc", p: reply }));
    const back = await fromHost;
    assert.equal(back.v, "aabbcc");
    assert.equal(back.p, reply);

    // Legitimate host with the same auth can reconnect and replace its socket.
    const reconnect = await m.dispatchFetch(
      `https://sinal.test/r/salaTest1?role=host&auth=${hostAuth}`,
      { headers: { Upgrade: "websocket" } },
    );
    assert.equal(reconnect.status, 101);
    const hostWs2 = reconnect.webSocket;
    hostWs2.accept();

    hostWs2.close(1000, "done");
    viewWs.close(1000, "done");
  } finally {
    await m.dispose();
  }
});

test("budget DO tracks monthly estimated egress and trips near the cap", async () => {
  const m = await mf();
  try {
    const snap = await m.dispatchFetch("https://sinal.test/budget");
    assert.equal(snap.status, 200);
    const body = await snap.json();
    assert.equal(body.ok, true);
    assert.ok(body.limit_bytes >= 900e9);
    assert.equal(body.used_bytes, 0);

    const env = await m.getBindings();
    const after = await env.BUDGET.getByName("global").add(900e9);
    assert.equal(after.ok, false);
    assert.ok(after.used_bytes >= 900e9);

    const again = await m.dispatchFetch("https://sinal.test/budget");
    const used = await again.json();
    assert.equal(used.ok, false);
  } finally {
    await m.dispose();
  }
});
