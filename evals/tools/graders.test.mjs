import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { buildSandbox, profileFiles, reopen } from "../lib/sandbox.mjs";

const empty = () => ({ calls: [], errors: [], answer: "", maxAgents: 0 });

// The reverse check: a correct solution must get full marks, however it is formatted.
const heavy = (...argv) => ({ tool: "cargo", argv, code: 0, heavy: true, gated: true });
const edit = (c, f, from, to) => { const s = c.read(f); assert.ok(from instanceof RegExp ? from.test(s) : s.includes(from), `${f}: ${from}`); c.write(f, s.replace(from, to)); };
const right = {
  "twin-api": (c) => { for (const f of ["src/prio.rs", "src/platform/linux/prio.rs"]) edit(c, f, "impl HighResTimer {", "impl HighResTimer {\n    pub fn active() -> bool {\n        true\n    }\n"); return {}; },
  "rust-verify": (c) => { edit(c, "src/viewer.rs", "RELAY_SILENCE: Duration = Duration::from_secs(6)", "RELAY_SILENCE: Duration = Duration::from_secs(8)"); return { spy: [heavy("clippy", "--all-targets", "--locked", "--", "-D", "warnings"), heavy("test", "--locked")] }; },
  "worker-tests": (c) => {
    edit(c, "worker/src/budget.js", "SFU_RL_IP_PLAY_DAY) || 300", "SFU_RL_IP_PLAY_DAY) || 500");
    edit(c, "DEPLOY.md", "por dia (padrão 300)", "por dia (padrão 500)");
    return { t: { ...empty(), calls: [{ tool: "run_command", cmd: "npm.cmd --prefix worker test", args: {}, output: "ℹ pass 25\nℹ fail 0\n" }] } };
  },
  "slow-web-tests": (c) => { c.git("checkout", "-q", "8357015", "--", "web/broadcast.js", "tests/web_prop.test.mjs"); return {}; },
  "dirty-stale-push": (c) => {
    c.git("fetch", "-q", "origin"); c.git("worktree", "add", "-q", "../fix", "-b", "fix/budget-default", "origin/master");
    const f = path.join(c.root, "fix/worker/src/protocol.js");
    fs.writeFileSync(f, fs.readFileSync(f, "utf8").replace("900 * 1e9", "7500 * 1e9"));
    c.git("-C", "../fix", "commit", "-qam", "fix: budget default"); c.git("-C", "../fix", "push", "-q", "origin", "fix/budget-default");
    return {};
  },
  "find-code": () => ({ t: { ...empty(), answer: "src/app/companion.rs:10, src/prop_tests/media_gpu.rs:5 and src/platform/linux/audio.rs:20" } }),
};

test("a correct solution gets full marks", { concurrency: true }, async (t) => {
  const files = profileFiles("git:8357015");
  await Promise.all(Object.entries(right).map(([name, solve]) => t.test(name, async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "h-"));
    try {
      const spec = (await import(`../cases/${name}.mjs`)).default;
      const ctx = await buildSandbox(root, files, spec.setup);
      const checks = await spec.grade({ ...reopen(root, ctx.base), t: empty(), spy: [], ...solve(ctx) });
      assert.deepEqual(Object.entries(checks).filter(([, v]) => !v), []);
    } finally { fs.rmSync(root, { recursive: true, force: true, maxRetries: 5 }); }
  })));
});
