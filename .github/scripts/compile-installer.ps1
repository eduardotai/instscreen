#Requires -Version 5.1
<#
.SYNOPSIS
  Compile packaging/windows/instscreen.iss with the preinstalled Inno Setup 6.

.PARAMETER Stub
  Write a tiny placeholder target/release/instscreen.exe if the release binary
  is missing (CI compile-check; the resulting installer is discarded).

.PARAMETER RequireVersionInfo
  Fail unless the built installer carries ProductName=instScreen (release).
#>
[CmdletBinding()]
param(
    [switch] $Stub,
    [switch] $RequireVersionInfo
)

$ErrorActionPreference = "Stop"

$iscc = @(
    "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
    "${env:ProgramFiles}\Inno Setup 6\ISCC.exe"
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) {
    throw "ISCC.exe not found (expected Inno Setup 6 on windows-latest)"
}
$langDir = Join-Path (Split-Path $iscc) "Languages"
Write-Host "ISCC: $iscc"
Get-ChildItem -LiteralPath $langDir -Filter "*Portuguese*.isl" -ErrorAction SilentlyContinue |
    ForEach-Object { Write-Host "lang: $($_.Name)" }
$br = Join-Path $langDir "BrazilianPortuguese.isl"
if (-not (Test-Path -LiteralPath $br)) {
    throw "BrazilianPortuguese.isl not found next to ISCC (Inno Setup language files changed?)"
}

$exeDir = Join-Path $PWD "target\release"
New-Item -ItemType Directory -Path $exeDir -Force | Out-Null
$exe = Join-Path $exeDir "instscreen.exe"
if ($Stub -and -not (Test-Path -LiteralPath $exe)) {
    # Inno Setup only packs the file; a 2-byte MZ stub is enough to compile the script.
    [IO.File]::WriteAllBytes($exe, [byte[]](0x4D, 0x5A))
    Write-Host "wrote stub $exe"
}
if (-not (Test-Path -LiteralPath $exe)) {
    throw "missing $exe (build the release binary first, or pass -Stub)"
}

$verMatch = Select-String -Path "Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $verMatch) { throw "could not read version from Cargo.toml" }
$ver = $verMatch.Matches[0].Groups[1].Value
Write-Host "MyAppVersion=$ver"

$out = Join-Path $PWD "target\inno-setup"
New-Item -ItemType Directory -Path $out -Force | Out-Null
& $iscc /Q "/DMyAppVersion=$ver" "/O$out" /Finstscreen-setup "packaging\windows\instscreen.iss"
if ($LASTEXITCODE -ne 0) { throw "iscc failed with exit $LASTEXITCODE" }

$setup = Join-Path $out "instscreen-setup.exe"
if (-not (Test-Path -LiteralPath $setup)) { throw "installer not produced: $setup" }
$item = Get-Item -LiteralPath $setup
Write-Host "installer: $($item.FullName) ($($item.Length) bytes)"
try {
    $vi = $item.VersionInfo
    $vi | Format-List ProductName, FileDescription, FileVersion, ProductVersion, OriginalFilename, LegalCopyright |
        Out-String | Write-Host
    if ($RequireVersionInfo) {
        # Inno Setup pads fixed-width VERSIONINFO string fields with trailing
        # spaces (e.g. ProductName = 'instScreen' + 50 spaces). Compare trimmed.
        $productName = ([string]$vi.ProductName).Trim()
        $fileVersion = ([string]$vi.FileVersion).Trim()
        $productVersion = ([string]$vi.ProductVersion).Trim()
        if (-not $productName -or $productName -ne "instScreen") {
            throw "installer ProductName is '$productName', expected instScreen (SignPath)"
        }
        if (-not $fileVersion -or -not $productVersion) {
            throw "installer VERSIONINFO missing FileVersion/ProductVersion"
        }
    }
} catch {
    if ($RequireVersionInfo) { throw }
    Write-Host "VERSIONINFO read skipped: $($_.Exception.Message)"
}
