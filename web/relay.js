"use strict";
// Internet signaling: encrypted SDP through public MQTT-over-WebSocket brokers (must match src/relay.rs).
// Only the offer/answer travels here; video and audio go P2P.
const BROKERS = ["wss://broker.emqx.io:8084/mqtt", "wss://broker.hivemq.com:8884/mqtt", "wss://test.mosquitto.org:8081/mqtt"];
const te = new TextEncoder(), td = new TextDecoder();
const cat = (a, b) => { const o = new Uint8Array(a.length + b.length); o.set(a); o.set(b, a.length); return o; };
function mStr(s) { const b = te.encode(s); return cat(new Uint8Array([b.length >> 8, b.length & 255]), b); }
function mPkt(h, body) {
  const len = []; let n = body.length;
  do { let d = n % 128; n = Math.floor(n / 128); if (n > 0) d |= 128; len.push(d); } while (n > 0);
  return cat(new Uint8Array([h, ...len]), body);
}
const mConnect = id => mPkt(0x10, cat(cat(mStr("MQTT"), new Uint8Array([4, 2, 0, 30])), mStr(id)));
const mSub = t => mPkt(0x82, cat(cat(new Uint8Array([0, 1]), mStr(t)), new Uint8Array([0])));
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
function mqttOpen(url, topic) {
  return new Promise((resolve, reject) => {
    let settled = false;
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
          ws.send(mSub(topic));
        } else if (p.type === 9) {
          if (p.body.length >= 3 && p.body[2] === 0x80) return err(new Error("suback refused"));
          ok(st);
        } else if (p.type === 3 && st.onpub) {
          if (p.body.length < 2) continue;
          const tl = (p.body[0] << 8) | p.body[1]; let o = 2 + tl; if ((p.flags >> 1) & 3) o += 2;
          if (o <= p.body.length) st.onpub(p.body.slice(o));
        }
      }
    };
  });
}
async function relayKey(token) {
  const h = await crypto.subtle.digest("SHA-256", te.encode("instscreen-v1:" + token));
  return crypto.subtle.importKey("raw", h, "AES-GCM", false, ["encrypt", "decrypt"]);
}
async function seal(key, plain) {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  return cat(iv, new Uint8Array(await crypto.subtle.encrypt({ name: "AES-GCM", iv }, key, plain)));
}
async function unseal(key, data) {
  if (!data || data.length < 28) return null;
  try { return new Uint8Array(await crypto.subtle.decrypt({ name: "AES-GCM", iv: data.slice(0, 12) }, key, data.slice(12))); }
  catch { return null; }
}
window.relaySignal = async (room, token, body, customBrokers) => {
  if (!crypto.subtle) throw new Error("navegador sem WebCrypto (abra o link em https)");
  const extra = (customBrokers || []).filter(u => typeof u === "string" && /^wss:\/\/\S+$/.test(u));
  const list = extra.length ? extra : BROKERS;
  const key = await relayKey(token);
  const vid = Array.from(crypto.getRandomValues(new Uint8Array(6)), b => b.toString(16).padStart(2, "0")).join("");
  const env = { v: vid, ts: Math.floor(Date.now() / 1000), body };
  const sealed = await seal(key, te.encode(JSON.stringify(env)));
  const tH = `instscreen/v1/${room}/h`, tV = `instscreen/v1/${room}/v/${vid}`;
  return new Promise((resolve, reject) => {
    let done = false, fails = 0; const conns = [];
    const finish = (v, err) => {
      if (done) return; done = true; clearTimeout(timer);
      conns.forEach(c => { try { c.ws.close(); } catch {} });
      err ? reject(err) : resolve(v);
    };
    const timer = setTimeout(() => finish(null, new Error("sem resposta de quem transmite")), 20000);
    for (const url of list) {
      mqttOpen(url, tV).then(c => {
        conns.push(c);
        if (done) { c.ws.close(); return; }
        c.onpub = async p => {
          const plain = await unseal(key, p);
          if (!plain) return;
          try {
            const parsed = JSON.parse(td.decode(plain));
            // Ignore reflected request envelopes (host responses always carry `res`).
            if (parsed && parsed.res !== undefined) finish(parsed.res);
          } catch {}
        };
        c.ws.send(mPub(tH, sealed));
      }).catch(() => { if (++fails === list.length) finish(null, new Error("nenhum servidor de sinalização respondeu")); });
    }
  });
};

// Host-side signaling (mirrors src/relay.rs): subscribes to all brokers, deduplicates viewer offers,
// and replies with encrypted SDP answers so both web/index.html and the native Windows app can watch.
window.relayRandomId = n => {
  const A = "abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
  return Array.from(crypto.getRandomValues(new Uint8Array(n)), b => A[b % A.length]).join("");
};

window.relayHost = async (room, token, onOffer, customBrokers) => {
  if (!crypto.subtle) throw new Error("navegador sem WebCrypto (abra o link em https)");
  const extra = (customBrokers || []).filter(u => typeof u === "string" && /^wss:\/\/\S+$/.test(u));
  const list = extra.length ? extra : BROKERS;
  const key = await relayKey(token);
  const tH = `instscreen/v1/${room}/h`;
  const seen = [];
  const state = { stopped: false, conns: new Map(), timers: [], errs: new Map() };

  const startBroker = url => {
    let backoff = 1000;
    const loop = async () => {
      while (!state.stopped) {
        let c = null, ping = null;
        try {
          c = await mqttOpen(url, tH);
          if (state.stopped) { try { c.ws.close(); } catch {} return; }
          const openedAt = Date.now();
          state.conns.set(url, c);
          ping = setInterval(() => {
            if (c.ws.readyState === 1) try { c.ws.send(new Uint8Array([0xC0, 0x00])); } catch {}
          }, 20000);
          c.onpub = async payload => {
            if (state.stopped) return;
            const plain = await unseal(key, payload);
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
              res = { error: (e && e.message) || "Erro ao aceitar viewer." };
            }
            if (state.stopped) return;
            const reply = { ts: Math.floor(Date.now() / 1000), status: res && res.error ? 409 : 200, res };
            const sealed = await seal(key, te.encode(JSON.stringify(reply)));
            const tV = `instscreen/v1/${room}/v/${env.v}`;
            for (const conn of state.conns.values()) {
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

  list.forEach(startBroker);
  // Wait for one broker to subscribe, or for every broker to fail once (mqttOpen times out at 7s).
  await new Promise(resolve => {
    const start = Date.now();
    const poll = setInterval(() => {
      if (state.stopped || state.conns.size > 0 || state.errs.size >= list.length || Date.now() - start > 9000) {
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
