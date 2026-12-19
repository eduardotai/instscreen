# Windows Defender and code signing

Unsigned, freshly published native binaries (Rust, Go, Tauri) are a regular
Microsoft Defender **machine-learning** false positive. The usual name is
`Trojan:Win32/Wacatac.B!ml` (the `!ml` suffix means heuristic, not a known-malware
signature). SmartScreen may also warn on first download until the file builds
reputation.

## What we found on v0.11.0

Published asset:
[instscreen.exe](https://github.com/eduardotai/instscreen/releases/download/v0.11.0/instscreen.exe)
(`sha256:43e2a356591fee90dbe9022902cdb29945bbf222877e9eab1ab1d9ed14b79901`).

On a GitHub-hosted `windows-2025` runner (signatures `1.465.81.0`,
[identify run](https://github.com/eduardotai/instscreen/actions/runs/49184317428)):

- `Get-Item … VersionInfo` was **empty** (no `FileDescription`, `ProductName`,
  `CompanyName`, `FileVersion`, `OriginalFilename`).
- `MpCmdRun -Scan -ScanType 3 -DisableRemediation` reported **no threats**
  (`Get-MpThreatDetection` empty). GitHub Server images keep
  `RealTimeProtectionEnabled = False` even after `Set-MpPreference
  -DisableRealtimeMonitoring $false`. Wacatac-class `!ml` detections are
  FastPath/ML and typically **only fire on a consumer PC**. Use this scan as a
  signature gate, not as a reproduction of every home-PC heuristic.
- The name on the owner’s machine is almost certainly
  `Trojan:Win32/Wacatac.B!ml` (or another `Wacatac.*!ml` / `Bearfoos.*!ml`
  variant). Copy the **exact** string from Windows Security → Protection
  history when submitting to Microsoft.

This matches the usual shape: a new unsigned Rust GUI `.exe` with no VERSIONINFO
or application manifest, plus legitimate features that overlap malware
heuristics (global hotkeys, screen capture, HTTPS self-update that replaces the
running `.exe`). There is no packer (no UPX) and no Run/Startup persistence.
From v0.12.3 the release also ships an Inno Setup per-user installer
(`instscreen-setup.exe`); Defender scans that binary in the same gate.

After embedding VERSIONINFO + manifest + icon, a fresh release build on the
same runner had populated version info and still scanned **clean**:

`FileDescription=instScreen - share your screen with a link; ProductName=instScreen; CompanyName=instScreen; FileVersion=0.11.0; OriginalFilename=instscreen.exe`

Mitigations in this repo (do not remove features):

- `build.rs` + `winresource` embed VERSIONINFO, an `asInvoker` manifest, and an
  `.ico`.
- Release profile is not stripped or packed.
- The release workflow **fails** if Defender reports a threat before publish.
- Authenticode signing is wired but **skipped until secrets exist**.

## Authenticode (owner)

Signing is what actually moves Defender/SmartScreen. The release job looks at
secrets and signs in place when they are present; unsigned publish still works.

### SignPath Foundation (free for OSS)

1. Apply: <https://signpath.org/apply>
2. Install the SignPath GitHub App on `eduardotai/instscreen`.
3. Create a project `instscreen` and a `release-signing` policy (product name
   `instScreen`; the binary already carries ProductName/ProductVersion).
   Artifact configuration: [`.signpath/artifact-configuration.xml`](../.signpath/artifact-configuration.xml).
4. Repo secrets:
   - `SIGNPATH_API_TOKEN`
   - `SIGNPATH_ORGANIZATION_ID`
5. Code signing policy and privacy statement are already on the README, the
   site home/download section, and [docs/privacy.md](privacy.md).

### Azure Trusted Signing (cheap, Microsoft-issued)

1. Azure account → Trusted Signing account + certificate profile
   (<https://learn.microsoft.com/en-us/azure/trusted-signing/quickstart>).
2. Repo secrets:
   - `AZURE_TRUSTED_SIGNING_TENANT_ID`
   - `AZURE_TRUSTED_SIGNING_CLIENT_ID`
   - `AZURE_TRUSTED_SIGNING_CLIENT_SECRET` (or drop the secret and use OIDC
     with the job’s `id-token: write`)
   - `AZURE_TRUSTED_SIGNING_ENDPOINT` (e.g. `https://eus.codesigning.azure.net`)
   - `AZURE_TRUSTED_SIGNING_ACCOUNT`
   - `AZURE_TRUSTED_SIGNING_PROFILE`
3. If both SignPath and Azure secrets are set, **SignPath wins**.

EV/OV certificates from a public CA also work; they are not wired here.

## Submit a false positive to Microsoft

Do this for **each** quarantined build (at least v0.11.0 and the first signed
or VERSIONINFO build), from a Microsoft account, as the software developer.

1. Open <https://www.microsoft.com/en-us/wdsi/filesubmission> and sign in.
2. **Submission type:** Software developer.
3. Upload **only** the quarantined Windows binary (`instscreen.exe` or
   `instscreen-setup.exe` — not the Linux tarball, not a zip of the repo).
   Max 50 MB. If you must zip it, password is `infected`.
4. **What do you believe this file is?** *Incorrectly detected as malware/malicious*.
5. **Detection name:** the exact string from Windows Security → Protection
   history (commonly `Trojan:Win32/Wacatac.B!ml`). Paste it into “Specify a
   detection name”.
6. **Additional information** (English), include:
   - App: instScreen, open-source screen sharing, MIT,
     <https://github.com/eduardotai/instscreen>
   - Built by GitHub Actions on `windows-latest` from tag `vX.Y.Z`
   - SHA-256 from `SHA256SUMS.txt`
   - Security intelligence version from the PC that quarantined it
     (`Get-MpComputerStatus | Select AntivirusSignatureVersion`)
   - “Unsigned Rust GUI; no packer; VERSIONINFO+manifest embedded from v0.11.1”
7. Track it at <https://www.microsoft.com/wdsi/submissionhistory>. After a
   **Closed** determination you disagree with, use the developer contact form
   on that result page.

The same file from `%ProgramData%\Microsoft\Windows Defender\Quarantine` is
not required: upload the CI artifact or GitHub Release asset of that version.

## What users can do meanwhile

- Download from the official Releases page, then in Windows Security allow
  `instscreen.exe` / `instscreen-setup.exe` / restore it from Quarantine.
- Verify `Get-FileHash … -Algorithm SHA256` against `SHA256SUMS.txt`.
- Building from source (`cargo build --release`) produces a local binary that
  usually is not the cloud-flagged hash.
