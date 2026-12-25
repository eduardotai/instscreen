<#
.SYNOPSIS
    Compute-aware Cargo wrapper for Windows devs and parallel AI agent worktrees.

.DESCRIPTION
    Addresses the main local CPU/RAM/disk bottlenecks observed in multi-agent runs:
      1. Auto-configures rustup's bundled `lld-link.exe` (fast, low-RAM linking without
         extra installs or MSVC/mingw workarounds).
      2. Auto-detects `sccache` when installed on PATH.
      3. Enforces a cross-worktree build gate (default: max 2 concurrent Rust builds)
         and caps `CARGO_BUILD_JOBS` so parallel agents never thrash CPU or OOM the linker.
      4. Optionally reuses a shared `CARGO_TARGET_DIR` (`-SharedTarget` or
         `INSTSCREEN_SHARED_TARGET=1`) instead of duplicating 1.5-2.5 GB of `target/`
         artifacts per git worktree.

.EXAMPLE
    .\scripts\cargo-agent.ps1 test --locked
    .\scripts\cargo-agent.ps1 -SharedTarget clippy --all-targets --locked -- -D warnings
    .\scripts\cargo-agent.ps1 build --profile release-fast --locked
#>
# No param() block on purpose: PowerShell would bind cargo's own flags as script parameters.
# `-- -D warnings` failed with AmbiguousParameter, and `-V` / `-j` were swallowed.
$SharedTarget = $false
$MaxConcurrent = 2
$Jobs = 0
$CargoArgs = @()
for ($i = 0; $i -lt $args.Count; $i++) {
    $arg = [string]$args[$i]
    if ($CargoArgs.Count -gt 0) { $CargoArgs += $arg; continue }
    switch -Regex ($arg) {
        '^--?shared-?target$' { $SharedTarget = $true; break }
        '^--?max-?concurrent$' { $i++; $MaxConcurrent = [int]$args[$i]; break }
        '^--?jobs$' { $i++; $Jobs = [int]$args[$i]; break }
        default { $CargoArgs += $arg }
    }
}

# Called from inside a PowerShell session (not with -File), PowerShell drops the first bare `--`.
if ($CargoArgs -notcontains '--') {
    $tail = switch ($CargoArgs[0]) {
        'clippy' { '^-[DWAF]$' }
        'test' { '^--(nocapture|ignored|include-ignored|test-threads.*|exact|skip)$' }
    }
    for ($i = 1; $tail -and $i -lt $CargoArgs.Count; $i++) {
        if ($CargoArgs[$i] -cmatch $tail) {
            $CargoArgs = @($CargoArgs[0..($i - 1)]) + '--' + @($CargoArgs[$i..($CargoArgs.Count - 1)])
            break
        }
    }
}

$ErrorActionPreference = 'Stop'

if ($CargoArgs.Count -eq 0) {
    [Console]::Error.WriteLine("Usage: scripts/cargo-agent.ps1 [-SharedTarget] [-MaxConcurrent 2] [-Jobs N] <cargo args...>")
    exit 2
}

if ($MaxConcurrent -lt 1) { $MaxConcurrent = 1 }

# 1. Bundled lld-link.exe from the active rustup toolchain (same linker CI uses).
$sysroot = (& rustc --print sysroot 2>$null)
if ($LASTEXITCODE -eq 0 -and $sysroot) {
    $lldDir = Join-Path $sysroot.Trim() "lib\rustlib\x86_64-pc-windows-msvc\bin\gcc-ld"
    if (Test-Path (Join-Path $lldDir "lld-link.exe")) {
        $env:PATH = "$lldDir;$env:PATH"
        if (-not $env:RUSTFLAGS) {
            $env:RUSTFLAGS = "-C linker=lld-link.exe -C linker-flavor=msvc"
        } elseif ($env:RUSTFLAGS -notmatch 'linker=') {
            $env:RUSTFLAGS = "$($env:RUSTFLAGS) -C linker=lld-link.exe -C linker-flavor=msvc"
        }
    }
}

# 2. Optional sccache reuse when available.
if (-not $env:RUSTC_WRAPPER) {
    $sccache = Get-Command sccache -ErrorAction SilentlyContinue
    if ($sccache) { $env:RUSTC_WRAPPER = $sccache.Source }
}

# 3. Sensible per-build job cap so concurrent agent builds share cores cleanly.
$logical = [Environment]::ProcessorCount
if ($Jobs -gt 0) {
    $env:CARGO_BUILD_JOBS = "$Jobs"
} elseif (-not $env:CARGO_BUILD_JOBS) {
    $perSlot = [Math]::Max(2, [Math]::Floor($logical / [Math]::Max(2, $MaxConcurrent)))
    $env:CARGO_BUILD_JOBS = "$perSlot"
}

# 4. Optional shared target dir across worktrees (avoids 1.5-2.5 GB cold rebuilds per worktree).
if ($SharedTarget -or $env:INSTSCREEN_SHARED_TARGET -eq '1') {
    if (-not $env:CARGO_TARGET_DIR) {
        $commonDir = (& git rev-parse --git-common-dir 2>$null)
        if ($LASTEXITCODE -eq 0 -and $commonDir) {
            $resolved = Resolve-Path -LiteralPath $commonDir.Trim()
            $env:CARGO_TARGET_DIR = Join-Path $resolved.Path "shared-target"
        } else {
            $env:CARGO_TARGET_DIR = Join-Path ([IO.Path]::GetTempPath()) "instscreen-shared-target"
        }
    }
}

# 5. Cross-worktree lockfile gate so at most $MaxConcurrent Rust builds run at once.
$gateDir = Join-Path ([IO.Path]::GetTempPath()) "instscreen-build-gate"
New-Item -ItemType Directory -Force -Path $gateDir | Out-Null
$heldLock = $null
$lockStream = $null

try {
    while (-not $lockStream) {
        for ($slot = 1; $slot -le $MaxConcurrent; $slot++) {
            $candidate = Join-Path $gateDir "slot-$slot.lock"
            try {
                $lockStream = [IO.File]::Open(
                    $candidate,
                    [IO.FileMode]::OpenOrCreate,
                    [IO.FileAccess]::ReadWrite,
                    [IO.FileShare]::None
                )
                $heldLock = $candidate
                $bytes = [Text.Encoding]::UTF8.GetBytes("pid=$PID`n")
                $lockStream.SetLength(0)
                $lockStream.Write($bytes, 0, $bytes.Length)
                $lockStream.Flush()
                break
            } catch [IO.IOException] {
                # Slot held by another live process.
            }
        }
        if (-not $lockStream) { Start-Sleep -Milliseconds 500 }
    }

    & cargo @CargoArgs
    exit $LASTEXITCODE
} finally {
    if ($lockStream) { $lockStream.Dispose() }
    if ($heldLock) { Remove-Item -LiteralPath $heldLock -ErrorAction SilentlyContinue }
}
