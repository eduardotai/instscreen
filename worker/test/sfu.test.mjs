import test from "node:test";
import assert from "node:assert/strict";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { Miniflare } from "miniflare";
import { parseRoomPath, estimateEgressBytes } from "../src/protocol.js";
import { playReserveBytes, PLAY_RESERVE_KBPS, PLAY_RESERVE_SECONDS } from "../src/sfu.js";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

function dummyOffer() {
  return {
    type: "offer",
    sdp: "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:0\r\n",
  };
}

function dummyAnswer(sdp) {
  return {
    type: "answer",
    sdp: String(sdp || "").replace("a=mid:0", "a=mid:0\r\na=setup:passive") || "v=0\r\n",
  };
}

function mockRealtime() {
  const sessions = new Map();
  return async (request) => {
    const url = new URL(request.url);
    const auth = request.headers.get("Authorization") || "";
    if (!auth.startsWith("Bearer ")) {
      return new Response(JSON.stringify({ error: "unauthorized" }), { status: 401 });
    }
    if (url.pathname.endsWith("/sessions/new") && request.method === "POST") {
      const id = "sess" + (sessions.size + 1);
      sessions.set(id, { tracks: [] });
      return Response.json({ sessionId: id });
    }
    const tm = url.pathname.match(/\/sessions\/([^/]+)\/tracks\/new$/);
    if (tm && request.method === "POST") {
      const body = await request.json();
      const sid = tm[1];
      if (!sessions.has(sid)) sessions.set(sid, { tracks: [] });
      sessions.get(sid).tracks.push(...(body.tracks || []));
      if (body.sessionDescription && body.sessionDescription.type === "offer") {
        return Response.json({
          sessionDescription: dummyAnswer(body.sessionDescription.sdp),
          tracks: body.tracks,
        });
      }
      return Response.json({
        sessionDescription: dummyOffer(),
        requiresImmediateRenegotiation: true,
        tracks: (body.tracks || []).map((t, i) => ({ ...t, mid: String(i) })),
      });
    }
    const rm = url.pathname.match(/\/sessions\/([^/]+)\/renegotiate$/);
    if (rm && request.method === "PUT") {
      return Response.json({ sessionDescription: dummyAnswer("ok") });
    }
    return new Response("not found", { status: 404 });
  };
}

async function mf(extra = {}) {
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
      REALTIME_APP_ID: extra.appId ?? "app-test",
      REALTIME_APP_SECRET: extra.secret ?? "secret-test",
      REALTIME_API_BASE: extra.apiBase ?? "https://rtc.example.test/v1",
      BUDGET_GB_LIMIT: extra.budgetGb ?? "900",
    },
    outboundService: extra.outbound ?? mockRealtime(),
  });
}

test("parseRoomPath distinguishes signaling WS from the SFU mint path", () => {
  assert.deepEqual(parseRoomPath("/r/salaTest1"), { roomId: "salaTest1", sfu: false });
  assert.deepEqual(parseRoomPath("/r/salaTest1/sfu"), { roomId: "salaTest1", sfu: true });
  assert.equal(parseRoomPath("/r/sala/sfu/extra"), null);
  assert.equal(parseRoomPath("/health"), null);
});

test("play reservation is 30 min at 2.5 Mbps for one viewer", () => {
  assert.equal(playReserveBytes(), estimateEgressBytes(PLAY_RESERVE_KBPS, PLAY_RESERVE_SECONDS, 1));
  assert.equal(playReserveBytes(), 562500000);
});

test("GET /r/:id/sfu reports sfu without leaking the app secret", async () => {
  const m = await mf();
  try {
    const res = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu");
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.equal(body.sfu, true);
    assert.equal(body.budget_ok, true);
    assert.equal(body.publisher, false);
    const raw = JSON.stringify(body);
    assert.equal(raw.includes("secret-test"), false);
  } finally {
    await m.dispose();
  }
});

test("publish then play mints CF sessions; play is refused at the budget cap", async () => {
  const m = await mf();
  try {
    const pub = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        action: "publish",
        sessionDescription: dummyOffer(),
        tracks: [
          { location: "local", mid: "0", trackName: "video" },
          { location: "local", mid: "1", trackName: "audio" },
        ],
      }),
    });
    assert.equal(pub.status, 200);
    const pubBody = await pub.json();
    assert.ok(pubBody.sessionId);
    assert.equal(pubBody.sessionDescription.type, "answer");
    assert.equal(JSON.stringify(pubBody).includes("secret-test"), false);

    const got = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu");
    const status = await got.json();
    assert.equal(status.publisher, true);

    const play = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ action: "play" }),
    });
    assert.equal(play.status, 200);
    const playBody = await play.json();
    assert.ok(playBody.sessionId);
    assert.notEqual(playBody.sessionId, pubBody.sessionId);
    assert.equal(playBody.sessionDescription.type, "offer");
    assert.equal(playBody.requiresImmediateRenegotiation, true);

    const ans = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        action: "answer",
        sessionId: playBody.sessionId,
        sessionDescription: dummyAnswer(playBody.sessionDescription.sdp),
      }),
    });
    assert.equal(ans.status, 200);

    const env = await m.getBindings();
    await env.BUDGET.getByName("global").add(900e9);
    const blocked = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ action: "play" }),
    });
    assert.equal(blocked.status, 429);
    const b = await blocked.json();
    assert.equal(b.budget_ok, false);
  } finally {
    await m.dispose();
  }
});

test("OPTIONS /r/:id/sfu echoes Access-Control-Request-Headers for Chromium/Opera preflight", async () => {
  const m = await mf();
  try {
    const res = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "OPTIONS",
      headers: {
        Origin: "https://instscreen.com.br",
        "Access-Control-Request-Method": "POST",
        "Access-Control-Request-Headers": "content-type, accept",
      },
    });
    assert.equal(res.status, 204);
    assert.equal(res.headers.get("Access-Control-Allow-Origin"), "https://instscreen.com.br");
    const allow = (res.headers.get("Access-Control-Allow-Headers") || "").toLowerCase();
    assert.ok(allow.includes("content-type"), allow);
    assert.ok(allow.includes("accept"), allow);
    const methods = (res.headers.get("Access-Control-Allow-Methods") || "").toUpperCase();
    assert.ok(methods.includes("POST"), methods);
  } finally {
    await m.dispose();
  }
});

test("play without a publisher is 409; missing secret is 503", async () => {
  const m = await mf();
  try {
    const play = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ action: "play" }),
    });
    assert.equal(play.status, 409);
    const body = await play.json();
    assert.equal(body.need_publish, true);
  } finally {
    await m.dispose();
  }

  const off = await mf({ secret: "" });
  try {
    const health = await off.dispatchFetch("https://sinal.test/health");
    assert.equal((await health.json()).sfu, false);
    const mint = await off.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ action: "publish", sessionDescription: dummyOffer(), tracks: [{ mid: "0" }] }),
    });
    assert.equal(mint.status, 503);
  } finally {
    await off.dispose();
  }
});
