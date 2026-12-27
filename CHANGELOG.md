# Changelog

## v0.12.19

Update the app to share several screens in one link. Friends only need to reload the page.

- One link now shares every screen, window and camera you put on air, from the app and from the browser page.
  Before, each one had its own link. Friends see them side by side, can make one larger, and can close the
  ones they do not want. Screens added later show up by themselves, within about 15 s over the internet.
- Stopping one screen keeps the others and the link, even when it was the first one. Someone removed is
  removed from every screen, and one person takes one seat however many screens they watch.
- When several screens carry the same sound, only one of them plays, so there is no echo.
- An app from before this version still opens the link, but shows only the first screen.
- Going live now puts the link first, with one big copy button, and friends asking to join show at the top (#106).
  "Novo link" asks before cutting off people who are watching, and no longer restarts the stream.
- "Máximo de amigos" now applies while live (#106).
- Text and buttons no longer run off the window or over each other in the app (#105).
- On the page, the name is optional, full screen should work on iPhone (not tried on a real one), and the link is
  copied by itself when you start sharing (#107).

## v0.12.18

Update the app to get these fixes. The relay server is already updated on our side.

- Sharing with an upload slower than the chosen quality no longer freezes the picture for up to 8 s again and
  again: the app settles a little below what the upload can carry (#104). On a 4 Mbps upload the picture was
  frozen or broken 7% of the time in our tests, instead of 68%. When a slow upload gets faster, full quality
  takes about 30 s to come back.
- When someone is removed, everyone else on the relay is back in about 1 s even if the goodbye packet gets
  lost. It could take 9 s before (#102, #103).

## v0.12.17

Update the app to get the desktop fixes. The browser page and the relay server are updated on our side.

- Watching in the app on a shaky connection no longer shows a smeared or blocky picture: the viewer keeps
  every frame of a burst instead of dropping most of it (#96). On a PC too slow for the stream, the delay
  grows by about 0.08 s.
- A minimized watch window stops decoding video, so it uses about 24 times less CPU (#95).
- The window no longer freezes while a camera opens on Windows, for about 5 s when it was missing (#90), or
  for about 0.3 s when a window or monitor share starts (#97).
- Browsers join through the relay in about 1.5 s instead of 5.5 s: the relay answers at once (#98) and the page
  prepares the first connection while the name is typed (#99).
- Browser viewers far from the relay on a lossy line freeze less, for about 0.08 s more delay (#101).
- The live dot on the page uses less CPU (#100).

## v0.12.16

- Eliminates video freezes from stale queue shedding, RTX pacing, and slow SFU NACK recovery.
- Fixes 11 high-severity concurrency, media, and Linux bugs (#93):
  - Fixes AB-BA mutex deadlock between `Hub::admit` and `supervise_sfu`, and a TOCTOU race where a kicked relay viewer could receive a rotated E2EE key.
  - Fixes Windows process-name decoding (`PROCESSENTRY32W` stale tail bytes), Media Foundation input-sample reuse UB, detached MF event-pump shutdown race, and the auto-updater UI hang race.
  - Fixes Linux companion session-count shadowing, Hyprland dual same-size monitor restore-token collisions, unbounded VA-API `appsrc` queuing, PipeWire `Node` proxy binding for process identity / own-PID exclusion, and 1080p USB webcam 5 fps YUY2 vs 30 fps MJPEG selection.
- Removes ~5,500 lines of dead leftover Servidor modules, unused widgets/CSS, and redundant dependencies.

## v0.12.15

The host must update for the freeze and audio fixes. The relay server and the Worker do not change.

v0.12.14 shipped with the app still reporting 0.12.13, so it kept offering itself as an update; v0.12.15 reports
its own version again.

- Streams no longer freeze at 0 fps with choppy audio when a game or another program uses the
  whole CPU. Windows was not running the capture, encode, network and audio threads at all while
  every core was busy. They now run level with the game, never above it.
- The app shows the video when you watch in a window. It was black except in full screen.
- Full frames are sent over a few milliseconds instead of all at once, so home routers stop
  dropping part of them, and resending lost packets is no longer capped at 15% of the stream.
- Audio no longer gets short silences mixed in while something is playing, and browsers keep a
  small audio and video buffer (40 ms and 30 ms) instead of none.
- Relay viewers are back in 1 s, not 9 s, when someone is removed (#88).
- Stop ends the stream at once and frees its encoder and port (#89).
- Joining on the local network no longer waits for the internet (#91).

## v0.12.13

- Lower CPU and RAM usage across the live media path: SFrame E2EE (`src/media/e2ee.rs`)
  now encrypts and decrypts in-place without intermediate full-frame copies, and
  the Go SFU (`sfu/`) forwards RTP packets zero-copy and lock-free while compacting
  closed-session history.
- Browser sharing (`web/broadcast.js`) now clears direct-peer handshake and SFU
  disconnect timers on connect/cleanup, fixing timer/closure retention and speeding
  up the web test suite by 13×.
- Build and CI compute optimizations: stripped third-party dev debuginfo, added a
  `release-fast` local benchmark profile, trimmed 4 unused Windows crate features,
  path-gated and deduplicated CI jobs, and added compute-gated Cargo wrappers
  (`scripts/cargo-agent.{ps1,sh}`).

## v0.12.12

- Still screens now stay at a steady 60 fps instead of dropping to 0 fps on Chrome
  and 5 fps on the host: both Windows and Linux repeat the last frame at the
  configured frame rate, CBR filler NALs are stripped cleanly, and the SFrame
  video header (`0xe1`) parses cleanly in Chromium's H.264 depacketizer for
  single-packet and STAP-A frames on both desktop and browser hosts.
- Security, concurrency and reliability fixes across the desktop app, browser
  host/viewer, Go SFU and Cloudflare Worker (in-flight kick/ban & key-rotation
  checks, `same_viewer` empty-`cid` hardening, `"Amigo"` kick fix, SFU
  subscriber error isolation & PLI throttling, Worker settlement ordering &
  month-rollover billing, Windows 10 power-throttling fallback).

## v0.12.11

- Streams from Windows 11 no longer drop from 60 to 20 fps. Windows power saving
  made the AMD encoder wait about 46 ms per frame, at any quality. The app now opts
  out of it while sharing, watching or in a call. The host must update; browsers,
  the relay server and the Worker do not change.

## v0.12.10

- Browsers watching the app through the relay get every frame. They only showed
  full frames, one every 2 seconds: they find where a frame starts in data that is
  encrypted here, so the app now marks it. The host must update; viewers, the relay
  server and the Worker do not change.

## v0.12.9

Fixes laggy streams and black screens on the relay. The relay server (SFU) must
be updated too; the Worker does not change.

- Video packets lost between the host and the relay are sent again. The relay did
  not offer the resend stream (RTX) the app needs, so every loss broke the picture
  until the next full frame. It also asks for lost packets every 20 ms (was 100).
- The app asks for a full frame when it starts watching, and again until it gets
  one. "Live" now means there is a picture, not just data coming in.
- The relay asks for a full frame when a viewer has really connected, and the host
  no longer ignores requests that come too close together.

## v0.12.8

Relay hardening and plain language in the app and pages. Deploy order: SFU, then Worker, then pages and app
([DEPLOY.md](DEPLOY.md)).

- **The native app now sends video through the relay.** The publisher waited for
  an event that never comes to the side making the offer, so relay viewers of the
  app got no picture.
- Browsers use the encrypted relay again (its script failed to load), and no longer
  stay on "Ligando no relé cifrado…" when the video connects before the reply.
- Links that carry a name (`&n=`) no longer crash the viewer page.
- Removed or refused people and the room limit now also apply to the relay, and
  viewers who leave disappear from the list.
- Relay streams survive a dropped publisher: the host publishes again and viewers
  reconnect when the picture stops, even a full room all at once. Sessions last up
  to 12 h (was 30 min).
- Having the link is no longer enough to publish on the relay or to take over the
  host connection on the Worker: that needs a secret that never leaves the host.
  Removing someone from the relay also changes the media key.
- Browser sharing never sends an unencrypted frame to the relay, and never reuses
  an encryption nonce after reconnecting.
- The bitrate adapts to packet loss. A dead video encoder ends the share with a
  message instead of freezing it, and a dead signaling connection is noticed.
- Rate limits are per IP address across all rooms, and the relay budget counts
  the traffic really sent.
- The app and web pages use everyday words instead of networking terms, and error
  messages say what to do next.
- The privacy statement names the real relay (own server, Hostinger São Paulo).

Known limits: over the public MQTT fallback, someone with the link can still
pretend to be the host. In a public share, a removed person can come back with a
new name and a new browser tab.

## v0.12.7

Ships the Worker host/SFU authentication and fail-closed video E2EE from the
security audit (#60), plus host live-room controls: a QR code for the share
link, a signaling reconnect indicator, and cross-platform viewer kick (#62).
Desktop users still on v0.12.6 do not send the new HMAC to the updated
signaling Worker, so they should update to this release.

**What is true in this release**

- The host derives `hostAuthToken` and `sfuAuthToken` with HMAC-SHA256 from the
  room key, so the Worker never sees the raw E2EE fragment key. The room
  rejects missing or unauthorized `role=host` takeover attempts, requires the
  SFU auth token on `publish`, `play`, and `answer`, binds `answer` to a
  `sessionId` issued for that room, and rate-limits SFU mint endpoints.
- Video E2EE fails closed: frames that cannot be encrypted or parsed are
  dropped instead of being sent in plaintext, and the SFU peer requests a
  keyframe.
- `serde_json` is bumped to 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650,
  RUSTSEC-2026-0659).
- The share link card gets a `QR` toggle rendered with `qrcodegen`, the
  preview badge and a status banner show reconnecting or unstable signaling,
  and the viewer list shows `Assistindo (N)` with an `Expulsar` button on
  every platform.
- GitHub Releases still publish `instscreen-setup.exe`, `instscreen.exe`,
  `instscreen-linux-x86_64.tar.gz`, and `SHA256SUMS.txt` as in v0.12.6.

**What this release does not claim**

- Video does not skip every server. The landing copy never claims otherwise.
- A live relay stream is not exercised in CI (unit, property, Miniflare
  and a mocked SFU mint are).
- The in-app updater still replaces the running `instscreen.exe` (portable
  and installed copies); it does not download the installer.

**Windows signing**

Code signing policy: https://github.com/eduardotai/instscreen#code-signing-policy
https://instscreen.com.br/#code-signing-policy

Free code signing provided by SignPath.io, certificate by SignPath Foundation.

Paste the updated `.signpath/artifact-configuration.xml` (`*.exe`, product
instScreen, version from the tag) into the SignPath project before tagging so
both `instscreen.exe` and `instscreen-setup.exe` can be approved.

### PRs

- #60 Worker host/SFU HMAC auth, fail-closed E2EE, serde_json and CI hardening
- #62 share link QR code, signaling reconnect banner, and viewer kick controls
- (this release) bump to 0.12.7

## v0.12.6

Stream audio stays in sync with the picture: Opus is stamped on the same
capture QPC timeline as H.264, capture and peer queues cannot grow past
~40 ms, and Chromium/Opera viewers (P2P and SFU) use a zero jitter-buffer
target instead of the default 100–400 ms audio delay.

**What is true in this release**

- Host audio writes `qpc.instant(capture_time)` and `playout_delay(0, 0)`,
  matching video, so RTCP Sender Reports / abs-capture-time can lip-sync.
  Capture time comes from WASAPI `GetBuffer` QPC (or `now` minus queue age).
- At most two Opus packets per peer and two WASAPI PCM frames (~40 ms);
  extras are dropped. Trimmed PCM skips the RTP clock by the discarded
  samples so remaining packets stay on the capture timeline.
- WASAPI `IAudioClient::Initialize` requests 0 / 20 / 40 ms (engine
  period) instead of 100 ms. Linux PipeWire keeps three in-flight frames
  and skips RTP when a frame is dropped.
- The browser viewer sets `jitterBufferTarget` / `playoutDelayHint` to 0
  on both P2P and SFU tracks and re-applies that from `getStats`.
- GitHub Releases still publish `instscreen-setup.exe`, `instscreen.exe`,
  `instscreen-linux-x86_64.tar.gz`, and `SHA256SUMS.txt` as in v0.12.5.
  The SFU VPS binary and signaling Worker do not need a deploy for this
  fix; the desktop app and `web/` (GitHub Pages) do.

**What this release does not claim**

- Video does not skip every server. The landing copy never claims otherwise.
- A live relay stream is not exercised in CI (unit, property, Miniflare
  and a mocked SFU mint are).
- The in-app updater still replaces the running `instscreen.exe` (portable
  and installed copies); it does not download the installer.

**Windows signing**

Code signing policy: https://github.com/eduardotai/instscreen#code-signing-policy
https://instscreen.com.br/#code-signing-policy

Free code signing provided by SignPath.io, certificate by SignPath Foundation.

Paste the updated `.signpath/artifact-configuration.xml` (`*.exe`, product
instScreen, version from the tag) into the SignPath project before tagging so
both `instscreen.exe` and `instscreen-setup.exe` can be approved.

### PRs

- #74 lip-sync stream audio with video capture clock; ship as 0.12.6

## v0.12.5

Windows installer (Inno Setup, per-user, Brazilian Portuguese), a live-room
layout fix so the hotkey chips and **Parar transmissão** no longer paint on
top of the empty-peers line and the action row, host-minted SFU play SDP so
Opera viewers can join the encrypted relay, a VERSIONINFO trim so the
installer ProductName check survives Inno Setup's trailing-space padding,
and a release-workflow fix so GitHub Actions publishes those files at all.

**What is true in this release**

- GitHub Releases publish `instscreen-setup.exe` (stable name for
  `releases/latest/download/…`) alongside the portable `instscreen.exe`,
  `instscreen-linux-x86_64.tar.gz`, and `SHA256SUMS.txt`. The Windows
  artifact stages both `.exe` files into one `dist/` folder before upload
  so `download-artifact` with `merge-multiple` keeps them flat (v0.12.4
  stored `release/` and `inno-setup/` prefixes and checksums failed). Tags
  `v0.12.3` and `v0.12.4` are left as-is. The installer is per-user
  (`PrivilegesRequired=lowest`, `{localappdata}\instScreen`), with a Start
  Menu shortcut, optional Desktop shortcut, Add/Remove Programs uninstaller,
  and a launch-after-install option. A stable `AppId` GUID upgrades in place.
- The landing page and README treat the installer as the primary Windows
  download; the portable `.exe` stays linked next to it.
- The live share view reserves the stop bar with `egui::Panel::bottom` and
  scrolls the rest. `Layout::bottom_up` after `set_min_height(available_height)`
  was overlapping widgets when the filled frame had less remaining height than
  the bar (default 440×700 and smaller).
- The host mints the SFU play session itself and returns
  `{relay, sessionId, sessionDescription}` over signaling. Browser viewers
  (including Opera) apply that SDP instead of a cross-origin fetch to the
  Worker after signaling. Retrying the same name no longer duplicates the
  viewer row. UI copy says “relé cifrado”.
- Windows CI compiles the `.iss` against a stub with `-RequireVersionInfo`.
  The post-compile ProductName check trims Inno Setup's fixed-width
  VERSIONINFO padding before comparing. The release job builds the installer
  from the signed app, signs the installer, and Defender-scans both binaries.

**What this release does not claim**

- Video does not skip every server. The landing copy never claims otherwise.
- A live relay stream is not exercised in CI (unit, property, Miniflare
  and a mocked SFU mint are).
- The in-app updater still replaces the running `instscreen.exe` (portable
  and installed copies); it does not download the installer.

**Windows signing**

Code signing policy: https://github.com/eduardotai/instscreen#code-signing-policy
https://instscreen.com.br/#code-signing-policy

Free code signing provided by SignPath.io, certificate by SignPath Foundation.

Paste the updated `.signpath/artifact-configuration.xml` (`*.exe`, product
instScreen, version from the tag) into the SignPath project before tagging so
both `instscreen.exe` and `instscreen-setup.exe` can be approved.

### PRs

- #70 Windows Inno Setup installer, landing/README primary download, live-room overlap fix
- #71 host-minted SFU play SDP so Opera viewers can join the relay
- #72 trim Inno Setup VERSIONINFO padding; ship as 0.12.4
- (this release) flatten Windows release artifacts; ship as 0.12.5

## v0.12.2

Hover motion on Compartilhar and related controls, auto-suggested per-app
audio when you pick a window, and an audio picker that lists only open apps.
The signaling Worker is pinned to the Hostinger São Paulo VPS relay so a
future `wrangler deploy` from git does not revert to Cloudflare Realtime.

**What is true in this release**

- The circular **Compartilhar** button eases scale, glow ring, fill, and icon
  size on hover/press. Source rows, primary/ghost/danger buttons, segmented
  control, Trocar, and the Som/Qualidade/Quem entra cards get the same kind
  of subtle feedback.
- Picking **Aplicativo / Uma janela** matches that window to a picker entry
  (PID, then executable, then title) and switches audio to that app when
  the current choice is Auto/Sistema or the last auto-match. Sem áudio or
  an explicit other app gets a one-click “Capturar o áudio de {app}?”.
- “Só alguns apps” is the union of visible window owners and active user
  audio sessions (WASAPI / PipeWire), not every process on the machine.
  Helpers and instScreen itself are dropped; multiple PIDs of the same exe
  collapse to one row.
- `worker/wrangler.jsonc` production vars point at
  `https://rele.instscreen.com.br/v1` with `BUDGET_GB_LIMIT=7500`. Rust and
  browser clients are unchanged on the wire (same protocol as v0.12.0 /
  v0.12.1).

**What this release does not claim**

- Video does not skip every server. The landing copy never claims otherwise.
- A live relay stream is not exercised in CI (unit, property, Miniflare
  and a mocked SFU mint are).

**Windows signing**

Code signing policy: https://github.com/eduardotai/instscreen#code-signing-policy
https://instscreen.com.br/#code-signing-policy

Free code signing provided by SignPath.io, certificate by SignPath Foundation.

### PRs

- #67 pin instscreen-signal SFU to Hostinger SP VPS
- #68 hover animations, auto-suggested per-app audio, open-apps-only picker

## v0.12.1

Internet (non-LAN) streams use the Cloudflare Realtime E2EE SFrame relay
from the first viewer, instead of waiting until the 4th.

**What is true in this release**

- On the internet, when the Worker reports `sfu: true` and `budget_ok: true`,
  the host publishes once to Cloudflare Realtime starting at 1 viewer. Media
  on that path is SFrame-encrypted (RFC 9605-style): the relay forwards
  packets and can see traffic volume, but not the picture. There is no
  unencrypted relay.
- LAN shares stay direct (DTLS-SRTP) and do not consume Cloudflare quota.
- Direct P2P is the automatic fallback if the SFU is unavailable, the
  monthly 900 GB budget is exhausted, or relay session setup fails.
- The Entrega indicator in the native app and the viewer route badge
  (`Direto · P2P` vs `Relé cifrado · SFrame`) follow the active path.
- The Worker is unchanged: it already mints Realtime sessions and does not
  decide P2P vs relay. No Worker redeploy is required for this release.

**What this release does not claim**

- Video does not skip every server. The landing copy never claims otherwise.
- A live relay stream is not exercised in CI (unit, property, Miniflare
  and a mocked SFU mint are).

**Windows signing**

Code signing policy: https://github.com/eduardotai/instscreen#code-signing-policy
https://instscreen.com.br/#code-signing-policy

Free code signing provided by SignPath.io, certificate by SignPath Foundation.

### PRs

- (this release) relay from the 1st internet viewer; LAN stays P2P

## v0.12.0

Own signaling Worker on Cloudflare (`wss://sinal.instscreen.com.br`) and a hybrid
relay so a fourth viewer (or a failed ICE pair) does not need a second copy of
the host's upload.

**What is true in this release**

- Until 3 internet viewers, media stays peer-to-peer (DTLS-SRTP).
- From the 4th viewer, or if ICE fails, the host publishes once to Cloudflare
  Realtime and viewers pull from it. Media on that path is SFrame-encrypted
  (RFC 9605-style): the relay forwards packets and can see traffic volume, but
  not the picture. There is no unencrypted relay.
- Signaling is AES-256-GCM. The Worker sees a room id (`#s=`), IP, time and
  ciphertext — not the fragment key (`#k=` / legacy `#t=`). If the Worker is
  unreachable, hosts still fall back to the public MQTT brokers.
- The Worker mints Realtime sessions (the app secret stays server-side) and
  refuses new play sessions near 900 GB/month of estimated SFU egress (free
  tier is 1 000 GB/month).
- LAN shares never use the relay.

**What this release does not claim**

- Video does not skip every server. The landing copy never claims otherwise.
- A live 4+ viewer relay stream is not exercised in CI (unit, property, Miniflare
  and a mocked SFU mint are). The owner verified `/health` (`sfu: true`) and a
  publish mint that returned a real SDP answer.

**Windows signing**

Code signing policy: https://github.com/eduardotai/instscreen#code-signing-policy
https://instscreen.com.br/#code-signing-policy

Free code signing provided by SignPath.io, certificate by SignPath Foundation.

### PRs

- #50 signaling Worker + Durable Objects, fragment split, MQTT fallback
- #51 SFrame E2EE (desktop NAL + browser encoded transforms)
- #53 hybrid P2P + Realtime SFU, budget guard, ICE-fail fallback
- #54 v0.12 landing/Foco copy
- #57 SignPath Foundation policy and signing workflow
