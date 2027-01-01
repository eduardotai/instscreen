# AGENTS.md — instscreen

`instscreen` is a Rust (Edition 2024) desktop screen-sharing app (`eframe`, `str0m` WebRTC, `rusty-opus`) with a browser viewer in `web/` (GitHub Pages), a signaling Worker in `worker/` (Cloudflare) and a relay in `sfu/` (Go, on a VPS). Its owner works on Windows 11. Linux (Omarchy / Arch) is a native target too.

## Where things are
- `src/app/` is all UI, one file per screen (`share.rs`, `watch.rs`, `companion.rs`, ...). `src/media/` is shared (small `cfg` OS helpers allowed). `src/prop_tests/` holds the property tests.
- **Twins:** `src/x.rs` (Windows) and `src/platform/linux/x.rs` (Linux), selected in `main.rs` with `#[path]`. Cargo compiles only this system's half. Matching public APIs: `src/prop_tests/layout.rs` (also `scripts/verify.mjs`).
- Paths here are easy to guess wrong. List them with `git ls-files` or search with `git grep` before opening a file you have not seen.

## Checking your work
- **`node scripts/verify.mjs`** before you call any change done. It works on Windows and Linux, looks at what you changed and runs only the checks that needs: a `web/` or docs change takes seconds and never builds Rust. It installs the Worker's packages when they are missing, and says which checks this PC cannot run.
- One area only: `node scripts/verify.mjs worker` (also `web`, `sfu`, `rust`).
- Other Cargo commands go through `scripts/cargo-agent.ps1` (Windows: `powershell -NoProfile -ExecutionPolicy Bypass -File scripts/cargo-agent.ps1 <cargo args>`) or `scripts/cargo-agent.sh`. It picks the bundled linker, allows two builds at a time and, with `-SharedTarget`, saves 2 GB per worktree. Do not install MinGW or MSVC.
- Local benchmarks use `--profile release-fast`; `--release` is for releases.
- A bug fix comes with a test that fails without the fix. Take the fix out once and watch it fail.
- Public copy in `web/*.html`: no Discord, no "nothing passes through a server" claims (`tests/web_prop.test.mjs`).
- On Linux, `just verify` runs everything and `just relay-e2e` tests the relay end to end. CI runs both systems on every PR.

## Shell on Windows
- Not installed: `just`, `go`, `python`, `rg`, `jq`. Use `node` and `git grep`.
- In PowerShell 5.1: use `npm.cmd` and `npx.cmd` (the plain names are blocked by the execution policy), and `;` with `if ($?)` instead of `&&`. It strips double quotes from arguments to programs, so anything with quotes in it (`node -e`, `gh --jq`, `ssh host '...'`) goes in a scratch file outside the repo. A command ending in a cmdlet that found nothing exits 1 even with `-ErrorAction SilentlyContinue`: read the output first.
- In Git Bash: `tail -n 3 a b`, not `tail -3 a b`.

## Subagents
- **At most 3 running at once**, also when asked for "lots" or for one per part: give each several parts, or start the next when one finishes. Eight at once emptied the owner's 5-hour quota in minutes. Do small lookups yourself.

## Git
- The checkout often has the owner's unfinished work and an old `master`. Run `git fetch` first and start from `origin/master` in a separate worktree (`git worktree add ../<name> -b <branch> origin/master`). Never stash, reset or commit changes you did not make.
- Leave `.github/workflows/` alone unless asked: pushes that touch it are rejected.

## Relay server
- This PC can reach the relay VPS over SSH. Use the `relay-server` skill (`.agents/skills/relay-server/SKILL.md` / `.claude/skills/relay-server/SKILL.md`) for anything on the server or any deploy, and before saying you have no access.

## Linux only
- Platform crypto, tray, GStreamer: `src/prop_tests/layout.rs` (`wincrypto` Windows-only; tray-icon `ksni` / no GTK; GStreamer crate `v1_28`). `just gtk-guard` checks the resolved Linux graph.
- Needs GStreamer packages and `libpipewire` on the machine (`just doctor`). Toolchain is `rust-toolchain.toml`.
- Look at `web/` changes with `omarchy agent look page`.
