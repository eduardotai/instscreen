import { DurableObject } from "cloudflare:workers";
import {
  AUTH_RE,
  MAX_VIEWERS,
  VID_RE,
  encodeEnvelope,
  parseEnvelope,
  sha256Hex,
  timingSafeEqualHex,
} from "./protocol.js";
import { sessionState, settleSession } from "./sfu.js";

const RATE_WINDOW_MS = 60_000;
const SESSION_TTL_MS = 24 * 60 * 60 * 1000;
const MAX_STORED_SESSIONS = 128;
const MAX_STATUS_SESSIONS = 16;
const SETTLE_EVERY_MS_DEFAULT = 5 * 60 * 1000;
/** An unused room forgets everything after this long. */
const ROOM_IDLE_MS = 24 * 60 * 60 * 1000;

/**
 * One Durable Object per share-link route id (`#s=`).
 * Hibernatable WebSockets: host tagged "host", viewers tagged `v:{vid}`.
 * The object only forwards opaque ciphertext; it never sees the fragment key.
 */
export class Room extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    this.ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
    this.rateBuckets = new Map();
  }

  /** Per-room limit. The per-IP limit is global (Budget.allow): room names are free to invent. */
  rateLimit(action) {
    const env = this.env || {};
    const roomLimits = {
      publish: Number(env.SFU_RL_ROOM_PUBLISH) || 10,
      play: Number(env.SFU_RL_ROOM_PLAY) || 60,
      answer: Number(env.SFU_RL_ROOM_ANSWER) || 60,
      status: Number(env.SFU_RL_ROOM_STATUS) || 20,
    };
    const now = Date.now();
    let b = this.rateBuckets.get(action);
    if (!b || now >= b.resetAt) {
      b = { count: 0, resetAt: now + RATE_WINDOW_MS };
      this.rateBuckets.set(action, b);
    }
    if (b.count >= roomLimits[action]) return false;
    b.count += 1;
    return true;
  }

  settleEveryMs() {
    return Number(this.env.SFU_SETTLE_MS) || SETTLE_EVERY_MS_DEFAULT;
  }

  /** Wake up at `at`, or earlier if an alarm is already set for sooner. */
  async wakeBy(at) {
    const cur = await this.ctx.storage.getAlarm();
    if (cur === null || cur > at) await this.ctx.storage.setAlarm(at);
  }

  /** Settle relay sessions against real traffic, then forget a room nobody uses. */
  async alarm() {
    const now = Date.now();
    const sessions = (await this.ctx.storage.get("sfu_sessions")) || {};
    const month = {};
    let live = false;
    for (const [id, raw] of Object.entries(sessions)) {
      // Before v0.12.8 the value was only a timestamp: already charged, nothing to settle.
      if (typeof raw !== "object" || raw.done) continue;
      let st;
      try {
        st = await sessionState(this.env, id);
      } catch {
        live = now - raw.ts < SESSION_TTL_MS || live; // SFU unreachable: try again later
        continue;
      }
      const { rec, delta } = settleSession(raw, st, now);
      sessions[id] = rec;
      if (delta) month[rec.month] = (month[rec.month] || 0) + delta;
      live = live || !rec.done;
    }
    // Apply budget deltas before persisting `done: true` / updated `charged`, so a transient
    // settlement failure is retried on the next alarm instead of permanently lost.
    for (const [m, delta] of Object.entries(month)) {
      await this.env.BUDGET.getByName("global").settle(delta, m);
    }
    if (Object.keys(sessions).length) {
      // Re-read: a play may have been recorded while we were waiting on the SFU.
      const cur = (await this.ctx.storage.get("sfu_sessions")) || {};
      await this.ctx.storage.put("sfu_sessions", { ...cur, ...sessions });
      live = live || Object.keys(cur).some((id) => !(id in sessions));
    }
    if (live) return this.wakeBy(now + this.settleEveryMs());
    const seen = Number(await this.ctx.storage.get("seen")) || 0;
    if (this.ctx.getWebSockets().length > 0) return this.wakeBy(now + ROOM_IDLE_MS);
    if (now - seen < ROOM_IDLE_MS) return this.wakeBy(seen + ROOM_IDLE_MS);
    await this.ctx.storage.deleteAll();
  }

  async fetch(request) {
    const url = new URL(request.url);
    if (request.headers.get("Upgrade") !== "websocket") {
      if (request.method === "GET" && url.pathname.endsWith("/status")) {
        return Response.json(this.status());
      }
      if (url.pathname.endsWith("/publisher")) {
        if (request.method === "GET") {
          const pub = (await this.ctx.storage.get("publisher")) || {};
          return Response.json(pub);
        }
        if (request.method === "POST") {
          const body = await request.json().catch(() => ({}));
          const sessionId = String(body.sessionId || "");
          if (!sessionId) {
            return Response.json({ error: "sessionId" }, { status: 400 });
          }
          if (typeof body.authHash === "string" && AUTH_RE.test(body.authHash)) {
            const incoming = body.authHash.toLowerCase();
            const existing = await this.ctx.storage.get("sfu_auth_hash");
            if (existing) {
              if (!timingSafeEqualHex(existing, incoming)) {
                return Response.json({ error: "não autorizado" }, { status: 403 });
              }
            } else {
              await this.ctx.storage.put("sfu_auth_hash", incoming);
            }
          }
          const pub = {
            sessionId,
            video: body.video || "video",
            audio: body.audio || null,
          };
          await this.ctx.storage.put("publisher", pub);
          // Lets v0.12.7 apps (which answer with a link-derived token) finish a play the host
          // minted for them. It opens nothing else.
          if (typeof body.answerHash === "string" && AUTH_RE.test(body.answerHash)) {
            await this.ctx.storage.put("sfu_answer_hash", body.answerHash.toLowerCase());
          }
          await this.wakeBy(Date.now() + ROOM_IDLE_MS);
          return Response.json(pub);
        }
      }
      if (url.pathname.endsWith("/sfu-guard") && request.method === "POST") {
        const body = await request.json().catch(() => ({}));
        const action = String(body.action || "").toLowerCase();
        if (!["publish", "play", "answer", "status"].includes(action)) {
          return Response.json({ error: "action=publish|play|answer|status" }, { status: 400 });
        }
        if (!this.rateLimit(action)) {
          return Response.json(
            { error: "muitas requisições ao relé, aguarde um instante", rate_limited: true },
            { status: 429 },
          );
        }
        const auth = String(body.auth || "");
        if (!AUTH_RE.test(auth)) {
          return Response.json({ error: "auth obrigatório" }, { status: 401 });
        }
        const authHash = await sha256Hex(auth.toLowerCase());
        const storedSfuHash = await this.ctx.storage.get("sfu_auth_hash");
        if (action === "publish") {
          if (storedSfuHash && !timingSafeEqualHex(storedSfuHash, authHash)) {
            return Response.json({ error: "não autorizado" }, { status: 403 });
          }
          return Response.json({ ok: true, authHash });
        }
        if (action === "play") {
          if (storedSfuHash && !timingSafeEqualHex(storedSfuHash, authHash)) {
            return Response.json({ error: "não autorizado" }, { status: 403 });
          }
          const pub = (await this.ctx.storage.get("publisher")) || {};
          if (!pub.sessionId) {
            return Response.json(
              { error: "host ainda não publicou no relé", need_publish: true },
              { status: 409 },
            );
          }
          return Response.json({ ok: true, publisher: pub });
        }
        const isHost = Boolean(storedSfuHash) && timingSafeEqualHex(storedSfuHash, authHash);
        if (action === "status") {
          if (!isHost) return Response.json({ error: "não autorizado" }, { status: 403 });
          const known = (await this.ctx.storage.get("sfu_sessions")) || {};
          const ids = (Array.isArray(body.sessions) ? body.sessions : [])
            .map(String)
            .filter((id) => Object.prototype.hasOwnProperty.call(known, id))
            .slice(0, MAX_STATUS_SESSIONS);
          const publisher = (await this.ctx.storage.get("publisher")) || {};
          return Response.json({ ok: true, publisher, sessions: ids });
        }
        // action === "answer"
        const answerHash = await this.ctx.storage.get("sfu_answer_hash");
        if (!isHost && !(answerHash && timingSafeEqualHex(answerHash, authHash))) {
          return Response.json({ error: "não autorizado" }, { status: 403 });
        }
        const sessionId = String(body.sessionId || "");
        const sessions = (await this.ctx.storage.get("sfu_sessions")) || {};
        if (!sessionId || !Object.prototype.hasOwnProperty.call(sessions, sessionId)) {
          return Response.json(
            { error: "sessionId não pertence a esta sala" },
            { status: 403 },
          );
        }
        return Response.json({ ok: true });
      }
      if (url.pathname.endsWith("/sfu-session") && request.method === "POST") {
        const body = await request.json().catch(() => ({}));
        const sessionId = String(body.sessionId || "");
        if (!sessionId) {
          return Response.json({ error: "sessionId" }, { status: 400 });
        }
        const now = Date.now();
        const sessions = (await this.ctx.storage.get("sfu_sessions")) || {};
        sessions[sessionId] = {
          ts: now,
          charged: Math.max(0, Number(body.charged) || 0),
          month: String(body.month || ""),
        };
        const at = (v) => Number(typeof v === "object" ? v.ts : v) || 0;
        const isDone = (v) => typeof v !== "object" || Boolean(v.done);
        // Keep unsettled sessions ahead of already-settled ones so high-churn rooms never evict
        // an active session before alarm() settles its egress.
        const entries = Object.entries(sessions)
          .filter(([, v]) => !isDone(v) || now - at(v) < SESSION_TTL_MS)
          .sort((a, b) => Number(isDone(a[1])) - Number(isDone(b[1])) || at(b[1]) - at(a[1]))
          .slice(0, MAX_STORED_SESSIONS);
        await this.ctx.storage.put("sfu_sessions", Object.fromEntries(entries));
        await this.wakeBy(now + this.settleEveryMs());
        return Response.json({ ok: true });
      }
      return new Response("Upgrade: websocket required", { status: 426 });
    }

    const role = (url.searchParams.get("role") || "").toLowerCase();
    const vid = url.searchParams.get("vid") || "";
    if (role === "host") {
      const auth = url.searchParams.get("auth") || "";
      if (!AUTH_RE.test(auth)) {
        return new Response("auth obrigatório", { status: 401 });
      }
      const authHash = await sha256Hex(auth.toLowerCase());
      const stored = await this.ctx.storage.get("host_auth_hash");
      if (stored) {
        if (!timingSafeEqualHex(stored, authHash)) {
          return new Response("host não autorizado", { status: 403 });
        }
      } else {
        await this.ctx.storage.put("host_auth_hash", authHash);
      }
      // Bind the relay credential now, before anyone has the link. Otherwise the first person to
      // publish would own the room's relay.
      const sfu = url.searchParams.get("sfu") || "";
      if (AUTH_RE.test(sfu) && !(await this.ctx.storage.get("sfu_auth_hash"))) {
        await this.ctx.storage.put("sfu_auth_hash", sfu.toLowerCase());
      }
      await this.ctx.storage.put("seen", Date.now());
      await this.wakeBy(Date.now() + ROOM_IDLE_MS);
      return this.accept("host", "host");
    }
    if (role === "viewer") {
      if (!VID_RE.test(vid)) {
        return new Response("vid inválido", { status: 400 });
      }
      if (this.ctx.getWebSockets("v:" + vid).length >= 1) {
        // Same viewer reconnecting: drop the stale socket.
        for (const old of this.ctx.getWebSockets("v:" + vid)) {
          try {
            old.close(1000, "replaced");
          } catch {
            /* ignore */
          }
        }
      }
      if (this.viewerCount() >= MAX_VIEWERS) {
        return new Response("sala cheia", { status: 429 });
      }
      return this.accept("viewer", "v:" + vid, vid);
    }
    return new Response("role=host|viewer obrigatório", { status: 400 });
  }

  accept(role, tag, vid) {
    const pair = new WebSocketPair();
    const [client, server] = Object.values(pair);
    if (role === "host") {
      for (const old of this.ctx.getWebSockets("host")) {
        try {
          old.close(1000, "replaced");
        } catch {
          /* ignore */
        }
      }
    }
    this.ctx.acceptWebSocket(server, [tag, role]);
    server.serializeAttachment({ role, vid: vid || null });
    return new Response(null, { status: 101, webSocket: client });
  }

  viewerCount() {
    return this.ctx.getWebSockets().filter((ws) => {
      const a = ws.deserializeAttachment() || {};
      return a.role === "viewer";
    }).length;
  }

  status() {
    const host = this.ctx.getWebSockets("host").length > 0;
    return { host, viewers: this.viewerCount() };
  }

  async webSocketMessage(ws, message) {
    const parsed = parseEnvelope(message);
    if (parsed.ping) return;
    const att = ws.deserializeAttachment() || {};
    if (parsed.error) {
      try {
        ws.send(JSON.stringify({ error: parsed.error }));
      } catch {
        /* ignore */
      }
      return;
    }
    if (att.role === "viewer") {
      const hosts = this.ctx.getWebSockets("host");
      if (!hosts.length) {
        try {
          ws.send(JSON.stringify({ error: "host offline" }));
        } catch {
          /* ignore */
        }
        return;
      }
      const frame = encodeEnvelope(att.vid || parsed.v, parsed.p);
      for (const h of hosts) {
        try {
          h.send(frame);
        } catch {
          /* ignore */
        }
      }
      return;
    }
    if (att.role === "host") {
      const dest = this.ctx.getWebSockets("v:" + parsed.v);
      const frame = encodeEnvelope(parsed.v, parsed.p);
      if (!dest.length) {
        // Viewer may have dropped; ignore.
        return;
      }
      for (const v of dest) {
        try {
          v.send(frame);
        } catch {
          /* ignore */
        }
      }
    }
  }

  async webSocketClose(ws, code) {
    try {
      ws.close(code, "bye");
    } catch {
      /* ignore */
    }
  }

  async webSocketError(ws) {
    try {
      ws.close(1011, "error");
    } catch {
      /* ignore */
    }
  }
}
