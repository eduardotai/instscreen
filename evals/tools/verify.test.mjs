// scripts/verify.mjs in throwaway clones: which checks it picks, and that it goes red when it should.
import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn } from "node:child_process";
import { buildSandbox, profileFiles } from "../lib/sandbox.mjs";

const { NODE_TEST_CONTEXT: _, ...env } = process.env;
const verify = (dir, ...args) => new Promise((resolve) => {
  const p = spawn(process.execPath, ["scripts/verify.mjs", ...args], { cwd: dir, env });
  let out = "";
  p.stdout.on("data", (d) => (out += d));
  p.stderr.on("data", (d) => (out += d));
  p.on("close", (code) => resolve({ code, out }));
});
const picks = (r) => r.out.match(/checking: ([\w, ]+?)(?: \(|\n)/)[1];
const append = (c, f, s) => c.write(f, c.read(f) + s);

const cases = {
  "docs only: web tests": async (c) => { append(c, "README.md", "\n"); assert.equal(picks(await verify(c.dir, "--list")), "web"); },
  "worker change adds the worker": async (c) => { append(c, "worker/src/index.js", "\n"); assert.equal(picks(await verify(c.dir, "--list")), "web, worker"); },
  "a committed Rust change still counts": async (c) => { append(c, "src/stun.rs", "\n"); c.commit("x"); assert.equal(picks(await verify(c.dir, "--list")), "web, rust"); },
  "broken web code is red": async (c) => { c.write("web/relay.js", "syntax error here"); const r = await verify(c.dir); assert.equal(r.code, 1); assert.match(r.out, /FAIL {2}web tests/); },
  "untouched web code is green": async (c) => { const r = await verify(c.dir, "web"); assert.equal(r.code, 0, r.out); },
  "one-sided pub fn is red before any build": async (c) => {
    c.write("src/prio.rs", c.read("src/prio.rs").replace("impl HighResTimer {", "impl HighResTimer {\n    pub fn active() -> bool {\n        true\n    }\n"));
    const r = await verify(c.dir, "rust");
    assert.equal(r.code, 1);
    assert.match(r.out, /src\/prio\.rs adds pub `active`, but its twin src\/platform\/linux\/prio\.rs/);
    assert.doesNotMatch(r.out, /cargo/);
  },
  "unknown area is a usage error": async (c) => assert.equal((await verify(c.dir, "nope")).code, 2),
};

test("verify.mjs", { concurrency: true }, async (t) => {
  const files = profileFiles("worktree");
  await Promise.all(Object.entries(cases).map(([name, fn]) => t.test(name, async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "v-"));
    try { await fn(await buildSandbox(root, files)); } finally { fs.rmSync(root, { recursive: true, force: true, maxRetries: 5 }); }
  })));
});
