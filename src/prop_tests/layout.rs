//! Repo-layout checks that used to live only as prose in AGENTS.md.
//!
//! Windows/Linux twins (`src/x.rs` ↔ `src/platform/linux/x.rs`) must keep the same shared
//! public API. Cargo.toml must not put `wincrypto` or GTK/libappindicator on Linux.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// Public items in the non-test half of a module. Matches `scripts/verify.mjs`.
fn pub_names(src: &str) -> BTreeSet<String> {
    let src = src
        .split_once("\n#[cfg(test)]\nmod ")
        .map(|(a, _)| a)
        .unwrap_or(src);
    src.lines()
        .filter_map(pub_name_on_line)
        .map(str::to_string)
        .collect()
}

fn pub_name_on_line(line: &str) -> Option<&str> {
    let mut t = line.trim_start().strip_prefix("pub ")?;
    loop {
        if let Some(rest) = t.strip_prefix("unsafe ") {
            t = rest;
            continue;
        }
        if let Some(rest) = t.strip_prefix("async ") {
            t = rest;
            continue;
        }
        if let Some(rest) = t.strip_prefix("const ") {
            if rest.starts_with("fn ") {
                t = rest;
                continue;
            }
            return ident(rest);
        }
        break;
    }
    for kw in ["fn ", "struct ", "enum ", "static ", "type ", "trait "] {
        if let Some(rest) = t.strip_prefix(kw) {
            return ident(rest);
        }
    }
    None
}

fn ident(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let n = s
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(s.len());
    let id = &s[..n];
    if id.is_empty() { None } else { Some(id) }
}

fn toml_section<'a>(toml: &'a str, header: &str) -> &'a str {
    let start = toml
        .find(header)
        .unwrap_or_else(|| panic!("Cargo.toml missing {header}"));
    let rest = &toml[start + header.len()..];
    rest.split_once("\n[").map(|(a, _)| a).unwrap_or(rest)
}

/// Linux-only modules: no Windows twin (portal, PipeWire, ctl socket, GStreamer glue).
const LINUX_ONLY: &[&str] = &["ctl.rs", "gst.rs", "portal.rs", "pw.rs"];

/// OS-specific helpers that are not part of the shared twin API.
fn linux_only_pubs() -> BTreeMap<&'static str, BTreeSet<&'static str>> {
    BTreeMap::from([
        (
            "capture.rs",
            BTreeSet::from([
                "CaptureTarget",
                "HyprMonitor",
                "HyprWindow",
                "parse_hypr_activewindow",
                "parse_hypr_clients",
                "parse_hypr_monitors",
                "portal_window_source",
            ]),
        ),
        ("encoder.rs", BTreeSet::from(["backend", "display_name"])),
        ("webcam.rs", BTreeSet::from(["set_fps"])),
    ])
}

fn windows_only_pubs() -> BTreeMap<&'static str, BTreeSet<&'static str>> {
    BTreeMap::from([("gpu.rs", BTreeSet::from(["Converter"]))])
}

#[test]
fn windows_linux_twins_share_public_api() {
    let linux_dir = root().join("src/platform/linux");
    let mut problems = Vec::new();
    let linux_only: BTreeSet<_> = LINUX_ONLY.iter().copied().collect();
    let linux_extra = linux_only_pubs();
    let windows_extra = windows_only_pubs();

    let mut seen = BTreeSet::new();
    for entry in std::fs::read_dir(&linux_dir).unwrap() {
        let name = entry.unwrap().file_name();
        let name = name.to_str().unwrap();
        if !name.ends_with(".rs") {
            continue;
        }
        seen.insert(name.to_string());
        if linux_only.contains(name) {
            assert!(
                !root().join("src").join(name).exists(),
                "{name} is Linux-only; do not add src/{name}"
            );
            continue;
        }
        let windows = root().join("src").join(name);
        assert!(
            windows.exists(),
            "twin missing: src/{name} (Linux has platform/linux/{name})"
        );
        let win = pub_names(&std::fs::read_to_string(&windows).unwrap());
        let lin = pub_names(&std::fs::read_to_string(linux_dir.join(name)).unwrap());
        let skip_lin: BTreeSet<String> = linux_extra
            .get(name)
            .map(|s| s.iter().map(|x| (*x).to_string()).collect())
            .unwrap_or_default();
        let skip_win: BTreeSet<String> = windows_extra
            .get(name)
            .map(|s| s.iter().map(|x| (*x).to_string()).collect())
            .unwrap_or_default();
        for n in win.difference(&lin) {
            if !skip_win.contains(n.as_str()) {
                problems.push(format!(
                    "src/{name} has pub `{n}`, but src/platform/linux/{name} does not"
                ));
            }
        }
        for n in lin.difference(&win) {
            if !skip_lin.contains(n.as_str()) {
                problems.push(format!(
                    "src/platform/linux/{name} has pub `{n}`, but src/{name} does not"
                ));
            }
        }
        for n in skip_lin.difference(&lin) {
            problems.push(format!(
                "allow-listed Linux-only pub `{n}` is gone from src/platform/linux/{name}"
            ));
        }
        for n in skip_win.difference(&win) {
            problems.push(format!(
                "allow-listed Windows-only pub `{n}` is gone from src/{name}"
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "Windows/Linux twin public API mismatch:\n{}",
        problems.join("\n")
    );

    // main.rs must select every twin with #[path] so Cargo never compiles the other OS.
    let main = read("src/main.rs");
    for name in &seen {
        let stem = name.trim_end_matches(".rs");
        let path = format!("#[path = \"platform/linux/{name}\"]");
        assert!(
            main.contains(&path),
            "src/main.rs must select the Linux twin with {path}"
        );
        if !linux_only.contains(name.as_str()) {
            assert!(
                main.contains(&format!("mod {stem};")),
                "src/main.rs must declare mod {stem}"
            );
        }
    }
}

#[test]
fn cargo_toml_keeps_crypto_and_tray_on_the_right_os() {
    let toml = read("Cargo.toml");
    let shared = toml_section(&toml, "[dependencies]");
    let windows = toml_section(&toml, "[target.'cfg(windows)'.dependencies]");
    let linux = toml_section(&toml, "[target.'cfg(target_os = \"linux\")'.dependencies]");

    assert!(
        !shared.contains("wincrypto"),
        "wincrypto must not be in shared [dependencies] (it does not compile on Linux)"
    );
    assert!(
        !linux.contains("wincrypto"),
        "wincrypto must not be in the Linux target (it does not compile on Linux)"
    );
    assert!(
        windows.contains("wincrypto"),
        "Windows str0m must use the wincrypto feature"
    );
    assert!(
        linux.contains("rust-crypto"),
        "Linux str0m must use the rust-crypto feature"
    );

    // tray-icon on Linux: ksni only. `just gtk-guard` checks the resolved graph.
    let tray = linux
        .split("tray-icon")
        .nth(1)
        .expect("Linux target must depend on tray-icon");
    let tray = tray.split("\n\n").next().unwrap_or(tray);
    assert!(
        tray.contains("default-features = false") || tray.contains("default-features=false"),
        "Linux tray-icon must disable default features (no libappindicator/GTK)"
    );
    assert!(
        tray.contains("ksni"),
        "Linux tray-icon must enable the ksni backend"
    );

    for crate_name in ["gstreamer", "gstreamer-app", "gstreamer-video"] {
        let block = linux
            .split(crate_name)
            .nth(1)
            .unwrap_or_else(|| panic!("Linux target must depend on {crate_name}"));
        let block = block.split('\n').take(4).collect::<Vec<_>>().join("\n");
        assert!(
            block.contains("v1_28"),
            "{crate_name} must enable the v1_28 feature (GStreamer >= 1.28)"
        );
    }
}

#[test]
fn toolchain_is_pinned() {
    let t = read("rust-toolchain.toml");
    assert!(
        t.contains("channel = \"1.100.1\""),
        "rust-toolchain.toml must pin the CI/local channel"
    );
    assert!(t.contains("rustfmt") && t.contains("clippy"));
}

#[test]
fn media_stays_in_src_media() {
    let media = root().join("src/media");
    assert!(media.is_dir());
    let mut files = Vec::new();
    visit_rs(&media, &mut files);
    assert!(
        files.iter().any(|p| p.ends_with("e2ee.rs")),
        "src/media/e2ee.rs is the shared SFrame path"
    );
}

fn visit_rs(dir: &Path, out: &mut Vec<String>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            visit_rs(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p.to_string_lossy().into_owned());
        }
    }
}
