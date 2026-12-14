import { DurableObject } from "cloudflare:workers";
import { monthKey, BUDGET_LIMIT_BYTES_DEFAULT } from "./protocol.js";

/**
 * Singleton Durable Object that tracks estimated Realtime SFU egress for the
 * current UTC month. New relay sessions are refused near the free-tier cap.
 */
export class Budget extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    this.ctx.storage.sql.exec(
      `CREATE TABLE IF NOT EXISTS usage (
         month TEXT PRIMARY KEY,
         bytes INTEGER NOT NULL
       )`,
    );
  }

  limitBytes() {
    const n = Number(this.env.BUDGET_GB_LIMIT);
    if (Number.isFinite(n) && n > 0) return n * 1e9;
    return BUDGET_LIMIT_BYTES_DEFAULT;
  }

  async usedBytes(month = monthKey()) {
    const row = this.ctx.storage.sql
      .exec("SELECT bytes FROM usage WHERE month = ?", month)
      .toArray()[0];
    return row ? Number(row.bytes) || 0 : 0;
  }

  async snapshot() {
    const month = monthKey();
    const used = await this.usedBytes(month);
    const limit = this.limitBytes();
    return {
      month,
      used_bytes: used,
      limit_bytes: limit,
      ok: used < limit,
      remaining_bytes: Math.max(0, limit - used),
    };
  }

  /** Add `bytes` of estimated egress. Returns the snapshot after the add. */
  async add(bytes) {
    const n = Math.max(0, Math.floor(Number(bytes) || 0));
    const month = monthKey();
    const used = await this.usedBytes(month);
    const next = used + n;
    this.ctx.storage.sql.exec(
      `INSERT INTO usage (month, bytes) VALUES (?, ?)
       ON CONFLICT(month) DO UPDATE SET bytes = excluded.bytes`,
      month,
      next,
    );
    const limit = this.limitBytes();
    return {
      month,
      used_bytes: next,
      limit_bytes: limit,
      ok: next < limit,
      remaining_bytes: Math.max(0, limit - next),
    };
  }

  async fetch(request) {
    const url = new URL(request.url);
    if (request.method === "GET") {
      return Response.json(await this.snapshot());
    }
    if (request.method === "POST" && url.pathname.endsWith("/add")) {
      const body = await request.json().catch(() => ({}));
      return Response.json(await this.add(body.bytes));
    }
    return new Response("not found", { status: 404 });
  }
}
