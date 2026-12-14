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
| `REALTIME_APP_ID` | ID público do app Cloudflare Realtime / Calls. Produção: `4be4ce8951365cfd93664dfa969ec8e3`. Vazio = SFU desligado. |
| `REALTIME_API_BASE` | Base da Connection API. Padrão `https://rtc.live.cloudflare.com/v1`. |
| `BUDGET_GB_LIMIT` | Teto estimado de egresso do relé, em GB/mês. Padrão `900` (free tier é 1 000 GB). |

O cliente usa `wss://sinal.instscreen.com.br` por padrão (`relay::DEFAULT_SIGNAL_URL` / `web/relay.js`). Dá para trocar em Configurações → Rede, ou no `config.json` (`signal_url`).

## 2. App Cloudflare Realtime (SFU)

1. Dashboard → **Realtime** / **Calls** → Create application.
2. Copie o **App ID** para `REALTIME_APP_ID`.
3. Copie o **App Secret** com `wrangler secret put REALTIME_APP_SECRET`.
4. Confira no painel se o plano grátis do SFU pede cartão. A guarda de orçamento recusa sessão nova perto de 900 GB/mês; o tráfego já aberto continua.

Sem App ID/Secret, `/health` responde `{ "ok": true, "sfu": false }` e o app fica só em P2P + sinalização.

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
| GET | `/r/:roomId?role=host\|viewer&vid=` | Upgrade WebSocket. O Worker só encaminha ciphertext hex. |
| GET/POST | `/r/:roomId/sfu` | Mint de sessão Cloudflare Realtime (`action=publish\|play\|answer`). O App Secret fica no Worker. Recusa perto do teto de 900 GB/mês. |

A chave (`#k=` / legado `#t=`) **nunca** vai na URL do Worker: só o id de rota `#s=`.
