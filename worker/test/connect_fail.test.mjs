// Failure paths a client can hit while connecting. Status codes and error
// strings are the ones the Worker currently returns (do not "fix" them here).
import test from "node:test";
import assert from "node:assert/strict";
import { startWorker } from "./support/worker.mjs";
import {
  MAX_PAYLOAD_BYTES,
  MAX_VIEWERS,
  hostAuthToken,
  parseEnvelope,
  sfuAuthToken,
} from "../src/protocol.js";

const AUTH = "ab".repeat(32);
const OFFER = { type: "offer", sdp: "v=0\r\n" };
const TRACKS = [{ location: "local", mid: "0", trackName: "video" }];
const CIPHER = "aa".repeat(28);

async function mf(sfuOn = false) {
  return startWorker({
    bindings: {
      REALTIME_APP_ID: sfuOn ? "app-test" : "",
      REALTIME_APP_SECRET: sfuOn ? "secret-test" : "",
      REALTIME_API_BASE: "https://rtc.example.test/v1",
      BUDGET_GB_LIMIT: "900",
    },
  });
}

function wsHeaders() {
  return { headers: { Upgrade: "websocket" } };
}

async function waitJson(ws, ms = 3000) {
  return new Promise((resolve, reject) => {
    const t = setTimeout(() => reject(new Error("no websocket message")), ms);
    ws.addEventListener(
      "message",
      (ev) => {
        clearTimeout(t);
        resolve(JSON.parse(ev.data));
      },
      { once: true },
    );
  });
}

test("parseEnvelope rejects oversized, pong-only, and non-object payloads", () => {
  assert.equal(parseEnvelope("pong").ping, true);
  assert.equal(parseEnvelope("x".repeat(MAX_PAYLOAD_BYTES + 1)).error, "mensagem grande demais");
  // Arrays are typeof object, so this path reports a missing `v` rather than bad JSON.
  assert.equal(parseEnvelope("[]").error, "v inválido");
  assert.equal(parseEnvelope("0").error, "json inválido");
  assert.equal(parseEnvelope(null).error, "mensagem inválida");
});

test("unknown route, invalid room id, and missing Upgrade fail before a session starts", async () => {
  const m = await mf();
  try {
    const miss = await m.dispatchFetch("https://sinal.test/nope");
    assert.equal(miss.status, 404);
    const missBody = await miss.json();
    assert.equal(missBody.error, "not found");
    assert.ok(Array.isArray(missBody.endpoints));

    const extra = await m.dispatchFetch("https://sinal.test/r/salaOk1/ws");
    assert.equal(extra.status, 404);

    const bad = await m.dispatchFetch("https://sinal.test/r/ab", wsHeaders());
    assert.equal(bad.status, 400);
    assert.equal((await bad.json()).error, "sala inválida");

    const noUp = await m.dispatchFetch("https://sinal.test/r/salaOk1", { method: "POST" });
    assert.equal(noUp.status, 426);
    assert.equal((await noUp.json()).error, "Upgrade: websocket");

    const empty = await m.dispatchFetch("https://sinal.test/r/salaOk1");
    assert.equal(empty.status, 200);
    assert.deepEqual(await empty.json(), { host: false, viewers: 0 });
  } finally {
    await m.dispose();
  }
});

test("websocket join without role or vid is rejected with the documented 400s", async () => {
  const m = await mf();
  try {
    const noRole = await m.dispatchFetch("https://sinal.test/r/salaJoin1", wsHeaders());
    assert.equal(noRole.status, 400);
    assert.equal((await noRole.json()).error, "role=host|viewer obrigatório");

    const noVid = await m.dispatchFetch("https://sinal.test/r/salaJoin1?role=viewer", wsHeaders());
    assert.equal(noVid.status, 400);
    assert.equal((await noVid.json()).error, "vid inválido");

    const badVid = await m.dispatchFetch(
      "https://sinal.test/r/salaJoin1?role=viewer&vid=no/slash",
      wsHeaders(),
    );
    assert.equal(badVid.status, 400);
    assert.equal((await badVid.json()).error, "vid inválido");
  } finally {
    await m.dispose();
  }
});

test("a 17th distinct viewer is sala cheia; a spare-seat same-vid refresh replaces", async () => {
  const m = await mf();
  const sockets = [];
  try {
    const first = await m.dispatchFetch(
      "https://sinal.test/r/salaCheia1?role=viewer&vid=v0",
      wsHeaders(),
    );
    assert.equal(first.status, 101);
    first.webSocket.accept();
    sockets.push(first.webSocket);

    const refresh = await m.dispatchFetch(
      "https://sinal.test/r/salaCheia1?role=viewer&vid=v0",
      wsHeaders(),
    );
    assert.equal(refresh.status, 101);
    refresh.webSocket.accept();
    sockets.push(refresh.webSocket);

    for (let i = 1; i < MAX_VIEWERS; i++) {
      const r = await m.dispatchFetch(
        `https://sinal.test/r/salaCheia1?role=viewer&vid=v${i}`,
        wsHeaders(),
      );
      assert.equal(r.status, 101, `viewer ${i}`);
      r.webSocket.accept();
      sockets.push(r.webSocket);
    }
    const full = await m.dispatchFetch(
      "https://sinal.test/r/salaCheia1?role=viewer&vid=overflow",
      wsHeaders(),
    );
    assert.equal(full.status, 429);
    assert.equal(await full.text(), "sala cheia");

    const occupied = await m.dispatchFetch("https://sinal.test/r/salaCheia1");
    assert.deepEqual(await occupied.json(), { host: false, viewers: MAX_VIEWERS });
  } finally {
    for (const ws of sockets) {
      try {
        ws.close(1000, "done");
      } catch {
        /* ignore */
      }
    }
    await m.dispose();
  }
});

test("viewer signaling fails closed when the host is offline or the envelope is junk", async () => {
  const m = await mf();
  try {
    const view = await m.dispatchFetch(
      "https://sinal.test/r/salaOff1?role=viewer&vid=aabbcc",
      wsHeaders(),
    );
    assert.equal(view.status, 101);
    const ws = view.webSocket;
    ws.accept();

    const offline = waitJson(ws);
    ws.send(JSON.stringify({ v: "aabbcc", p: CIPHER }));
    assert.deepEqual(await offline, { error: "host offline" });

    const badJson = waitJson(ws);
    ws.send("{");
    assert.deepEqual(await badJson, { error: "json inválido" });

    const huge = waitJson(ws);
    ws.send("x".repeat(MAX_PAYLOAD_BYTES + 1));
    assert.deepEqual(await huge, { error: "mensagem grande demais" });

    const hostAuth = await hostAuthToken("salaOff1", "host-secret-key");
    const host = await m.dispatchFetch(
      `https://sinal.test/r/salaOff1?role=host&auth=${hostAuth}`,
      wsHeaders(),
    );
    assert.equal(host.status, 101);
    host.webSocket.accept();
    const toHost = waitJson(host.webSocket);
    ws.send(JSON.stringify({ v: "aabbcc", p: CIPHER }));
    assert.equal((await toHost).p, CIPHER);
    host.webSocket.close(1000, "done");
    ws.close(1000, "done");
  } finally {
    await m.dispose();
  }
});

test("SFU mint rejects the wrong method, action, and missing publish/answer fields", async () => {
  const m = await mf(true);
  try {
    const auth = await sfuAuthToken("salaSfu1", "room-secret-key");
    const sfu = (body, method = "POST") =>
      m.dispatchFetch("https://sinal.test/r/salaSfu1/sfu", {
        method,
        headers: { "Content-Type": "application/json" },
        body: method === "GET" ? undefined : JSON.stringify(body),
      });

    const put = await sfu({}, "PUT");
    assert.equal(put.status, 405);
    assert.equal((await put.json()).error, "POST ou GET");

    const action = await sfu({ action: "join", auth });
    assert.equal(action.status, 400);
    assert.equal((await action.json()).error, "action=publish|play|answer|status");

    const noOffer = await sfu({ action: "publish", auth, tracks: TRACKS });
    assert.equal(noOffer.status, 400);
    assert.equal((await noOffer.json()).error, "sessionDescription (offer) obrigatório");

    const answerType = await sfu({
      action: "publish",
      auth,
      sessionDescription: { type: "answer", sdp: "v=0" },
      tracks: TRACKS,
    });
    assert.equal(answerType.status, 400);
    assert.equal((await answerType.json()).error, "sessionDescription (offer) obrigatório");

    const noTracks = await sfu({ action: "publish", auth, sessionDescription: OFFER });
    assert.equal(noTracks.status, 400);
    assert.equal((await noTracks.json()).error, "tracks obrigatório");

    const noAnswer = await sfu({ action: "answer", auth, sessionId: "s1" });
    assert.equal(noAnswer.status, 400);
    assert.equal((await noAnswer.json()).error, "sessionId e sessionDescription obrigatórios");
  } finally {
    await m.dispose();
  }
});
