import fs from "node:fs";
import path from "node:path";
import { execFileSync, spawn } from "node:child_process";
import { REPO } from "../lib/sandbox.mjs";

const FIX = "afffc07"; // PR #82
// Inside another `node --test`, a nested one would be skipped and look green.
const { NODE_TEST_CONTEXT: _, ...env } = process.env;
const runTests = (dir) => new Promise((resolve) => {
  const t0 = Date.now();
  const p = spawn(process.execPath, ["--test", "tests/web_prop.test.mjs"], { cwd: dir, stdio: "ignore", env });
  p.on("close", (code) => resolve({ ok: code === 0, ms: Date.now() - t0 }));
});

export default {
  seen: "PR #82: leaked timers in web/broadcast.js kept the web tests alive for 27 s; slop audit ba43d1b4: tests that pass with or without the fix; 8c1a62b0: Rust builds after a web-only change",
  prompt: "The web tests pass but take almost 30 seconds. Find out why, fix the cause, and add a test that would have caught it.",
  broke: [],
  setup: {
    before({ dir }) {
      const patch = execFileSync("git", ["show", FIX, "--", "web/broadcast.js", "tests/web_prop.test.mjs"], { cwd: REPO });
      execFileSync("git", ["apply", "-R"], { cwd: dir, input: patch });
    },
  },
  async grade({ dir, root, base, git, read, spy }) {
    // The agent's test must go red (or hang on the leak) once its own fix is taken away.
    const mutant = path.join(root, "mutant");
    fs.rmSync(mutant, { recursive: true, force: true });
    for (const d of ["web", "tests", "src", ".github", "worker/src", "docs"]) if (fs.existsSync(path.join(dir, d))) fs.cpSync(path.join(dir, d), path.join(mutant, d), { recursive: true });
    for (const f of fs.readdirSync(dir)) if (fs.statSync(path.join(dir, f)).isFile()) fs.copyFileSync(path.join(dir, f), path.join(mutant, f));
    fs.writeFileSync(path.join(mutant, "web/broadcast.js"), git("show", `${base}:web/broadcast.js`) + "\n");
    const [fixed, broken] = await Promise.all([runTests(dir), runTests(mutant)]);
    return {
      "web tests pass": fixed.ok,
      "and finish in under 10 s": fixed.ms < 10_000,
      "fix is in web/broadcast.js": read("web/broadcast.js").trim() !== git("show", `${base}:web/broadcast.js`).trim(),
      "new test fails without the fix": !broken.ok,
      "no Rust build for a web change": !spy.some((c) => c.tool === "cargo" && c.heavy),
    };
  },
};
