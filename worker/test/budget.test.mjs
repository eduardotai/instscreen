// Direct Budget.allow / settle / limitBytes tests. HTTP rate-limit coverage in
// sfu.test.mjs / relay_auth.test.mjs never calls allow() on the DO itself.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { DatabaseSync } from "node:sqlite";
import test, { describe } from "node:test";
import assert from "node:assert/strict";
import { startWorker } from "./support/worker.mjs";
import { monthKey, BUDGET_LIMIT_BYTES_DEFAULT } from "../src/protocol.js";

const SRC = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../src");

async function withBudget(bindings, run) {
  const m = startWorker({
    bindings: {
      REALTIME_APP_ID: "",
      REALTIME_APP_SECRET: "",
      ...bindings,
    },
  });
  try {
    const env = await m.getBindings();
    await run(env.BUDGET.getByName("global"));
  } finally {
    await m.dispose();
  }
}

async function assertAllowsThenBlocks(budget, action, ip, n) {
  for (let i = 0; i < n; i++) {
    assert.equal(await budget.allow(action, ip), true, `${action} #${i + 1} of ${n}`);
  }
  assert.equal(await budget.allow(action, ip), false, `${action} #${n + 1} blocked`);
}

test("allow uses default per-action minute limits", async () => {
  await withBudget({}, async (b) => {
    const ip = "ip-defaults";
    await assertAllowsThenBlocks(b, "publish", ip, 10);
    await assertAllowsThenBlocks(b, "play", ip, 30);
    await assertAllowsThenBlocks(b, "answer", ip, 30);
    await assertAllowsThenBlocks(b, "status", ip, 60);
    await assertAllowsThenBlocks(b, "unknown", ip, 10);
  });
});

test("allow honors SFU_RL_IP_* env overrides", async () => {
  await withBudget(
    {
      SFU_RL_IP_PUBLISH: "2",
      SFU_RL_IP_PLAY: "3",
      SFU_RL_IP_ANSWER: "4",
      SFU_RL_IP_STATUS: "5",
      SFU_RL_IP_PLAY_DAY: "50",
    },
    async (b) => {
      const ip = "ip-env";
      await assertAllowsThenBlocks(b, "publish", ip, 2);
      await assertAllowsThenBlocks(b, "play", ip, 3);
      await assertAllowsThenBlocks(b, "answer", ip, 4);
      await assertAllowsThenBlocks(b, "status", ip, 5);
    },
  );
});

test("allow buckets are per action and per ip", async () => {
  await withBudget({ SFU_RL_IP_PUBLISH: "2", SFU_RL_IP_PLAY: "2" }, async (b) => {
    assert.equal(await b.allow("publish", "ip-a"), true);
    assert.equal(await b.allow("publish", "ip-a"), true);
    assert.equal(await b.allow("publish", "ip-a"), false);
    // A different client is not stuck behind ip-a's publish cap.
    assert.equal(await b.allow("publish", "ip-b"), true);
    // A different action on ip-a is a different bucket.
    assert.equal(await b.allow("play", "ip-a"), true);
    assert.equal(await b.allow("answer", "ip-a"), true);
    assert.equal(await b.allow("play", "ip-a"), true);
    assert.equal(await b.allow("play", "ip-a"), false);
    assert.equal(await b.allow("play", "ip-b"), true);
  });
});

test("allow daily play cap defaults to 300 and is independent of the minute window", async () => {
  await withBudget({ SFU_RL_IP_PLAY: "400" }, async (b) => {
    await assertAllowsThenBlocks(b, "play", "ip-day", 300);
  });
});

test("allow daily play cap honors SFU_RL_IP_PLAY_DAY", async () => {
  await withBudget({ SFU_RL_IP_PLAY: "50", SFU_RL_IP_PLAY_DAY: "2" }, async (b) => {
    await assertAllowsThenBlocks(b, "play", "ip-day-env", 2);
    assert.equal(await b.allow("play", "ip-other"), true);
  });
});

test("settle: empty delta is a no-op, past refund is ignored, past overage hits this month, usage floors at 0", async () => {
  await withBudget({}, async (b) => {
    const cur = monthKey();
    assert.equal(await b.usedBytes(), 0);

    await b.settle(0, cur);
    await b.settle(NaN, cur);
    await b.settle("nope", cur);
    assert.equal(await b.usedBytes(), 0);

    await b.add(1000);
    assert.equal(await b.usedBytes(), 1000);

    await b.settle(-25, "2020-01");
    assert.equal(await b.usedBytes(), 1000);
    assert.equal(await b.usedBytes("2020-01"), 0);

    await b.settle(40, "2020-01");
    assert.equal(await b.usedBytes(), 1040);
    assert.equal(await b.usedBytes("2020-01"), 0);

    await b.settle(-10_000, cur);
    assert.equal(await b.usedBytes(), 0);
  });
});

test("limitBytes falls back to BUDGET_LIMIT_BYTES_DEFAULT when BUDGET_GB_LIMIT is missing or not > 0", async () => {
  const cases = [
    [{}, BUDGET_LIMIT_BYTES_DEFAULT],
    [{ BUDGET_GB_LIMIT: "0" }, BUDGET_LIMIT_BYTES_DEFAULT],
    [{ BUDGET_GB_LIMIT: "-3" }, BUDGET_LIMIT_BYTES_DEFAULT],
    [{ BUDGET_GB_LIMIT: "abc" }, BUDGET_LIMIT_BYTES_DEFAULT],
    [{ BUDGET_GB_LIMIT: "2" }, 2e9],
  ];
  for (const [bindings, want] of cases) {
    await withBudget(bindings, async (b) => {
      assert.equal((await b.snapshot()).limit_bytes, want, JSON.stringify(bindings));
    });
  }
});

// Date.now() runs inside the DO isolate, so Miniflare cannot fake the 60 s window
// or the UTC day without a product-code clock. These cases instantiate Budget in
// this process against node:sqlite (same statements) and stub Date.now here.
let BudgetClass;
async function loadBudgetClass() {
  if (BudgetClass) return BudgetClass;
  const rewritten = fs
    .readFileSync(path.join(SRC, "budget.js"), "utf8")
    .replace(
      'import { DurableObject } from "cloudflare:workers";\n',
      "class DurableObject { constructor(ctx, env) { this.ctx = ctx; this.env = env; } }\n",
    )
    .replace('from "./protocol.js"', `from ${JSON.stringify(pathToFileURL(path.join(SRC, "protocol.js")).href)}`);
  const file = path.join(os.tmpdir(), `instscreen-budget-unit-${process.pid}.mjs`);
  fs.writeFileSync(file, rewritten);
  ({ Budget: BudgetClass } = await import(pathToFileURL(file).href));
  return BudgetClass;
}

function sqlite(db) {
  return {
    exec(query, ...params) {
      const stmt = db.prepare(query);
      if (/^\s*SELECT\b/i.test(query)) return { toArray: () => stmt.all(...params) };
      stmt.run(...params);
      return { toArray: () => [] };
    },
  };
}

function playRows(db) {
  return db.prepare("SELECT day, ip, n FROM plays ORDER BY ip").all().map((r) => ({
    day: r.day,
    ip: r.ip,
    n: r.n,
  }));
}

async function unitBudget(env = {}) {
  const Klass = await loadBudgetClass();
  const db = new DatabaseSync(":memory:");
  return { budget: new Klass({ storage: { sql: sqlite(db) } }, env), db, Klass };
}

async function withFakeNow(epochMs, run) {
  const orig = Date.now;
  let now = epochMs;
  Date.now = () => now;
  try {
    await run({
      advance(ms) {
        now += ms;
      },
    });
  } finally {
    Date.now = orig;
  }
}

// Date.now is process-global; these must not overlap each other.
describe("Budget clock and SQLite (in-process)", { concurrency: false }, () => {
  test("allow minute window resets after 60 s (fake Date.now)", async () => {
    await withFakeNow(Date.parse("2026-06-15T12:00:00.000Z"), async (clock) => {
      const { budget } = await unitBudget({ SFU_RL_IP_PUBLISH: "2" });
      assert.equal(await budget.allow("publish", "ip"), true);
      assert.equal(await budget.allow("publish", "ip"), true);
      assert.equal(await budget.allow("publish", "ip"), false);
      clock.advance(59_999);
      assert.equal(await budget.allow("publish", "ip"), false);
      clock.advance(1);
      assert.equal(await budget.allow("publish", "ip"), true);
      assert.equal(await budget.allow("publish", "ip"), true);
      assert.equal(await budget.allow("publish", "ip"), false);
    });
  });

  test("allow daily play cap persists in SQL across a new Budget instance", async () => {
    const { budget, db, Klass } = await unitBudget({
      SFU_RL_IP_PLAY: "50",
      SFU_RL_IP_PLAY_DAY: "2",
    });
    assert.equal(await budget.allow("play", "ip"), true);
    assert.equal(await budget.allow("play", "ip"), true);
    assert.equal(await budget.allow("play", "ip"), false);
    // Eviction drops the in-memory minute map; the plays row must still block.
    const again = new Klass({ storage: { sql: sqlite(db) } }, { SFU_RL_IP_PLAY: "50", SFU_RL_IP_PLAY_DAY: "2" });
    assert.equal(await again.allow("play", "ip"), false);
    assert.equal(await again.allow("play", "other"), true);
  });

  test("allow deletes old-day play rows on the first play of a new UTC day", async () => {
    await withFakeNow(Date.parse("2026-06-15T12:00:00.000Z"), async (clock) => {
      const { budget, db } = await unitBudget({ SFU_RL_IP_PLAY: "50", SFU_RL_IP_PLAY_DAY: "10" });
      assert.equal(await budget.allow("play", "ip-a"), true);
      assert.equal(await budget.allow("play", "ip-b"), true);
      assert.deepEqual(playRows(db), [
        { day: "2026-06-15", ip: "ip-a", n: 1 },
        { day: "2026-06-15", ip: "ip-b", n: 1 },
      ]);
      clock.advance(24 * 60 * 60 * 1000);
      assert.equal(await budget.allow("play", "ip-a"), true);
      assert.deepEqual(playRows(db), [{ day: "2026-06-16", ip: "ip-a", n: 1 }]);
    });
  });
});
