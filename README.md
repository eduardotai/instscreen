<img src="assets/icon.svg" width="64" height="64" alt="">

# instScreen

**Compartilhe a tela com um link.** A forma mais fácil, de código aberto, de transmitir a tela para os amigos: quem assiste não instala nada. App nativo para Windows e Linux, ou pelo navegador. P2P, grátis, sem conta.

**[instscreen.com.br](https://instscreen.com.br/)** · **[Compartilhar no navegador](https://instscreen.com.br/transmitir.html)** · **[Baixar](https://github.com/eduardotai/instscreen/releases/latest)**

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

Compartilhamento de tela, áudio, texto e voz entre amigos — **grátis, de código aberto**, escrito em Rust para Windows e Linux.

O vídeo sai **do seu PC direto para cada amigo (P2P)**, cifrado, sem servidor de mídia e com custo de infra zero. Quem transmite usa o app nativo (recomendado para jogos) ou o próprio navegador; quem assiste abre um link no navegador, ou o app.

## Por que existe

O instScreen nasceu para **poucos amigos vendo a tela de quem está jogando**, com o jogo em primeiro lugar. Sem hook, sem injeção, sem encode na CPU no caminho principal, sem copiar o frame da GPU para a RAM. Ferramentas de reunião e de live ou pesam no jogo, ou passam a mídia por um servidor, ou as duas coisas.

Documentação interna do projeto: [PRD.md](PRD.md) (requisitos e decisões) e [METRICS.md](METRICS.md) (metas e medições).

## O que tem

- **Captura sem hook nem injeção** (`Windows.Graphics.Capture`): monitor, janela ou webcam. Seguro com anti-cheat porque não toca no processo do jogo.
- **Frame na GPU até o encoder de hardware** (AMF, NVENC ou QuickSync via Media Foundation). Conversão BGRA → NV12 e o encode acontecem na VRAM (`VideoProcessorBlt` + `MFCreateDXGISurfaceBuffer`). Zero cópia GPU→CPU no caminho principal.
- **1 encode para todos os amigos** (até 5 viewers por padrão; o teto da config é 10). Os mesmos NALs H.264 são enviados a cada peer.
- **Amigos assistem pelo navegador** (só o link) ou **pelo app** (aba Assistir). Mesmo link, mesmo protocolo.
- **Áudio do sistema sem a voz do Discord**, só os apps que você marcar, ou nenhum. WASAPI loopback → Opus.
- **Servidor próprio** (aba Servidor): canais de texto e de voz no PC de um dos amigos, cifrado de ponta a ponta, voz em pacotes de 10 ms, transmissão de tela dentro da chamada, importação de canais e histórico do Discord.
- **Atalhos globais:** `Ctrl+Shift+L` inicia/para a transmissão; `Ctrl+Shift+G` pega o jogo em foco e o áudio dele; `Ctrl+Shift+R` salva o Instant Replay (buffer dos últimos N segundos já encoded, sem re-encode); `Ctrl+Shift+M` / `Ctrl+Shift+D` mutam / ensurdecem na chamada.
- Um único `.exe`, sem instalador. Atualização opcional pelo GitHub Releases (SHA-256 conferido no download).

## Usar

### Pelo navegador (sem instalar)

Abra [instscreen.com.br/transmitir.html](https://instscreen.com.br/transmitir.html), escolha tela, janela ou câmera, clique em **Compartilhar tela e gerar link** e mande o link. Funciona em Windows, macOS e Linux; navegadores de celular não capturam a tela, só a câmera. Para jogos pesados, use o app: o navegador pode codificar o vídeo na CPU.

### Pelo app para Windows

1. Baixe o `instscreen.exe` em [Releases](https://github.com/eduardotai/instscreen/releases/latest) (arquivo único, Windows 10 2004 ou superior) ou compile (abaixo).
2. Escolha **o que transmitir** (monitor, janela ou webcam), o **áudio** (sistema, só os apps marcados, ou nenhum) e a **qualidade** (preset de resolução/bitrate, ou a resolução do preset com **Bitrate próprio**).
3. Clique em **Iniciar transmissão** ou aperte **Ctrl+Shift+L**.
4. Clique em **Copiar** e mande o link.

- **Várias telas ao mesmo tempo:** ao vivo, **Adicionar tela** põe mais um monitor, janela ou câmera no ar, cada um com o próprio link. O upload medido é dividido entre elas.
- **Quem pode entrar:** **Qualquer um com o link**, ou **Só quem eu aceitar**.
- **Dica:** em **Seu upload**, clique em **medir**. O app usa esse valor para dividir a banda e recusar um amigo a mais quando o upload não comporta.

O app fica no ícone da bandeja (vermelho enquanto transmite). Fechar a janela só a esconde; para sair, use **Sair** no menu da bandeja.

### Assistir pelo app (opcional)

Quem tem o `instscreen.exe` cola o link na aba **Assistir**. Tela cheia com **F11** ou duplo clique. O botão **+** abre mais um link; só a tela em foco tem som.

Pelo terminal: `instscreen watch "<link>"`.

### Servidor (texto e voz)

1. Quem hospeda abre a aba **Servidor** e clica em **Abrir meu servidor**. Canais e mensagens ficam em `%APPDATA%\instScreen\servidor.json`; o código de convite não muda entre um dia e outro.
2. **Convidar amigos** gera o link (`https://…/servidor.html#s=…&t=…`).
3. Quem tem o app cola o link em **Servidor → Entrar**. Quem não tem abre no navegador (Chrome, Edge, Firefox ou celular): texto e voz, sem instalar. Quem entra recebe o histórico.

Resumo do que o servidor faz (detalhe na interface):

- Texto com reenvio até o host confirmar; reações, edição e exclusão no app.
- Voz em canal: microfone só abre dentro do canal; mixagem no PC de quem assiste.
- Transmitir a tela na chamada (qualidade e áudio vêm da aba Transmitir; o áudio da própria chamada é excluído para não haver eco).
- Mensagens diretas, amigos, bloqueio, perfil (nome, foto até 2 MB, bio, status).
- Anexos de até 25 MB, cifrados, cota de 2 GB no host (só no app por enquanto).
- Importar canais e as últimas 1000 mensagens de um servidor do Discord (token usado só na hora, não fica salvo). Passo a passo: [discord.com/developers/applications](https://discord.com/developers/applications) → Bot (Reset Token + Message Content Intent) → OAuth2 com `bot`, View Channels e Read Message History → copiar o ID do servidor com o Modo Desenvolvedor.

Quem hospeda precisa deixar o app aberto (pode ficar na bandeja). Fechando o servidor, todos saem; ao reabrir, tudo volta.

Criptografia de texto: AES-256-GCM com a chave da sala. O `servidor.json` guarda só as caixas cifradas; o token fica protegido pelo DPAPI do Windows. Voz: Opus 10 ms, 64 kbps, FEC, AES-256-GCM no UDP; o host só repassa, não decodifica. Pelo navegador, a página fala WebRTC (DTLS) com o PC de quem hospeda (`src/web_bridge.rs`).

Se ninguém conseguir entrar no servidor, vale o mesmo da seção abaixo. Uma terceira saída é abrir a **porta UDP 47800** no roteador de quem hospeda, apontando para o PC dele (`voice_host::DEFAULT_PORT`).

### O amigo não consegue conectar?

Sem TURN, algumas combinações de rede não se conectam: os dois lados sem IPv6 e atrás de CGNAT restritivo. A página do amigo mostra o motivo. O que costuma resolver:

1. **Ativar o IPv6 no roteador**, de um dos dois lados.
2. Testar outra rede (ex.: o roteador do celular).

## Compilar o app nativo (Windows)

Requisitos:

- Windows 10 2004 ou superior (API `Windows.Graphics.Capture`).
- [Rust estável](https://rustup.rs/) com toolchain **MSVC** e suporte a `edition = "2024"` (rustc ≥ 1.85).
- Não precisa de cmake, Node, nem SDK extra além do Windows.

```bat
git clone https://github.com/eduardotai/instscreen.git
cd instscreen
cargo build --release
target\release\instscreen.exe
```

O CI (`.github/workflows/ci.yml`) roda `cargo test --release --locked` em `windows-latest`. O release (tag `v*`) roda `cargo build --release --locked` e anexa o `.exe`. Defender no Windows às vezes marca o `.exe` novo e sem assinatura (falso positivo); o que fazer e como assinar: [docs/windows-defender.md](docs/windows-defender.md).

**Atualizações do binário baixado:** ao abrir, o app pergunta ao GitHub se existe versão nova (requisição anônima). O botão **Atualizar para vX** baixa, confere o SHA-256 publicado e troca o `.exe`. Nada é baixado sem o clique.

### Linha de comando

Flags conferidas em `src/main.rs`. Sem argumentos (ou com `--gui`) abre a janela. Com `serve`, o stdin aceita `kick NOME`, `accept NOME`, `refuse NOME` e `stop`.

```
instscreen [--gui] [<link>]
instscreen list
instscreen serve [--monitor N | --window TITULO]
                 [--height 1080] [--fps 60] [--kbps 6000]
                 [--port 8787] [--upload-kbps 40000] [--max-viewers 5]
                 [--no-audio | --audio-system | --audio-app EXE]
                 [--no-internet] [--viewer-url URL] [--private]
                 [--stats-csv f.csv] [--seconds N]
instscreen watch "<link>"
instscreen watch-test "<link>" [--name NOME] [--seconds N]
instscreen bench [--monitor 0] [--window TITULO] [--seconds 30]
                 [--out teste.h264] [--stats-csv cp0.csv]
                 [--height 1080] [--fps 60] [--kbps 6000]
instscreen loadgen [--seconds 30]
instscreen upload-test
instscreen relay-test "<link de internet>"
instscreen voz-host [--port 47800] [--name N] [--tone] [--say TEXTO]
                    [--send ARQUIVO] [--seconds N]
instscreen voz "<código>" [--name N] [--tone] [--say TEXTO]
                          [--send ARQUIVO] [--seconds N]
```

Faixas aceitas pelo CLI: `--height` 144–4320, `--fps` 1–240, `--kbps` 200–50000, `--port` 1024–65520, `--max-viewers` 1–10. Presets da UI (`src/pipeline.rs`): 720p30 / 720p60 / 1080p60 / 1440p60.

## Linux / Omarchy

Há um build nativo para Linux (Wayland, testado no Omarchy com Hyprland): captura pelo portal e PipeWire, áudio por app (com a opção de excluir o Discord), encode e decode H.264 por VA-API (com OpenH264 como reserva), tema do Omarchy ao vivo e webcam V4L2.

- **Instalar:** `makepkg -si` em `packaging/arch`, ou `cargo build --release` + `just install-desktop`. `just doctor` confere as dependências.
- **Abrir:** pelo launcher ou `uwsm app -- instscreen`. Aberto direto de um terminal, os atalhos globais do portal não casam com o `instscreen` do Hyprland.
- **Atalhos:** `bind = CTRL SHIFT, L, exec, instscreen ctl toggle-live` (e `game-share`, `replay`, `toggle-mute`, `toggle-deafen`, `ptt-down`/`ptt-up`), ou o portal GlobalShortcuts.
- **Dados:** `~/.config/instscreen/`; socket de controle em `$XDG_RUNTIME_DIR/instscreen.sock`.

Guia completo (atalhos, regras de janela, áudio, aceleração e solução de problemas): [docs/linux.md](docs/linux.md).

## App web (viewer e servidor no navegador)

Não há `package.json` nem passo de build. A pasta `web/` é HTML/JS estático:

| Arquivo | Função |
|---|---|
| `web/index.html` | Landing (sem fragmento) e player da transmissão (`#s=` / `#k=` / `#t=`). |
| `web/transmitir.html` | Compartilhar pelo navegador, ou controlar o app nativo pela página. |
| `web/privacidade.html` | Política de privacidade (PT-BR); o texto em inglês está em `docs/privacy.md`. |
| `web/broadcast.js` | Captura e envio pelo navegador, e a ponte com o app nativo. |
| `web/landing.css` | Estilo da landing; só é pedido quando não há fragmento de sala. |
| `web/servidor.html` | UI do servidor (texto + voz) para quem não instalou o app. |
| `web/relay.js` | Sinalização: Worker próprio + MQTT de reserva, a mesma do `src/relay.rs`. |
| `worker/` | Cloudflare Worker + Durable Object (`wss://sinal.instscreen.com.br`). Ver [DEPLOY.md](DEPLOY.md). |

**Como roda de verdade**

- **Rede local:** o próprio `instscreen.exe` serve `index.html` e `relay.js` por HTTP (`tiny_http`, porta padrão 8787, `src/signal.rs`). O link LAN aponta para o PC de quem transmite.
- **Internet:** o host está atrás de CGNAT e não consegue servir HTTP para fora. A página pública é `https://instscreen.com.br/` (GitHub Pages; o endereço antigo `https://eduardotai.github.io/instscreen/` continua abrindo). O workflow `.github/workflows/pages.yml` publica a pasta `web/` a cada push em `master` que altere `web/**` (em **Settings → Pages**, Source = GitHub Actions). A mídia **não** passa pelo GitHub: só a página estática. SDP/ICE vai cifrado (AES-256-GCM, chave no `#k=` / legado `#t=`) pelo Worker de sinalização, com os brokers MQTT públicos de reserva se o Worker estiver fora; vídeo e áudio vão P2P.

Para apontar o link de internet para outro host, troque `viewer_url` em `%APPDATA%\instScreen\config.json` (e, se for o caso, o campo equivalente na página).

O navegador assiste, transmite tela ou câmera (`web/transmitir.html`) e entra no servidor hospedado por alguém com o app aberto. A captura sem hook com encode na GPU continua exclusiva do app para Windows.

Sinalização na internet precisa de contexto seguro (`https`): `crypto.subtle` é obrigatório em `web/relay.js`. Abrir o HTML como `file://` na internet não cifra o SDP.

## Como funciona

```
Seu PC: WGC → textura D3D11 → conversão NV12 na GPU → encoder H.264 de hardware ─┐
        WASAPI loopback → Opus ──────────────────────────────────────────────────┤
                                                                                 ▼
                                                              str0m (WebRTC) → N amigos (P2P, DTLS-SRTP)
Sinalização (só SDP/ICE, AES-256-GCM): LAN = HTTP do próprio app;
                                       internet = Worker (Durable Object) + MQTT de reserva.
Página do viewer: web/index.html (app na LAN, https://instscreen.com.br/ na internet).
Página do servidor: web/servidor.html. Sinalização compartilhada: web/relay.js.
Viewer nativo (aba Assistir): mesma sinalização → str0m → decoder H.264 do Windows
                              (Media Foundation, NV12) → shader na GPU (egui/OpenGL);
                              Opus → WASAPI, jitter buffer de ~40 ms.
Voz: mic WASAPI → Opus 10 ms (64 kbps, FEC) → AES-256-GCM → UDP → PC de quem hospeda
     (só repassa) → cada amigo: um decoder e um buffer de 20 ms por pessoa, mixados.
     Encontrar o host: STUN + endereços cifrados nos brokers MQTT + furo de NAT.
Texto: pedidos cifrados no mesmo UDP; o host numera (servidor.json, só caixas cifradas)
       e cada amigo busca o que falta (sync) e reenvia até aparecer no histórico.
Navegador no servidor: WebRTC (data channel + 1 trilha Opus) até o host
                       → um cliente de voz dentro do app (src/web_bridge.rs).
```

- A chave da sala vai no `#k=` (legado `#t=`), que o navegador **não** envia a servidor nenhum. O Worker só vê o id de rota `#s=` e o ciphertext.
- Quem foi expulso não volta com o mesmo nome durante a transmissão.
- Brokers, `signal_url`, STUN e URL da página estão em `%APPDATA%\instScreen\config.json` (Linux: XDG). Sem o Worker publicado, o app cai nos brokers MQTT. TURN/SFU ainda não entram neste PR.

Threads de captura, encode, rede e áudio rodam em prioridade `BELOW_NORMAL` (`src/prio.rs`): o jogo fica na frente. Tela estática reenvia o último frame a 5 fps. Fila curta: se o encoder atrasar, o frame cai; a pipeline não espera a rede.

## Desempenho

O princípio (PRD §3): **o jogo tem prioridade**. Se a stream e o jogo disputarem, a stream perde qualidade; o jogo não deve ser afetado.

Isso está no código, não só no texto:

| Escolha | Onde | Por quê |
|---|---|---|
| Captura WGC, sem hook | `src/capture.rs` | Não injeta no jogo (anti-cheat). |
| Device D3D11 com `VIDEO_SUPPORT` | `src/gpu.rs` | O conversor e o MFT exigem isso. |
| BGRA → NV12 na GPU (`VideoProcessorBlt`) | `src/gpu.rs` | Escala e converte na VRAM. |
| Encoder HW NV12 via DXGI surface | `src/encoder.rs` | `MFCreateDXGISurfaceBuffer`; sem software H.264 no MVP. |
| Sem B-frames, low-latency, Baseline | `src/encoder.rs` | Compatível com Firefox/OpenH264; menos atraso. |
| 1 encode, fan-out dos mesmos NALs | `src/rtc.rs` | Custo de encode não cresce com o nº de viewers. |
| Threads abaixo do normal | `src/prio.rs` | MMCSS “Capture” subiria a prioridade e disputaria o jogo. |
| Sem TURN / sem SFU | `src/relay.rs`, PRD N7 | Mídia P2P; infra R$ 0. |

**Números medidos** (não inventados). PC de desenvolvimento em 2026-11-28, Ryzen 7 5700X3D + RX 9070 XT (AMF / `AMDh264Encoder`), stream 1080p60 6 Mbps. Tabela completa e protocolo A/B em [METRICS.md](METRICS.md). CSVs em `bench/results/`.

| Métrica | Valor | Fonte | Observação |
|---|---|---|---|
| ΔFPS% (proxy `loadgen`) | 0,03% (295,6 → 295,5 fps) | `bench/results/ab.txt`, M0.1 | **Não é jogo real.** Falta PresentMon em jogo. |
| Δp99 frame time (proxy) | −0,01 ms | idem, M0.2 | Mesma ressalva. |
| Encode p50 / p99 | 4,9 / 9,6 ms | M0.3 | **Não bateu** a meta (≤ 2 / ≤ 4 ms). Latência da stream, não do frame time do jogo. |
| Cópias GPU→CPU no caminho principal | 0 | M0.8, código | WGC → VideoProcessorBlt → MFCreateDXGISurfaceBuffer. |
| CPU do instScreen | 0,4–0,9% | M0.5 | Nesse PC, transmitindo. |
| RAM transmitindo | 62–91 MB | M0.7 | |
| Tamanho do `.exe` | 13,1 MB | M5.2 | Meta ≤ 20 MB. |
| Idle na bandeja | ~0% CPU / 0,1 MB working set | M5.4 | Com a janela aberta, ~84 MB (OpenGL). |
| FPS no viewer | 59–61 | M1.3 | LAN, fonte a 60 fps. |
| Link → 1º frame | 0,89 s | M1.2 | |
| 5 viewers (4 Chromium + 1 Firefox headless) | 60 fps, 0 descartes, 1 encoder, CPU do host ~2% | M4.1 / M4.3 | Não foram 5 amigos em casas diferentes. |
| Soak 4,08 h | RAM −0,15 MB/h, 0 crashes | `bench/results/soak4h.csv`, M6.1–M6.2 | Tela majoritariamente estática. |

**Ainda pendente** (METRICS.md): A/B com PresentMon em jogo real; sucesso de conexão entre operadoras diferentes; 5 viewers reais; NVIDIA e Intel; anti-cheat (ex. Valorant) por 1 h; amigo que não programa do download ao 1º frame.

Não use os números de proxy (`loadgen`) como “não pesa em qualquer jogo”. O desenho (zero-copy + encoder de hardware + um encode + prioridade baixa) é o que o código garante hoje.

## Contribuir

Issues e PRs em [eduardotai/instscreen](https://github.com/eduardotai/instscreen). O princípio que guia o código: **o jogo tem prioridade** (PRD §3). Captura, encode e rede não podem ganhar da thread do jogo.

1. Fork e branch a partir de `master`.
2. App nativo: Windows + `cargo test --release --locked` (é o que o CI roda). `cargo fmt` / `clippy` ainda não estão no workflow.
3. Páginas web: edite `web/index.html` (landing + viewer), `web/landing.css`, `web/servidor.html` e `web/relay.js`. Worker: `cd worker && npm test`. O `include_str!` em `src/signal.rs` embute o HTML no `.exe` — mude os dois lados se o protocolo de sinalização mudar. Links novos são `…/#s=…&k=…` (`#t=` ainda é aceito); LAN continua `http://ip:porta/#t=`.
4. Métricas novas: protocolo em METRICS.md; CSVs em `bench/results/`. Não invente números no README.
5. Backlog conhecido: [IMPROVEMENTS.md](IMPROVEMENTS.md).

Testes unitários vivem nos próprios módulos (`#[cfg(test)]` em `src/*.rs`). O binário é específico de Windows; o CI não roda em Linux/macOS.

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/).

Windows releases of instScreen (`instscreen.exe`) are built from this repository by GitHub Actions ([`.github/workflows/release.yml`](.github/workflows/release.yml)) and signed through SignPath. Every signing request needs manual approval by an approver.

### Team roles

instScreen is maintained by a single person, [Eduardo Tai de Salles Rodrigues (@eduardotai)](https://github.com/eduardotai):

- **Committers and reviewers:** [@eduardotai](https://github.com/eduardotai). Changes from outside contributors arrive as pull requests and are reviewed by @eduardotai before they are merged. Reviews include build scripts and CI workflows.
- **Approvers:** [@eduardotai](https://github.com/eduardotai). Each signing request is approved manually.

### Privacy policy

See [Privacy and network communication](docs/privacy.md) (English + PT-BR) and the site page [instscreen.com.br/privacidade.html](https://instscreen.com.br/privacidade.html).

instScreen has no accounts, ads or telemetry. It contacts other networked systems only as described in the privacy statement: the instScreen signaling Worker on Cloudflare (`wss://sinal.instscreen.com.br`) with public MQTT brokers as fallback, both carrying AES-256-GCM connection setup; STUN servers (Google, Cloudflare) to discover the public address for the direct connection; Cloudflare's speed-test endpoint when the user clicks **Medir**; and GitHub to check for updates when the app starts and to download an update when the user clicks **Atualizar**. The automatic update check is the only network request the app makes without a user action.

## Licença

O instScreen está licenciado sob a [MIT License](LICENSE). Copyright (c) 2026 Eduardo Tai de Salles Rodrigues.

A fonte [Archivo](https://github.com/Omnibus-Type/Archivo) (Omnibus-Type), embutida no app, está sob a SIL Open Font License 1.1 — [assets/fonts/OFL.txt](assets/fonts/OFL.txt).
