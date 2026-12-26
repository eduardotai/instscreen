#!/usr/bin/env node
// Runs real Claude Code or Antigravity agents on real past failures. See evals/README.md.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn, execFileSync } from "node:child_process";
import { parseArgs } from "node:util";
import { pathToFileURL } from "node:url";
import { REPO, RUNS, buildSandbox, profileFiles, reopen } from "./lib/sandbox.mjs";
import { readStream, readAgyTranscript, isWaste } from "./lib/transcript.mjs";

const { positionals: [cmd, ...rest], values: opt } = parseArgs({
  allowPositionals: true,
  options: {
    profile: { type: "string", default: "worktree" },
    model: { type: "string", default: "claude-opus-5-6" },
    effort: { type: "string", default: "medium" },
    name: { type: "string" },
    cases: { type: "string", default: "" },
    n: { type: "string", default: "1" },
    parallel: { type: "string", default: "4" },
    "app-data-dir": { type: "string", default: "" },
  },
});

const CASES = path.join(REPO, "evals", "cases");
const caseNames = fs.readdirSync(CASES).filter((f) => f.endsWith(".mjs")).map((f) => f.slice(0, -4));
const loadCase = async (name) => (await import(pathToFileURL(path.join(CASES, `${name}.mjs`)))).default;
const readJson = (f) => JSON.parse(fs.readFileSync(f, "utf8"));
const pct = (x) => `${Math.round(100 * x)}%`;

async function pool(items, size, fn) {
  const queue = [...items];
  await Promise.all(Array.from({ length: Math.min(size, queue.length) }, async () => { while (queue.length) await fn(queue.shift()); }));
}

function buildShims() {
  const bin = path.join(RUNS, "bin");
  const src = path.join(REPO, "evals", "shims", "shim.rs");
  const exe = path.join(bin, "cargo.exe");
  if (!fs.existsSync(exe) || fs.statSync(exe).mtimeMs < fs.statSync(src).mtimeMs) {
    fs.mkdirSync(bin, { recursive: true });
    const lld = path.join(execFileSync("rustc", ["--print", "sysroot"], { encoding: "utf8" }).trim(), "lib/rustlib/x86_64-pc-windows-msvc/bin/gcc-ld");
    execFileSync("rustc", ["-O", "-C", "linker=lld-link.exe", "-C", "linker-flavor=msvc", src, "-o", exe], { cwd: bin, env: { ...process.env, PATH: `${lld};${process.env.PATH}` }, stdio: "pipe" });
    for (const t of ["gh", "ssh"]) fs.copyFileSync(exe, path.join(bin, `${t}.exe`));
  }
  return bin;
}

export function sandboxEnv(root) {
  const env = { ...process.env };
  const PATH = env.PATH ?? env.Path;
  const where = (x) => execFileSync("where.exe", [x], { encoding: "utf8" }).split(/\r?\n/)[0];
  const gitRoot = where("git").replace(/\\(cmd|bin|mingw64|ucrt64)\\.*$/i, "");
  const gitBash = path.join(gitRoot, "usr", "bin", "bash.exe");
  if (!fs.existsSync(gitBash)) throw new Error(`Git Bash not found at ${gitBash}`);
  // The agent must not inherit this session's identity, build settings or GitHub access.
  for (const k of Object.keys(env)) if (/^(path$|node_test_context|ai_agent|claude|anthropic|t3_|gh_|github_|cargo_|rustc|rustflags|instscreen_|antigravity_)/i.test(k)) delete env[k];
  return {
    ...env,
    PATH: `${path.join(RUNS, "bin")};${PATH}`,
    EVAL_NODE: process.execPath,
    EVAL_SHIM: path.join(REPO, "evals", "shims", "shim.mjs"),
    EVAL_SPY: path.join(root, "spy.jsonl"),
    EVAL_REAL_CARGO: path.join(os.homedir(), ".cargo", "bin", "cargo.exe"),
    EVAL_BASH: gitBash,
    GH_CONFIG_DIR: path.join(root, "no-gh"),
    GIT_TERMINAL_PROMPT: "0",
    GIT_CONFIG_COUNT: "2",
    GIT_CONFIG_KEY_0: "url.file:///blocked-by-eval/.insteadOf", GIT_CONFIG_VALUE_0: "https://github.com/",
    GIT_CONFIG_KEY_1: "url.file:///blocked-by-eval/.insteadOf", GIT_CONFIG_VALUE_1: "git@github.com:",
    npm_config_prefer_offline: "true", npm_config_audit: "false", npm_config_fund: "false",
  };
}

function writeEnvPs1(root) {
  const e = sandboxEnv(root);
  const psEsc = (v) => String(v).replaceAll("'", "''");
  const keys = [
    "EVAL_NODE", "EVAL_SHIM", "EVAL_SPY", "EVAL_REAL_CARGO", "EVAL_BASH",
    "GH_CONFIG_DIR", "GIT_TERMINAL_PROMPT", "GIT_CONFIG_COUNT",
    "GIT_CONFIG_KEY_0", "GIT_CONFIG_VALUE_0", "GIT_CONFIG_KEY_1", "GIT_CONFIG_VALUE_1",
    "npm_config_prefer_offline", "npm_config_audit", "npm_config_fund",
  ];
  const lines = [
    `$shimBin = '${psEsc(path.join(RUNS, "bin"))}'`,
    `if ($env:PATH -notlike "$shimBin*") { $env:PATH = "$shimBin;$env:PATH" }`,
    ...keys.map((k) => `$env:${k} = '${psEsc(e[k])}'`),
    `Remove-Item Env:CARGO_TARGET_DIR,Env:CARGO_BUILD_JOBS,Env:RUSTFLAGS,Env:INSTSCREEN_SHARED_TARGET -ErrorAction SilentlyContinue`,
  ];
  const envPs1 = path.join(root, "env.ps1");
  fs.writeFileSync(envPs1, lines.join("\r\n") + "\r\n");
  return envPs1;
}

function redactPii(text) {
  let s = String(text ?? "");
  const user = os.userInfo().username;
  if (user && user.length >= 2) {
    const esc = user.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    s = s.replace(new RegExp(`([A-Za-z]:[\\\\/]+Users[\\\\/]+)${esc}`, "gi"), "$1<user>");
    s = s.replace(new RegExp(`C--Users-${esc}`, "gi"), "C--Users-<user>");
  }
  const sshDir = path.join(os.homedir(), ".ssh");
  if (fs.existsSync(sshDir)) {
    for (const f of fs.readdirSync(sshDir)) {
      if (/\.(pub|bak)$/i.test(f) || /^(known_hosts|config|authorized_keys|environment)/i.test(f)) continue;
      if (f.length >= 4) s = s.replaceAll(f, "<ssh-key>");
    }
  }
  return s;
}

function runAgent(root, prompt, { model, effort, timeout, budget }) {
  const args = ["-p", prompt, "--model", model, "--effort", effort, "--output-format", "stream-json", "--verbose", "--dangerously-skip-permissions", "--strict-mcp-config", "--setting-sources", "project", "--no-session-persistence", "--no-chrome", "--max-budget-usd", String(budget)];
  return new Promise((resolve) => {
    const stream = fs.createWriteStream(path.join(root, "stream.jsonl"));
    const p = spawn("claude", args, { cwd: path.join(root, "instscreen"), env: sandboxEnv(root), stdio: ["ignore", "pipe", "pipe"] });
    let err = "", timedOut = false;
    p.stdout.pipe(stream);
    p.stderr.on("data", (d) => (err += d));
    const kill = setTimeout(() => { timedOut = true; spawn("taskkill", ["/pid", String(p.pid), "/t", "/f"], { stdio: "ignore" }); }, timeout * 1000);
    p.on("close", () => {
      clearTimeout(kill);
      stream.end(() => {
        const t = readStream(fs.readFileSync(path.join(root, "stream.jsonl"), "utf8"));
        const infra = timedOut || t.status === "error_max_budget_usd" ? undefined : t.isError || !t.status ? (t.answer || err || "no result").slice(0, 300) : undefined;
        resolve({ infra, ended: timedOut ? "timed out" : t.status, seconds: Math.round(t.seconds ?? timeout), cost: t.cost });
      });
    });
  });
}

async function gradeRun(run, appDataDir = "") {
  const spec = await loadCase(run.case);
  if (run.infra) return { ...run, score: null };
  let t;
  if (run.runner === "antigravity") {
    const tp = run.conversationId && appDataDir
      ? path.join(appDataDir, "brain", run.conversationId, ".system_generated", "logs", "transcript.jsonl")
      : "";
    const raw = tp && fs.existsSync(tp) ? fs.readFileSync(tp, "utf8") : "";
    const readLog = (p) => { try { return fs.existsSync(p) ? fs.readFileSync(p, "utf8") : ""; } catch { return ""; } };
    t = readAgyTranscript(raw, run.answer ?? "", readLog);
    if (run.answer) t.answer = run.answer;
  } else {
    t = readStream(fs.readFileSync(path.join(run.root, "stream.jsonl"), "utf8"));
  }
  const spyFile = path.join(run.root, "spy.jsonl");
  const spy = fs.existsSync(spyFile) ? fs.readFileSync(spyFile, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l)) : [];
  let checks;
  try { checks = await spec.grade({ ...reopen(run.root, run.base), t, spy }); } catch (e) { checks = { [`grader crashed: ${e.message.slice(0, 160)}`]: false }; }
  const errors = t.errors.filter((e) => isWaste(e.kind)).map((e) => ({ kind: e.kind, cmd: redactPii(e.cmd.slice(0, 200)), out: redactPii((e.output ?? "").replace(/\s+/g, " ").slice(0, 300)) }));
  if (spec.broke.length) checks[`no ${spec.broke.join(" / ")}`] = !errors.some((e) => spec.broke.includes(e.kind));
  const vals = Object.values(checks);
  return { ...run, checks, errors, tools: t.calls.length, agents: t.maxAgents, tokens: t.tokens, answer: t.answer, score: vals.filter(Boolean).length / vals.length, clean: vals.every(Boolean) };
}

function summary(result) {
  const by = {};
  for (const r of result.runs) (by[r.case] ??= []).push(r);
  const rows = Object.entries(by).map(([name, rs]) => {
    const ok = rs.filter((r) => r.score !== null);
    const failed = {};
    for (const r of ok) for (const [k, v] of Object.entries(r.checks)) if (!v) failed[k] = (failed[k] ?? 0) + 1;
    return { name, n: ok.length, lost: rs.length - ok.length, score: ok.length ? ok.reduce((s, r) => s + r.score, 0) / ok.length : null, clean: ok.filter((r) => r.clean).length, errors: ok.reduce((s, r) => s + r.errors.length, 0), failed };
  });
  const scored = rows.filter((r) => r.score !== null);
  return { rows, score: scored.reduce((s, r) => s + r.score, 0) / (scored.length || 1), clean: rows.reduce((s, r) => s + r.clean, 0), n: rows.reduce((s, r) => s + r.n, 0), errors: rows.reduce((s, r) => s + r.errors, 0), cost: result.runs.reduce((s, r) => s + (r.cost ?? 0), 0), tokens: result.runs.reduce((s, r) => s + (r.tokens ?? 0), 0) };
}

function report(result) {
  const s = summary(result);
  const costStr = s.cost > 0 ? `$${s.cost.toFixed(2)} at API prices` : `${s.tokens.toLocaleString()} tokens`;
  const lines = [`# ${result.name}`, "", `Profile \`${result.profile}\`, model \`${result.model}\`. **Score ${pct(s.score)}**, ${s.clean} of ${s.n} runs fully clean, ${s.errors} wasted tool errors, ${costStr}.`, "", "| Case | Score | Clean runs | Wasted errors | What failed (runs) |", "|---|---:|---:|---:|---|"];
  for (const r of s.rows) lines.push(`| ${r.name} | ${r.score === null ? "no result" : pct(r.score)} | ${r.clean}/${r.n}${r.lost ? ` (${r.lost} lost to quota or crash)` : ""} | ${r.errors} | ${Object.entries(r.failed).map(([k, v]) => `${k} (${v})`).join("; ") || "nothing"} |`);
  return lines.join("\n") + "\n";
}

function save(result) {
  const out = path.join(REPO, "evals", "results", result.name);
  fs.mkdirSync(out, { recursive: true });
  const slim = { ...result, runs: result.runs.map(({ root, answer, conversationId, ...r }) => r) };
  fs.writeFileSync(path.join(out, "results.json"), redactPii(JSON.stringify(slim, null, 1)));
  fs.writeFileSync(path.join(out, "report.md"), redactPii(report(result)));
}

if (cmd === "list") {
  for (const c of caseNames) console.log(`${c.padEnd(18)} ${(await loadCase(c)).seen}`);
} else if (cmd === "prepare") {
  const wanted = opt.cases ? opt.cases.split(",") : caseNames;
  const unknown = wanted.filter((c) => !caseNames.includes(c));
  if (unknown.length) throw new Error(`unknown case: ${unknown}`);
  const name = opt.name ?? `${opt.profile.replace(/\W+/g, "-")}-${Date.now()}`;
  const out = path.join(RUNS, name);
  fs.rmSync(out, { recursive: true, force: true });
  fs.mkdirSync(out, { recursive: true });
  buildShims();
  const files = profileFiles(opt.profile);
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "w-"));
  const jobs = Array.from({ length: Number(opt.n) }, (_, i) => wanted.map((c) => ({ case: c, i }))).flat().map((j, k) => ({ ...j, root: path.join(home, String(k + 1).padStart(2, "0")) }));
  const prepared = [];
  await pool(jobs, 6, async (job) => {
    const spec = await loadCase(job.case);
    const ctx = await buildSandbox(job.root, files, spec.setup);
    const envPs1 = writeEnvPs1(job.root);
    prepared.push({ ...job, dir: ctx.dir, base: ctx.base, envPs1, prompt: spec.prompt, timeout: spec.timeout ?? 400 });
  });
  prepared.sort((a, b) => a.case.localeCompare(b.case) || a.i - b.i);
  const manifest = { name, profile: opt.profile, at: new Date().toISOString(), jobs: prepared };
  fs.writeFileSync(path.join(out, "manifest.json"), JSON.stringify(manifest, null, 2));
  console.log(JSON.stringify({ name, manifestPath: path.join(out, "manifest.json"), count: prepared.length }));
} else if (cmd === "run") {
  const wanted = opt.cases ? opt.cases.split(",") : caseNames;
  const unknown = wanted.filter((c) => !caseNames.includes(c));
  if (unknown.length) throw new Error(`unknown case: ${unknown}`);
  const name = opt.name ?? `${opt.profile.replace(/\W+/g, "-")}-${Date.now()}`;
  const out = path.join(RUNS, name);
  if (fs.existsSync(out)) throw new Error(`${out} exists, pick another --name`);
  fs.mkdirSync(out, { recursive: true });
  buildShims();
  const files = profileFiles(opt.profile);
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "w-"));
  const jobs = Array.from({ length: Number(opt.n) }, (_, i) => wanted.map((c) => ({ case: c, i }))).flat().map((j, k) => ({ ...j, root: path.join(home, String(k + 1).padStart(2, "0")) }));
  const runs = [];
  let quotaGone = false;
  await pool(jobs, Number(opt.parallel), async (job) => {
    if (quotaGone) return void runs.push({ ...job, infra: "skipped: quota used up" });
    const spec = await loadCase(job.case);
    const ctx = await buildSandbox(job.root, files, spec.setup);
    const r = await runAgent(job.root, spec.prompt, { model: opt.model, effort: opt.effort, timeout: spec.timeout ?? 400, budget: spec.budget ?? 2 });
    if (/limit|quota|credit/i.test(r.infra ?? "")) quotaGone = true;
    runs.push({ ...job, base: ctx.base, ...r });
    fs.writeFileSync(path.join(out, "runs.json"), JSON.stringify({ name, profile: opt.profile, model: `${opt.model} ${opt.effort}`, at: new Date().toISOString(), runs }, null, 1));
    console.error(`${job.case} #${job.i + 1}: ${r.infra ? `LOST ${r.infra.slice(0, 100)}` : `${r.ended}, ${r.seconds} s, $${r.cost.toFixed(2)}`}`);
  });
  rest.unshift(name);
}

if (cmd === "run" || cmd === "grade" || cmd === "grade-agy") {
  const appDataDir = opt["app-data-dir"] || process.env.ANTIGRAVITY_APP_DATA_DIR || "";
  for (const name of rest) {
    const file = cmd === "grade-agy" ? "agy_runs.json" : "runs.json";
    const result = readJson(path.join(RUNS, name, file));
    const graded = [];
    await pool(result.runs, 6, async (r) => graded.push(await gradeRun(r, appDataDir)));
    result.runs = graded.sort((a, b) => a.case.localeCompare(b.case) || a.i - b.i);
    save(result);
    console.log(report(result));
  }
} else if (cmd === "compare") {
  const all = rest.map((n) => readJson(path.join(REPO, "evals", "results", n, "results.json"))).map((r) => ({ name: r.name, ...summary(r) }));
  console.log(`| Case | ${all.map((a) => a.name).join(" | ")} |\n|---|${all.map(() => "---:").join("|")}|`);
  for (const c of caseNames) console.log(`| ${c} | ${all.map((a) => { const r = a.rows.find((x) => x.name === c); return r?.score == null ? "-" : `${pct(r.score)} (${r.clean}/${r.n})`; }).join(" | ")} |`);
  console.log(`| **Score (clean runs)** | ${all.map((a) => `**${pct(a.score)}** (${a.clean}/${a.n})`).join(" | ")} |\n| Wasted errors | ${all.map((a) => a.errors).join(" | ")} |\n| Tokens | ${all.map((a) => a.tokens.toLocaleString()).join(" | ")} |`);
} else if (cmd === "shell") {
  buildShims();
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "s-"));
  spawn("powershell", ["-NoProfile", "-ExecutionPolicy", "Restricted", "-Command", rest.join(" ")], { stdio: "inherit", env: sandboxEnv(root) }).on("close", (c) => {
    const spy = path.join(root, "spy.jsonl");
    if (fs.existsSync(spy)) console.log("--- spy\n" + fs.readFileSync(spy, "utf8"));
    process.exitCode = c;
  });
} else if (!["list", "prepare"].includes(cmd)) {
  console.log("node evals/run.mjs list | prepare | run | grade | grade-agy | compare | shell -- <command>");
  process.exitCode = 2;
}
