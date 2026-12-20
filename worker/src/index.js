import { Room } from "./room.js";
import { Budget } from "./budget.js";
import { handleSfu } from "./sfu.js";
import {
  corsHeaders,
  json,
  parseRoomPath,
  parseRole,
  ROOM_RE,
} from "./protocol.js";

export { Room, Budget };

function budgetStub(env) {
  return env.BUDGET.getByName("global");
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const origin = request.headers.get("Origin") || "*";

    if (request.method === "OPTIONS") {
      return new Response(null, {
        status: 204,
        headers: corsHeaders(origin, request.headers.get("Access-Control-Request-Headers")),
      });
    }

    if (url.pathname === "/health" && request.method === "GET") {
      const sfu = Boolean(env.REALTIME_APP_ID && env.REALTIME_APP_SECRET);
      let budget = null;
      if (sfu) {
        try {
          budget = await budgetStub(env).snapshot();
        } catch {
          budget = { ok: false };
        }
      }
      return json(
        {
          ok: true,
          sfu,
          budget_ok: budget ? budget.ok : true,
        },
        200,
        origin,
      );
    }

    if (url.pathname === "/budget" && request.method === "GET") {
      const snap = await budgetStub(env).snapshot();
      return json(snap, 200, origin);
    }

    const path = parseRoomPath(url.pathname);
    if (path) {
      if (!ROOM_RE.test(path.roomId)) {
        return json({ error: "sala inválida" }, 400, origin);
      }
      if (path.sfu) {
        try {
          return await handleSfu(request, env, path.roomId, origin);
        } catch (e) {
          const status = e.status && e.status >= 400 ? e.status : 502;
          return json({ error: e.message || "sfu" }, status, origin);
        }
      }
      const stub = env.ROOM.getByName(path.roomId);
      if (request.headers.get("Upgrade") === "websocket") {
        const role = parseRole(url);
        if (role.error) return json({ error: role.error }, role.status || 400, origin);
        return stub.fetch(request);
      }
      if (request.method === "GET") {
        return stub.fetch(new Request("https://room/status", { method: "GET" }));
      }
      return json({ error: "Upgrade: websocket" }, 426, origin);
    }

    return json(
      {
        error: "not found",
        endpoints: ["/health", "/r/:roomId?role=host|viewer", "/r/:roomId/sfu"],
      },
      404,
      origin,
    );
  },
};
