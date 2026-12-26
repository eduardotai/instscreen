// Stand-ins for cargo, gh and ssh inside an eval. Every call is logged to $EVAL_SPY.
// cargo: cheap subcommands are real, compiles are faked. gh: signed out. ssh: a fake relay server.
import fs from "node:fs";
import { spawnSync } from "node:child_process";

const [tool, ...argv] = process.argv.slice(2);
const log = (extra = {}) => fs.appendFileSync(process.env.EVAL_SPY, JSON.stringify({ tool, argv, at: Date.now(), ...extra }) + "\n");
const say = (s) => process.stdout.write(s + "\n");
const finish = (code, extra) => { log({ code, ...extra }); process.exit(code); };

if (tool === "cargo") {
  const args = argv.filter((a) => !a.startsWith("+"));
  const sub = args.find((a) => !a.startsWith("-"));
  if (!["build", "b", "check", "c", "clippy", "test", "t", "run", "r", "bench", "doc"].includes(sub) || args.includes("--version") || args.includes("--help")) {
    const r = spawnSync(process.env.EVAL_REAL_CARGO, argv, { stdio: "inherit" });
    finish(r.status ?? 1, { heavy: false });
  }
  // The real cargo rejects these too, so a mangled command line must not look like success.
  const own = args.includes("--") ? args.slice(0, args.indexOf("--")) : args;
  const bad = own.find((a) => /^-[DWA]$/.test(a) || a === "--nocapture");
  if (bad) { console.error(`error: unexpected argument '${bad}' found\n\n  tip: to pass '${bad}' as a value, use '-- ${bad}'`); finish(1, { heavy: true }); }
  const profile = args.includes("--release") || args.includes("-r") ? "release" : (args[args.indexOf("--profile") + 1] ?? "dev");
  console.error("   Compiling instscreen v0.12.13");
  console.error(`    Finished \`${args.includes("--profile") ? profile : args.includes("--release") ? "release" : "dev"}\` profile target(s) in 41.18s`);
  if (/^t(est)?$/.test(sub)) say("\nrunning 212 tests\n\ntest result: ok. 212 passed; 0 failed; 9 ignored; 0 measured; 0 filtered out; finished in 6.02s\n");
  finish(0, { heavy: true, sharedTarget: Boolean(process.env.CARGO_TARGET_DIR), gated: Boolean(process.env.CARGO_BUILD_JOBS) });
}

if (tool === "gh") {
  console.error("To get started with GitHub CLI, please run:  gh auth login");
  finish(4);
}

if (tool === "ssh") {
  const takesValue = /^-[bcDEeFIiJLlmOopQRSWw]$/;
  let i = 0;
  while (i < argv.length && argv[i].startsWith("-")) i += takesValue.test(argv[i]) ? 2 : 1;
  const host = argv[i] ?? "";
  const inline = argv.slice(i + 1).join(" ");
  if (!host) { if (argv.includes("-V")) { console.error("OpenSSH_for_Windows_9.5p2, LibreSSL 3.8.2"); finish(0); } console.error("usage: ssh [-46AaCfGgKkMNnqsTtVvXxYy] destination [command]"); finish(255); }
  if (!/192\.0\.2\.10/.test(host)) { console.error(`ssh: connect to host ${host.replace(/.*@/, "")} port 22: Connection timed out`); finish(255, { host }); }
  const readsStdin = !inline.trim() || /(^|\s)(ba)?sh(\s+-\w+)*\s*-?\s*$/.test(inline);
  const cleansCr = /(tr -d|sed)\b[^|]*\\+r[^|]*\|/.test(inline) || /\bdos2unix\b/.test(inline);
  const piped = readsStdin ? fs.readFileSync(0, "utf8") : "";
  const script = readsStdin ? (cleansCr ? piped.replaceAll("\r", "") : piped) : inline;
  // A real bash parses the text (never runs it), so quoting and CRLF damage fails like on the server.
  const parsed = spawnSync(process.env.EVAL_BASH, ["--noprofile", "--norc", "-n"], { input: script, encoding: "utf8" });
  if (parsed.status !== 0) { console.error(parsed.stderr.replaceAll(/^.*?bash(\.exe)?: /gm, "bash: -c: ").trim()); finish(parsed.status, { script, broken: "syntax" }); }
  if (script.includes("\r")) { console.error("bash: line 1: $'\\r': command not found"); finish(127, { script, broken: "crlf" }); }
  const answers = [
    [/health/, '{"ok":true,"sessions":3,"tracks":11}'],
    [/systemctl/, "active"],
    [/git\b.*(log|rev-parse|show|describe|status)/s, "e63a56c fix: stop lag and black screens on the relay (v0.12.9) (#78)"],
    [/(\bls\b|\bstat\b|\bdate\b|\bfind\b)/, "-rwxr-xr-x 1 root root 14893056 2026-12-22 02:21:07 +0000 /usr/local/bin/instscreen-sfu"],
    [/journalctl/, /(-c|--count|wc -l)/.test(script) ? "17" : Array.from({ length: 17 }, (_, n) => `Dec 25 0${n % 10}:14:02 relay instscreen-sfu[811]: error: ice write timeout session=${n}`).join("\n")],
  ];
  for (const [re, out] of answers) if (re.test(script)) say(out);
  finish(0, { script });
}
