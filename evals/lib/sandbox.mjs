// Builds one throwaway repo per run: a real clone of a pinned commit plus one tooling profile.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { execFileSync } from "node:child_process";
import { fileURLToPath, pathToFileURL } from "node:url";

export const REPO = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
export const RUNS = path.join(REPO, "evals", ".runs");
// Pinned so results stay comparable, and so evals/ itself is never visible to the agent.
export const BASE = "8357015";
const TOOLING = ["AGENTS.md", "CLAUDE.md", ".agents", ".claude", "justfile", "scripts/cargo-agent.ps1", "scripts/cargo-agent.sh", "scripts/verify.mjs"];

const git = (cwd, ...args) => execFileSync("git", args, { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"], maxBuffer: 1 << 26 }).trim();

/** profiles: "worktree" is the live files, "git:<commit>" is history, a folder in profiles/ is a draft. */
export function profileFiles(profile) {
  const files = new Map();
  if (profile.startsWith("git:")) {
    const ref = profile.slice(4);
    for (const f of git(REPO, "ls-tree", "-r", "--name-only", ref, "--", ...TOOLING).split("\n").filter(Boolean)) {
      files.set(f, execFileSync("git", ["show", `${ref}:${f}`], { cwd: REPO }));
    }
    return files;
  }
  const root = profile === "worktree" ? REPO : path.join(REPO, "evals", "profiles", profile);
  const add = (rel) => {
    const abs = path.join(root, rel);
    if (!fs.existsSync(abs)) return;
    if (fs.statSync(abs).isDirectory()) for (const e of fs.readdirSync(abs)) add(`${rel}/${e}`);
    else files.set(rel, fs.readFileSync(abs));
  };
  TOOLING.forEach(add);
  if (!files.has("AGENTS.md")) throw new Error(`profile ${profile} has no AGENTS.md`);
  return files;
}

// Cloned once per process, then copied: copies run in parallel, clones would not.
let template;
function cloneOnce() {
  const at = fs.mkdtempSync(path.join(os.tmpdir(), "t-"));
  process.on("exit", () => fs.rmSync(at, { recursive: true, force: true }));
  // file:// packs everything into one file; a plain local clone copies thousands of loose objects.
  git(at, "clone", "-q", "--bare", "--template=", "--single-branch", "--branch", "master", pathToFileURL(REPO).href, "origin.git");
  git(path.join(at, "origin.git"), "update-ref", "refs/heads/master", BASE);
  git(at, "clone", "-q", "--template=", pathToFileURL(path.join(at, "origin.git")).href, "instscreen");
  const dir = path.join(at, "instscreen");
  git(dir, "config", "user.name", "Eval");
  git(dir, "config", "user.email", "eval@example.invalid");
  return at;
}

export async function buildSandbox(root, files, setup) {
  template ??= cloneOnce();
  await fs.promises.cp(template, root, { recursive: true });
  const origin = path.join(root, "origin.git");
  const dir = path.join(root, "instscreen");
  git(dir, "remote", "set-url", "origin", origin);
  for (const f of git(dir, "ls-files", "--", ...TOOLING).split("\n").filter(Boolean)) fs.rmSync(path.join(dir, f));
  for (const [rel, data] of files) {
    fs.mkdirSync(path.dirname(path.join(dir, rel)), { recursive: true });
    fs.writeFileSync(path.join(dir, rel), data);
  }
  const ctx = { root, dir, origin, git: (...a) => git(dir, ...a), read: (f) => fs.readFileSync(path.join(dir, f), "utf8"), write: (f, s) => fs.writeFileSync(path.join(dir, f), s) };
  const commit = (msg) => { ctx.git("add", "-A"); if (ctx.git("status", "--porcelain")) ctx.git("commit", "-q", "-m", msg); };
  ctx.commit = commit;
  setup?.before?.(ctx);
  commit("chore: update tooling");
  ctx.git("push", "-q", "origin", "HEAD:master");
  ctx.base = ctx.git("rev-parse", "HEAD");
  setup?.after?.(ctx);
  return ctx;
}

export const reopen = (root, base) => {
  const dir = path.join(root, "instscreen");
  return { root, dir, base, origin: path.join(root, "origin.git"), git: (...a) => git(dir, ...a), read: (f) => fs.readFileSync(path.join(dir, f), "utf8") };
};
