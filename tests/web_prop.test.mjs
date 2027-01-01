// Property-based regression tests for every bug fixed in web/relay.js, web/index.html,
// and web/servidor.html. Loads and executes the REAL production files directly via node:vm
// (zero npm dependencies; runs with `node --test tests/web_prop.test.mjs`).

import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { webcrypto, createHash, createHmac } from "node:crypto";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const WEB_DIR = path.join(ROOT, "web");
const RELAY_SRC = fs.readFileSync(path.join(WEB_DIR, "relay.js"), "utf8");
const INDEX_HTML = fs.readFileSync(path.join(WEB_DIR, "index.html"), "utf8").replaceAll("\r\n", "\n");
const SERVIDOR_HTML = fs.readFileSync(path.join(WEB_DIR, "servidor.html"), "utf8");
const TRANSMITIR_HTML = fs.readFileSync(path.join(WEB_DIR, "transmitir.html"), "utf8").replaceAll("\r\n", "\n");

// Deterministic xorshift64* PRNG for reproducible property testing.
function makeRng(seed = 0x9e3779b97f4a7c15n) {
  let x = BigInt(seed);
  return {
    u32() {
      x ^= x >> 12n;
      x ^= (x << 25n) & 0xffffffffffffffffn;
      x ^= x >> 27n;
      return Number(((x * 0x2545f4914f6cdd1dn) >> 32n) & 0xffffffffn);
    },
    int(min, max) {
      return min + (this.u32() % (max - min + 1));
    },
    bool() {
      return (this.u32() & 1) === 1;
    },
    bytes(len) {
      const a = new Uint8Array(len);
      for (let i = 0; i < len; i++) a[i] = this.u32() & 0xff;
      return a;
    },
    pick(arr) {
      return arr[this.u32() % arr.length];
    },
    str(alphabet, minLen, maxLen) {
      const n = this.int(minLen, maxLen);
      let s = "";
      for (let i = 0; i < n; i++) s += alphabet[this.u32() % alphabet.length];
      return s;
    },
  };
}

// Loads web/relay.js into a sandboxed vm context and exports its internal helpers for testing.
function loadRelaySandbox(MockWebSocket) {
  const win = {};
  const ctx = vm.createContext({
    window: win,
    crypto: webcrypto,
    WebSocket: MockWebSocket,
    TextEncoder,
    TextDecoder,
    Uint8Array,
    Array,
    Map,
    Set,
    Promise,
    Error,
    Math,
    Date,
    JSON,
    setTimeout,
    clearTimeout,
    setInterval,
    clearInterval,
  });
  // Append an internal export hook so we test the REAL file-scoped functions without duplicating them.
  const instrumented = `${RELAY_SRC}\n;window.__test = { BROKERS, SIGNAL_URL, mPkt, mConnect, mSub, mPub, mNext, mqttOpen, relayKey, topicTagV2, seal, unseal, hexEncode, hexDecode, aadHostV3, aadViewerV3, signalWsUrl, isSignalUrl, hostAuthToken, sfuAuthToken, signalHostWsUrl };`;
  vm.runInContext(instrumented, ctx, { filename: "web/relay.js" });
  return { window: win, ...win.__test };
}

// Helper to extract a balanced top-level `function name(...) { ... }` from an HTML file.
function extractFunction(html, fnName) {
  const marker = `function ${fnName}(`;
  const start = html.indexOf(marker);
  assert.notEqual(start, -1, `could not find ${marker}`);
  const braceStart = html.indexOf("{", start);
  let depth = 0;
  let inStr = null;
  let inRegex = false;
  let inClass = false;
  for (let i = braceStart; i < html.length; i++) {
    const ch = html[i];
    if (inStr) {
      if (ch === "\\" && i + 1 < html.length) i++;
      else if (ch === inStr) inStr = null;
      continue;
    }
    if (inRegex) {
      if (ch === "\\" && i + 1 < html.length) i++;
      else if (ch === "[") inClass = true;
      else if (ch === "]") inClass = false;
      else if (ch === "/" && !inClass) inRegex = false;
      continue;
    }
    if (ch === '"' || ch === "'" || ch === "`") {
      inStr = ch;
    } else if (ch === "/" && html[i + 1] !== "/" && html[i + 1] !== "*") {
      const prev = html.slice(Math.max(0, i - 20), i).trimEnd();
      if (/[=(!&|,?:;{\n]$/.test(prev) || prev.endsWith("return")) {
        inRegex = true;
      }
    } else if (ch === "{") {
      depth++;
    } else if (ch === "}") {
      depth--;
      if (depth === 0) return html.slice(start, i + 1);
    }
  }
  throw new Error(`unclosed function ${fnName}`);
}

// =============================================================================
// 1. web/relay.js: mNext 4-byte varint limit, fuzz resilience, chunked framing roundtrip (73fa3d2)
// =============================================================================
test("prop(73fa3d2): web/relay.js mNext enforces 4-byte varint cap and roundtrips chunked streams", () => {
  const { mConnect, mSub, mPub, mNext } = loadRelaySandbox(class {});
  const rng = makeRng(101n);
  const ALPHA = "abcdefghijklmnopqrstuvwxyz0123456789/_-";

  // Fuzz: arbitrary random bytes & >4 continuation-byte varints never throw or infinite-loop.
  for (let trial = 0; trial < 200; trial++) {
    const raw = rng.bytes(rng.int(0, 128));
    const st = { buf: raw };
    let steps = 0;
    while (mNext(st) !== null) {
      steps++;
      assert.ok(steps <= 128, "mNext loop must terminate");
    }

    // Explicit >4-byte malformed remaining-length varint resets st.buf to empty!
    const badVarint = new Uint8Array([0x30, 0x80, 0x80, 0x80, 0x80, 0x01, 0x00]);
    const stBad = { buf: badVarint };
    assert.equal(mNext(stBad), null);
    assert.equal(stBad.buf.length, 0);
  }

  // Roundtrip: arbitrary sequence of Connect/Sub/Pub split across random chunk boundaries.
  for (let trial = 0; trial < 100; trial++) {
    const expected = [];
    const chunks = [];
    const count = rng.int(1, 8);
    for (let k = 0; k < count; k++) {
      const kind = rng.int(0, 2);
      if (kind === 0) {
        const pkt = mConnect(rng.str(ALPHA, 1, 20));
        expected.push({ type: 1 });
        chunks.push(pkt);
      } else if (kind === 1) {
        const pkt = mSub(rng.int(1, 65535), rng.str(ALPHA, 1, 40));
        expected.push({ type: 8 });
        chunks.push(pkt);
      } else {
        const topic = rng.str(ALPHA, 1, 40);
        const payload = rng.bytes(rng.int(0, 400));
        const pkt = mPub(topic, payload);
        expected.push({ type: 3, topic, payload });
        chunks.push(pkt);
      }
    }
    const totalLen = chunks.reduce((a, c) => a + c.length, 0);
    const stream = new Uint8Array(totalLen);
    let off = 0;
    for (const c of chunks) {
      stream.set(c, off);
      off += c.length;
    }

    // Feed stream into mNext using randomized byte-slice splits.
    const st = { buf: new Uint8Array(0) };
    const decoded = [];
    let pos = 0;
    while (pos < stream.length) {
      const step = rng.int(1, Math.max(1, Math.min(37, stream.length - pos)));
      const next = new Uint8Array(st.buf.length + step);
      next.set(st.buf);
      next.set(stream.subarray(pos, pos + step), st.buf.length);
      st.buf = next;
      pos += step;
      let p;
      while ((p = mNext(st))) decoded.push(p);
    }
    assert.equal(st.buf.length, 0);
    assert.equal(decoded.length, expected.length);
    for (let i = 0; i < expected.length; i++) {
      assert.equal(decoded[i].type, expected[i].type);
      if (expected[i].type === 3) {
        const b = decoded[i].body;
        const tl = (b[0] << 8) | b[1];
        const topic = new TextDecoder().decode(b.slice(2, 2 + tl));
        assert.equal(topic, expected[i].topic);
        assert.deepEqual(b.slice(2 + tl), expected[i].payload);
      }
    }
  }
});

// =============================================================================
// 2. web/relay.js: seal/unseal (<28B, AAD tamper rejection) & topicTagV2 Rust parity (73fa3d2, 19226c7)
// =============================================================================
test("prop(73fa3d2, 19226c7): web/relay.js unseal guards <28B, binds AAD, and topicTagV2 matches Rust", async () => {
  const { relayKey, topicTagV2, seal, unseal } = loadRelaySandbox(class {});
  const rng = makeRng(202n);
  const ALPHA = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-";

  for (let trial = 0; trial < 40; trial++) {
    const token = rng.str(ALPHA, 10, 28);
    const day = rng.int(0, 100000);
    const key = await relayKey(token);
    const aad = `instscreen/v2/${await topicTagV2(token, day)}/h`;
    const plain = rng.bytes(rng.int(0, 200));

    // Short buffers (< 28 bytes) always return null without throwing.
    const shortBuf = rng.bytes(rng.int(0, 27));
    assert.equal(await unseal(key, shortBuf, aad), null);
    assert.equal(await unseal(key, null, aad), null);

    // Valid roundtrip with AAD.
    const sealed = await seal(key, plain, aad);
    assert.deepEqual(await unseal(key, sealed, aad), plain);

    // Wrong or missing AAD MUST fail!
    assert.equal(await unseal(key, sealed, aad + "x"), null);
    assert.equal(await unseal(key, sealed, null), null);

    // Flipping any bit in nonce/ciphertext/tag MUST fail!
    const bad = new Uint8Array(sealed);
    bad[rng.int(0, bad.length - 1)] ^= 1;
    assert.equal(await unseal(key, bad, aad), null);

    // topicTagV2 matches exact Rust SHA-256(`instscreen-v2-topic:${token}:${day}`)[0..8] hex.
    const expectedTag = createHash("sha256")
      .update(`instscreen-v2-topic:${token}:${day}`)
      .digest("hex")
      .slice(0, 16);
    assert.equal(await topicTagV2(token, day), expectedTag);
  }
});

test("web/relay.js v3 hex + Worker URL match the Rust protocol", () => {
  const { hexEncode, hexDecode, aadHostV3, aadViewerV3, signalWsUrl, SIGNAL_URL, isSignalUrl } =
    loadRelaySandbox(class {});
  const rng = makeRng(404n);
  for (let trial = 0; trial < 40; trial++) {
    const raw = rng.bytes(rng.int(1, 80));
    const hex = hexEncode(raw);
    assert.equal(hex.length, raw.length * 2);
    assert.deepEqual(hexDecode(hex), raw);
    assert.equal(hexDecode("0"), null);
    assert.equal(hexDecode("zz"), null);
  }
  assert.equal(aadHostV3("sala"), "instscreen/v3/sala/h");
  assert.equal(aadViewerV3("sala", "ab"), "instscreen/v3/sala/v/ab");
  assert.equal(SIGNAL_URL, "wss://sinal.instscreen.com.br");
  assert.equal(signalWsUrl(SIGNAL_URL, "sala", "host"), "wss://sinal.instscreen.com.br/r/sala?role=host");
  assert.equal(
    signalWsUrl("wss://sinal.instscreen.com.br/", "sala", "viewer", "aa"),
    "wss://sinal.instscreen.com.br/r/sala?role=viewer&vid=aa",
  );
  assert.equal(isSignalUrl("wss://sinal.instscreen.com.br"), true);
  assert.equal(isSignalUrl("ws://127.0.0.1:8788"), true);
  assert.equal(isSignalUrl("ws://localhost:8788"), true);
  assert.equal(isSignalUrl("ws://evil.example"), false);
  assert.equal(isSignalUrl("https://evil"), false);
});

// =============================================================================
// 3. web/relay.js: mqttOpen array/string topics, late SUBACK after settle, error handling (4b1cff0, 73fa3d2)
// =============================================================================
test("prop(4b1cff0, 73fa3d2): web/relay.js mqttOpen handles string/array topics, late SUBACK, and error codes", async () => {
  const rng = makeRng(303n);
  const ALPHA = "abcdefghijklmnopqrstuvwxyz0123456789/_-";

  function makeMockWs(behavior) {
    return class MockWS {
      constructor(url) {
        this.url = url;
        this.readyState = 1;
        this.sent = [];
        this.closed = false;
        this.listeners = new Map();
        queueMicrotask(() => behavior(this));
      }
      addEventListener(ev, fn) {
        if (!this.listeners.has(ev)) this.listeners.set(ev, []);
        this.listeners.get(ev).push(fn);
      }
      send(data) {
        this.sent.push(new Uint8Array(data));
        if (this._onSend) this._onSend(new Uint8Array(data));
      }
      emitMessage(bytes) {
        if (this.onmessage) this.onmessage({ data: bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) });
      }
      close() {
        this.closed = true;
        this.readyState = 3;
        if (this.onclose) this.onclose();
        for (const fn of this.listeners.get("close") || []) fn();
      }
    };
  }

  // Test string & multi-topic arrays of length 1..5, plus late SUBACK after settlement (4b1cff0).
  for (let trial = 0; trial < 25; trial++) {
    const nTopics = rng.int(1, 5);
    const topics = Array.from({ length: nTopics }, () => rng.str(ALPHA, 3, 25));
    const input = nTopics === 1 && rng.bool() ? topics[0] : topics;

    let capturedWs = null;
    const subscribedTopics = [];
    const MockWS = makeMockWs(ws => {
      capturedWs = ws;
      ws._onSend = pkt => {
        const type = pkt[0] >> 4;
        if (type === 1) {
          // Send CONNACK rc=0
          ws.emitMessage(new Uint8Array([0x20, 0x02, 0x00, 0x00]));
        } else if (type === 8) {
          // Parse SUBSCRIBE topic and reply SUBACK rc=0
          const pidHi = pkt[2], pidLo = pkt[3];
          const tl = (pkt[4] << 8) | pkt[5];
          subscribedTopics.push(new TextDecoder().decode(pkt.slice(6, 6 + tl)));
          ws.emitMessage(new Uint8Array([0x90, 0x03, pidHi, pidLo, 0x00]));
        }
      };
      if (ws.onopen) ws.onopen();
    });

    const { mqttOpen } = loadRelaySandbox(MockWS);
    const st = await mqttOpen("wss://mock.broker/mqtt", input);
    assert.deepEqual(subscribedTopics, topics);

    // Late SUBACK (e.g. UTC day rollover dynamic subscribe) must be ignored cleanly!
    const sentBefore = capturedWs.sent.length;
    capturedWs.emitMessage(new Uint8Array([0x90, 0x03, 0x00, 0x09, 0x00]));
    assert.equal(capturedWs.sent.length, sentBefore);
    assert.equal(capturedWs.closed, false);

    // Truncated PUBLISH (body.length < 2 or topic length > body) must NOT crash or invoke onpub!
    let called = 0;
    st.onpub = () => called++;
    capturedWs.emitMessage(new Uint8Array([0x30, 0x01, 0x00])); // body.length === 1
    capturedWs.emitMessage(new Uint8Array([0x30, 0x03, 0x00, 0x10, 0x41])); // tl=16 > body
    assert.equal(called, 0);
  }

  // Non-zero CONNACK and 0x80 SUBACK must reject cleanly (73fa3d2).
  for (const rc of [1, 2, 4, 5]) {
    const MockBadConn = makeMockWs(ws => {
      ws._onSend = () => ws.emitMessage(new Uint8Array([0x20, 0x02, 0x00, rc]));
      if (ws.onopen) ws.onopen();
    });
    const { mqttOpen } = loadRelaySandbox(MockBadConn);
    await assert.rejects(() => mqttOpen("wss://mock.broker/mqtt", ["t1"]), /connack/);
  }
  {
    const MockBadSub = makeMockWs(ws => {
      ws._onSend = pkt => {
        if ((pkt[0] >> 4) === 1) ws.emitMessage(new Uint8Array([0x20, 0x02, 0x00, 0x00]));
        else ws.emitMessage(new Uint8Array([0x90, 0x03, 0x00, 0x01, 0x80]));
      };
      if (ws.onopen) ws.onopen();
    });
    const { mqttOpen } = loadRelaySandbox(MockBadSub);
    await assert.rejects(() => mqttOpen("wss://mock.broker/mqtt", ["t1"]), /suback refused/);
  }
});

// =============================================================================
// 4. web/relay.js: relayHost v2/v1 signaling, dedupe, fast-fail errors (4b1cff0, bbd8f08)
// =============================================================================
test("prop(4b1cff0, bbd8f08): web/relay.js relayHost handles v2 AAD, v1 fallback, dedupe, and surfaces broker errors", async () => {
  // Part A: when all brokers fail immediately, relayHost exits well below 9s and reports errors!
  {
    class FailingWS {
      constructor() {
        this.readyState = 3;
        queueMicrotask(() => { if (this.onerror) this.onerror(); });
      }
      addEventListener() {}
      close() {}
    }
    const { window: win } = loadRelaySandbox(FailingWS);
    const t0 = Date.now();
    const host = await win.relayHost("room1", "tok1234567890", async () => ({ ok: true }), [
      "wss://b1.example/mqtt",
      "wss://b2.example/mqtt",
    ], "");
    const elapsed = Date.now() - t0;
    assert.equal(host.connectedCount(), 0);
    assert.ok(host.errors().includes("b1.example") && host.errors().includes("b2.example"));
    assert.ok(elapsed < 2000, `should exit early when all brokers fail, took ${elapsed}ms`);
    host.stop();
  }

  // Part B: v2 AAD + v1 fallback + (v, ts) deduplication + invalid envelope rejection.
  {
    let serverWs = null;
    const published = [];
    class HubWS {
      constructor(url) {
        this.url = url;
        this.readyState = 1;
        this.listeners = new Map();
        serverWs = this;
        queueMicrotask(() => { if (this.onopen) this.onopen(); });
      }
      addEventListener(ev, fn) {
        if (!this.listeners.has(ev)) this.listeners.set(ev, []);
        this.listeners.get(ev).push(fn);
      }
      emitMessage(bytes) {
        if (this.onmessage) this.onmessage({ data: bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) });
      }
      send(data) {
        const pkt = new Uint8Array(data);
        const type = pkt[0] >> 4;
        if (type === 1) this.emitMessage(new Uint8Array([0x20, 0x02, 0x00, 0x00]));
        else if (type === 8) this.emitMessage(new Uint8Array([0x90, 0x03, pkt[2], pkt[3], 0x00]));
        else if (type === 3) published.push(pkt);
      }
      close() {
        this.readyState = 3;
        for (const fn of this.listeners.get("close") || []) fn();
      }
    }

    const { window: win, relayKey, topicTagV2, seal, unseal, mPub, mNext } = loadRelaySandbox(HubWS);
    const room = "abc12345";
    const token = "SecretTokenValue123456";
    const key = await relayKey(token);
    const day = Math.floor(Date.now() / 1000 / 86400);
    const tag = await topicTagV2(token, day);
    const tH2 = `instscreen/v2/${tag}/h`;
    const tH1 = `instscreen/v1/${room}/h`;

    let offerCalls = 0;
    const host = await win.relayHost(room, token, async body => {
      offerCalls++;
      return { answer: { type: "answer", sdp: "v=0", echo: body.n } };
    }, ["wss://mock.broker/mqtt"], "");
    assert.equal(host.connectedCount(), 1);

    const now = Math.floor(Date.now() / 1000);
    // Valid v2 offer + duplicate resend -> onOffer called ONCE, reply uses v2 viewer topic with AAD!
    const v2Env = new TextEncoder().encode(JSON.stringify({ v: "viewer01", ts: now, body: { n: 1 } }));
    const v2Sealed = await seal(key, v2Env, tH2);
    serverWs.emitMessage(mPub(tH2, v2Sealed));
    serverWs.emitMessage(mPub(tH2, v2Sealed)); // duplicate!

    // Stale ts (>120s old) and invalid v (contains '/') must be ignored!
    const staleEnv = new TextEncoder().encode(JSON.stringify({ v: "viewer02", ts: now - 500, body: { n: 2 } }));
    serverWs.emitMessage(mPub(tH2, await seal(key, staleEnv, tH2)));
    const badVidEnv = new TextEncoder().encode(JSON.stringify({ v: "../bad", ts: now, body: { n: 3 } }));
    serverWs.emitMessage(mPub(tH2, await seal(key, badVidEnv, tH2)));

    // Legacy v1 offer (null AAD) must also succeed and reply on v1 viewer topic with null AAD!
    const v1Env = new TextEncoder().encode(JSON.stringify({ v: "viewer03", ts: now, body: { n: 4 } }));
    serverWs.emitMessage(mPub(tH1, await seal(key, v1Env, null)));

    await new Promise(r => setTimeout(r, 50));
    assert.equal(offerCalls, 2);
    assert.equal(published.length, 2);

    // Decrypt both published replies and verify topic + AAD match!
    const parsePub = pkt => {
      const p = mNext({ buf: pkt });
      const tl = (p.body[0] << 8) | p.body[1];
      return { topic: new TextDecoder().decode(p.body.slice(2, 2 + tl)), payload: p.body.slice(2 + tl) };
    };
    const r1 = parsePub(published[0]);
    assert.equal(r1.topic, `instscreen/v2/${tag}/v/viewer01`);
    assert.equal(await unseal(key, r1.payload, null), null, "v2 reply must require AAD");
    const r1Json = JSON.parse(new TextDecoder().decode(await unseal(key, r1.payload, r1.topic)));
    assert.equal(r1Json.res.answer.echo, 1);

    const r2 = parsePub(published[1]);
    assert.equal(r2.topic, `instscreen/v1/${room}/v/viewer03`);
    const r2Json = JSON.parse(new TextDecoder().decode(await unseal(key, r2.payload, null)));
    assert.equal(r2Json.res.answer.echo, 4);

    host.stop();
  }
});

// =============================================================================
// 5. web/index.html: candSummary fuzz, 4-way IPv6 diagnostics, script load order (73fa3d2, f4b9dbf)
// =============================================================================
test("prop(73fa3d2, f4b9dbf): web/index.html candSummary, 4-way iceFailed, and script load order", () => {
  // Script load order check (73fa3d2): relay.js must load BEFORE the main viewer inline script!
  const relayScriptPos = INDEX_HTML.indexOf('src="relay.js"');
  const connectPos = INDEX_HTML.indexOf("async function connect(");
  assert.ok(relayScriptPos !== -1 && connectPos !== -1 && relayScriptPos < connectPos);

  const candSummarySrc = extractFunction(INDEX_HTML, "candSummary");
  const iceFailedSrc = extractFunction(INDEX_HTML, "iceFailed");
  const rng = makeRng(505n);

  const failedCalls = [];
  const ctx = vm.createContext({
    diag: {},
    pc: null,
    fail(title, msg, steps) {
      failedCalls.push({ title, msg, steps });
    },
  });
  vm.runInContext(`${candSummarySrc}\n${iceFailedSrc}`, ctx);

  // Property on candSummary: never throws on malformed/truncated candidates; IPv4 never counts as v6!
  for (let trial = 0; trial < 200; trial++) {
    const lines = [];
    let expectHostV4 = 0, expectSrflxV4 = 0, expectHostV6 = 0, expectSrflxV6 = 0;
    const n = rng.int(0, 12);
    for (let i = 0; i < n; i++) {
      const kind = rng.int(0, 4);
      if (kind === 0) {
        // Malformed / truncated candidate line (<5 tokens).
        lines.push("a=candidate:" + "x ".repeat(rng.int(0, 3)).trim());
      } else if (kind === 1) {
        lines.push(`a=candidate:1 1 udp 100 192.168.${rng.int(0, 255)}.${rng.int(1, 254)} 5000 typ host ext a:b`);
        expectHostV4++;
      } else if (kind === 2) {
        lines.push(`a=candidate:2 1 udp 100 203.0.113.${rng.int(1, 254)} 5000 typ srflx raddr 0.0.0.0`);
        expectSrflxV4++;
      } else if (kind === 3) {
        lines.push(`a=candidate:3 1 udp 100 2001:db8::${rng.int(1, 99)} 5000 typ host`);
        expectHostV6++;
      } else {
        lines.push(`a=candidate:4 1 udp 100 2804:14c::${rng.int(1, 99)} 5000 typ srflx`);
        expectSrflxV6++;
      }
    }
    const sep = rng.bool() ? "\r\n" : "\n";
    const s = ctx.candSummary(lines.join(sep));
    assert.equal(s.total, n);
    assert.equal(s.host, expectHostV4 + expectHostV6);
    assert.equal(s.srflx_v4, expectSrflxV4);
    assert.equal(s.srflx_v6, expectSrflxV6);
    assert.equal(s.host_v6_visible, expectHostV6);
  }
  assert.deepEqual({ ...ctx.candSummary(null) }, { total: 0, host: 0, srflx_v4: 0, srflx_v6: 0, host_v6_visible: 0 });

  // Property on iceFailed: all 4 (localV6, remoteV6) scenarios yield 4 pairwise-distinct messages!
  const msgs = [];
  for (const [lv6, rv6] of [[false, false], [false, true], [true, false], [true, true]]) {
    failedCalls.length = 0;
    ctx.diag = {
      local: { srflx_v6: lv6 ? 1 : 0, host_v6_visible: 0 },
      remote: { srflx_v6: 0, host_v6_visible: rv6 ? 1 : 0 },
    };
    ctx.iceFailed();
    assert.equal(failedCalls.length, 1);
    msgs.push(failedCalls[0].msg);
  }
  assert.equal(new Set(msgs).size, 4, "all 4 IPv6 scenarios must produce distinct diagnostics");
});

// =============================================================================
// 5b. web/index.html: A/V latency hints on both P2P and SFU paths
// =============================================================================
test("viewer tunes jitter buffer on P2P and SFU tracks so audio does not lag video", () => {
  const tuneSrc = extractFunction(INDEX_HTML, "tuneReceiverLatency");
  const attachSrc = extractFunction(INDEX_HTML, "attachRemoteTrack");
  const connectSrc = extractFunction(INDEX_HTML, "connect");
  const connectSfuSrc = extractFunction(INDEX_HTML, "connectSfu");
  assert.match(tuneSrc, /jitterBufferTarget/);
  assert.match(tuneSrc, /playoutDelayHint/);
  assert.match(attachSrc, /tuneReceiverLatency\(e\.receiver\)/);
  assert.match(connectSrc, /attachRemoteTrack\(ms, e, null\)/);
  assert.match(connectSfuSrc, /attachRemoteTrack\(ms, e, worker\)/);
  const startStatsSrc = extractFunction(INDEX_HTML, "startStats");
  assert.match(startStatsSrc, /getReceivers\(\)\.forEach\(tuneReceiverLatency\)/);
  // The old SFU ontrack only attached E2EE and never zeroed the jitter buffer.
  assert.equal(
    /pc\.ontrack = e => \{\s*try \{ window\.instscreenE2ee\.attachReceiverE2ee/.test(connectSfuSrc),
    false,
  );

  const audioRecv = { track: { kind: "audio" }, jitterBufferTarget: 200, playoutDelayHint: 0.4 };
  const videoRecv = { track: { kind: "video" }, jitterBufferTarget: 200, playoutDelayHint: 0.4 };
  const legacyRecv = { track: { kind: "video" }, playoutDelayHint: 0.4 };
  const ctx = vm.createContext({ audioRecv, videoRecv, legacyRecv, viaRelay: false, resendWait: 0, window: {} });
  vm.runInContext(
    `${tuneSrc}\ntuneReceiverLatency(audioRecv);\ntuneReceiverLatency(videoRecv);\ntuneReceiverLatency(legacyRecv);`,
    ctx,
  );
  // Direct P2P: 40 ms audio / 30 ms video, setting jitterBufferTarget without fighting playoutDelayHint.
  assert.equal(ctx.audioRecv.jitterBufferTarget, 40);
  assert.equal(ctx.audioRecv.playoutDelayHint, 0.4);
  assert.equal(ctx.videoRecv.jitterBufferTarget, 30);
  assert.equal(ctx.videoRecv.playoutDelayHint, 0.4);
  // Legacy receivers without jitterBufferTarget still fall back to playoutDelayHint.
  assert.equal(ctx.legacyRecv.playoutDelayHint, 0.03);

  // SFU relay (2-hop): 50 ms cushion so single-packet NACK/RTX recovers without incrementing freezeCount.
  ctx.viaRelay = true;
  vm.runInContext("tuneReceiverLatency(audioRecv); tuneReceiverLatency(videoRecv); tuneReceiverLatency(legacyRecv);", ctx);
  assert.equal(ctx.audioRecv.jitterBufferTarget, 50);
  assert.equal(ctx.videoRecv.jitterBufferTarget, 50);
  assert.equal(ctx.legacyRecv.playoutDelayHint, 0.05);
});

test("viewer waits for packets the relay sends again when they take longer than its buffer, and stops when the losses do", () => {
  const recv = { track: { kind: "video" }, jitterBufferTarget: 0 };
  const ctx = vm.createContext({ recv, viaRelay: true, hist: [] });
  vm.runInContext(INDEX_HTML.match(/^let resends = .*$/m)[0] + extractFunction(INDEX_HTML, "waitForResends") + extractFunction(INDEX_HTML, "tuneReceiverLatency"), ctx);
  // One second of the stats timer: `lost` packets were asked for again.
  let nackCount = 0;
  const tick = (lost, rtt) => {
    Object.assign(ctx, { v: { nackCount: nackCount += lost }, rtt });
    vm.runInContext("waitForResends(v, rtt); hist.push({ rtt_ms: rtt }); tuneReceiverLatency(recv);", ctx);
    return recv.jitterBufferTarget;
  };
  for (let i = 0; i < 10; i++) assert.equal(tick(3, i % 4 ? 40 : 250), 50, "a near relay with odd readings: the normal wait is enough");
  for (let i = 0; i < 6; i++) assert.equal(tick(3, 150), 50, "not before the distance is sure");
  assert.equal(tick(0, 150), 50, "far, nothing lost");
  assert.equal(tick(1, 150), 210, "far and losing packets");
  assert.equal(tick(1, 120), 210, "does not go up and down with every reading");
  for (let i = 0; i < 6; i++) tick(1, 3000);
  assert.equal(tick(1, 3000), 400, "never more than this");
  vm.runInContext("viaRelay = false; tuneReceiverLatency(recv); viaRelay = true;", ctx);
  assert.equal(recv.jitterBufferTarget, 30, "a direct connection does not need it");
  for (let i = 0; i < 20; i++) assert.equal(tick(0, 150), 400);
  assert.equal(tick(0, 150), 50, "20 s without a resend");
  // A new connection counts from zero; before its first video there are no numbers at all.
  nackCount = 0; ctx.hist.length = 0;
  Object.assign(ctx, { v: undefined, rtt: null });
  vm.runInContext("waitForResends(v, rtt);", ctx);
  for (let i = 0; i < 6; i++) assert.equal(tick(1, 150), 50);
  assert.equal(tick(1, 150), 210);
  assert.match(extractFunction(INDEX_HTML, "startStats"), /waitForResends\(v, rtt\);/);
});

test("viewer leaves the video buffer to a relay that sets it, and keeps its own otherwise", async () => {
  const ext = "a=extmap:5 http://www.webrtc.org/experiments/rtp-hdrext/playout-delay\r\n";
  const join = async (offer, answer) => {
    const video = { track: { kind: "video" }, jitterBufferTarget: 200 };
    const audio = { track: { kind: "audio" }, jitterBufferTarget: 200 };
    const ctx = vm.createContext({
      $: () => ({}), show: () => {}, supportsSframe: () => true, relayFail: e => { throw e; },
      SCREEN: "", report: () => {}, play: () => {},
      ROOM: "r", TOKEN: "t", VIEWER_ID: "v", CUSTOM_BROKER: "", SIGNAL_URL: "", SIGNAL: "", diag: {},
      MediaStream: class { addTrack() {} }, waitGathering: async () => {},
      startStats: () => ctx.pc.getReceivers().forEach(ctx.tuneReceiverLatency),
      setTimeout: () => 1, clearTimeout: () => {}, restarting: () => false,
      RTCPeerConnection: class {
        connectionState = "connected"; localDescription = { type: "answer", sdp: "m=video 9 UDP/TLS/RTP/SAVPF 102\r\n" + answer };
        getReceivers() { return [video, audio]; }
        async setRemoteDescription() { for (const r of [video, audio]) this.ontrack({ receiver: r, track: r.track }); }
        async createAnswer() {} async setLocalDescription() {}
      },
    });
    ctx.window = { instscreenSfu: {}, instscreenE2ee: { sframeRtcConfig: () => ({}), e2eeWorker: () => ({}), attachReceiverE2ee() {} },
      relaySignal: async () => ({ ok: true }) };
    vm.runInContext("var pc, viaRelay, sfuWorker, relayWatch, giveUpTimer, discTimer, statTimer, resendWait = 0;"
      + extractFunction(INDEX_HTML, "tuneReceiverLatency") + extractFunction(INDEX_HTML, "attachRemoteTrack")
      + "\nasync " + extractFunction(INDEX_HTML, "connectSfu"), ctx);
    await ctx.connectSfu("Ana", { sessionId: "s", sessionDescription: { type: "offer", sdp: offer } });
    assert.equal(ctx.diag.playout, ctx.relayWatch.playout);
    const tune = () => { ctx.startStats(); return [video.jitterBufferTarget, audio.jitterBufferTarget]; };
    return { ctx, now: [video.jitterBufferTarget, audio.jitterBufferTarget], tune };
  };

  const paced = await join(ext, ext);
  assert.deepEqual(paced.now, [0, 40]);
  paced.ctx.resendWait = 210;
  assert.deepEqual(paced.tune(), [0, 210], "the relay raises the video buffer itself; audio follows");
  paced.ctx.viaRelay = false;
  assert.deepEqual(paced.tune(), [30, 40], "a direct connection afterwards is untouched");

  assert.deepEqual((await join("", "")).now, [50, 50], "relay without the extension");
  assert.deepEqual((await join(ext, "")).now, [50, 50], "browser that refused the extension");
  assert.deepEqual((await join(ext, ext.replace("\r\n", "-other\r\n"))).now, [50, 50]);
});

test("viewer stats show the buffer of the last second", async () => {
  let tick, stats;
  const ctx = vm.createContext({
    $: () => ({}), performance: { now: () => 1000 }, setInterval: f => { tick = f; return 1; },
    pc: { getReceivers: () => [], getStats: async () => new Map(stats.map((s, i) => [i, s])) },
    viaRelay: false, relayWatch: null, diag: {},
  });
  vm.runInContext("var prev, last = {}, hist = [], statTimer;" + INDEX_HTML.match(/^let resends = .*$/m)[0]
    + ["tuneReceiverLatency", "waitForResends", "startStats", "summary"].map(f => extractFunction(INDEX_HTML, f)).join("\n"), ctx);
  const second = async (n, held, aimed) => {
    stats = [{ type: "inbound-rtp", kind: "video", bytesReceived: 0, packetsLost: 0, packetsReceived: 1, nackCount: 3, pliCount: 1,
      jitterBufferEmittedCount: n, jitterBufferDelay: held, jitterBufferTargetDelay: aimed },
    { type: "candidate-pair", nominated: true, state: "succeeded", currentRoundTripTime: 0.02 }];
    await tick();
    return [ctx.last.buffer_ms, ctx.last.buffer_target_ms, ctx.last.latency_est_ms];
  };
  ctx.startStats();
  assert.deepEqual(await second(0, 0, 0), [0, 0, 10]);
  assert.deepEqual(await second(100, 20, 20), [200, 200, 210]);
  assert.deepEqual(await second(200, 21, 22), [10, 20, 20], "not the average since the start");
  assert.deepEqual(await second(200, 21, 22), [105, 110, 115], "no new frames");
  assert.equal(ctx.last.resends, 3);
  assert.equal(ctx.last.keyframe_asks, 1);
  assert.equal(ctx.summary().avg_buffer_ms, 78.8);
});

// =============================================================================
// 6. web/servidor.html: sunset page (Servidor feature removed)
// =============================================================================
test("servidor.html is a sunset page and old share hashes still redirect to the viewer", () => {
  assert.match(SERVIDOR_HTML, /<meta name="robots" content="noindex, nofollow">/);
  assert.match(SERVIDOR_HTML, /A aba Servidor saiu/);
  assert.match(SERVIDOR_HTML, /location\.replace\("index\.html"/);
  assert.equal(SERVIDOR_HTML.includes("function safeHttp"), false);
  assert.equal(SERVIDOR_HTML.includes("renderLiveBars"), false);
  assert.match(INDEX_HTML, /DTLS-SRTP/);
  assert.equal(INDEX_HTML.includes("O vídeo não passa por servidor"), false);
  assert.equal(INDEX_HTML.includes("não usa servidor intermediário"), false);
  assert.equal(INDEX_HTML.includes("Nada passa por servidor"), false);
  assert.equal(INDEX_HTML.includes("Nesta versão não há relé"), false);
  assert.match(INDEX_HTML, /Toca pra ativar o som/);
  assert.match(INDEX_HTML, /Não deu pra conectar/);
});

// =============================================================================
// 8. web/broadcast.js: stop() releases camera tracks first even on callback errors, no idle stat spam
// =============================================================================
test("prop: web/broadcast.js stop() always stops tracks first and statTimer skips redundant idle notifications", async () => {
  const BROADCAST_SRC = fs.readFileSync(path.join(WEB_DIR, "broadcast.js"), "utf8");
  const intervals = [];
  let relayStopped = false;
  let trackStoppedCount = 0;
  let endedRemoved = false;
  let pcClosed = false;

  const fakeTrack = {
    label: "Fake Webcam",
    stop() { trackStoppedCount++; },
    addEventListener() {},
    removeEventListener(ev) { if (ev === "ended") endedRemoved = true; },
  };
  const fakeStream = {
    getVideoTracks: () => [fakeTrack],
    getAudioTracks: () => [],
    getTracks: () => [fakeTrack],
  };

  const win = {
    relayRandomId: n => "a".repeat(n),
    relayHost: async () => ({
      connectedCount: () => 1,
      errors: () => "",
      stop() {
        relayStopped = true;
        throw new Error("simulated relay close error");
      },
    }),
  };

  const ctx = vm.createContext({
    window: win,
    location: { href: "https://instscreen.com.br/servidor.html" },
    URL,
    navigator: {
      mediaDevices: {
        getUserMedia: async () => fakeStream,
      },
    },
    RTCPeerConnection: class {
      close() { pcClosed = true; }
    },
    RTCRtpSender: { getCapabilities: () => ({ codecs: [] }) },
    Map,
    Set,
    Promise,
    Error,
    Math,
    Date,
    String,
    Object,
    Array,
    performance: { now: () => 1000 },
    setTimeout,
    clearTimeout,
    setInterval(fn) {
      const id = intervals.length + 1;
      intervals.push({ id, fn, cleared: false });
      return id;
    },
    clearInterval(id) {
      const it = intervals.find(x => x.id === id);
      if (it) it.cleared = true;
    },
  });
  vm.runInContext(BROADCAST_SRC, ctx, { filename: "web/broadcast.js" });

  let changeCount = 0;
  let endCalled = false;
  const ctrl = await win.InstBrowserShare.start({
    kind: "camera",
    preset: 0,
    onChange() { changeCount++; },
    onEnd() {
      endCalled = true;
      throw new Error("simulated UI error on end");
    },
  });

  // Initial notify on start = 1.
  assert.equal(changeCount, 1);
  assert.equal(intervals.length, 1);

  // Repeated stat ticks with 0 viewers must NOT spam onChange.
  for (let i = 0; i < 20; i++) {
    await intervals[0].fn();
  }
  assert.equal(changeCount, 1, "idle 0-viewer ticks must not trigger redundant onChange rebuilds");

  // stop() must stop tracks FIRST, clear interval, call relay.stop() and onEnd() without throwing.
  assert.doesNotThrow(() => ctrl.stop());
  assert.equal(trackStoppedCount, 1, "media track must be stopped immediately");
  assert.equal(endedRemoved, true, "ended listener must be removed");
  assert.equal(relayStopped, true, "relay must be stopped");
  assert.equal(endCalled, true, "onEnd callback must still run");
  assert.equal(intervals[0].cleared, true, "statTimer must be cleared");
  assert.equal(changeCount, 1, "stop() must not emit extra onChange notifications");
  assert.equal(pcClosed, false);
});

// =============================================================================
// 8b. Plain language: protocol jargon stays inside "Detalhes técnicos" (<details>) and code
// =============================================================================
test("viewer, landing and broadcaster copy never shows networking jargon outside technical details", () => {
  const jargon = /rel[ée]\b|SFrame|\bSFU\b|P2P|DTLS|\bLAN\b|MQTT|sinaliza|zero-copy|encoder|\bviewers?\b|CGNAT|\bNAT\b/i;
  const broadcast = fs.readFileSync(path.join(WEB_DIR, "broadcast.js"), "utf8");
  for (const [name, html] of [["index.html", INDEX_HTML], ["transmitir.html", TRANSMITIR_HTML]]) {
    const body = html.slice(html.indexOf("<body"));
    const visible = body
      .replace(/<script[\s\S]*?<\/script>/g, " ")
      .replace(/<details[\s\S]*?<\/details>/g, " ")
      .replace(/<!--[\s\S]*?-->/g, " ")
      .replace(/<[^>]*>/g, " ");
    assert.equal(visible.match(jargon)?.[0], undefined, `${name}: jargon in visible copy`);
  }
  // Script strings that read like a sentence (accents or a space) are user-facing messages.
  const scripts = [INDEX_HTML, TRANSMITIR_HTML].flatMap((h) => [...h.matchAll(/<script>([\s\S]*?)<\/script>/g)].map((m) => m[1]));
  for (const src of [...scripts, broadcast]) {
    for (const line of src.split(/\r?\n/)) {
      if (/^\s*(\/\/|\*)|console\./.test(line)) continue;
      for (const [, str] of line.matchAll(/["`]([A-ZÁÉÍÓÚÂÊÔÃÕÇ][^"`]* [^"`]*)["`]/g)) {
        assert.equal(str.match(jargon)?.[0], undefined, `jargon in message: ${str}`);
      }
    }
  }
});

// =============================================================================
// 8c. Public copy: honest about servers, Discord stays out of product text
// Video can go through the SFU and signaling through the Worker, so "no server"
// claims would be false. Scan shipped pages (HTML + broadcast.js UI strings);
// skip comments, URLs, protocol JS, and this test file.
// =============================================================================
test("public web copy never claims no server and never mentions Discord", () => {
  const RULES = [
    ["server-honesty", /nada passa por (um |o |nenhum )?servidor/i],
    ["server-honesty", /nothing passes through a server/i],
    ["server-honesty", /\bsem (nenhum )?servidor(es)?\b/i],
    ["server-honesty", /\bno servers?\b/i],
    ["server-honesty", /\bserverless\b/i],
    ["server-honesty", /100%\s*p2p/i],
    ["server-honesty", /não usa servidor/i],
    ["server-honesty", /não passa por (um |o |nenhum )?servidor/i],
    ["discord", /\bdiscord\b/i],
  ];
  const stripUrls = (s) => s.replace(/https?:\/\/[^\s"'`<>]+/gi, " ");
  const check = (file, line, text, hits) => {
    if (!text || !/\S/.test(text)) return;
    for (const [rule, re] of RULES) {
      const m = text.match(re);
      if (m) hits.push(`${file}:${line} ${rule} ${JSON.stringify(m[0])}`);
    }
  };
  const checkJs = (file, line, raw, hits) => {
    if (/^\s*(\/\/|\*|console\.)/.test(raw)) return;
    check(file, line, stripUrls(raw.replace(/\/\/.*$/, "")), hits);
  };
  function scanHtml(file, src, hits) {
    let mode = "html";
    for (const [i, orig] of src.replaceAll("\r\n", "\n").split("\n").entries()) {
      const n = i + 1;
      let line = orig;
      if (mode === "comment") {
        const end = line.indexOf("-->");
        if (end < 0) continue;
        line = line.slice(end + 3);
        mode = "html";
      }
      if (mode === "style") {
        if (/<\/style>/i.test(line)) mode = "html";
        continue;
      }
      if (mode === "ext") {
        if (/<\/script>/i.test(line)) mode = "html";
        continue;
      }
      if (mode === "script" || mode === "jsonld") {
        if (/<\/script>/i.test(line)) {
          const inner = line.replace(/<\/script>[\s\S]*$/i, "");
          if (mode === "jsonld") check(file, n, stripUrls(inner), hits);
          else checkJs(file, n, inner, hits);
          mode = "html";
        } else if (mode === "jsonld") {
          check(file, n, stripUrls(line), hits);
        } else {
          checkJs(file, n, line, hits);
        }
        continue;
      }
      if (line.includes("<!--") && !line.includes("-->")) {
        check(file, n, stripUrls(line.replace(/<!--[\s\S]*$/, " ")), hits);
        mode = "comment";
        continue;
      }
      line = line.replace(/<!--[\s\S]*?-->/g, " ");
      if (/<style[\s>]/i.test(line) && !/<\/style>/i.test(line)) {
        mode = "style";
        continue;
      }
      const open = line.match(/<script\b([^>]*)>/i);
      if (open) {
        const attrs = open[1] || "";
        const jsonld = /type\s*=\s*["']application\/ld\+json["']/i.test(attrs);
        const ext = /\bsrc\s*=/i.test(attrs);
        if (/<\/script>/i.test(line)) {
          if (!ext) {
            const inner = line.replace(/^[\s\S]*<script\b[^>]*>/i, "").replace(/<\/script>[\s\S]*$/i, "");
            if (jsonld) check(file, n, stripUrls(inner), hits);
            else checkJs(file, n, inner, hits);
          }
          continue;
        }
        mode = ext ? "ext" : jsonld ? "jsonld" : "script";
        continue;
      }
      check(file, n, stripUrls(line), hits);
    }
  }
  function scanJsFile(file, src, hits) {
    let block = false;
    for (const [i, orig] of src.replaceAll("\r\n", "\n").split("\n").entries()) {
      let line = orig;
      if (block) {
        const end = line.indexOf("*/");
        if (end < 0) continue;
        line = line.slice(end + 2);
        block = false;
      }
      const start = line.indexOf("/*");
      if (start >= 0 && !line.slice(0, start).includes("//")) {
        const end = line.indexOf("*/", start + 2);
        if (end < 0) {
          line = line.slice(0, start);
          block = true;
        } else {
          line = `${line.slice(0, start)} ${line.slice(end + 2)}`;
        }
      }
      checkJs(file, i + 1, line, hits);
    }
  }

  const fixtureHits = [];
  scanHtml(
    "fixture.html",
    [
      "<p>Nada passa por servidor</p>",
      "<p>Nothing passes through a server</p>",
      "<p>sem servidor</p>",
      "<p>no server</p>",
      "<p>serverless</p>",
      "<p>100% P2P</p>",
      "<p>Join Discord</p>",
      "<!-- discord in a comment -->",
      "<p>Quem tem o link assiste. Via servidor · protegido.</p>",
    ].join("\n"),
    fixtureHits,
  );
  assert.deepEqual(fixtureHits, [
    'fixture.html:1 server-honesty "Nada passa por servidor"',
    'fixture.html:2 server-honesty "Nothing passes through a server"',
    'fixture.html:3 server-honesty "sem servidor"',
    'fixture.html:4 server-honesty "no server"',
    'fixture.html:5 server-honesty "serverless"',
    'fixture.html:6 server-honesty "100% P2P"',
    'fixture.html:7 discord "Discord"',
  ]);

  const hits = [];
  for (const f of fs.readdirSync(WEB_DIR).filter((n) => n.endsWith(".html")).sort()) {
    scanHtml(f, fs.readFileSync(path.join(WEB_DIR, f), "utf8"), hits);
  }
  scanJsFile("broadcast.js", fs.readFileSync(path.join(WEB_DIR, "broadcast.js"), "utf8"), hits);
  assert.equal(hits.length, 0, hits.join("\n"));
});

// =============================================================================
// 9. Public site SEO: crawlable title/meta, JSON-LD claims, OG image, robots/sitemap
// =============================================================================
test("seo: landing tags, JSON-LD, og.png, robots/sitemap, dual-mode and noindex for fragment pages", () => {
  assert.match(INDEX_HTML, /<html lang="pt-BR">/);
  assert.match(INDEX_HTML, /<title>instScreen — compartilhar tela com um link<\/title>/);
  assert.match(INDEX_HTML, /compartilhar tela com um link/);
  assert.match(INDEX_HTML, /transmitir tela sem instalar nada/i);
  assert.match(INDEX_HTML, /Tua tela,/);
  assert.match(INDEX_HTML, /num link\./);
  assert.match(INDEX_HTML, /<link rel="canonical" href="https:\/\/instscreen.com.br\/">/);
  assert.match(INDEX_HTML, /<meta name="theme-color" content="#1B1E22">/);
  assert.match(INDEX_HTML, /<meta property="og:image" content="https:\/\/instscreen.com.br\/og.png">/);
  assert.match(INDEX_HTML, /<meta name="twitter:card" content="summary_large_image">/);
  assert.match(INDEX_HTML, /<meta name="twitter:image" content="https:\/\/instscreen.com.br\/og.png">/);
  assert.equal(INDEX_HTML.includes("eduardotai.github.io/instscreen/og.png"), false);
  assert.match(INDEX_HTML, /<link rel="icon" href="favicon.svg"/);
  assert.match(INDEX_HTML, /<link rel="apple-touch-icon" href="apple-touch-icon.png"/);

  const landingCssWrite = INDEX_HTML.indexOf('document.write(\'<link rel="stylesheet" href="landing.css">\')');
  assert.ok(landingCssWrite !== -1, "landing.css stays landing-only so LAN /#t= never requests it");
  assert.match(INDEX_HTML, /dataset.mode = landing \? "landing" : "viewer"/);
  assert.match(INDEX_HTML, /p.get\("t"\) \|\| p.get\("k"\) \|\| p.get\("s"\)/);
  assert.equal(INDEX_HTML.includes('href="/instscreen/') || INDEX_HTML.includes('src="/instscreen/'), false);

  // Viewer rooms are hash URLs: inject noindex only in the viewer branch, never on the landing.
  const modeScriptEnd = INDEX_HTML.indexOf("</script>");
  const modeScript = INDEX_HTML.slice(0, modeScriptEnd);
  assert.match(modeScript, /robots.content = "noindex, nofollow"/);
  assert.match(modeScript, /else \{/);
  assert.equal(/<meta name="robots"/i.test(INDEX_HTML.slice(modeScriptEnd)), false);

  const ldMatch = INDEX_HTML.match(/<script type="application\/ld\+json">\s*([\s\S]*?)<\/script>/);
  assert.ok(ldMatch, "JSON-LD script");
  const ld = JSON.parse(ldMatch[1]);
  const graph = ld["@graph"];
  assert.ok(Array.isArray(graph));
  const types = new Set(graph.map(n => n["@type"]));
  assert.equal(types.has("SoftwareApplication"), true);
  assert.equal(types.has("Organization"), true);
  assert.equal(types.has("WebSite"), true);
  const app = graph.find(n => n["@type"] === "SoftwareApplication");
  assert.equal(app.name, "instScreen");
  assert.equal(app.applicationCategory, "MultimediaApplication");
  assert.equal(app.operatingSystem, "Windows, Linux");
  assert.equal(app.offers["@type"], "Offer");
  assert.equal(app.offers.price, "0");
  assert.equal(app.isAccessibleForFree, true);
  assert.ok(app.sameAs.includes("https://github.com/eduardotai/instscreen"));
  assert.equal(app.downloadUrl, "https://github.com/eduardotai/instscreen/releases/latest");
  assert.match(app.license, /LICENSE/);
  const blob = JSON.stringify(app);
  assert.equal(/cortou|bloquead/i.test(blob), false, "JSON-LD must not claim Discord is down");

  const og = fs.readFileSync(path.join(WEB_DIR, "og.png"));
  assert.equal(og.toString("ascii", 1, 4), "PNG");
  assert.equal(og.readUInt32BE(16), 1200);
  assert.equal(og.readUInt32BE(20), 630);

  const robots = fs.readFileSync(path.join(WEB_DIR, "robots.txt"), "utf8");
  assert.match(robots, /Sitemap: https:\/\/instscreen.com.br\/sitemap.xml/);
  assert.match(robots, /Disallow: \/servidor.html/);

  const sitemap = fs.readFileSync(path.join(WEB_DIR, "sitemap.xml"), "utf8");
  assert.match(sitemap, /<loc>https:\/\/instscreen.com.br\/<\/loc>/);
  assert.match(sitemap, /<loc>https:\/\/instscreen.com.br\/transmitir.html<\/loc>/);
  assert.match(sitemap, /<loc>https:\/\/instscreen.com.br\/privacidade.html<\/loc>/);
  assert.equal(sitemap.includes("servidor.html"), false);
  assert.equal(sitemap.includes("#s="), false);

  assert.match(TRANSMITIR_HTML, /<link rel="canonical" href="https:\/\/instscreen.com.br\/transmitir.html">/);
  assert.match(TRANSMITIR_HTML, /<meta property="og:image" content="https:\/\/instscreen.com.br\/og.png">/);
  assert.match(SERVIDOR_HTML, /<meta name="robots" content="noindex, nofollow">/);

  assert.equal(/O Discord cortou o Go Live/i.test(INDEX_HTML), false);
  const landingHtml = INDEX_HTML.slice(INDEX_HTML.indexOf('id="landing"'), INDEX_HTML.indexOf('id="viewer"'));
  assert.equal(/discord/i.test(landingHtml), false, "landing copy must not mention Discord");
  assert.equal(/servidor\.html/i.test(landingHtml), false, "landing must not link the Servidor page");
  assert.match(landingHtml, /Tela do Edu/, "hero shows the viewer page, not a Servidor tab");
  assert.equal(/lp-tab">Servidor|Servidor no navegador/.test(landingHtml), false, "landing must not show the Servidor tab");
  assert.equal(INDEX_HTML.includes("13 MB"), false, "landing must not keep the stale 13 MB .exe size");
  assert.match(INDEX_HTML, /data-exe-size/);
  assert.match(INDEX_HTML, /data-release>v0\.12\.19</);
  assert.match(
    INDEX_HTML,
    /data-dl-primary href="https:\/\/github.com\/eduardotai\/instscreen\/releases\/latest\/download\/instscreen-setup\.exe"/,
  );
  assert.match(
    INDEX_HTML,
    /data-dl-nav href="https:\/\/github.com\/eduardotai\/instscreen\/releases\/latest\/download\/instscreen-setup\.exe"/,
  );
  assert.match(
    INDEX_HTML,
    /data-dl-portable href="https:\/\/github.com\/eduardotai\/instscreen\/releases\/latest\/download\/instscreen\.exe"/,
  );
  assert.match(
    INDEX_HTML,
    /href="https:\/\/github.com\/eduardotai\/instscreen\/releases\/latest\/download\/instscreen-linux-x86_64\.tar\.gz"/,
  );
  assert.match(INDEX_HTML, /a\.name === "instscreen-setup\.exe"/);
  assert.match(INDEX_HTML, /a\.name === "instscreen\.exe"/);
  assert.equal(INDEX_HTML.includes("Nada passa por servidor"), false);
  assert.equal(INDEX_HTML.includes("O vídeo não passa por servidor"), false);
  assert.equal(INDEX_HTML.includes("não usa servidor intermediário"), false);
  assert.equal(/nada passa por servidor/i.test(landingHtml), false);
  assert.equal(/não usa servidor intermediário/i.test(landingHtml), false);
  assert.match(landingHtml, /Quem tem o link assiste/);
  assert.match(landingHtml, /Trata como senha/);
  assert.match(landingHtml, /desde o 1º amigo/);
  assert.match(landingHtml, /Na LAN, vai direto/);
  assert.equal(/Do 4º/.test(landingHtml), false);
  assert.equal(/a partir do 4º/i.test(landingHtml), false);
  assert.equal(/Até 3 amigos, direto/.test(landingHtml), false);
  assert.match(landingHtml, /relé cifrado de ponta a ponta/);
  assert.equal(/relé da Cloudflare/.test(landingHtml), false, "media path is the SP VPS relay, not Cloudflare Realtime");
  assert.equal(/relé Cloudflare/.test(INDEX_HTML), false);
  assert.match(landingHtml, /o relé encaminha mas não consegue ver a imagem/);
  assert.match(landingHtml, /volume de tráfego/);
  assert.equal(/O vídeo passa por algum servidor\?[\s\S]{0,40}Não\./.test(landingHtml), false);
  assert.match(landingHtml, /o IP e o horário/);
  assert.match(landingHtml, /brokers MQTT públicos/);
  assert.match(landingHtml, /sinal\.instscreen\.com\.br/);
  assert.match(landingHtml, /AES-256-GCM/);
  assert.match(landingHtml, /<h2>Code signing policy<\/h2>/);
  assert.match(
    landingHtml,
    /Free code signing provided by <a href="https:\/\/signpath\.io\/"[^>]*>SignPath\.io<\/a>, certificate by <a href="https:\/\/signpath\.org\/"[^>]*>SignPath Foundation<\/a>\./,
  );
  assert.match(landingHtml, /@eduardotai/);
  assert.match(landingHtml, /href="privacidade.html"/);
  assert.equal(/servidor do instScreen/i.test(INDEX_HTML), false);
  assert.equal(/servidor do instScreen/i.test(TRANSMITIR_HTML), false);
  assert.match(TRANSMITIR_HTML, /brokers MQTT públicos/);
  assert.match(TRANSMITIR_HTML, /href="privacidade.html"/);

  const changelog = fs.readFileSync(path.join(ROOT, "CHANGELOG.md"), "utf8");
  assert.match(changelog, /^## v0\.12\.19/m);
  assert.match(changelog, /^## v0\.12\.16/m);
  assert.match(changelog, /^## v0\.12\.15/m);
  assert.match(changelog, /^## v0\.12\.5/m);
  assert.match(changelog, /^## v0\.12\.2/m);
  assert.match(changelog, /^## v0\.12\.1/m);
  assert.match(changelog, /^## v0\.12\.0/m);
  assert.match(changelog, /code-signing-policy/);
  assert.match(changelog, /instscreen-setup\.exe/);
  assert.match(changelog, /SHA256SUMS\.txt/);
  assert.match(changelog, /Parar transmissão/);
  assert.match(changelog, /relé cifrado/);
  assert.match(changelog, /VERSIONINFO/);
  assert.match(changelog, /jitterBufferTarget/);
  assert.match(changelog, /lip-sync/);
  assert.equal(/nada passa por servidor/i.test(changelog), false);

  const iss = fs.readFileSync(path.join(ROOT, "packaging/windows/instscreen.iss"), "utf8");
  assert.match(iss, /PrivilegesRequired=lowest/);
  assert.match(iss, /MessagesFile: "compiler:Languages\\BrazilianPortuguese\.isl"/);
  assert.equal(
    /MessagesFile: "compiler:Languages\\Portuguese\.isl"/.test(iss),
    false,
    "do not use European Portuguese.isl",
  );
  assert.match(iss, /AppId=\{\{13DEE6F1-7D5B-4B40-8250-3C57A002A33E\}/);
  assert.match(iss, /OutputBaseFilename=instscreen-setup/);
  assert.match(iss, /\{localappdata\}\\instScreen/);
  assert.match(iss, /SetupIconFile=instscreen\.ico/);
  assert.match(iss, /MyAppVersion "0\.12\.19"/);

  const privacyHtml = fs.readFileSync(path.join(WEB_DIR, "privacidade.html"), "utf8");
  assert.match(privacyHtml, /lp-ver">v0\.12</);
  assert.match(privacyHtml, /<h2>Code signing policy<\/h2>/);
  assert.match(privacyHtml, /Free code signing provided by/);
  assert.match(privacyHtml, /brokers MQTT públicos/);
  assert.match(privacyHtml, /sinal\.instscreen\.com\.br/);
  assert.match(privacyHtml, /AES-256-GCM/);
  assert.match(privacyHtml, /speed\.cloudflare\.com/);
  assert.match(privacyHtml, /api\.github\.com/);
  assert.match(privacyHtml, /SHA-256/);
  assert.equal(privacyHtml.includes("Não tem instalador"), false);
  assert.match(privacyHtml, /instscreen-setup\.exe/);
  assert.match(privacyHtml, /stun\.l\.google\.com/);
  assert.equal(/nada passa por servidor/i.test(privacyHtml), false);
  assert.match(privacyHtml, /<link rel="canonical" href="https:\/\/instscreen.com.br\/privacidade.html">/);

  const landingCss = fs.readFileSync(path.join(WEB_DIR, "landing.css"), "utf8");
  assert.match(landingCss, /--lp-font:/);
});

test("web/e2ee.js SFrame-style NAL encrypt keeps headers and roundtrips", async () => {
  const src = fs.readFileSync(path.join(WEB_DIR, "e2ee.js"), "utf8");
  const ctx = vm.createContext({
    crypto: webcrypto,
    TextEncoder,
    TextDecoder,
    Uint8Array,
    DataView,
    BigInt,
    Number,
    Math,
    Worker: class {},
    RTCRtpScriptTransform: undefined,
    RTCRtpSender: undefined,
    window: {},
    globalThis: {},
  });
  ctx.globalThis = ctx;
  ctx.window = ctx;
  vm.runInContext(src, ctx);
  const e = ctx.instscreenE2ee;
  const rng = makeRng(909n);
  const raw = rng.bytes(40);
  raw[0] = 0; raw[1] = 0; raw[2] = 1; raw[3] = 2;
  const enc = e.epbEncode(raw);
  for (let i = 0; i + 3 <= enc.length; i++) {
    assert.equal(enc[i] === 0 && enc[i + 1] === 0 && enc[i + 2] <= 1, false);
  }
  assert.deepEqual(e.epbDecode(enc), raw);

  const key = await e.mediaKey("tok");
  const au = new Uint8Array([
    0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1e,
    0, 0, 1, 0x65, 0x88, 0x80, 0x00, 0x00, 0x03, 0x01, 0xff,
  ]);
  const prot = await e.protectAnnexB(key, au, 7);
  assert.equal(prot[4], 0x67);
  const back = await e.unprotectAnnexB(key, prot);
  assert.deepEqual(back, au);
  const other = await e.mediaKey("other");
  assert.equal(await e.unprotectAnnexB(other, prot), null);
  const opus = new Uint8Array([0xfc, 1, 2, 3]);
  const op = await e.protectOpus(key, opus, 3);
  assert.deepEqual(await e.unprotectOpus(key, op), opus);
  assert.match(INDEX_HTML, /e2ee\.js/);
  assert.match(TRANSMITIR_HTML, /e2ee\.js/);
  assert.match(INDEX_HTML, /sfu\.js/);
  assert.match(TRANSMITIR_HTML, /sfu\.js/);
});

test("web/sfu.js plan relays from the first viewer when SFU is up", () => {
  const src = fs.readFileSync(path.join(WEB_DIR, "sfu.js"), "utf8");
  const ctx = vm.createContext({ window: {}, fetch: async () => ({ ok: false, json: async () => ({}) }) });
  vm.runInContext(src, ctx);
  const api = ctx.window.instscreenSfu;
  assert.equal(api.DIRECT_SLOTS, 0);
  assert.equal(api.SWITCH_ALL_AT, 1);
  assert.equal(api.PREPUBLISH_AT, 1);
  const p1 = api.sfuPlan(1, true);
  assert.equal(p1.publish, true);
  assert.equal(p1.switchNew, true);
  assert.equal(p1.relay, true);
  assert.equal(api.sfuPlan(3, true).relay, true);
  assert.equal(api.sfuPlan(10, false).relay, false);
  assert.equal(api.signalHttpUrl("wss://sinal.instscreen.com.br"), "https://sinal.instscreen.com.br");
  assert.equal(api.signalHttpUrl("ws://127.0.0.1:8788"), "http://127.0.0.1:8788");
  assert.equal(api.signalHttpUrl("ws://evil.example"), "");
});

test("browser viewer consumes host-minted play SDP and never depends on Worker /sfu first", () => {
  assert.match(INDEX_HTML, /sfu_answer:\s*true/);
  assert.match(INDEX_HTML, /function mintedFromRelay/);
  assert.match(INDEX_HTML, /Não deu para abrir a transmissão/);
  assert.match(INDEX_HTML, /force_p2p/);
  assert.match(INDEX_HTML, /sframe:\s*supportsSframe\(\)/);
  assert.match(INDEX_HTML, /mintedFromHost/);
  assert.match(fs.readFileSync(path.join(WEB_DIR, "broadcast.js"), "utf8"), /sfu_answer/);
  assert.match(fs.readFileSync(path.join(WEB_DIR, "broadcast.js"), "utf8"), /sessionDescription: minted\.sessionDescription/);
  const e2ee = fs.readFileSync(path.join(WEB_DIR, "e2ee.js"), "utf8");
  assert.match(e2ee, /\[streams\.readable,\s*streams\.writable\]/);
});

const RELEASE_FILES = [
  "instscreen.exe",
  "instscreen-setup.exe",
  "instscreen-linux-x86_64.tar.gz",
  "SHA256SUMS.txt",
];

test("release workflow stages a flat dist/ matching landing download names", () => {
  const yml = fs.readFileSync(path.join(ROOT, ".github/workflows/release.yml"), "utf8");
  const windows = yml.slice(0, yml.indexOf("build-linux:"));
  const publish = yml.slice(yml.indexOf("publish:"));

  assert.match(windows, /name: Stage Windows release files/);
  assert.match(windows, /Destination dist\\instscreen\.exe/);
  assert.match(windows, /Destination dist\\instscreen-setup\.exe/);
  assert.match(windows, /name: dist-windows\s+path: dist\//);
  assert.equal(
    /path:\s*\|\s+target\/release\/instscreen\.exe\s+target\/inno-setup\/instscreen-setup\.exe/.test(windows),
    false,
    "do not upload Windows binaries from two folders; that preserves release/ and inno-setup/",
  );

  assert.match(publish, /name: Flatten release files/);
  assert.match(
    publish,
    /sha256sum instscreen\.exe instscreen-setup\.exe instscreen-linux-x86_64\.tar\.gz > SHA256SUMS\.txt/,
  );
  for (const name of RELEASE_FILES) {
    assert.match(publish, new RegExp(`dist/${name.replaceAll(".", "\\.")}`));
  }

  const landingHrefs = [
    "https://github.com/eduardotai/instscreen/releases/latest/download/instscreen-setup.exe",
    "https://github.com/eduardotai/instscreen/releases/latest/download/instscreen.exe",
    "https://github.com/eduardotai/instscreen/releases/latest/download/instscreen-linux-x86_64.tar.gz",
  ];
  for (const href of landingHrefs) {
    assert.equal(INDEX_HTML.includes(href), true, href);
  }
});


test("web/relay.js and web/sfu.js HMAC auth tokens match RFC 2104 SHA-256", async () => {
  const r = loadRelaySandbox(class {});
  const h = await r.hostAuthToken("sala1", "segredo");
  const s = await r.sfuAuthToken("sala1", "segredo");
  const expH = createHmac("sha256", "segredo").update("instscreen/v3/host-auth/sala1").digest("hex");
  const expS = createHmac("sha256", "segredo").update("instscreen/v3/sfu-auth/sala1").digest("hex");
  assert.equal(h, expH);
  assert.equal(s, expS);
  assert.equal(
    r.signalWsUrl("wss://sinal.instscreen.com.br", "sala1", "host", null, h),
    `wss://sinal.instscreen.com.br/r/sala1?role=host&auth=${expH}`,
  );

  const SFU_SRC = fs.readFileSync(path.join(WEB_DIR, "sfu.js"), "utf8");
  const win = {};
  const ctx = vm.createContext({
    window: win,
    crypto: webcrypto,
    TextEncoder,
    Uint8Array,
    AbortController,
    setTimeout,
    clearTimeout,
    fetch: async () => ({ ok: true, json: async () => ({}) }),
  });
  vm.runInContext(SFU_SRC, ctx, { filename: "web/sfu.js" });
  assert.equal(await win.instscreenSfu.sfuAuthToken("sala1", "segredo"), expS);
});

// =============================================================================
// Relay hardening: fail-closed encryption, watchdog, host credentials, kick/ban/capacity
// =============================================================================
function loadE2ee(extra = {}) {
  const ctx = vm.createContext({
    crypto: webcrypto, TextEncoder, TextDecoder, Uint8Array, DataView, BigInt, Number, Math, Promise, ...extra,
  });
  ctx.window = ctx;
  ctx.self = ctx;
  ctx.globalThis = ctx;
  vm.runInContext(fs.readFileSync(path.join(WEB_DIR, "e2ee.js"), "utf8"), ctx);
  return ctx;
}

test("e2ee refuses frames it cannot protect instead of sending them in the clear", async () => {
  const e = loadE2ee().instscreenE2ee;
  const key = await e.mediaKey("tok");
  // Not H.264 at all (e.g. a VP8 frame), and an auxiliary slice (type 19).
  assert.equal(await e.protectVideo(key, new Uint8Array([0x9d, 1, 0x2a, 7, 7, 7]), 1), null);
  assert.equal(await e.protectVideo(key, new Uint8Array([0, 0, 0, 1, 0x73, 1, 2, 3]), 1), null);
  assert.equal(await e.unprotectVideo(key, new Uint8Array([0, 0, 0, 1, 0x73, 1, 2, 3])), null);
  // The NAL index is part of the nonce: past the last one the frame is refused.
  const au = n => new Uint8Array(Array.from({ length: n }, () => [0, 0, 1, 0x65, 0x88, 0x84]).flat());
  assert.deepEqual(await e.unprotectVideo(key, await e.protectVideo(key, au(254), 1)), au(254));
  assert.equal(await e.protectVideo(key, au(255), 1), null);
  assert.equal(e.sframeRtcConfig([]).encodedInsertableStreams, true, "older Chromium needs the opt-in");
  // Video payload starts with bits `111` (0xe1) so Chromium parses first_mb=0, slice_type=0, pps=0.
  const slice = new Uint8Array([0, 0, 0, 1, 0x41, 0x9a, 1, 2, 3]);
  const prot = await e.protectVideo(key, slice, 1);
  assert.equal(prot[5] & 0xe0, 0xe0);
  assert.deepEqual(await e.unprotectVideo(key, prot), slice);
  // 64-bit BigInt counter > 2^53 roundtrips in protectOpus / unprotectOpus without precision loss.
  const bigCtr = (1n << 54n) + 7n;
  const opus = new Uint8Array([0xfc, 9, 8, 7]);
  assert.deepEqual(await e.unprotectOpus(key, await e.protectOpus(key, opus, bigCtr)), opus);
});

test("e2ee worker holds frames until it has a key and never restarts its counters", async () => {
  const ctx = loadE2ee({ importScripts() {}, TransformStream });
  vm.runInContext(fs.readFileSync(path.join(WEB_DIR, "e2ee-transform.js"), "utf8"), ctx);
  const plain = new Uint8Array([0xfc, 1, 2, 3]);
  const pipe = () => {
    const ts = new TransformStream();
    const out = [];
    ctx.onmessage({ data: { type: "pipe", role: "encrypt", kind: "audio", streams: {
      readable: ts.readable, writable: new WritableStream({ write(f) { out.push(new Uint8Array(f.data)); } }),
    } } });
    return { w: ts.writable.getWriter(), out };
  };
  const tick = () => new Promise(r => setTimeout(r, 20));
  const a = pipe();
  a.w.write({ data: plain.slice().buffer });
  await tick();
  assert.equal(a.out.length, 0, "no key: nothing goes out");
  ctx.onmessage({ data: { type: "key", token: "um" } });
  await tick();
  assert.equal(a.out.length, 1);
  const e = ctx.instscreenE2ee;
  assert.deepEqual(await e.unprotectOpus(await e.mediaKey("um"), a.out[0]), plain);
  // Publishing again reuses the worker: same key, next counter.
  const b = pipe();
  b.w.write({ data: plain.slice().buffer });
  await tick();
  assert.notDeepEqual(b.out[0].slice(1, 9), a.out[0].slice(1, 9), "a repeated counter would repeat the nonce");
  ctx.onmessage({ data: { type: "key", token: "dois" } });
  b.w.write({ data: plain.slice().buffer });
  await tick();
  assert.equal(await e.unprotectOpus(await e.mediaKey("um"), b.out[1]), null, "new key after someone is removed");
  assert.deepEqual(await e.unprotectOpus(await e.mediaKey("dois"), b.out[1]), plain);
});

test("viewer watchdog tells a dead relay from a still screen", () => {
  const src = INDEX_HTML.match(/const RELAY_FIRST_FRAME_TICKS[^\n]*\n/)[0] + extractFunction(INDEX_HTML, "relayTick");
  const ctx = vm.createContext({});
  vm.runInContext(src + "; this.relayTick = relayTick;", ctx);
  const run = (w, n, bytes, decoded) => {
    let last = "";
    for (let i = 0; i < n && !last; i++) last = ctx.relayTick(w, bytes(i), decoded);
    return last;
  };
  const fresh = hb => ({ hb, live: false, ticks: 0, silent: 0, bytes: 0 });
  assert.equal(run(fresh(true), 14, i => i + 1, 0), "", "still waiting for the first picture");
  assert.equal(run(fresh(true), 15, i => i + 1, 0), "no-video", "bytes nobody can decrypt are not video");
  const w = fresh(true);
  assert.equal(ctx.relayTick(w, 100, 1), "live");
  assert.equal(run(w, 6, () => 100, 1), "");
  assert.equal(run(w, 1, () => 100, 1), "stalled");
  const quiet = fresh(false);
  ctx.relayTick(quiet, 100, 1);
  assert.equal(run(quiet, 500, () => 100, 1), "", "a browser host may be silent on a still screen");
});

test("browser host signs in with a secret that is not in the link", async () => {
  const r = loadRelaySandbox(class {});
  const u = await r.signalHostWsUrl("wss://sinal.instscreen.com.br", "sala1", "so-do-host");
  const h = createHmac("sha256", "so-do-host").update("instscreen/v3/host-auth/sala1").digest("hex");
  const s = createHmac("sha256", "so-do-host").update("instscreen/v3/sfu-auth/sala1").digest("hex");
  assert.equal(u, `wss://sinal.instscreen.com.br/r/sala1?role=host&auth=${h}&sfu=${createHash("sha256").update(s).digest("hex")}`);
});

/** The real broadcast.js + sfu.js with a fake browser and a fake relay. */
async function startBrowserHost({ encrypts = true, maxViewers = 3 } = {}) {
  const calls = [], rooms = [], keys = [], pcs = [], intervals = [];
  let offer, sessions = 0, seq = 0;
  const states = {};
  const track = { kind: "video", label: "Tela", stop() {}, addEventListener() {}, removeEventListener() {} };
  const stream = { getVideoTracks: () => [track], getAudioTracks: () => [], getTracks: () => [track] };
  class PC {
    constructor() { this.connectionState = "new"; this.iceGatheringState = "complete"; this.trs = []; pcs.push(this); }
    addTransceiver(t) {
      const tr = { mid: "0", sender: { track: t, getParameters: () => ({}), setParameters: async p => { tr.params = p; }, replaceTrack: async () => {} }, receiver: { track: { kind: "video" } } };
      this.trs.push(tr); return tr;
    }
    getTransceivers() { return this.trs; }
    async createOffer() { return { type: "offer", sdp: "v=0" }; }
    async createAnswer() { return { type: "answer", sdp: "v=0" }; }
    async setLocalDescription(d) { this.localDescription = d; }
    async setRemoteDescription(d) { if (d.type === "answer") this.set("connected"); }
    addEventListener() {}
    set(s) { this.connectionState = s; if (this.onconnectionstatechange) this.onconnectionstatechange(); }
    close() { this.connectionState = "closed"; }
    async getStats() { return new Map(); }
  }
  const win = {
    // Distinct lengths tell the room (10), the link token (22) and the secrets (32) apart.
    relayRandomId: n => (n === 22 ? "x22" : "x" + ++seq + "z").padEnd(n, "a"),
    relayHost: async (room, token, onOffer, _b, _u, hostSecret) => {
      offer = onOffer; win.host = { token, hostSecret, room, links: (win.host?.links || 0) + 1, closed: 0 };
      return { connectedCount: () => 1, errors: () => "", stop() { win.host.closed++; } };
    },
    instscreenE2ee: {
      supportsEncodedTransform: () => true, sframeRtcConfig: s => ({ iceServers: s }),
      e2eeWorker: k => { keys.push(k); return { terminate() {} }; }, setE2eeKey: (_w, k) => keys.push(k),
      attachSenderE2ee: () => encrypts,
    },
  };
  const ctx = vm.createContext({
    window: win, location: { href: "https://instscreen.com.br/transmitir.html" }, URL, crypto: webcrypto, TextEncoder,
    Uint8Array, AbortController, console: { warn() {} }, navigator: { mediaDevices: { getUserMedia: async () => stream } },
    RTCPeerConnection: PC, performance, setTimeout, clearTimeout,
    setInterval(fn) { intervals.push(fn); return intervals.length; }, clearInterval() {},
    fetch: async (url, init) => {
      const ok = v => ({ ok: true, status: 200, json: async () => v });
      if (url.endsWith("/health")) return ok({ sfu: true, budget_ok: true });
      const b = JSON.parse(init.body);
      calls.push(b); rooms.push(url.split("/").at(-2));
      if (b.action === "publish") return ok({ sessionId: "pub", sessionDescription: { type: "answer", sdp: "v=0" } });
      if (b.action === "play") return ok({ sessionId: "s" + ++sessions, sessionDescription: { type: "offer", sdp: "v=0" } });
      if (b.action === "status") return ok({ ok: true, publisher: "connected", sessions: Object.fromEntries(b.sessions.map(s => [s, states[s] || "connected"])) });
      return ok({ ok: true });
    },
  });
  for (const f of ["sfu.js", "broadcast.js"]) vm.runInContext(fs.readFileSync(path.join(WEB_DIR, f), "utf8"), ctx);
  const ctrl = await win.InstBrowserShare.start({ kind: "camera", preset: 0, maxViewers });
  const join = (name, cid, more) => offer({ t: win.host.token, name, cid, mk: 1, sframe: true, sdp: { type: "offer", sdp: "v=0" }, ...more });
  const wait = ms => new Promise(r => setTimeout(r, ms));
  const add = room => win.InstBrowserShare.start({ kind: "camera", preset: 0, room });
  return { ctrl, join, add, offer, calls, rooms, keys, pcs, states, win, tick: () => intervals[0](), wait };
}

test("browser host: relay viewers are listed, limited, expired, and removed for good", async () => {
  const h = await startBrowserHost({ maxViewers: 2 });
  const ana = await h.join("Ana", "cidana0001");
  assert.equal(ana.relay, true);
  assert.equal(ana.mk, undefined, "the link key is still the one");
  assert.equal((await h.join("Bia", "cidbia0001")).relay, true);
  assert.match((await h.join("Rui", "cidrui0001")).error, /cheia/);
  assert.equal((await h.join("Ana", "cidana0001")).relay, true, "a reconnect keeps its seat");
  assert.deepEqual([...h.ctrl.viewers()].map(v => v.name), ["Ana", "Bia"]);
  assert.equal(h.calls.filter(c => c.action === "publish").length, 1);

  // Every relay request is signed with the host secret, never with the link.
  const link = createHmac("sha256", h.win.host.token).update("instscreen/v3/sfu-auth/" + h.ctrl.room.id).digest("hex");
  const own = createHmac("sha256", h.win.host.hostSecret).update("instscreen/v3/sfu-auth/" + h.ctrl.room.id).digest("hex");
  assert.ok(!h.ctrl.link.includes(h.win.host.hostSecret));
  assert.ok(h.calls.every(c => c.auth === own));
  assert.equal(h.calls[0].answerHash, createHash("sha256").update(link).digest("hex"));

  // An answer only counts for a session of a current viewer.
  const ans = id => h.offer({ t: h.win.host.token, sfu_answer: true, sessionId: id, sessionDescription: { type: "answer", sdp: "v=0" } });
  assert.ok((await ans("s1")).error, "replaced by the reconnect");
  assert.equal((await ans("s3")).ok, true);

  // Remove Ana: new key, new publication, and she stays out under any name.
  h.ctrl.kick(h.ctrl.viewers().find(v => v.name === "Ana").id);
  await h.wait(50);
  assert.equal(h.calls.filter(c => c.action === "publish").length, 2);
  assert.equal(h.pcs[0].connectionState, "closed");
  assert.match((await h.join("Ana", "cidana0001")).error, /removeu/);
  assert.match((await h.join("Outra", "cidana0001")).error, /removeu/);
  const bia = await h.join("Bia", "cidbia0001");
  assert.equal(bia.mk, h.keys.at(-1));
  assert.notEqual(h.keys.at(-1), h.keys[0]);
  assert.equal((await h.join("Bia", "cidbia0001", { mk: 0 })).relay, undefined, "cannot learn the new key: direct");

  // Bia closes the tab: the relay says so and she leaves the list.
  h.states[bia.sessionId] = "closed";
  for (let i = 0; i < 10; i++) await h.tick();
  await h.wait(20);
  assert.equal(h.ctrl.viewerCount(), 0);
  h.ctrl.stop();
});

test("browser host: every screen goes in the same link, each with its own key", async () => {
  const h = await startBrowserHost({ maxViewers: 1 });
  const two = await h.add(h.ctrl.room);
  assert.equal(two.link, h.ctrl.link);
  assert.equal(h.win.host.links, 1);
  const list = async (name, cid) => h.offer({ t: h.win.host.token, screens: 1, name, cid });
  const [a, b] = (await list("Ana", "cidana0001")).screens;
  assert.deepEqual([a.label, b.label], ["Câmera", "Câmera 2"]);

  // One person asking for every screen at once takes the only seat, once.
  const [first, second] = await Promise.all([
    h.join("Ana", "cidana0001"), h.join("Ana", "cidana0001", { screen: b.id }), // the first asks like an older viewer
  ]);
  assert.deepEqual([first.screen, second.screen], [a.id, b.id]);
  assert.equal(first.mk, undefined);
  assert.ok(second.mk && !h.ctrl.link.includes(second.mk), "the same key twice would repeat nonces");
  assert.equal(new Set(h.keys).size, 2);
  const pubs = h.rooms.filter((_, i) => h.calls[i].action === "publish");
  assert.equal(new Set(pubs).size, 2, "each has its own place on the relay");
  assert.equal(h.ctrl.room.people().length, 1);
  assert.match((await h.join("Rui", "cidrui0001", { screen: b.id })).error, /cheia/);
  // The answer reaches the screen that opened the session, whatever the viewer says.
  const ans = await h.offer({ t: h.win.host.token, sfu_answer: true, sessionId: second.sessionId, sessionDescription: { type: "answer", sdp: "v=0" } });
  assert.equal(ans.ok, true);

  // The first one stops and the link goes on.
  h.ctrl.stop();
  assert.equal(h.win.host.closed, 0);
  const gone = await h.join("Ana", "cidana0001", { screen: a.id });
  assert.equal(gone.gone, true);
  assert.deepEqual([...gone.screens].map(s => s.id), [b.id]);
  assert.equal((await h.join("Ana", "cidana0001")).screen, b.id);

  // Removed from one is removed from all, and learns nothing more.
  const three = await h.add(two.room);
  assert.equal(three.label, "Câmera");
  await h.join("Ana", "cidana0001", { screen: three.id });
  three.kick(two.viewers()[0].id);
  assert.equal(two.viewerCount() + three.viewerCount(), 0);
  const out = await list("Ana", "cidana0001");
  assert.match(out.error, /removeu/);
  assert.equal(out.screens, undefined);
  assert.equal((await h.join("Rui", "cidrui0001")).relay, true, "her seat is free");

  two.stop(); three.stop();
  assert.equal(h.win.host.closed, 1);
  assert.match((await h.join("Rui", "cidrui0001")).error, /terminou/);
  const late = await h.add(two.room);
  assert.notEqual(late.link, two.link, "nothing was left in that link");
  late.stop();
});

test("browser host: a full room can come back all at once", async () => {
  const h = await startBrowserHost({ maxViewers: 2 });
  await h.join("Ana", "cidana0001");
  await h.join("Bia", "cidbia0001");
  const [ana, bia, rui] = await Promise.all([
    h.join("Ana", "cidana0001"), h.join("Bia", "cidbia0001"), h.join("Rui", "cidrui0001"),
  ]);
  assert.equal(ana.relay, true);
  assert.equal(bia.relay, true, "Ana on her way back is not a third person");
  assert.match(rui.error, /cheia/);
  // Empty cid must never hijack a seated viewer's slot by name.
  assert.match((await h.join("Ana", "")).error, /cheia/);
  h.ctrl.stop();
});

test("browser host: republishes when the relay drops it", async () => {
  const h = await startBrowserHost();
  await h.join("Ana", "cidana0001");
  h.pcs[0].set("failed");
  await h.wait(1200);
  assert.equal(h.calls.filter(c => c.action === "publish").length, 2);
  assert.equal(h.keys.length, 1, "same worker: nonce counters go on");
  h.ctrl.stop();
});

test("browser host: without encryption nothing is published", async () => {
  const h = await startBrowserHost({ encrypts: false });
  const r = await h.join("Ana", "cidana0001");
  assert.ok(r.answer && !r.relay, "falls back to a direct connection");
  assert.equal(h.calls.length, 0);
  h.ctrl.stop();
});

test("browser host: stop clears direct-peer handshake and SFU disconnect timers", async () => {
  const activeTimers = new Set();
  let seq = 0;
  const origSetTimeout = setTimeout;
  const origClearTimeout = clearTimeout;
  const calls = [];
  let offer;
  const track = { kind: "video", label: "Tela", stop() {}, addEventListener() {}, removeEventListener() {} };
  const stream = { getVideoTracks: () => [track], getAudioTracks: () => [], getTracks: () => [track] };
  class PC {
    constructor() { this.connectionState = "new"; this.iceGatheringState = "complete"; this.trs = []; }
    addTransceiver(t) {
      const tr = { mid: "0", sender: { track: t, getParameters: () => ({}), setParameters: async () => {}, replaceTrack: async () => {} }, receiver: { track: { kind: "video" } } };
      this.trs.push(tr); return tr;
    }
    getTransceivers() { return this.trs; }
    async createAnswer() { return { type: "answer", sdp: "v=0" }; }
    async setLocalDescription(d) { this.localDescription = d; }
    async setRemoteDescription() {}
    addEventListener() {}
    close() { this.connectionState = "closed"; }
    async getStats() { return new Map(); }
  }
  const win = {
    relayRandomId: n => "x".repeat(n),
    relayHost: async (_r, _t, onOffer) => { offer = onOffer; return { connectedCount: () => 1, errors: () => "", stop() {} }; },
    instscreenE2ee: {
      supportsEncodedTransform: () => false, sframeRtcConfig: s => ({ iceServers: s }),
      e2eeWorker: () => ({ terminate() {} }), setE2eeKey: () => {}, attachSenderE2ee: () => false,
    },
  };
  const ctx = vm.createContext({
    window: win, location: { href: "https://instscreen.com.br/transmitir.html" }, URL, crypto: webcrypto, TextEncoder,
    Uint8Array, AbortController, console: { warn() {} }, navigator: { mediaDevices: { getUserMedia: async () => stream } },
    RTCPeerConnection: PC, performance,
    setTimeout(fn, ms) {
      const id = origSetTimeout(() => { activeTimers.delete(id); fn(); }, ms);
      activeTimers.add(id);
      calls.push(ms);
      return id;
    },
    clearTimeout(id) { activeTimers.delete(id); origClearTimeout(id); },
    setInterval() { return ++seq; }, clearInterval() {},
    fetch: async () => ({ ok: true, status: 200, json: async () => ({ sfu: false, budget_ok: false }) }),
  });
  for (const f of ["sfu.js", "broadcast.js"]) vm.runInContext(fs.readFileSync(path.join(WEB_DIR, f), "utf8"), ctx);
  const ctrl = await win.InstBrowserShare.start({ kind: "camera", preset: 0, maxViewers: 2 });
  const r = await offer({ t: "x".repeat(22), name: "Ana", cid: "cidana0001", sdp: { type: "offer", sdp: "v=0" } });
  assert.ok(r.answer);
  assert.ok(calls.includes(25000), "schedules 25s handshake cleanup timer");
  assert.ok(activeTimers.size > 0);
  ctrl.stop();
  assert.equal(activeTimers.size, 0, "stop() must clear all pending peer timers");
});

test("relay viewer shows the stream when it connects before the host's reply", async () => {
  const shown = [];
  const ctx = vm.createContext({
    $: () => ({ play: async () => {} }), show: s => shown.push(s), supportsSframe: () => true, relayFail: e => { throw e; },
    SCREEN: "", report: () => {}, play: () => {},
    ROOM: "r", TOKEN: "t", VIEWER_ID: "v", ICE: [], CUSTOM_BROKER: "", SIGNAL_URL: "", SIGNAL: "", diag: {},
    MediaStream: class {}, waitGathering: async () => {}, startStats: () => shown.push("stats"),
    setTimeout: () => 1, clearTimeout: () => {}, restarting: () => false,
    RTCPeerConnection: class {
      connectionState = "new"; localDescription = { type: "answer", sdp: "x" };
      getReceivers() { return []; } async setRemoteDescription() {} async createAnswer() {} async setLocalDescription() {}
    },
  });
  ctx.window = { instscreenSfu: {}, instscreenE2ee: { sframeRtcConfig: () => ({}), e2eeWorker: () => ({}) },
    relaySignal: async () => { vm.runInContext('pc.connectionState = "connected"', ctx); return { ok: true }; } };
  vm.runInContext("var pc, viaRelay, sfuWorker, relayWatch, giveUpTimer, discTimer, statTimer, everConnected;"
    + extractFunction(INDEX_HTML, "connectSfu").replace(/^(async )?function/, "async function") + "; this.connectSfu = connectSfu;", ctx);
  await ctx.connectSfu("Ana", { sessionId: "s", sessionDescription: {} });
  assert.deepEqual(shown, ["connecting", "stage", "stats"]);
});

test("relay goodbye brings the viewer back at once, and an old connection's goodbye does nothing", async () => {
  const timers = [], pcs = [];
  let clock = 0;
  const ctx = vm.createContext({
    $: () => ({ play: async () => {} }), show: () => {}, supportsSframe: () => true, fail: t => { throw new Error(t); },
    SCREEN: "", report: () => {}, play: () => {},
    ROOM: "r", TOKEN: "t", VIEWER_ID: "v", ICE: [], CUSTOM_BROKER: "", SIGNAL_URL: "", SIGNAL: "", diag: {}, myName: "Ana",
    MediaStream: class {}, waitGathering: async () => {}, startStats: () => {}, performance: { now: () => clock },
    setTimeout: (f, ms) => timers.push(ms), clearTimeout: () => {},
    RTCPeerConnection: class {
      connectionState = "connected"; localDescription = { type: "answer", sdp: "x" };
      dtls = Object.assign(new EventTarget(), { state: "connected" });
      constructor() { pcs.push(this); }
      getReceivers() { return [{ transport: this.dtls }]; }
      goodbye() { this.dtls.state = "closed"; this.dtls.dispatchEvent(new Event("statechange")); }
      async setRemoteDescription() {} async createAnswer() {} async setLocalDescription() {}
    },
  });
  ctx.window = { instscreenSfu: {}, instscreenE2ee: { sframeRtcConfig: () => ({}), e2eeWorker: () => ({}) }, relaySignal: async () => ({ ok: true }) };
  vm.runInContext("var pc, viaRelay, sfuWorker, relayWatch, giveUpTimer, discTimer, statTimer, retryTimer, retries = 0, everConnected = true;"
    + "var goodbyeAt = -Infinity, restartTries = 0, direct = 0; function connect(n, o) { if (o && o.forceP2p) direct++; } function cleanup() { pc = null; }"
    + INDEX_HTML.match(/const RESTART_WINDOW[^\n]*\nconst restarting[^\n]*\n/)[0]
    + ["relayFail", "comeBack", "goodbye", "ended"].map(f => extractFunction(INDEX_HTML, f)).join("\n") + "\nasync " + extractFunction(INDEX_HTML, "connectSfu"), ctx);
  const join = async live => {
    await ctx.connectSfu("Ana", { sessionId: "s", sessionDescription: {} });
    ctx.relayWatch.live = live;
    return pcs.at(-1);
  };
  const waited = () => timers.splice(0);

  const first = await join(true);
  assert.deepEqual(waited(), [15000]);
  first.goodbye();
  const [quick, ...more] = waited();
  assert.ok(quick >= 100 && quick <= 400 && !more.length, "back at once, not everyone in the same instant");
  assert.equal(ctx.retries, 0, "an extra try: the usual ones are still there");

  // Someone else removed right after.
  clock = 1000;
  const second = await join(true);
  assert.deepEqual(waited(), [5000], "a session that ended before we got there cannot tell us");
  first.goodbye();
  assert.deepEqual(waited(), [], "the old connection does not end the new one");
  second.goodbye();
  assert.deepEqual(waited(), [2000]);
  // And again while coming back, or the relay refuses us: it stays the way.
  (await join(false)).goodbye();
  assert.deepEqual(waited(), [5000, 2000]);
  ctx.window.relaySignal = async () => ({ error: "x" });
  await ctx.connectSfu("Ana", { sessionId: "s", sessionDescription: {} });
  assert.deepEqual(waited(), [4000]);
  assert.equal(ctx.direct, 0);
  // Not coming back: a direct connection, as before.
  clock = 20000;
  await ctx.connectSfu("Ana", { sessionId: "s", sessionDescription: {} });
  assert.equal(ctx.direct, 1);
  ctx.window.relaySignal = async () => ({ ok: true });

  // Never had a picture: try a direct connection, as when no video arrives.
  ctx.everConnected = false; ctx.diag = {};
  (await join(false)).goodbye();
  assert.equal(ctx.direct, 2);
});

test("viewer page: the live dot over the video animates without repainting", () => {
  const frames = INDEX_HTML.match(/^@keyframes pulse\{(.*)\}$/m)[1];
  for (const [, prop] of frames.matchAll(/([\w-]+):/g)) assert.ok(["transform", "opacity"].includes(prop), prop);
  assert.match(INDEX_HTML, /^\.pill i::after\{.*animation:pulse /m);
  assert.match(INDEX_HTML, /^@media \(prefers-reduced-motion:reduce\)\{\.pill i::after,\.spinner\{animation:none\}\}$/m);
});

test("viewer page skips STUN only when opened at a local network address", () => {
  const line = INDEX_HTML.match(/^const ON_LAN = .*$/m)[0].replace("const ON_LAN =", "");
  const onLan = (url, ROOM = null) => vm.runInNewContext(line, { ROOM, location: new URL(url) });
  for (const h of ["192.168.0.9", "10.1.2.3", "172.16.0.1", "172.31.9.9"]) assert.equal(onLan(`http://${h}:8787/`), true, h);
  for (const h of ["203.0.113.9", "172.15.0.1", "172.32.0.1", "192.169.0.1", "100.64.0.1", "169.254.3.4", "127.0.0.1", "localhost", "[::ffff:192.168.0.9]",
    "[fe80::1]", "[fd00::1]", "10.example.org", "192.168.0.9.example.org", "instscreen.com.br"]) assert.equal(onLan(`http://${h}:8787/`), false, h);
  assert.equal(onLan("http://192.168.0.9:8787/", "sala"), false, "internet link");
  assert.match(extractFunction(INDEX_HTML, "connect"), /iceServers: ON_LAN \? \[\] : ICE/);
});

test("viewer page makes its slow first connection while the name is typed", () => {
  const from = INDEX_HTML.indexOf("if (!TOKEN) {"), code = INDEX_HTML.slice(from, INDEX_HTML.indexOf('$("joinForm").onsubmit', from));
  const open = (hash, RTCPeerConnection) => {
    const P = new URLSearchParams(hash), timers = [], out = { joined: 0 }, el = {};
    vm.runInNewContext(code, { P, EMBED: false, setSound: () => {}, TOKEN: P.get("k"), $: () => el, localStorage: { getItem: () => "" }, RTCPeerConnection,
      setTimeout: f => timers.push(f), connect: () => out.joined++, fail: () => {} });
    timers.forEach(f => f());
    return out;
  };
  let made = 0, closed = 0;
  class Pc { constructor() { made++; } close() { closed++; } }
  assert.equal(open("s=a&k=b", Pc).joined, 0);
  assert.deepEqual([made, closed], [1, 1]);
  assert.equal(open("s=a&k=b&n=Ana", Pc).joined, 1, "a link with a name joins at once");
  open("s=a", Pc);
  assert.deepEqual([made, closed], [1, 1], "nothing to prepare: it joins at once, or the link is broken");
  assert.doesNotThrow(() => open("s=a&k=b", undefined), "browser without WebRTC");
});

test("several screens in one link: the same sound plays once, and the grid makes them large", () => {
  const ctx = vm.createContext({});
  ctx.window = ctx;
  vm.runInContext(fs.readFileSync(path.join(WEB_DIR, "tiles.js"), "utf8"), ctx);
  const { withSound, columns } = ctx.instscreenTiles;
  const on = (sounds, prefer) => [...withSound(sounds.map((sound, i) => ({ id: String(i), sound })), prefer)].sort().join();
  assert.equal(on(["pc", "pc", ""]), "0,2");
  assert.equal(on(["app7", "pc", "app7"]), "1", "the whole PC includes any app");
  assert.equal(on(["app7", "app9", "app7"]), "0,1");
  assert.equal(on(["pc", "pc"], "1"), "1", "the one the person turned on");
  assert.equal(on(["app7", "pc", "app9"], "2"), "2");
  assert.equal(on(["app7", "app7", ""], "1"), "1,2");
  assert.equal(on(["pc", ""], "1"), "0,1", "a silent one takes nothing away");
  assert.deepEqual([1, 2, 3, 4, 6].map(n => columns(n, 1280, 720)), [1, 2, 2, 2, 3]);
  assert.equal(columns(3, 400, 900), 1, "phone held upright");
  // Same rule in the app.
  const rust = fs.readFileSync(path.join(ROOT, "src", "viewer.rs"), "utf8");
  assert.match(rust, /with_sound\(&\["app7", "pc", "app7"\]\), \[false, true, false\]/);
});

/** tiles.js on a page with just enough DOM. `tiles()`: each tile's label, and whether it is open. */
function startTiles() {
  const el = () => {
    const kids = [], on = new Set();
    return {
      kids, dataset: {}, style: { setProperty() {} }, hidden: false, textContent: "", contentWindow: { postMessage() {} },
      classList: { add: c => on.add(c), remove: (...c) => c.forEach(x => on.delete(x)), toggle: (c, v) => (v ? on.add(c) : on.delete(c)), contains: c => on.has(c) },
      append(...x) { x.forEach(k => { k.parent = this; kids.push(k); }); }, prepend(k) { k.parent = this; kids.unshift(k); },
      remove() { const p = this.parent?.kids; if (p?.includes(this)) p.splice(p.indexOf(this), 1); },
      getBoundingClientRect: () => ({ width: 1280, height: 720 }),
    };
  };
  const grid = el(), main = el(), left = [], joined = [];
  grid.append(main);
  const win = {}, doc = { createElement: el, documentElement: { toggleAttribute() {} }, addEventListener() {}, hidden: false };
  vm.runInNewContext(fs.readFileSync(path.join(WEB_DIR, "tiles.js"), "utf8"), { window: win, document: doc, location: { origin: "x" }, addEventListener() {}, setTimeout: () => 0, clearTimeout() {} });
  let mainId = "";
  const page = { grid, main, url: s => s.id, ask: async () => ({}), mainId: () => mainId, leave: () => left.push(1), join: () => joined.push(1), sound() {}, over() {} };
  const t = win.instscreenTiles.create(page);
  return {
    left, main, joined,
    heard(...ids) { mainId ||= ids[0]; t.heard({ screens: ids.map(id => ({ id, label: id, sound: "pc" })) }, 1000); },
    // The bar and the card hold the name; a frame is there only while it is open.
    tiles: () => grid.kids.slice(1).map(x => x.kids.at(-1).kids[0].textContent + (x.kids.some(k => k.src) ? "" : " fechada")),
  };
}

test("several screens in one link: a closed screen can still be joined when it is the only one left", () => {
  const p = startTiles();
  p.heard("a", "b");
  p.main.kids[0].kids[2].onclick(); // "Fechar"
  p.heard("a");
  assert.equal(p.main.kids.length, 2, "its card is still there");
  assert.ok(p.main.classList.contains("closed"));
  p.main.kids[1].kids[2].onclick(); // "Entrar"
  assert.equal(p.joined.length, 1);
  assert.equal(p.main.kids.length, 0, "back to a page with a single player");
  assert.ok(!p.main.classList.contains("closed"));
});

test("several screens in one link: whoever watched keeps watching when all of them are replaced", () => {
  const p = startTiles();
  p.heard("a", "b", "c", "d", "e");
  assert.deepEqual(p.tiles(), ["b", "c", "d", "e fechada"], "past four, it asks first");
  p.heard("f", "g", "h");
  assert.deepEqual(p.tiles(), ["f", "g", "h"], "the ones that ended do not count");
  assert.equal(p.left.length, 1);
});

test("every page's scripts load together, as in a real browser", async () => {
  for (const [name, html] of [["index.html", INDEX_HTML], ["transmitir.html", TRANSMITIR_HTML]]) {
    const ctx = vm.createContext({ crypto: webcrypto, TextEncoder, TextDecoder, URL, WebSocket: class {}, location: { href: "https://x/" } });
    ctx.window = ctx;
    // Top-level const/let are shared between classic scripts: a repeated name kills the whole file.
    for (const [, file] of html.matchAll(/<script src="([\w-]+\.js)"><\/script>/g)) {
      assert.doesNotThrow(() => vm.runInContext(fs.readFileSync(path.join(WEB_DIR, file), "utf8"), ctx, { filename: file }), name + ": " + file);
    }
    assert.equal(typeof ctx.instscreenE2ee.protectVideo, "function", name);
    assert.equal(typeof ctx.instscreenSfu.sfuPlan, "function", name);
  }
  // &n=Nome connects while the script is still running: its state must already exist.
  const viewer = INDEX_HTML.slice(INDEX_HTML.indexOf('src="sfu.js"'));
  assert.ok(viewer.indexOf('waitMsg = ""') < viewer.indexOf('connect($("name").value)'));
});

// Elements by id, made on demand, with just enough of the DOM for a handler to run.
function fakePage(more = {}) {
  const els = {};
  const $ = (id) => els[id] ??= {
    hidden: false, value: "", textContent: "",
    classList: { set: new Set(), add(c) { this.set.add(c); }, remove(c) { this.set.delete(c); } },
  };
  return { $, els, ctx: vm.createContext({ $, ...more }) };
}

test("viewer page: watching takes one click, with or without a name", () => {
  const from = INDEX_HTML.indexOf('$("joinForm").onsubmit'), code = INDEX_HTML.slice(from, INDEX_HTML.indexOf('$("retryBtn")', from));
  const saved = [], joined = [];
  const { $, ctx } = fakePage({ localStorage: { setItem: (_, v) => saved.push(v) }, connect: (n) => joined.push(n), setSound() {} });
  vm.runInContext(code, ctx);
  for (const name of ["", "  Bia "]) { $("name").value = name; $("joinForm").onsubmit({ preventDefault() {} }); }
  assert.deepEqual(joined, ["Amigo", "Bia"]);
  assert.deepEqual(saved, ["", "Bia"], "the stand-in name is not remembered as theirs");
  assert.equal(/<input id="name"[^>]*required/.test(INDEX_HTML), false);
});

test("viewer page: technical numbers show only when asked for", () => {
  assert.match(INDEX_HTML, /<div class="overlay" id="overlay"[^>]* hidden>/);
  assert.match(INDEX_HTML, /id="statsBtn" aria-pressed="false"/);
  assert.match(INDEX_HTML, /id="copyBtn"[^>]* hidden>/);
});

test("viewer page: full screen works on an iPhone too", () => {
  const src = extractFunction(INDEX_HTML, "toggleFullscreen"), calls = [];
  const run = (doc, stage, video) => vm.runInNewContext(src + "; toggleFullscreen()", { document: doc, $: (id) => id === "stage" ? stage : video });
  run({}, { requestFullscreen: async () => calls.push("stage") }, {});
  run({}, {}, { webkitEnterFullscreen: () => calls.push("video") });
  run({ fullscreenElement: {}, exitFullscreen: () => calls.push("exit") }, {}, {});
  assert.doesNotThrow(() => run({}, {}, {}));
  assert.deepEqual(calls, ["stage", "video", "exit"]);
});

test("viewer page: the first touch brings the hidden controls back without pressing one", () => {
  const timers = [];
  const { $, ctx } = fakePage({ idle: null, clearTimeout() {}, setTimeout: (f) => timers.push(f) });
  const stage = $("stage"), from = INDEX_HTML.indexOf('$("stage").onpointermove');
  const has = (c) => stage.classList.set.has(c);
  stage.classList.contains = has;
  vm.runInContext(extractFunction(INDEX_HTML, "wake") + INDEX_HTML.slice(from, INDEX_HTML.indexOf("\n}\n</script>", from)), ctx);
  const hide = () => { ctx.wake(); timers.pop()(); assert.ok(has("idle")); };
  // While "waking" the bar takes no touch: not a click, and not a drag of the volume either.
  assert.match(INDEX_HTML, /^\.stage\.waking \.bar\{pointer-events:none\}$/m);
  assert.match(INDEX_HTML, /^\.stage\.idle \.bar:not\(:has\(:focus-visible\)\)\{opacity:0;pointer-events:none\}$/m);
  for (const end of ["onpointerup", "onpointercancel"]) {
    hide();
    stage.onpointerdown({ pointerType: "touch" });
    assert.deepEqual([has("idle"), has("waking")], [false, true]);
    stage[end]();
    assert.ok(has("waking"), "the click comes after the finger is up");
    timers.pop()();
    assert.equal(has("waking"), false);
  }
  stage.onpointerdown({ pointerType: "touch" });
  assert.equal(has("waking"), false, "the second touch counts");
  hide();
  stage.onpointerdown({ pointerType: "mouse" });
  assert.equal(has("waking"), false);
});

test("broadcaster page: the link is copied by itself, and it says so only when it was", async () => {
  const src = TRANSMITIR_HTML.match(/^const COPY_HINT = .*$/m)[0]
    + extractFunction(TRANSMITIR_HTML, "showCopied") + TRANSMITIR_HTML.match(/^async function goLive[\s\S]*?^\}/m)[0];
  for (const works of [true, false]) {
    const copied = [];
    const { $, ctx } = fakePage({ active: null, renderLive() {}, copyText: async (t) => { copied.push(t); return works; } });
    vm.runInContext(src, ctx);
    await ctx.goLive({ link: "https://x/#s=a" });
    assert.deepEqual(copied, ["https://x/#s=a"]);
    assert.equal(/copiado/i.test($("linkHint").textContent), works);
  }
});

test("SFrame media key label matches Rust and the published SHA-256 vector", () => {
  const rust = fs.readFileSync(path.join(ROOT, "src/media/e2ee.rs"), "utf8");
  const js = fs.readFileSync(path.join(WEB_DIR, "e2ee.js"), "utf8");
  assert.match(rust, /format!\("instscreen-sframe-v1:\{token\}"\)/);
  assert.match(js, /"instscreen-sframe-v1:" \+ token/);
  assert.equal(
    createHash("sha256").update("instscreen-sframe-v1:tok").digest("hex"),
    "325ec67c70eb4d92f0a8f4ceb7ef4aa21babae2a37b2ad380873aa8900e3657c",
  );
});

test("viewer fragment prefers #k= over legacy #t=", () => {
  assert.match(INDEX_HTML, /const TOKEN = P\.get\("k"\) \|\| P\.get\("t"\)/);
  const token = (hash) => vm.runInNewContext('P.get("k") || P.get("t")', { P: new URLSearchParams(hash) });
  assert.equal(token("s=room&k=novo&t=velho"), "novo");
  assert.equal(token("s=room&t=velho"), "velho");
  assert.equal(token("s=room&k=novo"), "novo");
});

test("viewer P2P offer receives both audio and video and attachRemoteTrack keeps the track", () => {
  const connectSrc = extractFunction(INDEX_HTML, "connect");
  assert.match(connectSrc, /addTransceiver\("video", \{ direction: "recvonly" \}\)/);
  assert.match(connectSrc, /addTransceiver\("audio", \{ direction: "recvonly" \}\)/);
  const tuneSrc = extractFunction(INDEX_HTML, "tuneReceiverLatency");
  const attachSrc = extractFunction(INDEX_HTML, "attachRemoteTrack");
  assert.match(attachSrc, /ms\.addTrack\(e\.track\)/);
  const added = [];
  const track = { kind: "audio", id: "a1" };
  const ctx = vm.createContext({
    ms: { addTrack(t) { added.push(t); } },
    e: { track, receiver: { track, jitterBufferTarget: 200 } },
    worker: null,
    window: { instscreenE2ee: { attachReceiverE2ee() { throw new Error("P2P has no worker"); } } },
    viaRelay: false,
    resendWait: 0,
  });
  vm.runInContext(`${tuneSrc}\n${attachSrc}\nattachRemoteTrack(ms, e, null);`, ctx);
  assert.equal(added[0], track);
  assert.equal(ctx.e.receiver.jitterBufferTarget, 40, "audio P2P jitter buffer");
});

test("broadcaster page: closing the tab asks first, and staying keeps the stream", () => {
  const handlers = {}, from = TRANSMITIR_HTML.indexOf("function askBeforeLeaving"), to = TRANSMITIR_HTML.indexOf("if (!window.isSecureContext)", from);
  let stopped = 0, asked = 0;
  const { ctx } = fakePage({ active: null, nativePoll: null, renderLive() {}, window: { addEventListener: (k, f) => (handlers[k] ??= []).push(f) } });
  vm.runInContext(TRANSMITIR_HTML.match(/^async function stopActive[\s\S]*?^\}/m)[0] + TRANSMITIR_HTML.slice(from, to), ctx);
  const fire = (k) => handlers[k].forEach((f) => f({ preventDefault: () => asked++ }));
  fire("beforeunload");
  assert.equal(asked, 0, "nothing to lose: no question");
  ctx.active = { mode: "browser", shares: [1, 2].map(() => ({ stop: () => stopped++ })) };
  fire("beforeunload");
  assert.deepEqual([asked, stopped], [1, 0]);
  fire("pagehide");
  assert.equal(stopped, 2, "every screen");
});
