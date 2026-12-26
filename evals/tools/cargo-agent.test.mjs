// Runs the real scripts/cargo-agent.ps1 against a stub cargo and checks what cargo receives.
import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";

const script = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../scripts/cargo-agent.ps1");
const opts = { skip: process.platform !== "win32", concurrency: true };

function run(psArgs) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "cargo-agent-test-"));
  const log = path.join(dir, "argv.json");
  fs.writeFileSync(path.join(dir, "stub.mjs"), `import fs from "node:fs"; fs.writeFileSync(${JSON.stringify(log)}, JSON.stringify({ argv: process.argv.slice(2), target: process.env.CARGO_TARGET_DIR ?? null, jobs: process.env.CARGO_BUILD_JOBS }));`);
  fs.writeFileSync(path.join(dir, "cargo.cmd"), `@"${process.execPath}" "%~dp0stub.mjs" %*\r\n`);
  // TEMP moves the build gate too, so a real build on this machine cannot block the test.
  const env = { ...process.env, TEMP: dir, TMP: dir };
  for (const k of Object.keys(env)) if (/^(path|cargo_target_dir|cargo_build_jobs|instscreen_shared_target)$/i.test(k)) delete env[k];
  env.PATH = `${dir};${process.env.PATH}`;
  return new Promise((resolve) => {
    const p = spawn("powershell", ["-NoProfile", "-ExecutionPolicy", "Bypass", ...psArgs], { env });
    let err = "";
    p.stderr.on("data", (d) => (err += d));
    p.on("close", (code) => {
      const got = fs.existsSync(log) ? JSON.parse(fs.readFileSync(log, "utf8")) : null;
      fs.rmSync(dir, { recursive: true, force: true });
      resolve({ code, err, ...got });
    });
  });
}
const file = (...a) => run(["-File", script, ...a]);

test("cargo-agent.ps1", opts, async (t) => {
  await Promise.all([
    t.test("-- -D warnings reaches cargo", async () => {
      const r = await file("clippy", "--all-targets", "--locked", "--", "-D", "warnings");
      assert.equal(r.code, 0, r.err);
      assert.deepEqual(r.argv, ["clippy", "--all-targets", "--locked", "--", "-D", "warnings"]);
    }),
    t.test("in-session call keeps the separator", async () => {
      const r = await run(["-Command", `& '${script}' -SharedTarget clippy --locked -- -D warnings; exit $LASTEXITCODE`]);
      assert.deepEqual(r.argv, ["clippy", "--locked", "--", "-D", "warnings"]);
      assert.ok(r.target);
    }),
    t.test("cargo's short flags are not swallowed", async () => {
      const r = await file("build", "-v", "-j", "3", "-p", "instscreen");
      assert.deepEqual(r.argv, ["build", "-v", "-j", "3", "-p", "instscreen"]);
    }),
    t.test("wrapper flags still work", async () => {
      const r = await file("-SharedTarget", "-Jobs", "3", "test", "--locked");
      assert.deepEqual(r.argv, ["test", "--locked"]);
      assert.equal(r.jobs, "3");
      assert.ok(r.target);
    }),
    t.test("no arguments is a usage error", async () => assert.equal((await file()).code, 2)),
  ]);
});
