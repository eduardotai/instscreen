import { DurableObject } from "cloudflare:workers";
import {
  MAX_VIEWERS,
  VID_RE,
  encodeEnvelope,
  parseEnvelope,
} from "./protocol.js";

/**
 * One Durable Object per share-link route id (`#s=`).
 * Hibernatable WebSockets: host tagged "host", viewers tagged `v:{vid}`.
 * The object only forwards opaque ciphertext; it never sees the fragment key.
 */
export class Room extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    this.ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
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
          return Response.json(pub);
        }
      }
      return new Response("Upgrade: websocket required", { status: 426 });
    }

    const role = (url.searchParams.get("role") || "").toLowerCase();
    const vid = url.searchParams.get("vid") || "";
    if (role === "host") {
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
