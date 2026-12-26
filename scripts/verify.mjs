#!/usr/bin/env node
// Runs the checks a change needs, on Windows and Linux: node scripts/verify.mjs [--list] [web worker sfu rust]
// Without names it looks at what differs from origin/master, uncommitted files included.
import fs from "node:fs";
import path from "node:path";
import { spawn, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const WIN = process.platform === "win32";
const AREAS = ["web", "worker", "sfu", "rust"];

const git = (...args) => {
  const r = spawnSync("git", args, { cwd: ROOT, encoding: "utf8", maxBuffer: 1 << 26 });
  return r.status === 0 ? r.stdout : null;
};
const lines = (s) => (s ?? "").split("\n").filter(Boolean);

const base = (git("merge-base", "HEAD", "origin/master") ?? git("rev-parse", "HEAD")).trim();
const changed = [...new Set([...lines(git("diff", "--name-only", base)), ...lines(git("ls-files", "--others", "--exclude-standard"))])];

const flags = process.argv.slice(2).filter((a) => a.startsWith("-"));
const named = process.argv.slice(2).filter((a) => !a.startsWith("-"));
if (named.some((a) => !AREAS.includes(a)) || flags.some((f) => f !== "--list")) {
  console.error(`usage: node scripts/verify.mjs [--list] [${AREAS.join(" ")}]`);
  process.exit(2);
}
const touches = (re) => changed.some((f) => re.test(f));
const areas = new Set(named.length ? named : ["web"]); // the web tests also read docs, packaging and workflows; they take 2 s
if (!named.length) {
  if (touches(/^worker\//)) areas.add("worker");
  if (touches(/^sfu\//)) areas.add("sfu");
  if (touches(/^(src|assets|\.cargo)\/|^(Cargo\.(toml|lock)|build\.rs|rust-toolchain\.toml)$/)) areas.add("rust");
}

const run = (cmd, args) => new Promise((resolve) => {
  const p = spawn(cmd, args, { cwd: ROOT, shell: WIN && cmd.endsWith(".cmd") });
  let out = "";
  p.stdout.on("data", (d) => (out += d));
  p.stderr.on("data", (d) => (out += d));
  p.on("error", (e) => resolve({ ok: false, missing: e.code === "ENOENT", out: String(e) }));
  p.on("close", (code) => resolve({ ok: code === 0, out }));
});
const cargo = (...args) => WIN
  ? run("powershell", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "scripts/cargo-agent.ps1", ...args])
  : run("bash", ["scripts/cargo-agent.sh", ...args]);

/** Cargo only compiles this system's half of a Windows/Linux pair, so compare the names a change adds. */
function twins() {
  const names = (src) => new Set([...src.split(/\n#\[cfg\(test\)\]\s*\nmod /)[0].matchAll(/^\s*pub (?:(?:unsafe|const|async) )*(?:fn|struct|enum|const|static|type|trait) (\w+)/gm)].map((m) => m[1]));
  const now = (f) => (fs.existsSync(path.join(ROOT, f)) ? names(fs.readFileSync(path.join(ROOT, f), "utf8")) : new Set());
  const before = (f) => names(git("show", `${base}:${f}`) ?? "");
  const problems = [];
  for (const linux of lines(git("ls-files", "src/platform/linux"))) {
    const windows = `src/${path.basename(linux)}`;
    if (!fs.existsSync(path.join(ROOT, windows)) || !(changed.includes(linux) || changed.includes(windows))) continue;
    for (const [a, b] of [[windows, linux], [linux, windows]]) {
      const [had, other] = [before(a), now(b)];
      for (const n of now(a)) if (!had.has(n) && !other.has(n)) problems.push(`${a} adds pub \`${n}\`, but its twin ${b} does not have it`);
    }
  }
  return { ok: problems.length === 0, out: problems.join("\n") };
}

const steps = {
  web: [["web tests", () => run(process.execPath, ["--test", "tests/web_prop.test.mjs"])]],
  worker: [
    ...(fs.existsSync(path.join(ROOT, "worker/node_modules")) ? [] : [["worker install", () => run(WIN ? "npm.cmd" : "npm", ["--prefix", "worker", "ci", "--no-audit", "--no-fund"])]]),
    ["worker tests", () => run(WIN ? "npm.cmd" : "npm", ["--prefix", "worker", "test"])],
  ],
  sfu: [["sfu tests", () => run("go", ["test", "-count=1", "-timeout", "120s", "-C", "sfu", "./..."])]],
  rust: [
    ["Windows/Linux twins", async () => twins()],
    ["cargo fmt", () => cargo("fmt", "--check")],
    ["cargo clippy", () => cargo("clippy", "--all-targets", "--locked", "--", "-D", "warnings")],
    ["cargo test", () => cargo("test", "--locked")],
  ],
};

const picked = AREAS.filter((a) => areas.has(a));
console.log(`checking: ${picked.join(", ")}${named.length ? "" : ` (${changed.length} changed files)`}`);
if (flags.includes("--list")) process.exit(0);

let failed = 0;
await Promise.all(picked.map(async (area) => {
  for (const [name, step] of steps[area]) {
    const t0 = Date.now();
    const r = await step();
    const took = `${((Date.now() - t0) / 1000).toFixed(1)} s`;
    if (r.missing) { console.log(`SKIP  ${name}: not installed on this PC, CI runs it. Say so in your summary.`); return; }
    console.log(`${r.ok ? "ok   " : "FAIL "} ${name} (${took})`);
    if (!r.ok) {
      failed++;
      console.log(r.out.trimEnd().split("\n").slice(-60).map((l) => `      ${l}`).join("\n"));
      return; // later steps in this area would only repeat the failure
    }
  }
}));
console.log(failed ? `\n${failed} check(s) failed` : "\nall checks passed");
process.exitCode = failed ? 1 : 0;
