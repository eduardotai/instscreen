# AGENTS.md — instscreen

## What this repo is
`instscreen` is a Rust (Edition 2024) desktop screen-sharing app (`eframe`, `str0m` WebRTC, `rusty-opus`) paired with a browser viewer in `web/` (published to GitHub Pages).

## Platform constraints (Omarchy / Arch Linux)
- Linux is a native build target on this branch: `cargo clippy` / `cargo test` run locally. Windows keeps `str0m` with `wincrypto` (`windows-latest`, `lld-link`, `instscreen.exe`); never try to compile `wincrypto` on Linux.
- Module layout: Windows twin `src/x.rs`, Linux twin `src/platform/linux/x.rs` (selected in `main.rs` via `#[cfg(...)] #[path]`), pure shared items in `src/media/`, small per-OS pieces in `src/platform/{clock,paths,secret}.rs`. Keep the public API of both twins identical.
- Never enable tray-icon's `libappindicator`/GTK on Linux (ksni only); `just gtk-guard` enforces it.
- Toolchain is pinned via `rust-toolchain.toml` (1.100.1, Edition 2024; dependencies require Rust >= 1.95).
- Linux builds require GStreamer >= 1.28 (`gstreamer`, `gst-plugins-base-libs`, `gst-plugins-base`, `gst-plugins-good`, `gst-plugins-bad-libs`) plus `libpipewire`.

## Verification
- Run `just verify` before declaring any change complete (fmt, clippy, tests, web tests, gtk-guard). `just doctor` checks the local toolchain.
- `cfg(windows)` code is type-checked locally with `just clippy-windows` (needs `rustup target add x86_64-pc-windows-msvc`).
- Relay changes: `just relay-e2e` runs a real host and viewers through the local Worker + SFU (needs Node and Go).
- Windows CI still runs clippy + tests on `windows-latest`, plus a Linux job; after pushing a PR branch, monitor with `just ci-watch` (`gh run watch`).
- For `web/` UI changes, inspect visually with `omarchy agent look page`.

## Windows & Multi-Agent Compute Discipline
- **Linker on Windows:** Do not download ad-hoc MinGW/MSVC toolchains. Rustup already bundles `lld-link.exe` inside `$(rustc --print sysroot)/lib/rustlib/x86_64-pc-windows-msvc/bin/gcc-ld/`. Use `powershell -NoProfile -ExecutionPolicy Bypass -File scripts/cargo-agent.ps1` (PowerShell) or `scripts/cargo-agent.sh` (Bash/Linux), which auto-enables `lld-link.exe` / `lld` and `sccache` when present.
- **Parallel agent cap:** Never spawn more than **2–3 concurrent subagents** on this repo. Spawning 6–8 parallel worktrees simultaneously saturates local CPU/RAM and drains LLM usage quota before measurements finish.
- **Build gating & shared target:** Each cold Rust `target/` directory costs 1.2–2.5 GB of disk plus full dependency compilation. Always run Cargo via `scripts/cargo-agent.ps1` / `scripts/cargo-agent.sh` (which gates concurrent Rust builds to 2 slots and caps `CARGO_BUILD_JOBS`), and pass `-SharedTarget` / `--shared-target` (or `INSTSCREEN_SHARED_TARGET=1`) when running read/test/check worktrees in parallel.
- **Fast local profiles:** Dev/test builds strip third-party debuginfo (`[profile.dev.package."*"] debug = 0`). For local benchmarks or perf probes, use `--profile release-fast` (no thin-LTO / no PDB) instead of full `--release`. Reserve `--release` for final release verification.
- **Path-scoped verification:** When touching only `web/` or `worker/`, run `node --test tests/web_prop.test.mjs` or `npm --prefix worker test` instead of triggering unnecessary Rust rebuilds.
