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
