"use strict";
// Internet signaling: encrypted SDP through the own Worker (Durable Object) plus MQTT-over-WebSocket
// brokers as fallback (must match src/relay.rs). Only offer/answer travels here.
// LAN media is P2P (DTLS-SRTP). Internet media uses the Cloudflare Realtime SFU with SFrame
// from the first viewer when the SFU is up; P2P is the fallback if setup fails.
const BROKERS = ["wss://broker.emqx.io:8084/mqtt", "wss://broker.hivemq.com:8884/mqtt", "wss://test.mosquitto.org:8081/mqtt"];
const SIGNAL_URL = "wss://sinal.instscreen.com.br";
const te = new TextEncoder(), td = new TextDecoder();
const cat = (a, b) => { const o = new Uint8Array(a.length + b.length); o.set(a); o.set(b, a.length); return o; };
function mStr(s) { const b = te.encode(s); return cat(new Uint8Array([b.length >> 8, b.length & 255]), b); }
function mPkt(h, body) {
  const len = []; let n = body.length;
  do { let d = n % 128; n = Math.floor(n / 128); if (n > 0) d |= 128; len.push(d); } while (n > 0);
  return cat(new Uint8Array([h, ...len]), body);
}
const mConnect = id => mPkt(0x10, cat(cat(mStr("MQTT"), new Uint8Array([4, 2, 0, 30])), mStr(id)));
const mSub = (pid, t) => mPkt(0x82, cat(cat(new Uint8Array([pid >> 8, pid & 255]), mStr(t)), new Uint8Array([0])));
const mPub = (t, p) => mPkt(0x30, cat(mStr(t), p));
function mNext(st) {
  const b = st.buf; if (b.length < 2) return null;
  let len = 0, mul = 1, i = 1, c;
  do {
    if (i > 4) { st.buf = new Uint8Array(0); return null; }
    if (i >= b.length) return null;
    c = b[i++]; len += (c & 127) * mul; mul *= 128;
  } while (c & 128);
  if (b.length < i + len) return null;
  const p = { type: b[0] >> 4, flags: b[0] & 15, body: b.slice(i, i + len) };
  st.buf = b.slice(i + len); return p;
}
function mqttOpen(url, topics) {
  return new Promise((resolve, reject) => {
    let settled = false, subIdx = 0;
    const topicList = Array.isArray(topics) ? topics : [topics];
    const ok = v => { if (!settled) { settled = true; clearTimeout(t); resolve(v); } };
    const err = e => { if (!settled) { settled = true; clearTimeout(t); try { ws.close(); } catch {} reject(e); } };
    const ws = new WebSocket(url, "mqtt"); ws.binaryType = "arraybuffer";
    const st = { buf: new Uint8Array(0), ws, onpub: null };
    const t = setTimeout(() => err(new Error("timeout " + url)), 7000);
    ws.onopen = () => ws.send(mConnect("isv-" + Math.random().toString(36).slice(2, 12)));
    ws.onerror = () => err(new Error("ws " + url));
    ws.onclose = () => err(new Error("closed " + url));
    ws.onmessage = e => {
      st.buf = cat(st.buf, new Uint8Array(e.data)); let p;
      while ((p = mNext(st))) {
        if (p.type === 2) {
          if (p.body.length < 2 || p.body[1] !== 0) return err(new Error("connack " + (p.body[1] ?? "?")));
          ws.send(mSub(subIdx + 1, topicList[subIdx]));
        } else if (p.type === 9) {
          if (settled) continue;
          if (p.body.length >= 3 && p.body[2] === 0x80) return err(new Error("suback refused"));
          if (++subIdx < topicList.length) ws.send(mSub(subIdx + 1, topicList[subIdx]));
          else ok(st);
        } else if (p.type === 3 && st.onpub) {
          if (p.body.length < 2) continue;
          const tl = (p.body[0] << 8) | p.body[1];
          const topic = td.decode(p.body.slice(2, 2 + tl));
          let o = 2 + tl; if ((p.flags >> 1) & 3) o += 2;
          if (o <= p.body.length) st.onpub(topic, p.body.slice(o));
        }
      }
    };
  });
}
async function relayKey(token) {
  const h = await crypto.subtle.digest("SHA-256", te.encode("instscreen-v1:" + token));
  return crypto.subtle.importKey("raw", h, "AES-GCM", false, ["encrypt", "decrypt"]);
}
async function topicTagV2(token, day) {
  const h = new Uint8Array(await crypto.subtle.digest("SHA-256", te.encode(`instscreen-v2-topic:${token}:${day}`)));
  return Array.from(h.slice(0, 8), b => b.toString(16).padStart(2, "0")).join("");
}
async function seal(key, plain, aad) {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const alg = aad ? { name: "AES-GCM", iv, additionalData: te.encode(aad) } : { name: "AES-GCM", iv };
  return cat(iv, new Uint8Array(await crypto.subtle.encrypt(alg, key, plain)));
}
async function unseal(key, data, aad) {
  if (!data || data.length < 28) return null;
  const alg = aad ? { name: "AES-GCM", iv: data.slice(0, 12), additionalData: te.encode(aad) } : { name: "AES-GCM", iv: data.slice(0, 12) };
  try { return new Uint8Array(await crypto.subtle.decrypt(alg, key, data.slice(12))); }
  catch { return null; }
}
function hexEncode(u8) {
  let s = "";
  for (let i = 0; i < u8.length; i++) s += u8[i].toString(16).padStart(2, "0");
  return s;
}
function hexDecode(s) {
  if (!s || s.length < 2 || s.length % 2) return null;
  const out = new Uint8Array(s.length / 2);
  for (let i = 0; i < out.length; i++) {
    const n = parseInt(s.slice(i * 2, i * 2 + 2), 16);
    if (Number.isNaN(n)) return null;
    out[i] = n;
  }
  return out;
}
function aadHostV3(room) { return `instscreen/v3/${room}/h`; }
function aadViewerV3(room, vid) { return `instscreen/v3/${room}/v/${vid}`; }
async function hmacSha256Hex(secret, message) {
  const k = await crypto.subtle.importKey("raw", te.encode(String(secret)), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  return hexEncode(new Uint8Array(await crypto.subtle.sign("HMAC", k, te.encode(String(message)))));
}
function hostAuthToken(room, token) {
  return hmacSha256Hex(token, `instscreen/v3/host-auth/${room}`);
}
function sfuAuthToken(room, token) {
  return hmacSha256Hex(token, `instscreen/v3/sfu-auth/${room}`);
}
/** `&sfu=`: hash of the relay credential, so the Worker binds it before anyone has the link. */
async function signalHostWsUrl(base, room, hostSecret) {
  const sfu = hexEncode(new Uint8Array(await crypto.subtle.digest("SHA-256", te.encode(await sfuAuthToken(room, hostSecret)))));
  return signalWsUrl(base, room, "host", null, await hostAuthToken(room, hostSecret)) + "&sfu=" + sfu;
}
function signalWsUrl(base, room, role, vid, auth) {
  const b = String(base || SIGNAL_URL).replace(/\/+$/, "");
  let q = `role=${role}`;
  if (vid) q += `&vid=${vid}`;
  if (auth) q += `&auth=${encodeURIComponent(auth)}`;
  return `${b}/r/${room}?${q}`;
}
function isSignalUrl(u) {
  if (typeof u !== "string") return false;
  const s = u.trim();
  if (/^wss:\/\/\S+$/.test(s)) return true;
  return /^ws:\/\/(127\.0\.0\.1|localhost|\[::1\])(:\d+)?(\/.*)?$/i.test(s);
}
function resolveSignalUrl(signalUrl) {
  if (signalUrl === undefined || signalUrl === null) return SIGNAL_URL;
  const u = String(signalUrl).trim();
  return isSignalUrl(u) ? u : "";
}

function workerOpen(url) {
  return new Promise((resolve, reject) => {
    let settled = false;
    const ws = new WebSocket(url);
    const t = setTimeout(() => { if (!settled) { settled = true; try { ws.close(); } catch {} reject(new Error("timeout " + url)); } }, 7000);
    ws.onopen = () => { if (!settled) { settled = true; clearTimeout(t); resolve(ws); } };
    ws.onerror = () => { if (!settled) { settled = true; clearTimeout(t); try { ws.close(); } catch {} reject(new Error("ws " + url)); } };
  });
}

async function workerRequest(signalUrl, room, token, vid, ts, body, timeoutMs, cancel) {
  if (cancel && cancel.stopped) throw new Error("cancelado");
  const key = await relayKey(token);
  const ws = await workerOpen(signalWsUrl(signalUrl, room, "viewer", vid));
  try {
    if (cancel && cancel.stopped) throw new Error("cancelado");
    const env = te.encode(JSON.stringify({ v: vid, ts, body }));
    const sealed = await seal(key, env, aadHostV3(room));
    ws.send(JSON.stringify({ v: vid, p: hexEncode(sealed) }));
    return await new Promise((resolve, reject) => {
      const t = setTimeout(() => reject(new Error("sem resposta de quem transmite")), timeoutMs);
      if (cancel) cancel.abortWorker = () => { clearTimeout(t); try { ws.close(); } catch {} reject(new Error("cancelado")); };
      ws.onmessage = async ev => {
        if (cancel && cancel.stopped) return;
        const text = typeof ev.data === "string" ? ev.data : td.decode(ev.data);
        if (text === "ping" || text === "pong") return;
        let obj;
        try { obj = JSON.parse(text); } catch { return; }
        if (obj && obj.error) { clearTimeout(t); reject(new Error(obj.error)); return; }
        if (!obj || typeof obj.p !== "string") return;
        const raw = hexDecode(obj.p);
        const plain = raw && await unseal(key, raw, aadViewerV3(room, vid));
        if (!plain) return;
        try {
          const parsed = JSON.parse(td.decode(plain));
          if (parsed && parsed.res !== undefined) { clearTimeout(t); resolve(parsed.res); }
        } catch {}
      };
      ws.onclose = () => { clearTimeout(t); reject(new Error("sinalização fechou")); };
      ws.onerror = () => { clearTimeout(t); reject(new Error("sinalização")); };
    });
  } finally {
    try { ws.close(); } catch {}
  }
}

// Asks something small over and over (what screens there are): only our own server, not the public ones.
window.relayAsk = (room, token, body, signalUrl) => {
  const own = resolveSignalUrl(signalUrl);
  if (!isSignalUrl(own)) return Promise.reject(new Error("sem servidor de sinalização"));
  const vid = Array.from(crypto.getRandomValues(new Uint8Array(6)), b => b.toString(16).padStart(2, "0")).join("");
  return workerRequest(own, room, token, vid, Math.floor(Date.now() / 1000), body, 8000);
};

window.relaySignal = async (room, token, body, customBrokers, signalUrl) => {
  if (!crypto.subtle) throw new Error("Abra esta página por um endereço que comece com https://.");
  const extra = (customBrokers || []).filter(u => typeof u === "string" && /^wss:\/\/\S+$/.test(u));
  const list = extra.length ? extra : BROKERS;
  const own = resolveSignalUrl(signalUrl);
  const key = await relayKey(token);
  const vid = Array.from(crypto.getRandomValues(new Uint8Array(6)), b => b.toString(16).padStart(2, "0")).join("");
  const ts = Math.floor(Date.now() / 1000);
  const day = Math.floor(ts / 86400);
  const tag = await topicTagV2(token, day);
  const tH2 = `instscreen/v2/${tag}/h`, tV2 = `instscreen/v2/${tag}/v/${vid}`;
  const tH1 = `instscreen/v1/${room}/h`, tV1 = `instscreen/v1/${room}/v/${vid}`;
  const raw = te.encode(JSON.stringify({ v: vid, ts, body }));
  const sealedV2 = await seal(key, raw, tH2);
  const sealedV1 = await seal(key, raw, null);
  return new Promise((resolve, reject) => {
    let done = false, fails = 0, workerFailed = !isSignalUrl(own); const conns = [];
    const cancel = { stopped: false };
    const finish = (v, err) => {
      if (done) return; done = true; cancel.stopped = true; clearTimeout(timer); clearTimeout(fbTimer);
      if (cancel.abortWorker) cancel.abortWorker();
      conns.forEach(c => { try { c.ws.close(); } catch {} });
      err ? reject(err) : resolve(v);
    };
    const allDown = () => fails === list.length && workerFailed;
    const timer = setTimeout(() => finish(null, new Error("sem resposta de quem transmite")), 20000);
    // Fallback to legacy v1 only if no v2 host answered within 4 s.
    const fbTimer = setTimeout(() => {
      if (done) return;
      for (const c of conns) { try { c.ws.send(mPub(tH1, sealedV1)); } catch {} }
    }, 4000);
    if (!workerFailed) {
      workerRequest(own, room, token, vid, ts, body, 20000, cancel)
        .then(res => finish(res))
        .catch(() => { workerFailed = true; if (!done && allDown()) finish(null, new Error("nenhum servidor de sinalização respondeu")); });
    }
    for (const url of list) {
      mqttOpen(url, [tV2, tV1]).then(c => {
        conns.push(c);
        if (done) { c.ws.close(); return; }
        c.onpub = async (topic, p) => {
          const aad = topic === tV2 ? tV2 : (topic === tV1 ? null : undefined);
          if (aad === undefined) return;
          const plain = await unseal(key, p, aad);
          if (!plain) return;
          try {
            const parsed = JSON.parse(td.decode(plain));
            // Ignore reflected request envelopes (host responses always carry `res`).
            if (parsed && parsed.res !== undefined) finish(parsed.res);
          } catch {}
        };
        c.ws.send(mPub(tH2, sealedV2));
      }).catch(() => { if (++fails === list.length && workerFailed) finish(null, new Error("nenhum servidor de sinalização respondeu")); });
    }
  });
};

// Host-side signaling (mirrors src/relay.rs): subscribes to all brokers, deduplicates viewer offers,
// and replies with encrypted SDP answers so both web/index.html and the native Windows app can watch.
window.relayRandomId = n => {
  const A = "abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
  return Array.from(crypto.getRandomValues(new Uint8Array(n)), b => A[b % A.length]).join("");
};

// `hostSecret` never goes in the link: with the link alone nobody can take the room over.
window.relayHost = async (room, token, onOffer, customBrokers, signalUrl, hostSecret) => {
  if (!crypto.subtle) throw new Error("Abra esta página por um endereço que comece com https://.");
  const extra = (customBrokers || []).filter(u => typeof u === "string" && /^wss:\/\/\S+$/.test(u));
  const list = extra.length ? extra : BROKERS;
  const own = resolveSignalUrl(signalUrl);
  const key = await relayKey(token);
  const tH1 = `instscreen/v1/${room}/h`;
  const utcDay = () => Math.floor(Date.now() / 1000 / 86400);
  const seen = [];
  const state = { stopped: false, conns: new Map(), timers: [], errs: new Map() };

  const startBroker = url => {
    let backoff = 1000;
    const loop = async () => {
      while (!state.stopped) {
        let c = null, ping = null;
        try {
          let subDay = utcDay(), subPid = 4;
          const tagToday = await topicTagV2(token, subDay);
          const tagPrev = await topicTagV2(token, Math.max(0, subDay - 1));
          const topics = [`instscreen/v2/${tagToday}/h`, `instscreen/v2/${tagPrev}/h`, tH1];
          c = await mqttOpen(url, topics);
          if (state.stopped) { try { c.ws.close(); } catch {} return; }
          const openedAt = Date.now();
          state.conns.set(url, c);
          ping = setInterval(async () => {
            if (c.ws.readyState !== 1) return;
            const curDay = utcDay();
            if (curDay !== subDay) {
              subDay = curDay;
              const tag = await topicTagV2(token, subDay);
              if (c.ws.readyState === 1) try { c.ws.send(mSub(subPid++, `instscreen/v2/${tag}/h`)); } catch {}
            }
            if (c.ws.readyState === 1) try { c.ws.send(new Uint8Array([0xC0, 0x00])); } catch {}
          }, 20000);
          c.onpub = async (pubTopic, payload) => {
            if (state.stopped) return;
            const isV2 = pubTopic.startsWith("instscreen/v2/");
            const plain = await unseal(key, payload, isV2 ? pubTopic : null);
            if (!plain) return;
            let env;
            try { env = JSON.parse(td.decode(plain)); } catch { return; }
            const now = Math.floor(Date.now() / 1000);
            if (!env || typeof env.v !== "string" || !/^[A-Za-z0-9]{1,32}$/.test(env.v)) return;
            if (typeof env.ts !== "number" || Math.abs(now - env.ts) > 120) return;
            const dedupe = `${env.v}:${env.ts}`;
            if (seen.includes(dedupe)) return;
            seen.push(dedupe);
            if (seen.length > 256) seen.shift();
            let res;
            try {
              res = await onOffer(env.body || {});
            } catch (e) {
              res = { error: (e && e.message) || "Não deu para entrar. Tente de novo." };
            }
            if (state.stopped) return;
            const reply = { ts: Math.floor(Date.now() / 1000), status: res && res.error ? 409 : 200, res };
            const tV = isV2
              ? `${pubTopic.replace(/\/h$/, "")}/v/${env.v}`
              : `instscreen/v1/${room}/v/${env.v}`;
            const sealed = await seal(key, te.encode(JSON.stringify(reply)), isV2 ? tV : null);
            for (const [k, conn] of state.conns.entries()) {
              if (k === "worker") continue;
              if (conn.ws.readyState === 1) {
                try { conn.ws.send(mPub(tV, sealed)); } catch {}
              }
            }
          };
          await new Promise(resolve => {
            c.ws.addEventListener("close", resolve, { once: true });
            c.ws.addEventListener("error", resolve, { once: true });
          });
          if (Date.now() - openedAt > 15000) backoff = 1000;
        } catch (e) { state.errs.set(url, (e && e.message) || "erro"); }
        if (ping) clearInterval(ping);
        state.conns.delete(url);
        if (c) try { c.ws.close(); } catch {}
        if (state.stopped) return;
        await new Promise(r => {
          const t = setTimeout(r, backoff);
          state.timers.push(t);
        });
        backoff = Math.min(backoff * 2, 30000);
      }
    };
    loop();
  };

  const startWorker = () => {
    if (!isSignalUrl(own)) return;
    let backoff = 1000;
    const loop = async () => {
      while (!state.stopped) {
        let ws = null, ping = null;
        try {
          ws = await workerOpen(await signalHostWsUrl(own, room, hostSecret || token));
          if (state.stopped) { try { ws.close(); } catch {} return; }
          const openedAt = Date.now();
          state.conns.set("worker", { ws });
          // No answer since the last ping: the connection is dead even if the browser has not
          // noticed (sleep, network change), and nobody new could get in.
          let alive = true, giveUp;
          const dead = new Promise(resolve => { giveUp = resolve; });
          ping = setInterval(() => {
            if (!alive) return giveUp();
            alive = false;
            if (ws.readyState === 1) try { ws.send("ping"); } catch {}
          }, 20000);
          ws.onmessage = async ev => {
            alive = true;
            if (state.stopped) return;
            const text = typeof ev.data === "string" ? ev.data : td.decode(ev.data);
            if (text === "ping" || text === "pong") return;
            let obj;
            try { obj = JSON.parse(text); } catch { return; }
            if (!obj || typeof obj.p !== "string" || typeof obj.v !== "string") return;
            const raw = hexDecode(obj.p);
            const plain = raw && await unseal(key, raw, aadHostV3(room));
            if (!plain) return;
            let env;
            try { env = JSON.parse(td.decode(plain)); } catch { return; }
            const now = Math.floor(Date.now() / 1000);
            if (!env || typeof env.v !== "string" || !/^[A-Za-z0-9]{1,32}$/.test(env.v)) return;
            if (typeof env.ts !== "number" || Math.abs(now - env.ts) > 120) return;
            const dedupe = `${env.v}:${env.ts}`;
            if (seen.includes(dedupe)) return;
            seen.push(dedupe);
            if (seen.length > 256) seen.shift();
            let res;
            try { res = await onOffer(env.body || {}); }
            catch (e) { res = { error: (e && e.message) || "Não deu para entrar. Tente de novo." }; }
            if (state.stopped) return;
            const reply = { ts: Math.floor(Date.now() / 1000), status: res && res.error ? 409 : 200, res };
            const sealed = await seal(key, te.encode(JSON.stringify(reply)), aadViewerV3(room, env.v));
            if (ws.readyState === 1) try { ws.send(JSON.stringify({ v: env.v, p: hexEncode(sealed) })); } catch {}
          };
          await new Promise(resolve => {
            ws.addEventListener("close", resolve, { once: true });
            ws.addEventListener("error", resolve, { once: true });
            dead.then(resolve);
          });
          if (Date.now() - openedAt > 15000) backoff = 1000;
        } catch (e) { state.errs.set("worker", (e && e.message) || "erro"); }
        if (ping) clearInterval(ping);
        state.conns.delete("worker");
        if (ws) try { ws.close(); } catch {}
        if (state.stopped) return;
        await new Promise(r => {
          const t = setTimeout(r, backoff);
          state.timers.push(t);
        });
        backoff = Math.min(backoff * 2, 30000);
      }
    };
    loop();
  };

  startWorker();
  list.forEach(startBroker);
  const targets = list.length + (isSignalUrl(own) ? 1 : 0);
  // Wait for one path to connect, or for every path to fail once.
  await new Promise(resolve => {
    const start = Date.now();
    const poll = setInterval(() => {
      if (state.stopped || state.conns.size > 0 || state.errs.size >= targets || Date.now() - start > 9000) {
        clearInterval(poll);
        resolve();
      }
    }, 100);
  });
  return {
    connectedCount: () => state.conns.size,
    errors: () => [...state.errs.values()].join("; "),
    stop: () => {
      state.stopped = true;
      state.timers.forEach(clearTimeout);
      state.timers.length = 0;
      for (const c of state.conns.values()) try { c.ws.close(); } catch {}
      state.conns.clear();
    },
  };
};
