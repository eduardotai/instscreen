# instScreen — PRD

> Compartilhamento de tela e áudio entre amigos, escrito em Rust, com impacto mínimo no FPS e no frame time dos jogos.

## 1. Problema

As lives do Discord estão bloqueadas no Brasil. As alternativas que existem são instáveis e derrubam o FPS e pioram o frame time (stutter) enquanto se joga. O instScreen precisa transmitir a tela para poucos amigos sem que quem transmite perceba diferença no jogo.

## 2. Público e uso

- **Quem transmite (host):** 1 pessoa no Windows, jogando e transmitindo ao mesmo tempo.
- **Quem assiste (viewers):** de 1 a 5 amigos, pela internet, cada um na sua casa.
- **Uso típico:** "abre aí, vou mostrar o jogo": sessões de 1 a 4 horas, sem nada para configurar.

## 3. Princípio que guia todas as decisões

**O jogo tem prioridade.** Se precisar escolher entre a qualidade da stream e o desempenho do jogo, a stream perde: o programa reduz bitrate, resolução ou FPS da stream, e o jogo nunca é afetado.

Isso se traduz em três regras técnicas:
1. **Zero-copy na GPU:** o frame capturado fica na VRAM (textura D3D11) e vai direto para o encoder de hardware. Nada de copiar frames da GPU para a CPU.
2. **Encoder dedicado:** codificação no bloco de hardware da GPU (NVENC / AMF / QuickSync), que não disputa os shaders com o jogo.
3. **Sem tocar no processo do jogo:** nenhuma injeção, hook ou overlay.

## 4. O que DEVE ser possível

| # | Requisito |
|---|-----------|
| D1 | Transmitir um **monitor inteiro** ou **uma janela específica**. |
| D2 | Transmitir **o áudio do sistema** ou **o áudio de um único processo** (só o jogo, sem o Discord e sem a sua voz). |
| D3 | Os amigos assistem **pelo navegador**, abrindo um link, sem instalar nada. |
| D4 | Funcionar **pela internet**: o host publica **uma** cópia cifrada (SFrame) no relé próprio (SFU em `sfu/`, VPS Hostinger SP) **desde o 1º viewer** (quando o SFU está no ar e dentro do orçamento) e os amigos puxam de lá. LAN fica em **P2P**. Se o SFU estiver fora, o orçamento estourar, ou a sessão do relé falhar, cai no P2P (IPv6 quando existir, hole punching STUN em IPv4). |
| D5 | Latência ponta a ponta **< 300 ms** em condições normais. |
| D6 | Até **5 viewers** por padrão (teto 10). **Um único encode**. Na internet o host sobe **uma** vez ao relé desde o 1º viewer e o upload deixa de crescer com cada amigo. Na LAN (e no fallback P2P) o bitrate é **≈ 70% do upload ÷ nº de viewers**. |
| D13 | **Custo de infraestrutura fixo e baixo**: sinalização no plano grátis da Cloudflare, relé num VPS com franquia de 8 TB/mês. A guarda de orçamento recusa sessão nova de relé perto de 7 500 GB/mês, contando o tráfego que o SFU realmente enviou. |
| D7 | Qualidade configurável: 720p/1080p/1440p, 30/60 fps, e bitrate. |
| D8 | **Adaptação automática**: com perda de pacotes ou falta de banda, reduz o bitrate sozinho em vez de travar. |
| D9 | Sala protegida: link com token aleatório; o host vê quem entrou e pode expulsar. |
| D10 | Iniciar e parar com **hotkey global** e pelo ícone na bandeja do sistema. |
| D11 | **Indicador visível** de que está transmitindo (ícone na bandeja muda de cor). |
| D12 | Overlay de estatísticas para debug (fps da stream, bitrate, RTT, perda, tempo de encode). |

### Metas de desempenho (critérios de aceite)

Medidas com [PresentMon](https://github.com/GameTechDev/PresentMon) / CapFrameX em um jogo de referência, 1080p60 stream, comparando "sem instScreen" e "com instScreen transmitindo":

| Métrica | Meta |
|---------|------|
| Queda de FPS médio | ≤ 2% |
| Aumento do frame time p99 (1% low) | ≤ 0,5 ms |
| CPU do instScreen | ≤ 3% em CPU de 8 núcleos |
| RAM do instScreen | ≤ 150 MB |
| Uso de 3D/shaders da GPU pelo instScreen | ≤ 2% (o encode fica no bloco "Video Encode") |
| Tempo de encode por frame | ≤ 4 ms |

## 5. O que NÃO deve ser possível (restrições)

| # | Proibido | Motivo |
|---|----------|--------|
| N1 | Injetar DLL, colocar hook em DirectX/Vulkan ou desenhar overlay dentro do jogo. | Gera **ban** em anti-cheats (Vanguard, EAC, BattlEye) e causa stutter. |
| N2 | Exigir privilégio de administrador ou driver em modo kernel. | Segurança, e não é necessário para capturar a tela. |
| N3 | Copiar frames da GPU para a CPU no caminho principal. | Esse é o principal motivo das outras ferramentas derrubarem o FPS. |
| N4 | Fazer encode por software (x264 na CPU) como padrão. | Disputa a CPU com o jogo. Fica apenas como fallback explícito, com aviso. |
| N5 | Transmitir sem indicador visível, ou começar a transmitir sozinho. | Privacidade. |
| N6 | Alguém entrar na sala sem o link/token, ou ver a lista de salas. | Privacidade. Não existe descoberta pública. |
| N7 | Relé de mídia **sem** cifra de ponta a ponta (SFrame / RFC 9605). | O relé encaminha, mas não pode ver o vídeo. P2P continua DTLS-SRTP. O Worker guarda o App Secret; o cliente só recebe SDP. |
| N11 | Depender de serviço que pede cartão, CNPJ ou cobra por uso. | D13. |
| N8 | Viewer controlar o PC do host (mouse/teclado). | Está fora do escopo e é um risco de segurança. |
| N9 | Telemetria ou envio de dados para terceiros. | — |
| N10 | Bloquear a thread de captura esperando a rede. | Se a rede atrasar, o frame é descartado e o pipeline não fica esperando. |

## 6. Fora do escopo do MVP (pode entrar depois)

Chat de texto ou voz (vocês continuam usando o Discord para voz), gravação local, transmitir webcam, macOS como host, HEVC/AV1, controle remoto, contas de usuário. Relé TURN próprio (o relé atual é um SFU próprio com SFrame).

## 7. Arquitetura proposta

```
 HOST (Windows, Rust)                                   VIEWER (navegador)
┌──────────────────────────────────────────┐          ┌─────────────────┐
│ Windows.Graphics.Capture ──► textura D3D11│          │ <video> WebRTC  │
│        │ (fica na GPU)                    │          │ (H.264 + Opus)  │
│        ▼                                  │  WebRTC  │                 │
│ Media Foundation HW MFT (NVENC/AMF/QSV)   │ ───────► │                 │
│        │ H.264 (NALs)                     │ DTLS-SRTP│  ou SFrame+SFU  │
│ WASAPI loopback (processo) ──► Opus       │          └─────────────────┘
│        ▼                                  │                  ▲
│ str0m (WebRTC sans-IO) ── fan-out p/ N    │  P2P     │                 │
└──────────────┬───────────────────────────┘ (IPv6 ou └────────┬────────┘
               │                              STUN v4)          │
               │ signaling (WebSocket, só SDP/ICE, poucos KB)   │
               ▼                                                ▼
     ┌──────────────────────────────┐      ┌─────────────────────────────┐
     │ Brokers MQTT públicos (WSS)  │      │ Página do viewer (estática) │
     │ mensagens AES-GCM cifradas   │      │ GitHub Pages / app na LAN   │
     └──────────────────────────────┘      └─────────────────────────────┘
               STUN público (stun.l.google.com) para descobrir IP:porta
```

Link da sala: `https://<pages>/#sala=<id>&t=<token>`. O token vai no **fragmento (#)**, que o navegador não envia ao servidor da página.

### Stack sugerida

| Camada | Escolha | Por quê |
|--------|---------|---------|
| Captura | WGC escrito direto com o crate `windows` | API moderna, captura janela ou monitor, entrega textura D3D11, sem hook. Feito à mão em vez do crate `windows-capture` para criar o device com `VIDEO_SUPPORT`, que o conversor e o encoder exigem. |
| Encode | Media Foundation H.264 HW MFT, pelo crate `windows` | Uma única API para NVIDIA, AMD e Intel, aceita textura D3D11 direto (zero-copy). Opção futura: NVENC SDK direto. |
| Codec | H.264 baseline/main, low-latency, sem B-frames | É o único codec que todo navegador decodifica em hardware. |
| Áudio | WASAPI process loopback (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`) + `rusty-opus` (Opus em Rust puro) | Padrão: sistema **menos o Discord** (exclui a árvore de processos dele), para não vazar a voz da call. Também há "só um app" e "todo o sistema". `rusty-opus` evita depender de cmake/libopus. |
| Transporte | `str0m` (WebRTC em Rust, sans-IO) | Permite viewer no navegador, NAT traversal, criptografia, controle de congestionamento (TWCC) e pacotes NACK/PLI. |
| Signaling | **Rede local:** HTTP do próprio app (`POST /offer`). **Internet:** Cloudflare Worker + Durable Object (`wss://sinal.instscreen.com.br`, só 443), AES-256-GCM com a chave no `#k=` (legado `#t=`). Brokers MQTT públicos de reserva se o Worker estiver fora. | O Worker só vê o id de rota `#s=` e o ciphertext. MQTT fica até o Worker estar no ar (merge-safe). |
| Página do viewer | HTML/JS estático no GitHub Pages | Grátis. O host atrás de CGNAT não consegue servir HTTP para a internet. |
| NAT / relé | IPv6 + STUN público; relé SFU próprio (SFrame) desde o 1º viewer na internet; P2P na LAN e se o SFU falhar | Muitas operadoras brasileiras já entregam IPv6. O relé cobre CGNAT nos dois lados sem TURN. |
| UI | Tray (`tray-icon`) + janela de config pequena (`egui`) | É leve; UI pesada roda junto com o jogo. |

### 7.1 Preparado para uma VPS futura (ex.: Hostinger, preço fixo)

O MVP não usa VPS, mas nada do que é feito nele impede adicionar uma depois. Três regras garantem isso:

1. **ICE servers vêm de configuração, não do código.** O host e a página do viewer recebem `iceServers` (STUN/TURN com usuário e senha) do signaling. Para adicionar TURN basta acrescentar uma entrada, sem recompilar o app. As credenciais do TURN são temporárias, no padrão REST do coturn (`use-auth-secret`), e o Worker gera essas credenciais.
2. **A URL do signaling é configurável** (`signaling_url` na config do host e na página do viewer). Trocar o Cloudflare Worker por um `axum` na VPS é só trocar a URL, porque o protocolo de mensagens (JSON sobre WebSocket) é o mesmo.
3. **O fan-out trata "peer" de forma genérica.** Um SFU futuro é só **um peer especial** que recebe a stream uma vez e a repassa. O código do host não muda: N peers, com N = 1.

Ordem de ativação, se o CP2 ou o uso real mostrar que é preciso (gatilho: métrica M2.1 em [METRICS.md](METRICS.md)):
- **Passo 1:** coturn na VPS, só para os pares que falham. Gasta pouca banda.
- **Passo 2:** signaling na VPS, se o Cloudflare free deixar de servir.
- **Passo 3:** SFU na VPS (ex.: LiveKit ou str0m), se o upload do host virar o gargalo.

Os três cabem em uma VPS de 1 a 2 vCPU com franquia fixa de tráfego. O requisito D13 fica "custo fixo e previsível", e continua valendo a proibição de serviços cobrados por uso.

### Regras de desempenho na implementação

- Threads de captura, encode, rede e áudio com prioridade `NORMAL`, igual à do jogo e nunca acima. Com `BELOW_NORMAL` o Windows deixava essas threads paradas quando o jogo ocupava todos os núcleos: a stream caía a 0 fps e o áudio picotava. O MMCSS foi descartado: a tarefa "Capture" eleva a prioridade acima do normal e disputaria a CPU com o jogo.
- Tela estática: reenviar o último frame a 5 fps, para que quem entra sempre receba um keyframe.
- Fila de frames com tamanho 1 a 2: se o encoder estiver atrasado, **descarta o frame**, nunca acumula.
- Limitar a captura ao FPS da stream (WGC `MinUpdateInterval`), sem capturar a 240 Hz para mandar 60.
- Escalonamento de resolução na própria GPU (Video Processor MFT / shader de compute), antes do encode.
- Nenhuma alocação por frame no caminho principal (pool de texturas e buffers).

## 8. Funcionalidades do MVP

1. Capturar monitor ou janela (D1).
2. Encode H.264 por hardware com zero-copy (regras 1 e 2).
3. Áudio do sistema ou de um processo, em Opus (D2).
4. Viewer pelo navegador com um link (D3).
5. Funcionar pela internet em relé cifrado desde o 1º viewer, com P2P na LAN e como fallback (D4), com custo de infra R$ 0 no uso previsto (D13).
6. Até 5 viewers com um só encode, dentro do upload do host (D6).
7. Presets de qualidade e bitrate adaptativo (D7, D8).
8. Sala com token + kick (D9).
9. Tray, hotkey e indicador (D10, D11).
10. Todas as metas de desempenho da seção 4 cumpridas.

## 9. Checkpoints de desenvolvimento

Cada checkpoint termina com algo **executável e medido**. Só se passa ao próximo depois que o atual cumprir o critério de "pronto". As métricas e os gates de cada checkpoint estão em [METRICS.md](METRICS.md).

### CP0: Spike de desempenho (o mais importante)
**Objetivo:** provar que captura + encode não afetam o jogo, antes de existir rede.
- CLI: `instscreen-bench --monitor 0 --fps 60 --out teste.h264`
- WGC → textura → MF HW encoder → arquivo `.h264`.
- **Pronto quando:** o arquivo toca no VLC/ffplay e o PresentMon mostra que as metas de FPS e frame time da seção 4 foram cumpridas em 1 jogo real.
- **Se falhar aqui, o projeto muda de rumo** (ex.: NVENC direto em vez de MF). Por isso ele vem primeiro.

### CP1: Stream local (LAN) para o navegador
- Servidor axum embutido no host serve a página do viewer; signaling local; str0m envia H.264.
- **Pronto quando:** outro PC na mesma rede abre `http://IP:porta/?t=token` e vê a tela a 1080p60 com latência < 150 ms.

### CP2: Pela internet (P2P)
- Signaling por brokers MQTT públicos cifrados, página do viewer no GitHub Pages, ICE com IPv6 + STUN público.
- Quando a conexão falhar, mostrar o motivo para o host e o viewer (ex.: "sem IPv6 e NAT simétrico"), sem erro genérico.
- **Pronto quando:** 2 amigos em operadoras diferentes (pelo menos um com CGNAT) assistem por 30 min sem cair. Anotar quais combinações de operadora/IPv6 conectam.

### CP3: Áudio
- WASAPI loopback (sistema e processo) → Opus → trilha de áudio WebRTC, sincronizada com o vídeo.
- **Pronto quando:** o amigo ouve o jogo, sem eco da sua voz do Discord, com dessincronia < 80 ms.

### CP4: Vários viewers + adaptação
- Fan-out para até 5 peers usando um único encode. O bitrate do encoder é o **menor** entre (a) a estimativa TWCC do pior peer e (b) 70% do upload total ÷ nº de peers. Keyframe sob demanda via PLI.
- Ao entrar um novo viewer, recalcular o bitrate. Se o upload não comportar o mínimo (ex.: 1,5 Mbps por peer), recusar o viewer com uma mensagem clara.
- Kick, lista de viewers.
- **Pronto quando:** 3 a 5 amigos assistem ao mesmo tempo; ao limitar a banda de um deles, a stream se adapta sem travar e o host não perde FPS.

### CP5: Produto usável
- Tray icon, hotkey global, janela de config (egui), presets, seleção de janela/monitor/processo de áudio, overlay de stats para o viewer, persistência de config (`%APPDATA%`).
- Instalador ou um único `.exe` portátil.
- **Pronto quando:** um amigo que não programa consegue transmitir sem ajuda.

### CP6: v1.0 (final)
- Teste de resistência: sessão de 4 h sem vazamento de memória (RAM estável) e sem queda de qualidade.
- Testado em GPU NVIDIA, AMD e Intel (pelo menos 2 das 3).
- Passada de metas de desempenho em 3 jogos (um competitivo com anti-cheat, um pesado em GPU, um pesado em CPU).
- Tratamento de erros: GPU sem encoder → aviso + fallback para software; janela fechada → para a stream; queda de rede → reconexão automática.
- **Pronto quando:** todas as linhas das seções 4 e 5 forem verificadas. **Fim do MVP.**

## 10. Riscos

| Risco | Mitigação |
|-------|-----------|
| Jogo em fullscreen exclusivo não aparecer no WGC. | Capturar o monitor (funciona com flip model/borderless); documentar. Fallback: DXGI Desktop Duplication. |
| Encoder MF de algum fabricante com latência ruim. | CP0 mede isso; plano B é NVENC/AMF SDK direto. |
| Upload do host insuficiente para 5 viewers (6 Mbps × 5 = 30 Mbps). | Bitrate dividido automaticamente (D6); preset 720p para upload baixo; recusar viewer quando não couber. |
| **Sem IPv6 e com CGNAT nos dois lados, o P2P falha.** | O viewer tenta o relé cifrado. Se o Worker/SFU estiver fora ou o orçamento do mês estourar, a mensagem diz o motivo. |
| Free plan da Cloudflare mudar ou exigir cartão. | Signaling é pequeno e trocável: plano B com relays públicos (Nostr/trackers). |
| Navegador não aceitar o perfil H.264. | Fixar `profile-level-id=42e01f` / constrained baseline. |

## 11. Questões em aberto

- Transmitir também para viewers em celular (afeta presets de resolução)?

## 12. Decisões tomadas

- **2026-11-28 — Distribuição P2P usando o upload do host, sem servidor de mídia.** Motivo: custo zero. SFU pago ou por uso foi descartado, e a Oracle Free também, porque pede CNPJ. Consequência: o número de viewers e a qualidade dependem do upload de quem transmite, e alguns pares sem IPv6 podem não conectar. **Superado em 2026-12-14 (v0.12).**
- **2026-12-14 — Relé híbrido cifrado (Cloudflare Realtime SFU + SFrame).** Até 3 viewers P2P; do 4º (e se o ICE falhar) o host publica uma vez, sempre com SFrame. Ingresso do SFU é grátis; guarda de orçamento a 900 GB/mês de egresso. Sinalização no Worker próprio; MQTT só de reserva. Nunca relé em claro.
- **2026-12-19 — Relé desde o 1º viewer na internet (v0.12.1).** LAN continua P2P. P2P fica de fallback se o SFU estiver fora, o orçamento estourar, ou a sessão do relé falhar. SFrame em todo o caminho do relé.
- **2026-12-19 — Relé pinado no VPS Hostinger SP (v0.12.2).** `worker/wrangler.jsonc` aponta `REALTIME_API_BASE` para `https://rele.instscreen.com.br/v1` e `BUDGET_GB_LIMIT=7500`, para um `wrangler deploy` a partir do git não reverter ao Cloudflare Realtime. Clientes no fio não mudam.
- **2026-12-19 — UI e picker de áudio (v0.12.2).** Hover no Compartilhar e nos controles; ao escolher uma janela, o app sugere o áudio daquele app; a lista “Só alguns apps” mostra só janelas abertas e sessões de áudio ativas.
- **2026-12-19 — Instalador Windows Inno Setup, layout ao vivo, Opera no relé, artefatos flat (v0.12.5).** Instalador por usuário (`instscreen-setup.exe`, sem UAC) publicado junto do `.exe` portátil. A sala ao vivo reserva a barra de Parar/atalhos em `Panel::bottom` e faz scroll do restante. O host emite o SDP de play do SFU na sinalização para viewers (Opera incluído) alcançarem o relé; o cheque VERSIONINFO do instalador ignora padding do Inno Setup. O job de release copia os `.exe` Windows para `dist/` antes do upload, para checksums e o GitHub Release verem `instscreen.exe` e `instscreen-setup.exe` no mesmo nível do tarball Linux.
- **2026-12-20 — Sincronia A/V da stream (v0.12.6).** Áudio Opus passa a usar o mesmo relógio de captura QPC que o vídeo, filas de captura e por peer limitadas a ~40 ms, WASAPI no período mínimo, e o viewer (P2P e SFU) zera `jitterBufferTarget` no Chromium/Opera para o áudio não atrasar a imagem.
- **2026-12-20 — Autenticação do Worker, E2EE fail-closed e controles da sala ao vivo (v0.12.7).** O host autentica `role=host` e os endpoints SFU com tokens HMAC derivados da chave da sala, o Worker limita taxa nos mints do SFU e a E2EE de vídeo descarta quadros que não consegue cifrar em vez de enviar em claro (#60). A sala ao vivo ganha QR code do link, indicador de reconexão da sinalização e botão `Expulsar` em todas as plataformas (#62).
- **2026-11-28 — Arquitetura preparada para uma VPS de preço fixo (opcional)**, ver §7.1. Gatilho: M2.1 < 90%.
- **2026-11-28 — Signaling pela internet via brokers MQTT públicos cifrados, em vez do Cloudflare Worker.** Motivo: funciona sem conta nem deploy. O Cloudflare exigiria conta e login. A página do viewer fica no GitHub Pages.
- **2026-11-28 — H.264 Baseline por padrão.** É o perfil com mais compatibilidade de decodificação nos navegadores (inclusive Firefox/OpenH264). Testar High depois, porque rende ~10–15% menos bitrate.
- **2026-11-28 — Sem fallback de encode por software no MVP.** Toda GPU desde ~2012 tem encoder H.264. Sem ele, o app mostra um erro claro (N4 cumprido: nunca há software silencioso).
- **2026-11-28 — Viewer nativo opcional no próprio app (aba Assistir), mantendo o navegador como padrão.** Usa o mesmo link e a mesma sinalização, então o host não muda (D3 continua valendo: o navegador segue sem instalar nada). Decode por software no decoder H.264 do Windows e conversão de cor na GPU. Ganha menos atraso (buffer mínimo) e abre caminho para H.264 High/HEVC só entre apps no futuro.
