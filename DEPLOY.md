# Deploy do servidor de sinalização (v0.12)

O app e o viewer funcionam **sem** este Worker: se `wss://sinal.instscreen.com.br` não resolver ou recusar a conexão, host e viewer caem nos brokers MQTT públicos. Só publique o Worker quando a conta Cloudflare estiver pronta.

Nada disto entra no cliente: o **App Secret** do Realtime SFU fica só no Worker.

## 1. Cloudflare Worker + Durable Object

No dashboard ([Workers & Pages](https://dash.cloudflare.com/)):

1. Crie um Worker chamado `instscreen-signal` (ou use `npx wrangler deploy` na pasta `worker/`).
2. A config em `worker/wrangler.jsonc` cria duas classes SQLite (plano Free):
   - `Room` — um Durable Object por `#s=` (WebSocket em hibernação)
   - `Budget` — uso estimado do relé SFU no mês
3. Domínio: DNS CNAME `sinal.instscreen.com.br` → o Worker (Custom Domain no Worker, só porta 443 / WSS).
4. Segredos e vars:

```bash
cd worker
npx wrangler login
npx wrangler deploy
# Relé SFU — o App Secret NÃO vai no git:
npx wrangler secret put REALTIME_APP_SECRET
```

Vars em `wrangler.jsonc` (ou no dashboard):

| Nome | O quê |
|---|---|
| `REALTIME_APP_ID` | ID público do app (mesmo valor que `SFU_APP_ID` no VPS). Produção: `4be4ce8951365cfd93664dfa969ec8e3`. Vazio = SFU desligado. |
| `REALTIME_API_BASE` | Base da Connection API. Produção (VPS Hostinger SP): `https://rele.instscreen.com.br/v1` (sem barra no fim). Não volte para `https://rtc.live.cloudflare.com/v1` no deploy. |
| `SFU_RL_IP_PLAY_DAY` | Opcional. Sessões de relé por IP por dia (padrão 300). |
| `BUDGET_GB_LIMIT` | Teto de egresso do relé, em GB/mês. Produção: `7500` (folga no 8 TB/mês do VPS SP). Fallback no código ainda é 900 GB se a var faltar. |

O cliente usa `wss://sinal.instscreen.com.br` por padrão (`relay::DEFAULT_SIGNAL_URL` / `web/relay.js`). Dá para trocar em Configurações → Rede, ou no `config.json` (`signal_url`).

## 2. Relé SFU (VPS Hostinger SP)

Produção aponta o Worker para o SFU próprio em `https://rele.instscreen.com.br` (binário em `sfu/`). O App ID/Secret tem que ser o mesmo no Worker e no VPS (`SFU_APP_ID` / `SFU_APP_SECRET`). O App Secret **não** entra no git: `wrangler secret put REALTIME_APP_SECRET`.

A guarda de orçamento recusa sessão nova perto de 7500 GB/mês; o tráfego já aberto continua. Cada sessão reserva 30 min a 2,5 Mbps e o Worker acerta a conta a cada 5 min com os bytes que o SFU informou (`egressBytes`).

**Ordem de deploy quando os três mudam:** 1) SFU no VPS, 2) Worker, 3) páginas e app. O app novo assina o papel de host com um segredo que não está no link; com um Worker antigo, um app v0.12.7 não consegue responder à sessão do relé e cai no P2P.

No VPS, confira `/etc/instscreen-sfu.env`: `SESSION_TTL` tem que ser longo (padrão agora 12h; com 30 min toda transmissão reconecta a cada meia hora).

Sem App ID/Secret, `/health` responde `{ "ok": true, "sfu": false }` e o app fica só em P2P + sinalização. Cloudflare Realtime (`https://rtc.live.cloudflare.com/v1`) fica só como fallback de código se `REALTIME_API_BASE` faltar — não use isso no próximo `wrangler deploy`.

## 3. Conferir localmente

```bash
cd worker
npm ci
npm test                 # protocolo + Durable Object (Miniflare)
npx wrangler dev --port 8788
```

No app: Configurações → Rede → servidor `ws://127.0.0.1:8788` (só loopback; produção é `wss://` na 443). Viewer: acrescente `&signal=ws://127.0.0.1:8788` no fragmento.

## 4. Endpoints

| Método | Caminho | Função |
|---|---|---|
| GET | `/health` | `{ ok, sfu, budget_ok }` |
| GET | `/budget` | uso estimado do mês |
| GET | `/r/:roomId?role=host\|viewer&vid=` | Upgrade WebSocket. O host manda `auth` e `sfu` (hash da credencial do relé), presos à sala na primeira conexão. O Worker só encaminha ciphertext hex. |
| GET/POST | `/r/:roomId/sfu` | Mint de sessão no relé (`action=publish\|play\|answer\|status`). Só o host abre sessão ou pergunta quem ainda está nela (`status`): a credencial vem de um segredo que não está no link. O App Secret fica no Worker. Recusa perto do teto de 7500 GB/mês. |

A chave (`#k=` / legado `#t=`) **nunca** vai na URL do Worker: só o id de rota `#s=`.

## 5. Relé próprio (VPS Hostinger)

Rode o binário em `sfu/` no VPS (`PUBLIC_IP=189.24.45.48`) atrás de Caddy em `https://rele.instscreen.com.br`. Instruções, unit systemd e variáveis: [`sfu/README.md`](sfu/README.md).

`worker/wrangler.jsonc` já aponta para esse relé (`REALTIME_API_BASE=https://rele.instscreen.com.br/v1`, `BUDGET_GB_LIMIT=7500`). Um `wrangler deploy` a partir do git **não** deve reverter para Cloudflare Realtime. Use o mesmo `REALTIME_APP_ID` / `REALTIME_APP_SECRET` que `SFU_APP_ID` / `SFU_APP_SECRET`. Clientes v0.12.0–v0.12.6 não mudam.
