/** Cloudflare Realtime Connection API client. App Secret never leaves this Worker. */

import { AUTH_RE, clientIp, estimateEgressBytes, hmacSha256Hex, ipBucket, json, monthKey } from "./protocol.js";

/** Code fallback only. Production is pinned in wrangler.jsonc to the Hostinger SP VPS. */
export const CF_API_DEFAULT = "https://rtc.live.cloudflare.com/v1";
export const TRACK_VIDEO = "video";
export const TRACK_AUDIO = "audio";
/**
 * Reservation per new play session: 30 min at 2.5 Mbps. The Room settles it against the bytes the
 * SFU really sent (see `settleSession`).
 */
export const PLAY_RESERVE_KBPS = 2500;
export const PLAY_RESERVE_SECONDS = 1800;

export function apiBase(env) {
  return (env.REALTIME_API_BASE || CF_API_DEFAULT).replace(/\/+$/, "");
}

export function sfuEnabled(env) {
  return Boolean(env.REALTIME_APP_ID && env.REALTIME_APP_SECRET);
}

export async function cfFetch(env, path, init = {}) {
  if (!sfuEnabled(env)) {
    const err = new Error("sfu desligado");
    err.status = 503;
    throw err;
  }
  const url = `${apiBase(env)}/apps/${env.REALTIME_APP_ID}${path}`;
  const res = await fetch(url, {
    ...init,
    headers: {
      Authorization: `Bearer ${env.REALTIME_APP_SECRET}`,
      "Content-Type": "application/json",
      ...(init.headers || {}),
    },
  });
  const text = await res.text();
  let body = {};
  if (text) {
    try {
      body = JSON.parse(text);
    } catch {
      body = { raw: text };
    }
  }
  if (!res.ok) {
    const err = new Error(body.errorDescription || body.error || `sfu ${res.status}`);
    err.status = res.status;
    err.body = body;
    throw err;
  }
  return body;
}

export async function createSession(env) {
  const body = await cfFetch(env, "/sessions/new", { method: "POST" });
  if (!body.sessionId) {
    const err = new Error("sfu sem sessionId");
    err.status = 502;
    throw err;
  }
  return body.sessionId;
}

export async function tracksNew(env, sessionId, payload) {
  return cfFetch(env, `/sessions/${sessionId}/tracks/new`, {
    method: "POST",
    body: JSON.stringify(payload),
  });
}

export async function renegotiate(env, sessionId, sessionDescription) {
  return cfFetch(env, `/sessions/${sessionId}/renegotiate`, {
    method: "PUT",
    body: JSON.stringify({ sessionDescription }),
  });
}

/** State of one SFU session: `{ state, egress }`; `egress` is null when the SFU does not report it. */
export async function sessionState(env, sessionId) {
  try {
    const s = await cfFetch(env, `/sessions/${sessionId}`, { method: "GET" });
    return {
      state: String(s.connectionState || "unknown"),
      egress: Number.isFinite(s.egressBytes) ? s.egressBytes : null,
    };
  } catch (e) {
    if (e.status === 404) return { state: "gone", egress: null };
    throw e;
  }
}

/**
 * Pure accounting step for a session that reserved `rec.charged` bytes at `rec.ts`.
 * Returns the record to keep and the correction to apply to the monthly budget.
 * Never refunds without a final byte count from the SFU.
 */
export function settleSession(rec, st, now) {
  const over = st.state === "closed" || st.state === "gone" || st.state === "failed";
  let charged = rec.charged;
  if (st.egress !== null) charged = over ? st.egress : Math.max(charged, st.egress);
  else if (!over) {
    charged = Math.max(charged, estimateEgressBytes(PLAY_RESERVE_KBPS, (now - rec.ts) / 1000, 1));
  }
  return { rec: { ...rec, charged, done: over }, delta: charged - rec.charged };
}

export function playReserveBytes() {
  return estimateEgressBytes(PLAY_RESERVE_KBPS, PLAY_RESERVE_SECONDS, 1);
}

function extractAuth(request, body) {
  if (body && typeof body.auth === "string" && body.auth) return body.auth;
  const header = request.headers.get("X-Instscreen-Auth");
  if (header) return header.trim();
  const bearer = request.headers.get("Authorization") || "";
  if (bearer.toLowerCase().startsWith("bearer ")) return bearer.slice(7).trim();
  return "";
}

/**
 * Mint a publisher or subscriber session. `room` is the Durable Object stub.
 * Returns a JSON Response (never includes the App Secret).
 */
export async function handleSfu(request, env, roomId, origin) {
  if (!sfuEnabled(env)) {
    return json({ error: "relé indisponível", sfu: false }, 503, origin);
  }
  const budget = env.BUDGET.getByName("global");
  const snap = await budget.snapshot();
  const stub = env.ROOM.getByName(roomId);

  if (request.method === "GET") {
    const pub = await stub.fetch(new Request("https://room/publisher"));
    const pubBody = await pub.json().catch(() => ({}));
    return json(
      {
        sfu: true,
        budget_ok: snap.ok,
        publisher: Boolean(pubBody.sessionId),
        remaining_bytes: snap.remaining_bytes,
      },
      200,
      origin,
    );
  }

  if (request.method !== "POST") {
    return json({ error: "POST ou GET" }, 405, origin);
  }

  const body = await request.json().catch(() => ({}));
  const action = String(body.action || "").toLowerCase();
  if (!["publish", "play", "answer", "status"].includes(action)) {
    return json({ error: "action=publish|play|answer|status" }, 400, origin);
  }

  const auth = extractAuth(request, body);
  // Reject missing/malformed auth or payloads before consuming IP rate/daily play quota.
  if (!AUTH_RE.test(auth)) {
    return json({ error: "auth obrigatório" }, 401, origin);
  }
  if (action === "publish") {
    const sd = body.sessionDescription;
    if (!sd || typeof sd.sdp !== "string" || sd.type !== "offer") {
      return json({ error: "sessionDescription (offer) obrigatório" }, 400, origin);
    }
    if (!Array.isArray(body.tracks) || !body.tracks.length) {
      return json({ error: "tracks obrigatório" }, 400, origin);
    }
  } else if (action === "answer") {
    const sid = String(body.sessionId || "");
    const sd = body.sessionDescription;
    if (!sid || !sd || typeof sd.sdp !== "string") {
      return json({ error: "sessionId e sessionDescription obrigatórios" }, 400, origin);
    }
  }
  // Keyed and dated, so the limiter never stores an address.
  const day = new Date().toISOString().slice(0, 10);
  const ip = await hmacSha256Hex(env.REALTIME_APP_SECRET, `ip/${day}/${ipBucket(clientIp(request))}`);
  if (!(await budget.allow(action, ip))) {
    return json(
      { error: "muitas requisições ao relé, aguarde um instante", rate_limited: true },
      429,
      origin,
    );
  }
  const guardRes = await stub.fetch(
    new Request("https://room/sfu-guard", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        action,
        auth,
        sessionId: action === "answer" ? String(body.sessionId || "") : undefined,
        sessions: action === "status" && Array.isArray(body.sessions) ? body.sessions : undefined,
      }),
    }),
  );
  const guard = await guardRes.json().catch(() => ({}));
  if (!guardRes.ok) {
    return json(guard, guardRes.status, origin);
  }

  if (action === "status") {
    // Host-only: which of its relay viewers are still connected.
    const ids = [...(guard.publisher?.sessionId ? [guard.publisher.sessionId] : []), ...guard.sessions];
    const states = await Promise.all(ids.map((id) => sessionState(env, id).then((s) => s.state)));
    const all = Object.fromEntries(ids.map((id, i) => [id, states[i]]));
    return json(
      {
        ok: true,
        publisher: all[guard.publisher?.sessionId] || "gone",
        sessions: Object.fromEntries(guard.sessions.map((id) => [id, all[id]])),
      },
      200,
      origin,
    );
  }

  if (action === "publish") {
    if (!snap.ok) {
      return json({ error: "orçamento do relé esgotado este mês", budget_ok: false }, 429, origin);
    }
    const sd = body.sessionDescription;
    if (!sd || typeof sd.sdp !== "string" || sd.type !== "offer") {
      return json({ error: "sessionDescription (offer) obrigatório" }, 400, origin);
    }
    const tracks = Array.isArray(body.tracks) ? body.tracks : [];
    if (!tracks.length) {
      return json({ error: "tracks obrigatório" }, 400, origin);
    }
    const sessionId = await createSession(env);
    const local = tracks.map((t) => ({
      location: "local",
      mid: String(t.mid ?? ""),
      trackName: t.trackName === TRACK_AUDIO ? TRACK_AUDIO : TRACK_VIDEO,
    }));
    const added = await tracksNew(env, sessionId, {
      sessionDescription: sd,
      tracks: local,
    });
    const pubRes = await stub.fetch(
      new Request("https://room/publisher", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          sessionId,
          video: TRACK_VIDEO,
          audio: local.some((t) => t.trackName === TRACK_AUDIO) ? TRACK_AUDIO : null,
          authHash: guard.authHash,
          answerHash: body.answerHash,
        }),
      }),
    );
    if (!pubRes.ok) {
      const errBody = await pubRes.json().catch(() => ({ error: "não autorizado" }));
      return json(errBody, pubRes.status, origin);
    }
    return json(
      {
        sessionId,
        sessionDescription: added.sessionDescription,
        tracks: added.tracks || local,
      },
      200,
      origin,
    );
  }

  if (action === "play") {
    if (!snap.ok) {
      return json({ error: "orçamento do relé esgotado este mês", budget_ok: false }, 429, origin);
    }
    const pub = guard.publisher || {};
    if (!pub.sessionId) {
      return json({ error: "host ainda não publicou no relé", need_publish: true }, 409, origin);
    }
    const sessionId = await createSession(env);
    const remote = [{ location: "remote", sessionId: pub.sessionId, trackName: pub.video || TRACK_VIDEO }];
    if (pub.audio) {
      remote.push({ location: "remote", sessionId: pub.sessionId, trackName: pub.audio });
    }
    const added = await tracksNew(env, sessionId, { tracks: remote });
    if (!added.sessionDescription) {
      // The publisher left between the guard and here: nothing to watch, nothing to charge.
      return json({ error: "host ainda não publicou no relé", need_publish: true }, 409, origin);
    }
    const charged = playReserveBytes();
    await budget.add(charged);
    await stub.fetch(
      new Request("https://room/sfu-session", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ sessionId, charged, month: monthKey() }),
      }),
    );
    return json(
      {
        sessionId,
        sessionDescription: added.sessionDescription,
        requiresImmediateRenegotiation: added.requiresImmediateRenegotiation !== false,
        tracks: added.tracks || remote,
      },
      200,
      origin,
    );
  }

  // action === "answer"
  const sessionId = String(body.sessionId || "");
  const sd = body.sessionDescription;
  if (!sessionId || !sd || typeof sd.sdp !== "string") {
    return json({ error: "sessionId e sessionDescription obrigatórios" }, 400, origin);
  }
  await renegotiate(env, sessionId, sd);
  return json({ ok: true }, 200, origin);
}
