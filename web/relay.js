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
  do { if (i >= b.length) return null; c = b[i++]; len += (c & 127) * mul; mul *= 128; } while (c & 128);
  if (b.length < i + len) return null;
  const p = { type: b[0] >> 4, flags: b[0] & 15, body: b.slice(i, i + len) };
  st.buf = b.slice(i + len); return p;
}
function mqttOpen(url, topic) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url, "mqtt"); ws.binaryType = "arraybuffer";
    const st = { buf: new Uint8Array(0), ws, onpub: null };
    const t = setTimeout(() => { ws.close(); reject(new Error("timeout " + url)); }, 7000);
    ws.onopen = () => ws.send(mConnect("isv-" + Math.random().toString(36).slice(2, 12)));
    ws.onerror = () => { clearTimeout(t); reject(new Error("ws " + url)); };
    ws.onmessage = e => {
      st.buf = cat(st.buf, new Uint8Array(e.data)); let p;
      while ((p = mNext(st))) {
        if (p.type === 2) ws.send(mSub(topic));
        else if (p.type === 9) { clearTimeout(t); resolve(st); }
        else if (p.type === 3 && st.onpub) {
          const tl = (p.body[0] << 8) | p.body[1]; let o = 2 + tl; if ((p.flags >> 1) & 3) o += 2;
          st.onpub(p.body.slice(o));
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
  try { return new Uint8Array(await crypto.subtle.decrypt({ name: "AES-GCM", iv: data.slice(0, 12) }, key, data.slice(12))); }
  catch { return null; }
}
window.relaySignal = async (room, token, body) => {
  if (!crypto.subtle) throw new Error("navegador sem WebCrypto (abra o link em https)");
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
    for (const url of BROKERS) {
      mqttOpen(url, tV).then(c => {
        conns.push(c);
        if (done) { c.ws.close(); return; }
        c.onpub = async p => { const plain = await unseal(key, p); if (plain) finish(JSON.parse(td.decode(plain)).res); };
        c.ws.send(mPub(tH, sealed));
      }).catch(() => { if (++fails === BROKERS.length) finish(null, new Error("nenhum servidor de sinalização respondeu")); });
    }
  });
};
