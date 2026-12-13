// Property-based regression tests for every bug fixed in web/relay.js, web/index.html,
// and web/servidor.html. Loads and executes the REAL production files directly via node:vm
// (zero npm dependencies; runs with `node --test tests/web_prop.test.mjs`).

import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { webcrypto, createHash } from "node:crypto";
import { fileURLToPath } from "node:url";

const WEB_DIR = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "web");
const RELAY_SRC = fs.readFileSync(path.join(WEB_DIR, "relay.js"), "utf8");
const INDEX_HTML = fs.readFileSync(path.join(WEB_DIR, "index.html"), "utf8");
const SERVIDOR_HTML = fs.readFileSync(path.join(WEB_DIR, "servidor.html"), "utf8");
const TRANSMITIR_HTML = fs.readFileSync(path.join(WEB_DIR, "transmitir.html"), "utf8");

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
  const instrumented = `${RELAY_SRC}\n;window.__test = { BROKERS, mPkt, mConnect, mSub, mPub, mNext, mqttOpen, relayKey, topicTagV2, seal, unseal };`;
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
    ]);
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
    }, ["wss://mock.broker/mqtt"]);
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
// 6. web/servidor.html: safeHttp XSS allowlist, txt() DOM linkification, no empty bubbles (66995b6, eea432d, 73fa3d2)
// =============================================================================
test("prop(66995b6, eea432d, 73fa3d2): web/servidor.html safeHttp, txt() XSS safety, and no empty bubbles", () => {
  const safeHttpSrc = extractFunction(SERVIDOR_HTML, "safeHttp");
  const elSrc = extractFunction(SERVIDOR_HTML, "el");
  const txtSrc = extractFunction(SERVIDOR_HTML, "txt");

  // Lightweight DOM mock so we run the REAL `txt()` and `el()` functions directly.
  function makeNode(tag) {
    return {
      tag,
      className: "",
      children: [],
      _text: "",
      set textContent(v) { this._text = String(v); },
      get textContent() {
        return this._text + this.children.map(c => (typeof c === "string" ? c : c.textContent)).join("");
      },
      append(...items) {
        for (const it of items) this.children.push(it);
      },
    };
  }
  const ctx = vm.createContext({
    document: { createElement: tag => makeNode(tag) },
  });
  vm.runInContext(`${elSrc}\n${safeHttpSrc}\n${txtSrc}`, ctx);

  const rng = makeRng(606n);
  const ALPHA = "abcdefghijklmnopqrstuvwxyz0123456789/_-";

  // safeHttp rejects all dangerous schemes, whitespace, quotes, angle brackets, non-strings.
  for (const bad of [
    null, undefined, 123, {}, "", "javascript:alert(1)", "JAVASCRIPT:alert(1)",
    "data:text/html,<script>", "file:///C:/Windows/win.ini", "vbscript:msgbox(1)",
    "https://example.com/a b", "https://example.com/<script>", 'https://example.com/"x',
    "ftp://example.com/f",
  ]) {
    assert.equal(ctx.safeHttp(bad), false, `safeHttp must reject ${String(bad)}`);
  }
  for (let i = 0; i < 100; i++) {
    const scheme = rng.bool() ? "https://" : "http://";
    const url = scheme + rng.str(ALPHA, 3, 25);
    assert.equal(ctx.safeHttp(url), true);
  }

  // txt() lossless DOM partition, strict http(s) <a> allowlist, rel=noopener noreferrer, no HTML parsing!
  const evilTokens = [
    "<script>alert(1)</script>",
    "javascript:alert(1)",
    "file:///C:/Windows/win.ini",
    "ms-settings:display",
    "https://",
    "http://",
  ];
  for (let i = 0; i < 150; i++) {
    const goodUrl = `https://example.com/${rng.str(ALPHA, 1, 15)}`;
    const punct = rng.pick(["", ".", ",", ")", "!", "?!", "'];"]);
    const input = `${rng.str(ALPHA + " ", 0, 20)} ${rng.pick(evilTokens)} ${goodUrl}${punct} end`;
    const root = ctx.txt("t", input);
    // Exact lossless text reconstruction.
    assert.equal(root.textContent, input);
    // Every child element must ONLY be a safe <a> with http(s) href and noopener noreferrer!
    for (const ch of root.children) {
      if (typeof ch === "string") continue;
      assert.equal(ch.tag, "a");
      assert.ok(/^https?:\/\//.test(ch.href));
      assert.equal(ch.target, "_blank");
      assert.equal(ch.rel, "noopener noreferrer");
      assert.ok(!/[.,;:!?)\]']$/.test(ch.href));
    }
  }

  // Verify drawMsgs in web/servidor.html explicitly filters out empty lines (eea432d).
  assert.ok(
    SERVIDOR_HTML.includes("l.ch === sel && (l.text || l.file || l.embed)"),
    "drawMsgs must filter out lines with empty text, no file, and no embed",
  );
});

// =============================================================================
// 7. web/servidor.html: renderLiveBars() reuses <video>/buttons and releases srcObject on stop
// =============================================================================
test("prop: web/servidor.html renderLiveBars reuses <video> and Stop button across stats ticks and detaches srcObject on removal", () => {
  const elSrc = extractFunction(SERVIDOR_HTML, "el");
  const liveBarTagSrc = extractFunction(SERVIDOR_HTML, "liveBarTag");
  const liveBarStatSrc = extractFunction(SERVIDOR_HTML, "liveBarStat");
  const renderLiveBarsSrc = extractFunction(SERVIDOR_HTML, "renderLiveBars");

  let videoCreated = 0;
  let stopClicks = [];
  function makeNode(tag) {
    const node = {
      tag,
      className: "",
      style: {},
      children: [],
      parent: null,
      _text: "",
      srcObject: null,
      paused: false,
      pause() { this.paused = true; },
      set textContent(v) { this._text = String(v); },
      get textContent() {
        return this._text + this.children.map(c => (typeof c === "string" ? c : c.textContent)).join("");
      },
      append(...items) {
        for (const it of items) {
          if (it && typeof it === "object") it.parent = this;
          this.children.push(it);
        }
      },
      remove() {
        if (!this.parent) return;
        const idx = this.parent.children.indexOf(this);
        if (idx >= 0) this.parent.children.splice(idx, 1);
        this.parent = null;
      },
    };
    if (tag === "video") videoCreated++;
    return node;
  }

  const host = makeNode("div");
  const streamA = { id: "cam-stream-A" };
  const streamB = { id: "scr-stream-B" };
  const ctx = vm.createContext({
    Map,
    Set,
    document: { createElement: tag => makeNode(tag) },
    $: id => (id === "liveBars" ? host : null),
    navigator: { clipboard: { writeText: async () => {} } },
    setTimeout,
    openShareModal() {},
    stopOneShare(id, remote) { stopClicks.push({ id, remote }); },
    myShares: [],
    liveBarEls: new Map(),
  });
  vm.runInContext(`${elSrc}\n${liveBarTagSrc}\n${liveBarStatSrc}\n${renderLiveBarsSrc}`, ctx);

  // Start sharing camera and simulate 150 consecutive 2-second stats ticks (5 minutes).
  const camShare = {
    id: "room-cam",
    mode: "browser",
    kind: "camera",
    label: "USB Camera",
    link: "https://instscreen.com.br/#s=room-cam&t=abc",
    viewers: 1,
    codec: "H264",
    encoderImpl: "OpenH264",
    hwStatus: "sw",
    fps: 30,
    kbps: 1800,
    ctrl: { stream: streamA },
  };
  ctx.myShares.push(camShare);
  ctx.renderLiveBars();

  assert.equal(videoCreated, 1, "must create exactly one <video> for the share");
  assert.equal(host.children.length, 1);
  const firstBar = host.children[0];
  const firstVideo = firstBar.children.find(c => c.tag === "video");
  const firstStopBtn = firstBar.children.find(c => c.tag === "button" && c.textContent === "Parar");
  assert.ok(firstVideo && firstStopBtn);
  assert.equal(firstVideo.srcObject, streamA);

  for (let tick = 0; tick < 150; tick++) {
    camShare.fps = 25 + (tick % 10);
    camShare.kbps = 1200 + tick * 5;
    camShare.hwStatus = tick % 2 === 0 ? "hw" : "sw";
    ctx.renderLiveBars();
  }

  assert.equal(videoCreated, 1, "stats updates must NEVER create additional <video> elements");
  assert.equal(host.children.length, 1);
  assert.equal(host.children[0], firstBar, "livebar DOM node must stay stable across stats ticks");
  assert.equal(host.children[0].children.find(c => c.tag === "button" && c.textContent === "Parar"), firstStopBtn);

  // Clicking the retained Stop button routes to stopOneShare with the share id.
  firstStopBtn.onclick();
  assert.deepEqual(stopClicks, [{ id: "room-cam", remote: true }]);

  // Add a second concurrent share and remove the first: first <video> must be paused & detached.
  ctx.myShares.push({
    id: "room-scr",
    mode: "browser",
    kind: "screen",
    label: "Monitor 1",
    link: "https://instscreen.com.br/#s=room-scr&t=xyz",
    viewers: 0,
    codec: "H264",
    hwStatus: "unknown",
    fps: 0,
    kbps: 0,
    ctrl: { stream: streamB },
  });
  ctx.renderLiveBars();
  assert.equal(videoCreated, 2);
  assert.equal(host.children.length, 2);

  ctx.myShares.shift();
  ctx.renderLiveBars();
  assert.equal(firstVideo.paused, true, "removed <video> must be paused");
  assert.equal(firstVideo.srcObject, null, "removed <video> must clear srcObject to release camera consumer");
  assert.equal(host.children.length, 1);
  assert.equal(ctx.liveBarEls.size, 1);

  // Verify connecting screen has a cancel button and leaveVc updates UI optimistically.
  assert.ok(SERVIDOR_HTML.includes('id="cancelConnBtn"'), "#connecting must expose a cancel/stop button");
  assert.ok(SERVIDOR_HTML.includes("curPc.onconnectionstatechange ="), "server pc must monitor ICE failures");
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
  assert.match(INDEX_HTML, /p.get\("t"\) \|\| p.get\("s"\)/);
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
  assert.equal(INDEX_HTML.includes("Nada passa por servidor"), false);
  assert.equal(/nada passa por servidor/i.test(landingHtml), false);
  assert.equal(/não usa servidor intermediário/i.test(landingHtml), false);
  assert.match(INDEX_HTML, /O vídeo não passa por servidor/);
  assert.match(landingHtml, /Quem tem o link assiste/);
  assert.match(landingHtml, /Trata como senha/);
  assert.match(landingHtml, /O vídeo vai direto do teu PC pra quem assiste, cifrado/);
  assert.match(landingHtml, /ele vê só IP e horário/);
  const landingCss = fs.readFileSync(path.join(WEB_DIR, "landing.css"), "utf8");
  assert.match(landingCss, /--lp-font:/);
});

