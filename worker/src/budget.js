import { DurableObject } from "cloudflare:workers";
import { monthKey, BUDGET_LIMIT_BYTES_DEFAULT } from "./protocol.js";

const RATE_WINDOW_MS = 60_000;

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
    // Daily relay plays per client. `ip` is a keyed hash that changes every day, never the address.
    this.ctx.storage.sql.exec(
      `CREATE TABLE IF NOT EXISTS plays (
         day TEXT NOT NULL,
         ip TEXT NOT NULL,
         n INTEGER NOT NULL,
         PRIMARY KEY (day, ip)
       )`,
    );
    this.buckets = new Map();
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

  /**
   * Per-client limit shared by every room (a per-room limit resets with an invented room name).
   * Minute windows live in memory; the daily play cap survives eviction.
   */
  async allow(action, ip) {
    const now = Date.now();
    const env = this.env;
    const max = {
      publish: Number(env.SFU_RL_IP_PUBLISH) || 10,
      play: Number(env.SFU_RL_IP_PLAY) || 30,
      answer: Number(env.SFU_RL_IP_ANSWER) || 30,
      status: Number(env.SFU_RL_IP_STATUS) || 60,
    }[action] ?? 10;
    if (this.buckets.size > 4096) {
      for (const [k, v] of this.buckets) if (now >= v.resetAt) this.buckets.delete(k);
    }
    const key = `${action}:${ip}`;
    let b = this.buckets.get(key);
    if (!b || now >= b.resetAt) {
      b = { count: 0, resetAt: now + RATE_WINDOW_MS };
      this.buckets.set(key, b);
    }
    if (b.count >= max) return false;
    if (action === "play") {
      const day = new Date(now).toISOString().slice(0, 10);
      const sql = this.ctx.storage.sql;
      const row = sql.exec("SELECT n FROM plays WHERE day = ? AND ip = ?", day, ip).toArray()[0];
      const n = row ? Number(row.n) : 0;
      if (n >= (Number(env.SFU_RL_IP_PLAY_DAY) || 300)) return false;
      if (!row) sql.exec("DELETE FROM plays WHERE day <> ?", day);
      sql.exec(
        "INSERT INTO plays (day, ip, n) VALUES (?, ?, 1) ON CONFLICT(day, ip) DO UPDATE SET n = n + 1",
        day,
        ip,
      );
    }
    b.count += 1;
    return true;
  }

  /** Correct an earlier reservation (either sign). Refunds only apply to the current month;
   * positive overages from sessions spanning UTC month-end are billed to the current month. */
  async settle(delta, month) {
    const n = Math.trunc(Number(delta) || 0);
    if (!n) return;
    const cur = monthKey();
    if (month !== cur && n < 0) return;
    const target = month === cur ? month : cur;
    this.ctx.storage.sql.exec(
      `INSERT INTO usage (month, bytes) VALUES (?, MAX(0, ?))
       ON CONFLICT(month) DO UPDATE SET bytes = MAX(0, bytes + ?)`,
      target,
      n,
      n,
    );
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
