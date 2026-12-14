# instScreen — Métricas de desenvolvimento

Complementa o [PRD.md](PRD.md). Cada checkpoint (CP) só fecha quando **todas** as métricas marcadas como **gate** atingem a meta. As outras métricas são acompanhadas para ver a tendência, mas não bloqueiam.

## 1. Como medir (vale para todas as fases)

### Ferramentas

| O quê | Ferramenta | Saída |
|---|---|---|
| FPS e frame time do jogo | PresentMon 2.x (`--output_file`), coluna `MsBetweenPresents` | CSV |
| CPU, RAM, GPU 3D, GPU Video Encode | `instscreen --stats-csv stats.csv` (o próprio app registra 1 linha por segundo) + Gerenciador de Tarefas/PresentMon para conferir | CSV |
| Encode, fps enviado, bitrate, RTT, perda por peer | `--stats-csv` (lê os stats do str0m/TWCC) | CSV |
| Recepção no viewer (fps, freezes, jitter, áudio) | Botão **"Copiar stats"** na página do viewer (`RTCPeerConnection.getStats()`) | JSON |
| Latência glass-to-glass | Extensão RTP `abs-capture-time` + `requestVideoFrameCallback().captureTime` no viewer. Para calibrar uma vez: relógio em ms na tela do host + foto das duas telas | ms |
| Sucesso de conexão | O host grava cada tentativa em `%APPDATA%\instScreen\connections.csv` (`connected`, `route`, duração), só local, sem IP nem nome. O viewer mostra o motivo da falha em "Copiar diagnóstico" | CSV |

Os itens `--stats-csv` e "Copiar stats" fazem parte do escopo do CP0 e do CP1. Sem eles, não dá para medir.

### Protocolo de benchmark de desempenho (A/B)

1. Usar o mesmo jogo, a mesma cena e as mesmas configurações gráficas, com o FPS **destravado** (sem V-Sync e sem limitador).
2. **A** = sem instScreen. **B** = com instScreen transmitindo 1080p60.
3. Cada rodada dura 60 s. Fazer **3 rodadas de A e 3 de B, intercaladas** (A B A B A B).
4. Calcular a **mediana das 3 rodadas** de cada métrica:
   - **ΔFPS%** = (FPS médio A − FPS médio B) / FPS médio A × 100
   - **Δp99 (ms)** = p99(`MsBetweenPresents`) B − p99 A
   - **Δ1% low%** = mesma conta do ΔFPS, usando o 1% low
5. Jogos de referência, fixos durante todo o projeto:
   - **J1**, pesado em GPU (ex.: Cyberpunk).
   - **J2**, pesado em CPU (ex.: CS2).
   - **J3**, competitivo com anti-cheat kernel (ex.: Valorant). Neste o objetivo é só confirmar que não toma ban nem dá crash.

Os benchmarks de cada CP rodam em **J1**. O CP6 roda em J1, J2 e J3.

## 2. Métricas por checkpoint

Legenda: **G** = gate (bloqueia o CP), T = tendência.

### CP0: Spike captura + encode → arquivo

| ID | Métrica | Meta | Tipo |
|---|---|---|---|
| M0.1 | ΔFPS% (J1, 1080p60) | ≤ 2% | **G** |
| M0.2 | Δp99 frame time | ≤ 0,5 ms | **G** |
| M0.3 | Tempo de encode por frame p50 / p99 | ≤ 2 ms / ≤ 4 ms | **G** |
| M0.4 | Frames descartados pela captura/encoder | ≤ 1% | **G** |
| M0.5 | CPU do instScreen (média) | ≤ 3% | **G** |
| M0.6 | GPU 3D do instScreen | ≤ 2% | T |
| M0.7 | RAM do instScreen | ≤ 150 MB | T |
| M0.8 | Cópias GPU→CPU por frame no caminho principal | 0 (verificado no código/PIX) | **G** |
| M0.9 | `.h264` gerado toca no ffplay sem artefatos | sim | **G** |

### CP1: Stream na rede local para o navegador

| ID | Métrica | Meta | Tipo |
|---|---|---|---|
| M1.1 | Latência glass-to-glass p50 / p95 (LAN) | ≤ 100 / ≤ 150 ms | **G** |
| M1.2 | Tempo do link aberto até o 1º frame | ≤ 2 s | **G** |
| M1.3 | FPS recebido no viewer (`framesPerSecond`) | ≥ 58 | **G** |
| M1.4 | Freezes por minuto (`freezeCount`) | ≤ 0,2 | **G** |
| M1.5 | ΔFPS% com 1 viewer | ≤ 2% (não pode piorar em relação ao CP0) | **G** |

### CP2: Internet P2P

| ID | Métrica | Meta | Tipo |
|---|---|---|---|
| M2.1 | **Taxa de sucesso de conexão** (pares host↔amigo testados) | ≥ 90% | **G** |
| M2.2 | % das conexões via IPv6 / IPv4 hole punching | só registrar | T |
| M2.3 | Tempo até conectar p95 | ≤ 5 s | **G** |
| M2.4 | Latência glass-to-glass p50 (internet, mesma cidade/estado) | ≤ 300 ms | **G** |
| M2.5 | Quedas por hora / reconexão automática bem-sucedida | ≤ 1 / 100% | **G** |
| M2.6 | Sessões de 30 min concluídas sem queda | 3 de 3 | **G** |
| M2.7 | Falhas com motivo identificado (não "erro genérico") | 100% | T |

**M2.1 (v0.12):** o relé cifrado (Cloudflare Realtime SFU + SFrame) cobre os pares que o P2P não fecha. TURN próprio continua fora de escopo. Contar sucesso P2P e sucesso via relé em colunas separadas.

### CP3: Áudio

| ID | Métrica | Meta | Tipo |
|---|---|---|---|
| M3.1 | Dessincronia áudio/vídeo | ≤ 80 ms | **G** |
| M3.2 | Áudio "concealed" (`concealedSamples / totalSamplesReceived`) | ≤ 1% | **G** |
| M3.3 | Voz do Discord ausente no modo "só o jogo" | sim | **G** |
| M3.4 | CPU adicional do áudio | ≤ 0,5% | T |

### CP4: Vários viewers + adaptação

| ID | Métrica | Meta | Tipo |
|---|---|---|---|
| M4.1 | Viewers simultâneos estáveis por 15 min | 5 | **G** |
| M4.2 | **ΔFPS% com 5 viewers − ΔFPS% com 1 viewer** | ≤ 0,5 pp (o custo não pode crescer com o número de viewers) | **G** |
| M4.3 | Número de encoders ativos com N viewers | 1 | **G** |
| M4.4 | Tempo para adaptar após limitar a banda de 1 viewer (sem freeze) | ≤ 5 s | **G** |
| M4.5 | Freezes/min com 3% de perda simulada (clumsy) | ≤ 1 | **G** |
| M4.6 | Uso do upload do host | ≤ 70% | T |
| M4.7 | Viewer recusado quando o upload não comporta, com mensagem clara | sim | **G** |

### CP5: Produto usável

| ID | Métrica | Meta | Tipo |
|---|---|---|---|
| M5.1 | Amigo não-dev: do download até o 1º amigo assistindo | ≤ 3 min, 0 pedidos de ajuda | **G** |
| M5.2 | Tamanho do `.exe` | ≤ 20 MB | T |
| M5.3 | Tempo de abertura do app | ≤ 1 s | T |
| M5.4 | Idle na bandeja (sem transmitir): CPU / RAM | ≈ 0% / ≤ 40 MB | **G** |
| M5.5 | Configuração preservada após reiniciar | sim | **G** |

### CP6: v1.0 (fim do MVP)

| ID | Métrica | Meta | Tipo |
|---|---|---|---|
| M6.1 | Soak de 4 h: crescimento de RAM | ≤ 10 MB/h | **G** |
| M6.2 | Crashes na soak | 0 | **G** |
| M6.3 | Metas M0.1/M0.2 em J1, J2 e J3 | 3 de 3 | **G** |
| M6.4 | J3 (anti-cheat): sem kick/ban/crash em 1 h | sim | **G** |
| M6.5 | Fabricantes de GPU testados (NVIDIA/AMD/Intel) | ≥ 2 de 3 | **G** |
| M6.6 | Linhas das §4 e §5 do PRD verificadas | 100% | **G** |

## 3. Métricas de progresso (o projeto como um todo)

| Métrica | Como calcular |
|---|---|
| **Progresso do CP atual** | gates cumpridos ÷ gates do CP |
| **Progresso do MVP** | gates cumpridos em todos os CPs ÷ total de gates (hoje são 35) |
| **Regressões** | gates que já tinham passado e voltaram a falhar ao serem medidos de novo. Meta: 0. Refazer o A/B do CP0 ao fechar cada CP. |
| **Tempo por CP** | data em que o CP fechou − data em que abriu. Usado para estimar os próximos CPs. |

## 4. Efetividade depois do v1.0 (o produto resolveu o problema?)

Revisar mensalmente:

| Métrica | Meta |
|---|---|
| Sessões por semana com amigos | ≥ 2 (ou seja, a ferramenta está sendo usada) |
| Sessões que terminaram por problema técnico | ≤ 10% |
| Voltou a usar uma ferramenta concorrente? | não |
| Taxa de sucesso de conexão em uso real (`connections.csv`) | ≥ 90%. Se cair, é o gatilho para a VPS. |

## 5. Registro

Uma linha por medição. Anexar o CSV/JSON em `bench/results/AAAA-MM-DD-cpN/`.

Medições de 2026-11-28 no PC de desenvolvimento (Ryzen 7 5700X3D, RX 9070 XT / AMDh264Encoder, 1080p60, 6 Mbps), com League of Legends rodando com FPS destravado no monitor capturado. Dados em `bench/results/` (`cp0.csv`, `cp1.csv`, `soak.csv`).

**Pendente = precisa de você ou de amigos.** Inclui o A/B com PresentMon, o teste entre redes diferentes, 5 viewers reais e um amigo que não programa.

| Data | CP | Métrica | Valor | Meta | Passou? | Commit | Obs. |
|---|---|---|---|---|---|---|---|
| 2026-11-28 | CP0 | M0.1 ΔFPS% (jogo sintético `loadgen`) | 0,03% (295,6 → 295,5 fps, mediana de 3×30 s A/B) | ≤ 2% | Sim (proxy) | 3b97ea9 | `instscreen loadgen`: render sem vsync a ~300 fps no monitor capturado a 1080p60. Ainda falta repetir num jogo real com PresentMon. |
| 2026-11-28 | CP0 | M0.2 Δp99 frame time (proxy) | −0,01 ms (4,705 → 4,697 ms) | ≤ 0,5 ms | Sim (proxy) | 3b97ea9 | Dados em `bench/results/ab.txt`. |
| 2026-11-28 | CP0 | M0.3 encode p50 / p99 | 4,9 / 9,6 ms (mediana em 50 min) | ≤ 2 / ≤ 4 ms | **Não** | 63d7dcb | Medido do ProcessInput até a saída, com o jogo disputando a GPU. Acrescenta latência à stream, mas não ao frame time do jogo. Próximo passo: testar `QualityVsSpeed=100`. |
| 2026-11-28 | CP0 | M0.3 tuning `QualityVsSpeed` 0 / 50 / 100 | p50 5,0 / 5,0 / 5,5 ms; p99 18,5 / 12,9 / 17,7 ms | — | — | 3b97ea9 | Sem ganho: a latência base de ~5 ms é do AMF via Media Foundation, e o p99 vem da fila 3D disputada com o jogo. Ganhar mais exige o AMF SDK direto (pós-MVP). |
| 2026-11-28 | CP0 | M0.3 piso do encoder (GPU ociosa) | p50 5,5 ms / p99 11,5 ms | ≤ 2 / ≤ 4 ms | **Não** | e591661+ | O próprio AMF via Media Foundation já fica acima da meta mesmo sem carga, e corrigir o laço de eventos não mudou nada. A meta só é alcançável trocando a API (AMF SDK direto), ou deve ser revista. |
| 2026-11-28 | CP0 | M0.4 frames descartados | 0% (A/B loadgen e 5 viewers a 60 fps; soak de 4 h: 0 de 72 mil) | ≤ 1% | Sim (sem jogo real) | 3b97ea9 | Antes da fila de 2: 2,6% num soak de 50 min com LoL. Ainda falta confirmar num jogo real. |
| 2026-11-28 | CP0 | M0.5 CPU do instScreen | 0,4–0,9% | ≤ 3% | Sim | 63d7dcb | |
| 2026-11-28 | CP0 | M0.7 RAM | 62–91 MB | ≤ 150 MB | Sim | 63d7dcb | |
| 2026-11-28 | CP0 | M0.8 cópias GPU→CPU | 0 | 0 | Sim | 63d7dcb | Caminho: textura WGC → VideoProcessorBlt (NV12) → MFCreateDXGISurfaceBuffer. |
| 2026-11-28 | CP0 | M0.9 `.h264` decodifica | ffprobe/ffmpeg ok, 571 frames, BT.709 | sim | Sim | 63d7dcb | |
| 2026-11-28 | CP1 | M1.1 latência p50 | ~20–36 ms (estimada: rtt/2 + jitter buffer + decode) | ≤ 100 ms | Sim (estimado) | 63d7dcb | Não é glass-to-glass. Falta a foto com relógio na tela. |
| 2026-11-28 | CP1 | M1.2 link → 1º frame | 0,89 s | ≤ 2 s | Sim | 63d7dcb | |
| 2026-11-28 | CP1 | M1.3 FPS no viewer | 59–61 | ≥ 58 | Sim | 63d7dcb | Depois do fix do limitador (acumulador). Antes ficava em ~50. |
| 2026-11-28 | CP1 | M1.4 freezes/min | 0 | ≤ 0,2 | Sim | 63d7dcb | Com a fonte a 60 fps. Quando o próprio jogo entrega menos frames, o navegador conta freeze. |
| 2026-11-28 | CP2 | M2.1 sucesso de conexão | 100% (só na mesma máquina) | ≥ 90% | Pendente | 63d7dcb | Precisa de amigos em outras operadoras. Fica registrado em `connections.csv`. |
| 2026-11-28 | CP2 | M2.3 tempo até conectar | 2,4–3,2 s via internet (brokers) | ≤ 5 s | Sim (local) | 63d7dcb | Testado pela página real no GitHub Pages. |
| 2026-11-28 | CP3 | M3.2 áudio concealed | 0% | ≤ 1% | Sim | 63d7dcb | Jitter buffer de ~29 ms. |
| 2026-11-28 | CP3 | M3.3 sem voz do Discord | por construção (loopback excluindo a árvore do Discord) | sim | Pendente | 63d7dcb | Confirmar de ouvido numa call. |
| 2026-11-28 | CP4 | M4.1 viewers simultâneos | 5 (4 Chromium + 1 Firefox headless) a 60 fps, 0 descartes, CPU do host 2% | 5 | Sim | 3b97ea9 | O 6º viewer foi recusado com "A sala está cheia (5 viewers)". |
| 2026-11-28 | CP1 | Firefox como viewer | conectou e recebeu o stream (headless, IPv6) | — | Sim | 3b97ea9 | Decodificação visual no Firefox não conferida (headless). |
| 2026-11-28 | CP4 | M4.3 encoders com N viewers | 1 | 1 | Sim | 63d7dcb | CPU ficou em ~1% com 3 viewers. |
| 2026-11-28 | CP4 | M4.7 recusa sem upload | regra testada (`admission_rule`) | sim | Sim | 63d7dcb | |
| 2026-11-28 | CP4 | Expulsar + reconexão bloqueada | viewer vê "Você foi removido desta transmissão" | sim | Sim | 63d7dcb | |
| 2026-11-28 | CP5 | M5.2 tamanho do `.exe` | 13,1 MB | ≤ 20 MB | Sim | 63d7dcb | |
| 2026-11-28 | CP5 | M5.4 idle na bandeja CPU / RAM | 0% / 0,1 MB de working set | ≈0% / ≤ 40 MB | Sim | 3b97ea9 | Escondido na bandeja e sem transmitir, o app esvazia o working set a cada 30 s, e a RAM física volta para o jogo. Com a janela aberta, fica em ~84 MB (contexto OpenGL). |
| 2026-11-28 | CP5 | M5.5 config persiste | sim (`%APPDATA%\instScreen\config.json`) | sim | Sim | 63d7dcb | |
| 2026-11-28 | CP5 | M5.1 amigo não-dev | — | ≤ 3 min | Pendente | 63d7dcb | |
| 2026-11-28 | CP6 | M6.1 crescimento de RAM (soak) | −0,15 MB/h em 4,08 h (86,8 → 86,3 MB; máx. 97 MB) | ≤ 10 MB/h | Sim | 3b97ea9 | `bench/results/soak4h.csv`. A tela ficou majoritariamente estática (~6 fps), com trechos a 60 fps e 5 viewers. |
| 2026-11-28 | CP6 | M6.2 crashes | 0 (4 h + 50 min) | 0 | Sim | 3b97ea9 | |
| 2026-11-28 | CP6 | M6.3–M6.5 3 jogos, anti-cheat, 2 fabricantes | — | — | Pendente | 63d7dcb | Só AMD testado. |
