#!/usr/bin/env bash
# Compute-aware Cargo wrapper for Linux/Git-Bash devs and parallel AI agent worktrees.
# - Auto-enables bundled lld-link.exe on Windows/MSYS or system lld on Linux.
# - Auto-detects sccache when installed on PATH.
# - Caps concurrent Rust builds across worktrees (default: 2) and sets CARGO_BUILD_JOBS.
# - Supports --shared-target (or INSTSCREEN_SHARED_TARGET=1) to share deps across worktrees.
set -euo pipefail

shared_target="${INSTSCREEN_SHARED_TARGET:-0}"
max_concurrent="${INSTSCREEN_MAX_BUILDS:-2}"
jobs="${CARGO_BUILD_JOBS:-}"

while [ $# -gt 0 ]; do
  case "$1" in
    --shared-target) shared_target=1; shift ;;
    --max-concurrent) max_concurrent="$2"; shift 2 ;;
    --jobs) jobs="$2"; shift 2 ;;
    --) shift; break ;;
    *) break ;;
  esac
done

if [ $# -eq 0 ]; then
  echo "Usage: scripts/cargo-agent.sh [--shared-target] [--max-concurrent 2] [--jobs N] <cargo args...>" >&2
  exit 2
fi

# 1. Fast, low-RAM linker detection.
sysroot="$(rustc --print sysroot 2>/dev/null || true)"
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*)
    lld_dir="$sysroot/lib/rustlib/x86_64-pc-windows-msvc/bin/gcc-ld"
    if [ -x "$lld_dir/lld-link.exe" ]; then
      export PATH="$lld_dir:$PATH"
      case "${RUSTFLAGS:-}" in
        *linker=*) ;;
        *) export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C linker=lld-link.exe -C linker-flavor=msvc" ;;
      esac
    fi
    ;;
  Linux*)
    if command -v lld >/dev/null 2>&1 || command -v ld.lld >/dev/null 2>&1; then
      case "${RUSTFLAGS:-}" in
        *fuse-ld=*) ;;
        *) export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld" ;;
      esac
    fi
    ;;
esac

# 2. Optional sccache reuse.
if [ -z "${RUSTC_WRAPPER:-}" ] && command -v sccache >/dev/null 2>&1; then
  export RUSTC_WRAPPER="$(command -v sccache)"
fi

# 3. Sensible per-build job cap.
if [ -z "$jobs" ]; then
  cpus="$(nproc 2>/dev/null || echo 8)"
  denom="$max_concurrent"
  [ "$denom" -lt 2 ] && denom=2
  jobs=$(( cpus / denom ))
  [ "$jobs" -lt 2 ] && jobs=2
fi
export CARGO_BUILD_JOBS="$jobs"

# 4. Optional shared target dir across worktrees.
if [ "$shared_target" = "1" ] && [ -z "${CARGO_TARGET_DIR:-}" ]; then
  common_dir="$(git rev-parse --git-common-dir 2>/dev/null || true)"
  if [ -n "$common_dir" ]; then
    export CARGO_TARGET_DIR="$(cd "$common_dir" && pwd)/shared-target"
  else
    export CARGO_TARGET_DIR="${TMPDIR:-/tmp}/instscreen-shared-target"
  fi
fi

# 5. Cross-worktree build gate (stale-safe via PID/age).
gate_dir="${TMPDIR:-/tmp}/instscreen-build-gate"
mkdir -p "$gate_dir"
held=""
cleanup() { [ -n "$held" ] && rm -rf "$held"; }
trap cleanup EXIT INT TERM

stale() {
  local dir="$1" pid
  [ -d "$dir" ] || return 0
  pid="$(cat "$dir/pid" 2>/dev/null || true)"
  if [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; then
    rm -rf "$dir"
  fi
}

while [ -z "$held" ]; do
  i=1
  while [ "$i" -le "$max_concurrent" ]; do
    slot="$gate_dir/slot-$i.d"
    stale "$slot"
    if mkdir "$slot" 2>/dev/null; then
      echo "$$" > "$slot/pid"
      held="$slot"
      break
    fi
    i=$((i + 1))
  done
  [ -z "$held" ] && sleep 0.5
done

cargo "$@"
