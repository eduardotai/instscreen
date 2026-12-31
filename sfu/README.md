# instscreen-sfu

Self-hosted WebRTC SFU that implements Cloudflare's Realtime **Connection API**, so the existing signaling Worker (`worker/src/sfu.js`) can point `REALTIME_API_BASE` at this process with **zero changes** to v0.12.0–v0.12.6 Rust and browser clients.

Media is **raw RTP passthrough** (`TrackLocalStaticRTP.Write`). H.264 NALUs and Opus frames — including SFrame E2EE ciphertext — are never depacketized or decoded. RTCP PLI/FIR from viewers is forwarded to the publisher, and a PLI is sent as soon as a new subscriber attaches.

## Worker wiring

The Worker already calls:

```
POST {REALTIME_API_BASE}/apps/{REALTIME_APP_ID}/sessions/new
POST {REALTIME_API_BASE}/apps/{REALTIME_APP_ID}/sessions/{sessionId}/tracks/new
PUT  {REALTIME_API_BASE}/apps/{REALTIME_APP_ID}/sessions/{sessionId}/renegotiate
Authorization: Bearer {REALTIME_APP_SECRET}
```

These values are pinned in `worker/wrangler.jsonc` so a future `wrangler deploy` keeps using the VPS instead of Cloudflare Realtime. Keep the same App ID; `REALTIME_APP_SECRET` stays a Wrangler secret and is never committed:

| Worker var | Value on Eduardo's VPS |
|---|---|
| `REALTIME_API_BASE` | `https://rele.instscreen.com.br/v1` |
| `REALTIME_APP_ID` | same string as `SFU_APP_ID` below |
| `BUDGET_GB_LIMIT` | `7500` (safety brake under the VPS 8 TB/month allowance) |
| `REALTIME_APP_SECRET` | same string as `SFU_APP_SECRET` below (secret, not in git) |

Do **not** put a trailing slash on `REALTIME_API_BASE`. The Worker appends `/apps/{id}/...`.

## Build

Go 1.25+ (see `go.mod`). Static Linux binary:

```bash
cd sfu
CGO_ENABLED=0 go build -trimpath -ldflags="-s -w -X main.version=$(git describe --always --dirty)" \
  -o instscreen-sfu ./cmd/instscreen-sfu
sudo install -m 755 instscreen-sfu /usr/local/bin/instscreen-sfu
```

Tests:

```bash
go test -race ./...
```

## Run (behind Caddy on 443)

Listen on loopback; Caddy terminates HTTPS for `rele.instscreen.com.br`.

`/etc/instscreen-sfu.env`:

```
SFU_APP_ID=4be4ce8951365cfd93664dfa969ec8e3
SFU_APP_SECRET=<same value as the Worker REALTIME_APP_SECRET>
LISTEN_ADDR=127.0.0.1:8080
PUBLIC_IP=189.24.45.48
ICE_LITE=true
UDP_PORT_MIN=50000
UDP_PORT_MAX=50999
# Alternatively, one UDP port instead of the range:
# UDP_MUX_PORT=50000
IDLE_TIMEOUT=60s
CONNECT_TIMEOUT=60s
SESSION_TTL=12h
```

systemd:

```bash
sudo cp instscreen-sfu.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now instscreen-sfu
```

Caddy site (443 → loopback HTTP):

```
rele.instscreen.com.br {
    reverse_proxy 127.0.0.1:8080
}
```

Open **UDP 50000–50999** (or `UDP_MUX_PORT`) on the VPS firewall / Hostinger panel toward `0.0.0.0/0`. HTTPS 443 is only for the API.

Health (no auth): `GET https://rele.instscreen.com.br/health` → `{"ok":true,"sessions":N,"tracks":M}`.

## Environment

| Variable | Default | Meaning |
|---|---|---|
| `SFU_APP_ID` or `REALTIME_APP_ID` | required | Path `/v1/apps/{appId}/...` must match |
| `SFU_APP_SECRET` or `REALTIME_APP_SECRET` | required | `Authorization: Bearer` |
| `LISTEN_ADDR` | `127.0.0.1:8080` | HTTP bind (API only) |
| `PUBLIC_IP` | empty | ICE host rewrite (`NAT1To1IPs`) for 1:1 NAT |
| `UDP_PORT_MIN` / `UDP_PORT_MAX` | `50000` / `50999` | Ephemeral ICE UDP range |
| `UDP_MUX_PORT` | unset | If set, all ICE shares this one UDP port |
| `ICE_LITE` | `true` | ICE-Lite (clients do full ICE) |
| `PLAYOUT_DELAY` | `true` | Set each browser viewer's video buffer (see below). `false` turns it off |
| `INCLUDE_LOOPBACK` | `false` | Advertise `127.0.0.1` (tests only) |
| `IDLE_TIMEOUT` | `60s` | Close after ICE disconnected |
| `CONNECT_TIMEOUT` | `60s` | Close if ICE never connects |
| `SESSION_TTL` | `12h` | Hard cap per session (safety net) |
| `GATHER_TIMEOUT` | `5s` | ICE gather wait before returning SDP |

`REALTIME_*` aliases exist so the same names as the Worker can be copied into the env file.

## Adaptive video buffer

With `PLAYOUT_DELAY` on, the SFU writes the `playout-delay` RTP header extension on the video it sends to each viewer that negotiated it (`internal/sfu/playout.go`). The payload is not touched.

| Viewer state | Buffer (min–max) | Leaves when |
|---|---|---|
| Clean | 0–20 ms | The viewer sends a NACK, or a packet from the publisher is missing |
| Recovering | min = RTT + 20 ms, at least 50 ms (RTT + 60 ms past 100 ms of RTT), at most 400 ms; max = min + 100 ms | 20 s without loss, then it shrinks 10 ms every 250 ms |

The RTT to the viewer comes from its RTCP receiver reports. For loss on the publisher's side, the time missing packets took to arrive is used. The page (`web/index.html`) drops its own video buffer floor only when this extension was negotiated. Viewers that do not negotiate it, such as the desktop app, get packets unchanged.

To turn it off, set `PLAYOUT_DELAY=false` in `/etc/instscreen-sfu.env` and restart the service.

## HTTP API (Cloudflare-compatible)

Base: `/v1`. Auth on `/v1/apps/{appId}/...`: Bearer secret + matching app id.

| Method | Path | Notes |
|---|---|---|
| `GET` | `/health` | `{"ok":true,"sessions":N,"tracks":M}` — no auth |
| `POST` | `/v1/apps/{appId}/sessions/new` | **201** `{sessionId}` |
| `POST` | `/v1/apps/{appId}/sessions/{id}/tracks/new` | local (+ offer) → answer; remote → offer + `requiresImmediateRenegotiation: true` |
| `PUT` | `/v1/apps/{appId}/sessions/{id}/renegotiate` | viewer answer |
| `GET` | `/v1/apps/{appId}/sessions/{id}` | tracks + byte counters |
| `PUT` | `/v1/apps/{appId}/sessions/{id}/tracks/close` | `force: true` or with SDP |

Errors use `{errorCode, errorDescription, error}` so `worker/src/sfu.js` (`errorDescription \|\| error`) keeps working.

Byte accounting: the Worker reserves an estimate per play session (`playReserveBytes`), then reads the real `egressBytes` from `GET /sessions/{id}` every few minutes and settles the difference. A closed session keeps answering `{"connectionState":"closed","egressBytes":N}` (last 4096 sessions, in memory).

When a publisher session ends, its subscriber sessions are closed too, so viewers reconnect instead of staying on a frozen picture.

## VPS notes (Hostinger São Paulo)

- Advertise `PUBLIC_IP=189.24.45.48`. If the public address is already on the NIC (typical VPS), pion still uses it as the ICE host; the rewrite is harmless.
- 8 TB/month is far above the previous Cloudflare Realtime free-tier cap; production pins Worker `BUDGET_GB_LIMIT` to `7500` as a safety brake.
- Sessions and goroutines exit on ICE failed/closed, idle disconnect, TTL, or process shutdown.
