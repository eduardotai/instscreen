// Host-only relay credentials, the global per-IP limit, session status and budget settlement.
import test from "node:test";
import assert from "node:assert/strict";
import { startWorker } from "./support/worker.mjs";
import { hostAuthToken, ipBucket, sfuAuthToken, sha256Hex } from "../src/protocol.js";
import { playReserveBytes, settleSession } from "../src/sfu.js";

const OFFER = { type: "offer", sdp: "v=0\r\n" };
const TRACKS = [{ location: "local", mid: "0", trackName: "video" }];

/** Fake SFU. `states[id]` overrides what GET /sessions/{id} answers. */
function fakeSfu(states = {}) {
  let seq = 0;
  return async (request) => {
    const p = new URL(request.url).pathname;
    if (p.endsWith("/sessions/new")) return Response.json({ sessionId: `s${++seq}` });
    if (p.endsWith("/tracks/new")) {
      const isPub = Boolean((await request.json()).sessionDescription);
      return Response.json({ sessionDescription: { type: isPub ? "answer" : "offer", sdp: "v=0\r\n" } });
    }
    if (p.endsWith("/renegotiate")) return Response.json({});
    const id = p.split("/").pop();
    if (states[id] === null) return Response.json({ error: "session not found" }, { status: 404 });
    return Response.json(states[id] || { connectionState: "connected", egressBytes: 0 });
  };
}

async function withWorker(opts, run) {
  const m = startWorker({
    bindings: {
      REALTIME_APP_ID: "app-test",
      REALTIME_APP_SECRET: "secret-test",
      REALTIME_API_BASE: "https://rtc.example.test/v1",
      BUDGET_GB_LIMIT: "900",
      ...(opts.bindings || {}),
    },
    outboundService: fakeSfu(opts.states),
  });
  const sfu = async (room, body, ip = "198.51.100.1") => {
    const r = await m.dispatchFetch(`https://sinal.test/r/${room}/sfu`, {
      method: "POST",
      headers: { "Content-Type": "application/json", "CF-Connecting-IP": ip },
      body: JSON.stringify(body),
    });
    return { status: r.status, body: await r.json() };
  };
  const used = async () => (await (await m.dispatchFetch("https://sinal.test/budget")).json()).used_bytes;
  const host = async (room, secret) => {
    const q = `role=host&auth=${await hostAuthToken(room, secret)}&sfu=${await sha256Hex(await sfuAuthToken(room, secret))}`;
    const r = await m.dispatchFetch(`https://sinal.test/r/${room}?${q}`, { headers: { Upgrade: "websocket" } });
    if (r.webSocket) r.webSocket.accept();
    return r;
  };
  try {
    await run({ m, sfu, used, host });
  } finally {
    await m.dispose();
  }
}

async function until(fn, ms = 5000) {
  const end = Date.now() + ms;
  for (;;) {
    const v = await fn();
    if (v || Date.now() > end) return v;
    await new Promise((r) => setTimeout(r, 40));
  }
}

test("someone who only has the link cannot publish, play, ask status or replace the host", async () => {
  await withWorker({}, async ({ m, sfu, host }) => {
    const room = "salaAuth1";
    assert.equal((await host(room, "host-secret")).status, 101);
    const link = await sfuAuthToken(room, "link-key");
    const own = await sfuAuthToken(room, "host-secret");

    // Before the host ever publishes: the room's relay is already taken.
    const squat = await sfu(room, { action: "publish", auth: link, sessionDescription: OFFER, tracks: TRACKS });
    assert.equal(squat.status, 403);
    const pub = await sfu(room, {
      action: "publish", auth: own, answerHash: await sha256Hex(link), sessionDescription: OFFER, tracks: TRACKS,
    });
    assert.equal(pub.status, 200);
    assert.equal((await sfu(room, { action: "publish", auth: link, sessionDescription: OFFER, tracks: TRACKS })).status, 403);
    assert.equal((await sfu(room, { action: "play", auth: link })).status, 403);
    assert.equal((await sfu(room, { action: "status", auth: link, sessions: [] })).status, 403);
    const takeover = await m.dispatchFetch(
      `https://sinal.test/r/${room}?role=host&auth=${await hostAuthToken(room, "link-key")}`,
      { headers: { Upgrade: "websocket" } },
    );
    assert.equal(takeover.status, 403);

    // v0.12.7 viewers answer with the link token: only for a session the host minted.
    const play = await sfu(room, { action: "play", auth: own });
    assert.equal(play.status, 200);
    const answer = (sessionId) =>
      sfu(room, { action: "answer", auth: link, sessionId, sessionDescription: { type: "answer", sdp: "v=0" } });
    assert.equal((await answer(play.body.sessionId)).status, 200);
    assert.equal((await answer("s999")).status, 403);
  });
});

test("the per-IP limit does not reset with an invented room name", async () => {
  await withWorker({ bindings: { SFU_RL_IP_PLAY: "3", SFU_RL_IP_PUBLISH: "50" } }, async ({ sfu, used }) => {
    let ok = 0;
    let limited = 0;
    for (let i = 0; i < 6; i++) {
      const room = `inventada${i}`;
      const auth = await sfuAuthToken(room, "x");
      assert.equal((await sfu(room, { action: "publish", auth, sessionDescription: OFFER, tracks: TRACKS })).status, 200);
      const r = await sfu(room, { action: "play", auth });
      if (r.status === 200) ok++;
      else if (r.status === 429 && r.body.rate_limited) limited++;
    }
    assert.deepEqual([ok, limited], [3, 3]);
    assert.equal(await used(), 3 * playReserveBytes());
    // Someone else is not affected.
    const auth = await sfuAuthToken("inventada0", "x");
    assert.equal((await sfu("inventada0", { action: "play", auth }, "203.0.113.9")).status, 200);
  });
});

test("the daily play cap holds after the minute window", async () => {
  await withWorker({ bindings: { SFU_RL_IP_PLAY_DAY: "2" } }, async ({ sfu }) => {
    const auth = await sfuAuthToken("salaDia1", "x");
    await sfu("salaDia1", { action: "publish", auth, sessionDescription: OFFER, tracks: TRACKS });
    const got = [];
    for (let i = 0; i < 3; i++) got.push((await sfu("salaDia1", { action: "play", auth })).status);
    assert.deepEqual(got, [200, 200, 429]);
  });
});

test("status tells the host which viewers are gone and ignores foreign sessions", async () => {
  await withWorker({ states: { s3: { connectionState: "closed", egressBytes: 5 }, s4: null } }, async ({ sfu }) => {
    const auth = await sfuAuthToken("salaStat1", "x");
    await sfu("salaStat1", { action: "publish", auth, sessionDescription: OFFER, tracks: TRACKS });
    for (let i = 0; i < 3; i++) await sfu("salaStat1", { action: "play", auth });
    const r = await sfu("salaStat1", { action: "status", auth, sessions: ["s2", "s3", "s4", "foreign"] });
    assert.equal(r.status, 200);
    assert.equal(r.body.publisher, "connected");
    assert.deepEqual(r.body.sessions, { s2: "connected", s3: "closed", s4: "gone" });
  });
});

test("the budget ends up with the bytes the SFU really sent", async () => {
  const over = playReserveBytes() + 7_000;
  const states = {
    s2: { connectionState: "closed", egressBytes: 1234 }, // left early: refund
    s3: { connectionState: "connected", egressBytes: over }, // long stream: charged beyond the reservation
  };
  await withWorker({ states, bindings: { SFU_SETTLE_MS: "150" } }, async ({ sfu, used, host }) => {
    // As in real life: without a host, the room is erased once the first viewer is settled.
    assert.equal((await host("salaUso1", "x")).status, 101);
    const auth = await sfuAuthToken("salaUso1", "x");
    await sfu("salaUso1", { action: "publish", auth, sessionDescription: OFFER, tracks: TRACKS });
    for (let i = 0; i < 2; i++) {
      assert.equal((await sfu("salaUso1", { action: "play", auth })).status, 200);
    }
    const want = 1234 + over;
    await until(async () => (await used()) === want);
    assert.equal(await used(), want);
    // Settling again must not count anything twice.
    await new Promise((r) => setTimeout(r, 500));
    assert.equal(await used(), want);
  });
});

test("settleSession never refunds without a final count", () => {
  const rec = { ts: 0, charged: 1000, month: "2026-12" };
  assert.deepEqual(settleSession(rec, { state: "gone", egress: null }, 1), { rec: { ...rec, done: true }, delta: 0 });
  assert.equal(settleSession(rec, { state: "connected", egress: 10 }, 1).delta, 0);
  assert.equal(settleSession(rec, { state: "closed", egress: 10 }, 1).delta, -990);
  // An SFU that reports no bytes is charged by time: 1 h at 2.5 Mbps.
  assert.equal(settleSession(rec, { state: "connected", egress: null }, 3_600_000).rec.charged, 1_125_000_000);
});

test("ipBucket groups an IPv6 /64 and keeps IPv4 whole", () => {
  assert.equal(ipBucket("198.51.100.7"), "198.51.100.7");
  assert.equal(ipBucket("2804:14d:5c40:4bc4::11a8"), "2804:14d:5c40:4bc4");
  assert.equal(ipBucket("2804:014d:5c40:4bc4:1:2:3:4"), "2804:14d:5c40:4bc4");
  assert.equal(ipBucket("2804::1"), ipBucket("2804:0:0:0:9::2"));
  assert.equal(ipBucket(""), "unknown");
});
