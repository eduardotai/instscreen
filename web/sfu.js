"use strict";
// Mint SFU sessions via the signaling Worker. The App Secret never reaches here.
// Preferred path: the host mints play SDP and returns it in `{relay:true, sessionId, sessionDescription}`
// so the browser viewer never has to POST `/r/:room/sfu` (Opera/adblock/CORS often block that fetch
// even when encrypted signaling already succeeded). This module remains the fallback for older hosts
// and for the in-browser transmitter (web/broadcast.js).
// Media on this path is SFrame-encrypted (e2ee.js). LAN and SFU-down internet stay DTLS-SRTP P2P.

const DIRECT_SLOTS = 0;
const SWITCH_ALL_AT = 1;
const PREPUBLISH_AT = 1;

function signalHttpUrl(ws) {
  const u = String(ws || "").trim().replace(/\/+$/, "");
  if (u.startsWith("wss://")) return "https://" + u.slice(6);
  if (/^ws:\/\/(127\.0\.0\.1|localhost|\[::1\])/i.test(u)) return "http://" + u.slice(5);
  return "";
}

function sfuEndpoint(signalUrl, room) {
  const http = signalHttpUrl(signalUrl);
  if (!http || !room) return "";
  return http + "/r/" + encodeURIComponent(room) + "/sfu";
}

async function sfuAuthToken(room, token) {
  const te = new TextEncoder();
  const k = await crypto.subtle.importKey("raw", te.encode(String(token)), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const sig = new Uint8Array(await crypto.subtle.sign("HMAC", k, te.encode(`instscreen/v3/sfu-auth/${room}`)));
  let hex = "";
  for (let i = 0; i < sig.length; i++) hex += sig[i].toString(16).padStart(2, "0");
  return hex;
}

/** Hash of a credential: lets the Worker recognise it without being able to use it. */
async function sfuAuthHash(room, token) {
  const auth = await sfuAuthToken(room, token);
  const h = new Uint8Array(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(auth)));
  return Array.from(h, b => b.toString(16).padStart(2, "0")).join("");
}

/** `token`: the host-only secret when transmitting, the link token when only answering. */
async function sfuFetch(signalUrl, room, body, timeoutMs, token) {
  const url = sfuEndpoint(signalUrl, room);
  if (!url) throw new Error("servidor de sinalização inválido");
  let payload = body;
  if (body && token && !body.auth) {
    payload = { ...body, auth: await sfuAuthToken(room, token) };
  }
  const ctrl = new AbortController();
  const t = setTimeout(() => ctrl.abort(), timeoutMs || 12000);
  try {
    const r = await fetch(url, {
      method: payload ? "POST" : "GET",
      headers: payload ? { "Content-Type": "application/json" } : undefined,
      body: payload ? JSON.stringify(payload) : undefined,
      signal: ctrl.signal,
    });
    const data = await r.json().catch(() => ({}));
    if (!r.ok) {
      const err = new Error(data.error || ("sfu " + r.status));
      err.status = r.status;
      err.data = data;
      throw err;
    }
    return data;
  } finally {
    clearTimeout(t);
  }
}

async function sfuHealth(signalUrl) {
  const http = signalHttpUrl(signalUrl);
  if (!http) return { sfu: false, budget_ok: false };
  try {
    const r = await fetch(http + "/health", { method: "GET" });
    const data = await r.json().catch(() => ({}));
    return { sfu: !!data.sfu, budget_ok: data.budget_ok !== false };
  } catch {
    return { sfu: false, budget_ok: false };
  }
}

function sfuPlan(n, sfuOk) {
  if (!sfuOk) return { publish: false, switchNew: false, relay: false };
  return {
    publish: n >= PREPUBLISH_AT,
    switchNew: n >= SWITCH_ALL_AT,
    relay: n >= SWITCH_ALL_AT,
  };
}

window.instscreenSfu = {
  DIRECT_SLOTS, SWITCH_ALL_AT, PREPUBLISH_AT,
  signalHttpUrl, sfuEndpoint, sfuAuthToken, sfuAuthHash, sfuFetch, sfuHealth, sfuPlan,
};
