# Privacy and network communication

This statement describes which networked systems instScreen contacts, when, and what they can see. It applies to the Windows and Linux apps in this repository and to the browser pages on [instscreen.com.br](https://instscreen.com.br/).

instScreen has no user accounts, no ads and no telemetry or analytics. The project does not run a service that collects usage data.

Internet signaling (SDP/ICE) is encrypted with **AES-256-GCM** using a key from the `#` part of the link, which browsers never send to a server. The app tries the instScreen signaling service on Cloudflare first (`wss://sinal.instscreen.com.br`, a Worker with Durable Objects). If that service is down or not deployed, it falls back to **public MQTT brokers**. Those servers cannot read the messages, but they do see connection metadata (IP, time, and a route id or topic name). On the internet, from the first viewer, media is published once to Cloudflare Realtime with SFrame encryption whenever the SFU is available and within the monthly budget: the relay forwards packets and can see traffic volume, but not the picture. LAN shares stay peer to peer (DTLS-SRTP). If the SFU is down, the budget is exhausted, or relay setup fails, internet viewers fall back to P2P.

## What the app sends over the network

| When | Destination | What is sent / what the service can see | Started by |
|---|---|---|---|
| On startup, then every 30 minutes | GitHub API (`api.github.com`, `/repos/eduardotai/instscreen/releases/latest`) | An anonymous HTTPS request asking for the latest release. Like any web request, it reveals the user's IP address and the app version (User-Agent `instScreen/<version>`). No identifiers are sent. | Automatic |
| When the user clicks **Atualizar para vX** | GitHub Releases (`github.com`, `*.githubusercontent.com`) | Downloads the new `instscreen.exe` over HTTPS, checks its size and SHA-256 against what GitHub publishes, then replaces the running `.exe` and restarts it. | User |
| While sharing over the internet, or while watching | instScreen signaling Worker `wss://sinal.instscreen.com.br` (Cloudflare Worker + Durable Object), then public MQTT brokers if it fails: `wss://broker.emqx.io:8084/mqtt` (EMQX), `wss://broker.hivemq.com:8884/mqtt` (HiveMQ), `wss://test.mosquitto.org:8081/mqtt` (Eclipse Mosquitto) | Signaling only: the connection setup messages (SDP/ICE) that let the two computers find each other. Encrypted with AES-256-GCM using a key derived from the token in the `#k=` / `#t=` part of the link. The Worker sees the route id (`#s=`), IP, timestamps and ciphertext — not the key. Brokers see IP, time and topic names. Settings → Rede can change `signal_url` and the broker list. | User (starts or joins a share) |
| On a local network | The host PC itself (HTTP, default port 8787) | The host serves the viewer page and signaling directly. Nothing leaves the local network for signaling. | User |
| When connecting to a peer | STUN servers `stun.l.google.com:19302`, `stun1.l.google.com:19302`, `stun.cloudflare.com:3478` | A small request so each side learns its public IP address and port. The STUN server sees the IP address. Custom STUN servers can be set in Settings → Rede. | User (starts or joins a share) |
| During a share | LAN: the other participants directly. Internet: Cloudflare Realtime from the 1st viewer (P2P if the SFU is down, the budget is exhausted, or setup fails) | LAN: video and audio go peer to peer (DTLS-SRTP). Internet: one SFrame-encrypted ingress; the SFU forwards but cannot see the picture. The Worker mints sessions; the Realtime app secret stays server-side. | User |
| When the user clicks **Medir** (upload test) | Cloudflare speed test (`speed.cloudflare.com`) | Uploads 8 MiB of fixed bytes to measure upload speed. Cloudflare sees the IP address. The result is stored locally. | User |

The viewer page that friends open on instscreen.com.br is a static page hosted on GitHub Pages. It loads the page from GitHub Pages (which sees the visitor's IP address, as any web host does) and then uses the same signaling brokers and STUN servers listed above. The landing page asks the GitHub API for the latest version number to show it on the download button.

## Data stored on the computer

- Settings are stored in `%APPDATA%\instScreen\config.json` (Windows) or `~/.config/instscreen/` (Linux).
- The browser viewer stores only the display name the viewer typed, in the browser's local storage.

## Local companion bridge

The app listens on `127.0.0.1:17879` so that the "share in the browser" page can hand the capture over to the native app. It accepts only local connections and requires the user to approve pairing inside the app.

## Turning network features off

- The upload test only runs when the user clicks **Medir** or runs `instscreen upload-test`.
- Signaling URL, MQTT brokers, STUN servers and the viewer page URL can be changed in Settings → Rede.
- There is currently **no setting to turn off the automatic update check**.

## Removing instScreen

- **Windows (installer):** quit from the tray icon (**Sair**), uninstall from Settings → Apps, and optionally delete the settings folder `%APPDATA%\instScreen`.
- **Windows (portable `instscreen.exe`):** quit from the tray, delete `instscreen.exe`, and delete `%APPDATA%\instScreen`.
- **Linux:** quit the app, remove the binary (and the desktop entry if you installed one), and delete `~/.config/instscreen/`.

---

# Privacidade e comunicação em rede (PT-BR)

O instScreen não tem conta, anúncio nem telemetria. A sinalização na internet é cifrada com **AES-256-GCM** (chave depois do `#` do link). O app tenta primeiro o serviço de sinalização do instScreen na Cloudflare (`wss://sinal.instscreen.com.br`). Se esse serviço estiver fora, cai nos **brokers MQTT públicos**. Esses servidores não leem as mensagens, mas veem IP e horário. Na internet, desde o 1º amigo, o media passa por um relé da Cloudflare cifrado com SFrame (quando o SFU está no ar e dentro do orçamento): o relé encaminha mas não vê a imagem, e vê o volume de tráfego. Na LAN, vídeo e áudio vão direto entre os PCs (DTLS-SRTP). Se o relé estiver fora, o orçamento estourar, ou a sessão falhar, cai no P2P.

Ele acessa a rede nestes casos:

- **Ao abrir, e depois a cada 30 minutos:** consulta anônima ao GitHub (`api.github.com`) pra saber se existe versão nova. Como em qualquer acesso, o GitHub vê o IP e a versão do app (`User-Agent instScreen/<versão>`). O download da atualização só acontece quando o usuário clica em **Atualizar**; o arquivo é conferido pelo SHA-256 e substitui o `.exe`.
- **Ao transmitir pela internet ou assistir:** a conexão inicial (sinalização) tenta `wss://sinal.instscreen.com.br` (Worker na Cloudflare) e, se falhar, os brokers MQTT públicos (`broker.emqx.io`, `broker.hivemq.com`, `test.mosquitto.org`). Tudo cifrado com AES-256-GCM com a chave que vem depois do `#` do link. Os servidores não leem as mensagens, mas veem o IP e o horário. Dá pra trocar URL e lista em Configurações → Rede.
- **Na rede local:** o próprio PC hospeda a página e a sinalização (HTTP, porta 8787). Nada sai da rede local pra conectar.
- **Ao conectar:** servidores STUN do Google e da Cloudflare (`stun.l.google.com`, `stun1.l.google.com`, `stun.cloudflare.com`) ajudam cada lado a descobrir seu IP público.
- **Durante a transmissão:** na internet, desde o 1º amigo, uma cópia SFrame sobe ao relé da Cloudflare (Realtime SFU) quando o SFU está no ar e dentro do orçamento: o relé encaminha mas não vê a imagem. Na LAN, vídeo e áudio vão direto de um PC ao outro (DTLS-SRTP). Se o relé estiver fora, o orçamento estourar, ou a sessão falhar, cai no P2P.
- **Ao clicar em Medir:** o app envia 8 MiB de dados fixos ao teste de velocidade da Cloudflare (`speed.cloudflare.com`) pra medir o upload.

As configurações ficam em `%APPDATA%\instScreen\config.json` (Windows) ou `~/.config/instscreen/` (Linux). O app também escuta só em `127.0.0.1:17879` pra a página do navegador falar com o app nativo (conexão local, com aprovação na hora). Não existe opção pra desligar a consulta automática de atualização.

Pra remover o app no Windows: se instalou pelo `instscreen-setup.exe`, feche pela bandeja (**Sair**), desinstale em Configurações → Aplicativos e, se quiser, apague `%APPDATA%\instScreen`. Se usou o `.exe` portátil: feche pela bandeja, apague o `instscreen.exe` e a mesma pasta. No Linux: feche o app, remova o binário e apague `~/.config/instscreen/`.
