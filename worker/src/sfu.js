/** Cloudflare Realtime Connection API client. App Secret never leaves this Worker. */

import { clientIp, estimateEgressBytes, json } from "./protocol.js";

/** Code fallback only. Production is pinned in wrangler.jsonc to the Hostinger SP VPS. */
export const CF_API_DEFAULT = "https://rtc.live.cloudflare.com/v1";
export const TRACK_VIDEO = "video";
export const TRACK_AUDIO = "audio";
/** Conservative reservation per new play session: 30 min at 2.5 Mbps. */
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
  if (!["publish", "play", "answer"].includes(action)) {
    return json({ error: "action=publish|play|answer" }, 400, origin);
  }

  const auth = extractAuth(request, body);
  const ip = clientIp(request);
  const guardRes = await stub.fetch(
    new Request("https://room/sfu-guard", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        action,
        auth,
        ip,
        sessionId: action === "answer" ? String(body.sessionId || "") : undefined,
      }),
    }),
  );
  const guard = await guardRes.json().catch(() => ({}));
  if (!guardRes.ok) {
    return json(guard, guardRes.status, origin);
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
    await stub.fetch(
      new Request("https://room/publisher", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          sessionId,
          video: TRACK_VIDEO,
          audio: local.some((t) => t.trackName === TRACK_AUDIO) ? TRACK_AUDIO : null,
          authHash: guard.authHash,
        }),
      }),
    );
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
    await stub.fetch(
      new Request("https://room/sfu-session", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ sessionId }),
      }),
    );
    await budget.add(playReserveBytes());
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
