import { Room } from "./room.js";
import { Budget } from "./budget.js";
import {
  corsHeaders,
  json,
  parseRoomId,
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
      return new Response(null, { status: 204, headers: corsHeaders(origin) });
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

    const roomId = parseRoomId(url.pathname);
    if (roomId) {
      if (!ROOM_RE.test(roomId)) {
        return json({ error: "sala inválida" }, 400, origin);
      }
      const stub = env.ROOM.getByName(roomId);
      if (request.headers.get("Upgrade") === "websocket") {
        const role = parseRole(url);
        if (role.error) return json({ error: role.error }, 400, origin);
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
        endpoints: ["/health", "/r/:roomId?role=host|viewer"],
      },
      404,
      origin,
    );
  },
};
