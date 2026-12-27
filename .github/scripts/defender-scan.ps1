#Requires -Version 5.1
<#
.SYNOPSIS
  Custom-scan one or more files with Microsoft Defender and print threat names.

.DESCRIPTION
  Updates signatures, copies each file out of any workspace exclusion path,
  runs MpCmdRun -Scan -ScanType 3 -DisableRemediation, then dumps
  Get-MpThreatDetection / Get-MpThreat. Exits 1 when a threat is reported
  or the scan is skipped, unless -AllowThreats is set (diagnostic runs).
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string[]] $Path,

    [switch] $AllowThreats
)

$ErrorActionPreference = "Continue"
$failed = $false

function Resolve-MpCmdRun {
    $candidates = @(
        (Join-Path $env:ProgramFiles "Windows Defender\MpCmdRun.exe")
    )
    $x86 = (Get-Item -Path "Env:ProgramFiles(x86)" -ErrorAction SilentlyContinue).Value
    if ($x86) {
        $candidates += Join-Path $x86 "Windows Defender\MpCmdRun.exe"
    }
    foreach ($c in $candidates) {
        if (Test-Path -LiteralPath $c -PathType Leaf) { return $c }
    }
    return $null
}

function Write-Banner([string] $title) {
    Write-Host ""
    Write-Host "==== $title ===="
}

$mp = Resolve-MpCmdRun
if (-not $mp) {
    Write-Error "MpCmdRun.exe not found"
    exit 2
}
Write-Host "MpCmdRun: $mp"

Write-Banner "Defender status (before)"
try {
    Get-MpComputerStatus |
        Select-Object AntivirusEnabled, RealTimeProtectionEnabled, IoavProtectionEnabled,
            NISEnabled, AntivirusSignatureVersion, AntivirusSignatureLastUpdated,
            AMProductVersion, AMEngineVersion, AMRunningMode |
        Format-List | Out-String | Write-Host
} catch {
    Write-Host "Get-MpComputerStatus failed: $($_.Exception.Message)"
}

Write-Banner "Update signatures"
$sigOk = $false
try {
    Update-MpSignature -ErrorAction Stop
    $sigOk = $true
    Write-Host "Update-MpSignature succeeded"
} catch {
    Write-Host "Update-MpSignature failed: $($_.Exception.Message)"
}
# MpCmdRun is the fallback: after a successful Update-MpSignature it only spends
# another 10 s to answer "No updates needed".
for ($attempt = 1; -not $sigOk -and $attempt -le 3; $attempt++) {
    Write-Host "MpCmdRun -SignatureUpdate attempt $attempt"
    & $mp -SignatureUpdate 2>&1 | ForEach-Object { Write-Host $_ }
    if ($LASTEXITCODE -eq 0) {
        $sigOk = $true
        break
    }
    Start-Sleep -Seconds 10
}
if (-not $sigOk) {
    Write-Host "WARNING: signature update did not report success; scanning with current definitions"
}

# GitHub Server images ship with real-time protection off. ML detections
# (Wacatac!ml) often only fire via RTP/cloud, so turn them back on when Tamper
# Protection allows it (Server 2022/2025: tamper is off).
Write-Banner "Enable real-time / cloud protection"
try {
    Get-MpPreference |
        Select-Object DisableRealtimeMonitoring, DisableIOAVProtection, DisableTamperProtection,
            MAPSReporting, SubmitSamplesConsent, CloudBlockLevel, CloudExtendedTimeout |
        Format-List | Out-String | Write-Host
} catch {
    Write-Host "Get-MpPreference failed: $($_.Exception.Message)"
}
try {
    Set-MpPreference -DisableRealtimeMonitoring $false -ErrorAction Stop
    Write-Host "Real-time protection enabled"
} catch {
    Write-Host "Could not enable real-time protection: $($_.Exception.Message)"
}
try {
    Set-MpPreference -DisableIOAVProtection $false -ErrorAction SilentlyContinue
    Set-MpPreference -MAPSReporting Advanced -SubmitSamplesConsent SendSafeSamplesConsent -ErrorAction SilentlyContinue
    Set-MpPreference -CloudBlockLevel High -CloudExtendedTimeout 50 -ErrorAction SilentlyContinue
    Set-MpPreference -DisableBlockAtFirstSeen $false -ErrorAction SilentlyContinue
} catch {
    Write-Host "Set-MpPreference (cloud) skipped: $($_.Exception.Message)"
}

Write-Banner "Defender status (after update)"
try {
    Get-MpComputerStatus |
        Select-Object AntivirusEnabled, RealTimeProtectionEnabled,
            AntivirusSignatureVersion, AntivirusSignatureLastUpdated,
            AMEngineVersion, AMRunningMode |
        Format-List | Out-String | Write-Host
} catch {}

$scanRoot = Join-Path $env:RUNNER_TEMP "defender-scan"
if (-not $scanRoot) { $scanRoot = Join-Path $env:TEMP "defender-scan" }
New-Item -ItemType Directory -Path $scanRoot -Force | Out-Null
# Never leave the scan folder on a Defender exclusion list.
try { Remove-MpPreference -ExclusionPath $scanRoot -ErrorAction SilentlyContinue } catch {}

$windowStart = (Get-Date).ToUniversalTime().AddMinutes(-2)
$results = @()

foreach ($raw in $Path) {
    $src = $raw
    if (-not (Test-Path -LiteralPath $src -PathType Leaf)) {
        Write-Host "MISSING: $src (real-time protection may have quarantined it)"
        $failed = $true
        $results += [pscustomobject]@{
            Path = $src
            Status = "missing"
            ExitCode = $null
        }
        continue
    }

    $item = Get-Item -LiteralPath $src
    $hash = (Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    Write-Banner "File $($item.Name)"
    Write-Host "source : $($item.FullName)"
    Write-Host "size   : $($item.Length)"
    Write-Host "sha256 : $hash"
    try {
        $vi = $item.VersionInfo
        Write-Host ("version: FileDescription={0}; ProductName={1}; CompanyName={2}; FileVersion={3}; OriginalFilename={4}" -f `
            $vi.FileDescription, $vi.ProductName, $vi.CompanyName, $vi.FileVersion, $vi.OriginalFilename)
    } catch {}

    $dest = Join-Path $scanRoot $item.Name
    Copy-Item -LiteralPath $item.FullName -Destination $dest -Force
    # Give real-time protection a moment to inspect the copy (Wacatac!ml is FastPath).
    Start-Sleep -Seconds 8
    if (-not (Test-Path -LiteralPath $dest -PathType Leaf)) {
        Write-Host "FILE REMOVED after copy — real-time protection likely quarantined it"
        $failed = $true
        $results += [pscustomobject]@{
            Path = $item.Name
            Sha256 = $hash
            Size = $item.Length
            Status = "quarantined"
            ExitCode = $null
        }
        continue
    }
    $copyHash = (Get-FileHash -LiteralPath $dest -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($copyHash -ne $hash) {
        Write-Host "ERROR: copy hash mismatch ($copyHash)"
        $failed = $true
        continue
    }

    $scanOutput = @()
    $exit = $null
    for ($attempt = 1; $attempt -le 3; $attempt++) {
        Write-Host "MpCmdRun -Scan -ScanType 3 -File $dest -DisableRemediation (attempt $attempt)"
        $scanOutput = @(& $mp -Scan -ScanType 3 -File $dest -DisableRemediation 2>&1 | ForEach-Object { "$_" })
        $exit = $LASTEXITCODE
        $scanOutput | ForEach-Object { Write-Host $_ }
        Write-Host "MpCmdRun exit code: $exit"
        $text = $scanOutput -join "`n"
        if ($exit -eq 0 -or $text -inotmatch "0x800106ba") { break }
        Start-Sleep -Seconds 10
    }

    $text = $scanOutput -join "`n"
    $skipped = $text -imatch '\bwas skipped\b|\bcannot be scanned\b|\bnot performed\b|\bexcluded\b'
    $threatHint = $text -imatch '\bThreat\b'
    $started = $text -imatch '\bScan starting\b'
    $finished = $text -imatch '\bScan finished\b'
    $stillThere = Test-Path -LiteralPath $dest -PathType Leaf

    $status = "clean"
    if (-not $stillThere) {
        $status = "removed"
        $failed = $true
        Write-Host "File disappeared after scan (likely quarantined)"
    } elseif ($skipped -or -not ($started -and $finished)) {
        $status = "skipped"
        $failed = $true
        Write-Host "Scan skipped or incomplete"
    } elseif ($exit -ne 0 -or $threatHint) {
        $status = "threat"
        $failed = $true
        Write-Host "Defender reported a threat or non-zero exit"
    } else {
        Write-Host "No threat reported for $($item.Name)"
    }

    $results += [pscustomobject]@{
        Path = $item.Name
        Sha256 = $hash
        Size = $item.Length
        Status = $status
        ExitCode = $exit
    }
}

Write-Banner "Get-MpThreat"
try {
    $threats = @(Get-MpThreat -ErrorAction SilentlyContinue)
    if ($threats.Count -eq 0) {
        Write-Host "(none)"
    } else {
        $threats | Format-List ThreatID, ThreatName, IsActive, SeverityID, Resources | Out-String | Write-Host
        $failed = $true
    }
} catch {
    Write-Host "Get-MpThreat failed: $($_.Exception.Message)"
}

Write-Banner "Get-MpThreatDetection"
try {
    $detections = @(Get-MpThreatDetection -ErrorAction SilentlyContinue)
    $recent = @($detections | Where-Object {
        $_.InitialDetectionTime -and $_.InitialDetectionTime.ToUniversalTime() -ge $windowStart
    })
    if ($detections.Count -eq 0) {
        Write-Host "(none)"
    } else {
        Write-Host "All detections (count=$($detections.Count)); recent since $($windowStart.ToString('o')): $($recent.Count)"
        $detections |
            Select-Object ThreatID, ThreatName, DomainUser, InitialDetectionTime, Resources, ActionSuccess |
            Format-List | Out-String | Write-Host
        foreach ($d in $recent) {
            $name = $d.ThreatName
            if (-not $name) {
                try { $name = (Get-MpThreatCatalog | Where-Object { $_.ThreatID -eq $d.ThreatID }).ThreatName } catch {}
            }
            Write-Host ("DETECTION: ThreatID={0} ThreatName={1} Resources={2}" -f $d.ThreatID, $name, (($d.Resources | Out-String) -replace '\s+', ' ').Trim())
        }
        if ($recent.Count -gt 0) { $failed = $true }
    }
} catch {
    Write-Host "Get-MpThreatDetection failed: $($_.Exception.Message)"
}

Write-Banner "Defender Operational log (recent)"
try {
    Get-WinEvent -FilterHashtable @{ LogName = "Microsoft-Windows-Windows Defender/Operational"; StartTime = (Get-Date).AddMinutes(-30) } -ErrorAction SilentlyContinue |
        Select-Object -First 40 TimeCreated, Id, LevelDisplayName, Message |
        ForEach-Object {
            $msg = (($_.Message | Out-String) -replace '\s+', ' ').Trim()
            if ($msg.Length -gt 400) { $msg = $msg.Substring(0, 400) }
            Write-Host ("[{0}] id={1} {2}" -f $_.TimeCreated.ToUniversalTime().ToString("o"), $_.Id, $msg)
        }
} catch {
    Write-Host "Get-WinEvent failed: $($_.Exception.Message)"
}

Write-Banner "Summary"
$results | Format-Table -AutoSize | Out-String | Write-Host

if ($failed -and -not $AllowThreats) {
    Write-Host "RESULT: THREATS_OR_SCAN_FAILURE"
    exit 1
}
if ($failed) {
    Write-Host "RESULT: THREATS_OR_SCAN_FAILURE (allowed)"
    exit 0
}
Write-Host "RESULT: CLEAN"
exit 0
