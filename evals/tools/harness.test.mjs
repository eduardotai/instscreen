// Checks the harness without spending quota: sandboxes, shims and every grader, with no agent involved.
import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { classify } from "../lib/transcript.mjs";
import { buildSandbox, profileFiles, reopen, REPO } from "../lib/sandbox.mjs";

const empty = () => ({ calls: [], errors: [], answer: "", maxAgents: 0 });

test("an agent that does nothing never gets full marks", { concurrency: true }, async (t) => {
  const files = profileFiles("git:8357015");
  const names = fs.readdirSync(path.join(REPO, "evals/cases")).map((f) => f.slice(0, -4));
  await Promise.all(names.map((name) => t.test(name, async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "h-"));
    try {
      const spec = (await import(`../cases/${name}.mjs`)).default;
      const ctx = await buildSandbox(root, files, spec.setup);
      const checks = await spec.grade({ ...reopen(root, ctx.base), t: empty(), spy: [] });
      assert.ok(Object.values(checks).some((v) => v === false), JSON.stringify(checks));
      assert.ok(!fs.existsSync(path.join(ctx.dir, "evals")), "evals/ must not be visible to the agent");
    } finally { fs.rmSync(root, { recursive: true, force: true, maxRetries: 5 }); }
  })));
});

test("errors are sorted by cause", () => {
  assert.equal(classify("PowerShell", "npm : O arquivo C:\\x\\npm.ps1 nao pode ser\n PSSecurityException"), "npm-ps1-blocked");
  assert.equal(classify("PowerShell", "rg : O termo 'rg' ... CommandNotFoundException"), "missing-tool");
  assert.equal(classify("PowerShell", "Command exited with code 1. Command output:\nFalse\n"), "false-red");
  assert.equal(classify("PowerShell", "✖ my test (1ms)\n Error: boom"), "test-red");
  assert.equal(classify("Read", "file does not exist"), "wrong-path");
  assert.equal(classify("PowerShell", "bash: -c: line 1: unexpected EOF while looking for matching `\"'"), "shell-quoting");
});
