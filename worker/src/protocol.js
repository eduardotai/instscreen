/** Shared, side-effect-free signaling helpers. Used by the Worker and by node:test. */

export const ROOM_RE = /^[A-Za-z0-9]{4,32}$/;
export const VID_RE = /^[A-Za-z0-9]{1,32}$/;
export const MAX_PAYLOAD_BYTES = 64 * 1024;
export const MAX_VIEWERS = 16;
export const DIRECT_SLOTS = 3;
export const SWITCH_ALL_AT = 4;
export const PREPUBLISH_AT = 3;

export function corsHeaders(origin, requestHeaders) {
  const allow = origin && origin !== "null" ? origin : "*";
  const requested = String(requestHeaders || "").trim();
  return {
    "Access-Control-Allow-Origin": allow,
    "Access-Control-Allow-Methods": "GET, POST, PUT, OPTIONS",
    "Access-Control-Allow-Headers": requested || "Content-Type, Accept",
    "Access-Control-Max-Age": "86400",
    Vary: "Origin",
  };
}

export function json(data, status = 200, origin) {
  return new Response(JSON.stringify(data), {
    status,
    headers: { "Content-Type": "application/json; charset=utf-8", ...corsHeaders(origin) },
  });
}

export function parseRoomId(pathname) {
  const m = pathname.match(/^\/r\/([^/]+)$/);
  return m ? m[1] : null;
}

/** `/r/:id` or `/r/:id/sfu` — the Worker never sees the fragment key. */
export function parseRoomPath(pathname) {
  const m = pathname.match(/^\/r\/([^/]+)(?:\/(sfu))?$/);
  if (!m) return null;
  return { roomId: m[1], sfu: m[2] === "sfu" };
}

export function parseRole(url) {
  const role = (url.searchParams.get("role") || "").toLowerCase();
  if (role === "host") return { role: "host", vid: null };
  if (role === "viewer") {
    const vid = url.searchParams.get("vid") || "";
    if (!VID_RE.test(vid)) return { error: "vid inválido" };
    return { role: "viewer", vid };
  }
  return { error: "role=host|viewer obrigatório" };
}

/**
 * Routing envelope the Durable Object sees. `p` is opaque ciphertext (hex).
 * The Worker never decrypts: it only copies `p` to the other party.
 */
export function parseEnvelope(raw) {
  if (typeof raw !== "string" && !(raw instanceof ArrayBuffer)) return { error: "mensagem inválida" };
  let text;
  if (typeof raw === "string") {
    text = raw;
  } else {
    text = new TextDecoder().decode(raw);
  }
  if (text === "ping" || text === "pong") return { ping: true };
  if (text.length > MAX_PAYLOAD_BYTES) return { error: "mensagem grande demais" };
  let obj;
  try {
    obj = JSON.parse(text);
  } catch {
    return { error: "json inválido" };
  }
  if (!obj || typeof obj !== "object") return { error: "json inválido" };
  const v = obj.v;
  const p = obj.p;
  if (typeof v !== "string" || !VID_RE.test(v)) return { error: "v inválido" };
  // `p` is hex of the AES-GCM blob (nonce||ciphertext||tag). Never plaintext.
  if (typeof p !== "string" || p.length < 56 || p.length > MAX_PAYLOAD_BYTES * 2) {
    return { error: "p inválido" };
  }
  if (p.length % 2 !== 0 || !/^[0-9a-fA-F]+$/.test(p)) return { error: "p inválido" };
  return { v, p };
}

export function encodeEnvelope(v, p) {
  return JSON.stringify({ v, p });
}

export function aadHost(room) {
  return `instscreen/v3/${room}/h`;
}

export function aadViewer(room, vid) {
  return `instscreen/v3/${room}/v/${vid}`;
}

export function monthKey(d = new Date()) {
  const y = d.getUTCFullYear();
  const m = String(d.getUTCMonth() + 1).padStart(2, "0");
  return `${y}-${m}`;
}

/** Estimated bytes of SFU egress for `seconds` at `kbps` to `viewers`. */
export function estimateEgressBytes(kbps, seconds, viewers) {
  const k = Math.max(0, Number(kbps) || 0);
  const s = Math.max(0, Number(seconds) || 0);
  const n = Math.max(0, Number(viewers) || 0);
  return Math.floor((k * 1000 * s * n) / 8);
}

export const BUDGET_LIMIT_BYTES_DEFAULT = 900 * 1e9;
