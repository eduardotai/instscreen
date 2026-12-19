import test from "node:test";
import assert from "node:assert/strict";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { Miniflare } from "miniflare";
import { parseRoomPath, estimateEgressBytes, sfuAuthToken } from "../src/protocol.js";
import { playReserveBytes, PLAY_RESERVE_KBPS, PLAY_RESERVE_SECONDS } from "../src/sfu.js";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

function dummyOffer() {
  return { type: "offer", sdp: "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n" };
}

function dummyAnswer(sdp) {
  return { type: "answer", sdp: sdp || dummyOffer().sdp };
}

function mockRealtime() {
  let seq = 0;
  return async (request) => {
    const url = new URL(request.url);
    assert.equal(request.headers.get("Authorization"), "Bearer secret-test");
    if (url.pathname.endsWith("/sessions/new") && request.method === "POST") {
      seq += 1;
      return Response.json({ sessionId: `cf-sess-${seq}` });
    }
    if (url.pathname.endsWith("/tracks/new") && request.method === "POST") {
      const body = await request.json();
      const isPub = Boolean(body.sessionDescription);
      return Response.json({
        sessionDescription: isPub
          ? { type: "answer", sdp: "v=0\r\na=cf-answer\r\n" }
          : { type: "offer", sdp: "v=0\r\na=cf-offer\r\n" },
        requiresImmediateRenegotiation: !isPub,
        tracks: body.tracks || [],
      });
    }
    if (url.pathname.endsWith("/renegotiate") && request.method === "PUT") {
      return Response.json({ sessionDescription: { type: "answer", sdp: "v=0\r\n" } });
    }
    return new Response("unexpected " + url.pathname, { status: 404 });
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
      ...(extra.bindings || {}),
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

test("publish/play/answer require key-derived HMAC auth and bind sessionId to room", async () => {
  const m = await mf();
  try {
    const auth = await sfuAuthToken("salaTest1", "room-secret-key");
    const wrongAuth = await sfuAuthToken("salaTest1", "wrong-key");

    // Missing auth is rejected with 401.
    const unauthPub = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        action: "publish",
        sessionDescription: dummyOffer(),
        tracks: [{ location: "local", mid: "0", trackName: "video" }],
      }),
    });
    assert.equal(unauthPub.status, 401);

    // Legitimate publish succeeds and binds room's sfu_auth_hash.
    const pub = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        action: "publish",
        auth,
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

    // Outsider cannot overwrite publisher with a different auth token.
    const overwrite = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        action: "publish",
        auth: wrongAuth,
        sessionDescription: dummyOffer(),
        tracks: [{ location: "local", mid: "0", trackName: "video" }],
      }),
    });
    assert.equal(overwrite.status, 403);

    const got = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu");
    const status = await got.json();
    assert.equal(status.publisher, true);

    // Wrong auth cannot call play.
    const badPlay = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ action: "play", auth: wrongAuth }),
    });
    assert.equal(badPlay.status, 403);

    // Legitimate play mints a session bound to salaTest1.
    const play = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ action: "play", auth }),
    });
    assert.equal(play.status, 200);
    const playBody = await play.json();
    assert.ok(playBody.sessionId);
    assert.notEqual(playBody.sessionId, pubBody.sessionId);
    assert.equal(playBody.sessionDescription.type, "offer");
    assert.equal(playBody.requiresImmediateRenegotiation, true);

    // Answer with foreign/unknown sessionId is rejected with 403.
    const foreignAns = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        action: "answer",
        auth,
        sessionId: "cf-sess-foreign-999",
        sessionDescription: dummyAnswer(playBody.sessionDescription.sdp),
      }),
    });
    assert.equal(foreignAns.status, 403);

    // Answer with the room's issued sessionId succeeds.
    const ans = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        action: "answer",
        auth,
        sessionId: playBody.sessionId,
        sessionDescription: dummyAnswer(playBody.sessionDescription.sdp),
      }),
    });
    assert.equal(ans.status, 200);

    // Budget cap still blocks new play sessions with 429.
    const env = await m.getBindings();
    await env.BUDGET.getByName("global").add(900e9);
    const blocked = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ action: "play", auth }),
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

test("SFU rate limits play per IP and per room without draining budget", async () => {
  const m = await mf({
    bindings: { SFU_RL_IP_PLAY: "2", SFU_RL_ROOM_PLAY: "3" },
  });
  try {
    const auth = await sfuAuthToken("salaRate1", "rate-secret");
    const pub = await m.dispatchFetch("https://sinal.test/r/salaRate1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json", "CF-Connecting-IP": "198.51.100.1" },
      body: JSON.stringify({
        action: "publish",
        auth,
        sessionDescription: dummyOffer(),
        tracks: [{ location: "local", mid: "0", trackName: "video" }],
      }),
    });
    assert.equal(pub.status, 200);

    // Two plays from IP A succeed; third is rate-limited (429).
    for (let i = 0; i < 2; i++) {
      const r = await m.dispatchFetch("https://sinal.test/r/salaRate1/sfu", {
        method: "POST",
        headers: { "Content-Type": "application/json", "CF-Connecting-IP": "198.51.100.10" },
        body: JSON.stringify({ action: "play", auth }),
      });
      assert.equal(r.status, 200);
    }
    const ipLimited = await m.dispatchFetch("https://sinal.test/r/salaRate1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json", "CF-Connecting-IP": "198.51.100.10" },
      body: JSON.stringify({ action: "play", auth }),
    });
    assert.equal(ipLimited.status, 429);
    assert.equal((await ipLimited.json()).rate_limited, true);

    // One more play from IP B hits room limit of 3, then fourth from IP B is room-rate-limited.
    const ipB1 = await m.dispatchFetch("https://sinal.test/r/salaRate1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json", "CF-Connecting-IP": "198.51.100.20" },
      body: JSON.stringify({ action: "play", auth }),
    });
    assert.equal(ipB1.status, 200);
    const roomLimited = await m.dispatchFetch("https://sinal.test/r/salaRate1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json", "CF-Connecting-IP": "198.51.100.20" },
      body: JSON.stringify({ action: "play", auth }),
    });
    assert.equal(roomLimited.status, 429);
    assert.equal((await roomLimited.json()).rate_limited, true);

    // Budget was only charged for the 3 successful play calls, not the 2 rejected ones.
    const snap = await (await m.dispatchFetch("https://sinal.test/budget")).json();
    assert.equal(snap.used_bytes, 3 * playReserveBytes());
  } finally {
    await m.dispose();
  }
});

test("play without a publisher is 409; missing secret is 503", async () => {
  const m = await mf();
  try {
    const auth = await sfuAuthToken("salaTest1", "room-secret-key");
    const play = await m.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ action: "play", auth }),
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
    const auth = await sfuAuthToken("salaTest1", "room-secret-key");
    const mint = await off.dispatchFetch("https://sinal.test/r/salaTest1/sfu", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ action: "publish", auth, sessionDescription: dummyOffer(), tracks: [{ mid: "0" }] }),
    });
    assert.equal(mint.status, 503);
  } finally {
    await off.dispose();
  }
});
