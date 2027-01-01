set dotenv-load := false

# Full local verification (Linux native build; Windows cfg code is checked via `clippy-windows`)
verify: fmt-check clippy test web-test worker-test gtk-guard

# Fast local check using the compute-gated wrapper (lld + bounded jobs + optional shared target)
verify-fast:
    scripts/cargo-agent.sh --shared-target fmt --check
    scripts/cargo-agent.sh --shared-target clippy --all-targets --locked -- -D warnings
    scripts/cargo-agent.sh --shared-target test --locked
    node --test tests/web_prop.test.mjs

# Fast optimized binary for local benchmarking (no thin-LTO / no PDB; requires Cargo release-fast profile or falls back to release)
build-fast:
    scripts/cargo-agent.sh build --profile release-fast --locked

fmt-check:
    cargo fmt --check

fmt:
    cargo fmt

clippy:
    cargo clippy --all-targets --locked -- -D warnings

# Cross type-check of cfg(windows) code (needs `rustup target add x86_64-pc-windows-msvc`)
clippy-windows:
    cargo clippy --all-targets --locked --target x86_64-pc-windows-msvc -- -D warnings

test:
    cargo test --locked

web-test:
    node --test tests/web_prop.test.mjs

worker-test:
    npm --prefix worker ci
    npm --prefix worker test

sfu-test:
    go test -race -count=1 -timeout 120s -C sfu ./...

# Real host + viewers through the real Worker and SFU, all on this machine (Node + Go)
relay-e2e:
    npm --prefix worker ci
    go build -C sfu -o ../target/instscreen-sfu-e2e.exe ./cmd/instscreen-sfu
    node worker/test/support/local-stack.mjs target/instscreen-sfu-e2e.exe cargo test --locked relay_end_to_end -- --ignored --nocapture

# tray-icon must never pull GTK/libappindicator on Linux (ksni backend only).
# Cargo.toml shape is also checked by `src/prop_tests/layout.rs`.
gtk-guard:
    #!/usr/bin/env bash
    set -u
    out=$(cargo tree --locked -e features -i gtk --target x86_64-unknown-linux-gnu 2>&1)
    if echo "$out" | grep -qE '^gtk |^gtk v'; then
        echo "FAIL: gtk is in the Linux dependency graph:"; echo "$out"; exit 1
    fi
    echo "OK: gtk is not in the Linux dependency graph"

# Installs the desktop entry + icon for the current user (never run by `verify`).
# Exec points at target/release/instscreen when it exists, else at `instscreen` on PATH.
install-desktop:
    #!/usr/bin/env bash
    set -eu
    data="${XDG_DATA_HOME:-$HOME/.local/share}"
    exe=instscreen
    if [ -x "$PWD/target/release/instscreen" ]; then exe="$PWD/target/release/instscreen"; fi
    mkdir -p "$data/applications" "$data/icons/hicolor/scalable/apps"
    sed "s|^Exec=instscreen|Exec=$exe|" packaging/linux/instscreen.desktop > "$data/applications/instscreen.desktop"
    install -m 644 packaging/linux/instscreen.svg "$data/icons/hicolor/scalable/apps/instscreen.svg"
    if command -v update-desktop-database >/dev/null; then update-desktop-database "$data/applications"; fi
    echo "installed to $data (Exec=$exe)"

# Live VA-API encoder smoke test (needs a GPU; prints the per-frame size table)
va-smoke:
    cargo test --locked va_smoke -- --ignored --nocapture --test-threads=1

ci-watch:
    gh run watch

# Environment check: exit 1 only when a Wave-0 requirement is missing
doctor:
    #!/usr/bin/env bash
    fail=0
    req() { # name, command...
        local n=$1; shift
        if "$@" >/dev/null 2>&1; then echo "OK       $n"; else echo "MISSING  $n"; fail=1; fi
    }
    opt() { # name, note, command...
        local n=$1 note=$2; shift 2
        if "$@" >/dev/null 2>&1; then echo "OK       $n"; else echo "MISSING  $n ($note)"; fi
    }
    req "cargo" cargo --version
    if rustc --version >/dev/null 2>&1; then echo "OK       rustc $(rustc --version)"; else echo "MISSING  rustc"; fail=1; fi
    opt "rustup target x86_64-pc-windows-msvc" "optional, for just clippy-windows" \
        bash -c 'rustup target list --installed | grep -q x86_64-pc-windows-msvc'
    req "pkg-config" pkg-config --version
    req "openssl (pkg-config)" pkg-config --exists openssl
    req "c++ compiler" c++ --version
    req "node" node --version
    req "clang (bindgen for pipewire)" clang --version
    req "libpipewire-0.3" pkg-config --exists libpipewire-0.3
    req "gstreamer-1.0 (gstreamer + gst-plugins-base)" pkg-config --exists gstreamer-1.0 gstreamer-app-1.0 gstreamer-video-1.0
    req "gst-plugins-good (qtdemux, mp4mux, v4l2src)" bash -c 'for e in qtdemux mp4mux v4l2src; do gst-inspect-1.0 "$e" || exit 1; done'
    req "gst-plugins-bad-libs (h264parse)" gst-inspect-1.0 h264parse
    echo "--- recommended ---"
    opt "gst-libav (avdec_h264)" "clipes com outros codecs" gst-inspect-1.0 avdec_h264
    opt "gst vah264enc (gst-plugin-va)" "sem VA-API: encoder por software" gst-inspect-1.0 vah264enc
    opt "vainfo" "diagnostico de VA-API" vainfo
    if [ $fail -ne 0 ]; then echo "doctor: a required tool is missing"; exit 1; fi
    echo "doctor: all required tools present"
