# Changelog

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
