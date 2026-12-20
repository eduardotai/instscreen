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

const RATE_WINDOW_MS = 60_000;
const SESSION_TTL_MS = 24 * 60 * 60 * 1000;
const MAX_STORED_SESSIONS = 128;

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

  rateLimit(action, ip) {
    const env = this.env || {};
    const roomLimits = {
      publish: Number(env.SFU_RL_ROOM_PUBLISH) || 10,
      play: Number(env.SFU_RL_ROOM_PLAY) || 30,
      answer: Number(env.SFU_RL_ROOM_ANSWER) || 30,
    };
    const ipLimits = {
      publish: Number(env.SFU_RL_IP_PUBLISH) || 5,
      play: Number(env.SFU_RL_IP_PLAY) || 10,
      answer: Number(env.SFU_RL_IP_ANSWER) || 15,
    };
    const now = Date.now();
    const roomKey = `room:${action}`;
    const ipKey = `ip:${action}:${ip || "unknown"}`;
    const check = (key, max) => {
      let b = this.rateBuckets.get(key);
      if (!b || now >= b.resetAt) {
        b = { count: 0, resetAt: now + RATE_WINDOW_MS };
        this.rateBuckets.set(key, b);
      }
      return b.count < max;
    };
    const roomMax = roomLimits[action] || 30;
    const ipMax = ipLimits[action] || 15;
    if (!check(roomKey, roomMax) || !check(ipKey, ipMax)) {
      return false;
    }
    this.rateBuckets.get(roomKey).count += 1;
    this.rateBuckets.get(ipKey).count += 1;
    // Periodically prune stale buckets so memory stays bounded.
    if (this.rateBuckets.size > 256) {
      for (const [k, v] of this.rateBuckets) {
        if (now >= v.resetAt) this.rateBuckets.delete(k);
      }
    }
    return true;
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
          const pub = {
            sessionId,
            video: body.video || "video",
            audio: body.audio || null,
          };
          await this.ctx.storage.put("publisher", pub);
          if (typeof body.authHash === "string" && AUTH_RE.test(body.authHash)) {
            const existing = await this.ctx.storage.get("sfu_auth_hash");
            if (!existing) {
              await this.ctx.storage.put("sfu_auth_hash", body.authHash.toLowerCase());
            }
          }
          return Response.json(pub);
        }
      }
      if (url.pathname.endsWith("/sfu-guard") && request.method === "POST") {
        const body = await request.json().catch(() => ({}));
        const action = String(body.action || "").toLowerCase();
        const ip = String(body.ip || "unknown");
        if (!["publish", "play", "answer"].includes(action)) {
          return Response.json({ error: "action=publish|play|answer" }, { status: 400 });
        }
        if (!this.rateLimit(action, ip)) {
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
        // action === "answer"
        if (!storedSfuHash || !timingSafeEqualHex(storedSfuHash, authHash)) {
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
        sessions[sessionId] = now;
        const entries = Object.entries(sessions)
          .filter(([, ts]) => now - Number(ts) < SESSION_TTL_MS)
          .sort((a, b) => Number(b[1]) - Number(a[1]))
          .slice(0, MAX_STORED_SESSIONS);
        await this.ctx.storage.put("sfu_sessions", Object.fromEntries(entries));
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
