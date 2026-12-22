# instScreen no Linux (Omarchy / Hyprland)

Build nativo para Linux, pensado para Wayland (testado no Omarchy com Hyprland). O mesmo protocolo do app para Windows: os amigos assistem pelo navegador ou pelo app.

Captura via portal (PipeWire), áudio PipeWire, encode/decode H.264 por VA-API, tema do Omarchy ao vivo e atalhos globais pelo portal ou pelo `instscreen ctl`.

## Requisitos

Arch / Omarchy:

```bash
sudo pacman -S --needed pipewire gstreamer gst-plugin-pipewire gst-plugin-va \
  gst-plugins-base gst-plugins-good gst-plugins-bad-libs libva wayland libxkbcommon openssl
# opcionais
sudo pacman -S --needed xdg-desktop-portal-hyprland gst-libav libva-utils
```

- **GPU com VA-API** (AMD/Intel) para encode e decode por hardware. Confira com `vainfo`. Sem VA-API o app cai para OpenH264 (CPU).
- Para compilar: Rust (o `rust-toolchain.toml` fixa a versão), `clang`, `pkgconf`.
- `just doctor` confere o que falta (sai com código 1 só se faltar algo obrigatório):

```bash
just doctor
```

## Instalação

### a) Pelo PKGBUILD

```bash
git clone https://github.com/eduardotai/instscreen.git
cd instscreen/packaging/arch
makepkg -si
```

Instala `/usr/bin/instscreen`, a entrada `.desktop` e o ícone.

### b) Pelo código-fonte

```bash
git clone https://github.com/eduardotai/instscreen.git
cd instscreen
cargo build --release
just install-desktop
```

`just install-desktop` copia `instscreen.desktop` e o ícone para `~/.local/share` (ou `$XDG_DATA_HOME`). O `Exec=` aponta para `target/release/instscreen` quando ele existe, senão para `instscreen` no `PATH`.

## Abrindo o app corretamente

Abra pelo launcher (entrada `.desktop`) ou com:

```bash
uwsm app -- instscreen
```

> **Importante:** o portal de atalhos globais registra o app com o id do *cgroup* que o lançou. Aberto direto de um terminal, ele aparece como `foot:<id>` (o id do terminal) e os binds `global, instscreen:…` **não casam**. Pelo launcher ou por `uwsm app --` o id é `instscreen`. Para conferir:
>
> ```bash
> hyprctl globalshortcuts
> ```
>
> Os binds com `instscreen ctl …` (abaixo) funcionam de qualquer jeito.

O app tem instância única: abrir `instscreen` de novo só mostra a janela que já existe; `instscreen watch "<link>"` (ou um link `http(s)://…`) abre o link na instância aberta.

## Atalhos globais no Hyprland

O Wayland não deixa o app ouvir teclas fora da janela. Há dois caminhos.

| Ação | id do portal / comando `ctl` | Atalho sugerido |
|---|---|---|
| Iniciar/parar transmissão | `toggle-live` | `Ctrl+Shift+L` |
| Compartilhar o jogo em foco | `game-share` | `Ctrl+Shift+G` |
| Salvar Instant Replay | `replay` | `Ctrl+Shift+R` |
| Mutar/ligar o microfone | `toggle-mute` | `Ctrl+Shift+M` |
| Ensurdecer/ouvir | `toggle-deafen` | `Ctrl+Shift+D` |
| Apertar para falar | `ptt` (portal) / `ptt-down` + `ptt-up` (ctl) | sem sugestão (ex.: `F13`) |

### Opção A: `instscreen ctl` (funciona sempre)

Não depende do portal nem de como o app foi aberto.

**Omarchy (configuração em Lua, `~/.config/hypr/bindings.lua`):**

```lua
o.bind("CTRL + SHIFT + L", "instScreen: transmissão", "instscreen ctl toggle-live")
o.bind("CTRL + SHIFT + G", "instScreen: jogo em foco", "instscreen ctl game-share")
o.bind("CTRL + SHIFT + R", "instScreen: Instant Replay", "instscreen ctl replay")
o.bind("CTRL + SHIFT + M", "instScreen: mutar", "instscreen ctl toggle-mute")
o.bind("CTRL + SHIFT + D", "instScreen: ensurdecer", "instscreen ctl toggle-deafen")
-- Push-to-talk: um comando ao apertar e outro ao soltar.
o.bind_hold("F13", "instScreen: falar", "instscreen ctl ptt-down",
            "instScreen: parar de falar", "instscreen ctl ptt-up")
```

`o.bind_hold` é o mesmo helper que o Omarchy usa para o ditado por push-to-talk. Depois de editar, confira com `omarchy menu keybindings --print`.

**Hyprland com `hyprland.conf` (hyprlang):** é a sintaxe do bloco **Atalhos no Hyprland** em Configurações (com botão Copiar):

```ini
bind = CTRL SHIFT, L, exec, instscreen ctl toggle-live
bind = CTRL SHIFT, G, exec, instscreen ctl game-share
bind = CTRL SHIFT, R, exec, instscreen ctl replay
bind = CTRL SHIFT, M, exec, instscreen ctl toggle-mute
bind = CTRL SHIFT, D, exec, instscreen ctl toggle-deafen
bind  = , F13, exec, instscreen ctl ptt-down
bindr = , F13, exec, instscreen ctl ptt-up
```

`bind` dispara ao apertar e `bindr` ao soltar: é assim que o push-to-talk funciona.

### Opção B: portal GlobalShortcuts

Com `xdg-desktop-portal-hyprland`, o app registra os atalhos e sugere os gatilhos `Ctrl+Shift+L/G/R/M/D` (o `ptt` não tem gatilho sugerido). Depois ligue cada um no Hyprland:

```lua
-- Omarchy (Lua)
o.bind("CTRL + SHIFT + L", "instScreen: transmissão", hl.dsp.global("instscreen:toggle-live"))
```

```ini
# hyprland.conf
bind = CTRL SHIFT, L, global, instscreen:toggle-live
```

ids: `toggle-live`, `game-share`, `replay`, `toggle-mute`, `toggle-deafen`, `ptt`. Em Configurações aparece "Portal ativo: …" com o que o compositor aceitou. Lembre do aviso do app-id acima: confira o prefixo real com `hyprctl globalshortcuts`.

### Comandos `instscreen ctl`

| Comando | O que faz |
|---|---|
| `toggle-live` | inicia/para a transmissão |
| `game-share` | Smart Game Share |
| `replay` | salva o Instant Replay |
| `toggle-mute` / `toggle-deafen` | muta / ensurdece na chamada |
| `ptt-down` / `ptt-up` (ou `ptt down\|up`) | push-to-talk |
| `show` | mostra a janela |
| `status` | responde `ok {"live":…,"viewers":…,"muted":…,"deafened":…}` |
| `watch <link>` | abre um link na aba Assistir |
| `quit` | fecha o app |

O socket é `$XDG_RUNTIME_DIR/instscreen.sock` (ou `/tmp/instscreen-<uid>.sock` sem `XDG_RUNTIME_DIR`), com permissão `0600`. Sem o app aberto, `ctl` imprime "instScreen não está aberto" e sai com código 1.

## Regras de janela (Hyprland)

O app tem uma janela só: classe (`app_id`) `instscreen`, título `instScreen`. O modo mini (PiP) da aba Assistir é a mesma janela redimensionada para 540x320, então uma regra não consegue distinguir o mini do modo normal.

No Omarchy (Lua), no mesmo formato de `/usr/share/omarchy/default/hypr/apps/pip.lua`:

```lua
-- Janela do instScreen sempre flutuante; o tamanho fica com o app.
o.window({ class = "^instscreen$" }, { float = true })
```

Para manter o mini-viewer por cima das outras janelas, use o atalho do Omarchy **`Super + O`** ("Pop window out (float & pin)") com o mini-viewer em foco. Uma regra com `pin` valeria também para a janela grande, por isso é melhor fixar só quando precisar.

> A sintaxe de regras muda entre versões do Hyprland. Em `hyprland.conf` (hyprlang) consulte a [wiki do Hyprland](https://wiki.hypr.land/Configuring/Window-Rules/) para a versão instalada (`hyprctl version`).

### Limitações do Wayland

| Recurso | Windows | Linux / Wayland | Alternativa |
|---|---|---|---|
| Sempre no topo (mini-viewer) | pedido de janela sempre no topo | o compositor ignora o pedido | `Super + O` do Omarchy (flutuar e fixar) ou regra com `pin` |
| Posição/tamanho da janela | o app define | o compositor decide | `windowrule` com `size`/`move` |
| Capturar uma janela específica | por título | só pelo seletor do portal | **Uma janela** abre o seletor; a escolha é salva |
| Atalhos globais | teclas globais | só pelo portal ou `ctl` | binds do Hyprland (acima) |
| Push-to-talk por tecla | tecla global | sem captura fora da janela | `ptt` do portal ou `bind`/`bindr` |
| Foco da janela | o app traz a janela à frente | o compositor decide | `instscreen ctl show` + bind |

## Tema do Omarchy

Em **Configurações**, o toggle **Seguir tema do Omarchy** (ligado por padrão no Linux) aplica a paleta do tema atual. O app lê `colors.toml` de:

1. `~/.local/state/omarchy/current/theme/colors.toml`
2. `~/.config/omarchy/current/theme/colors.toml`

Ele confere o arquivo a cada ~1,5 s e troca a paleta quando o conteúdo muda, então `omarchy theme set …` reflete ao vivo, sem reiniciar.

## Áudio (PipeWire)

Modos de captura do áudio transmitido:

- **Sistema:** tudo que você ouve.
- **App(s):** só os aplicativos marcados (mistura vários).
- **Sistema sem Discord:** tudo, menos o Discord. Reconhece pelo binário, nome ou id de portal: `discord`, `vesktop`, `equibop`, `armcord`, `legcord`, `dorion`, `webcord` (e o stream `WEBRTC VoiceEngine` do Chromium).
- **Nenhum.**

Os links PipeWire são não destrutivos (o áudio continua saindo normalmente nas suas caixas) e o próprio processo do instScreen é excluído da captura, evitando eco. Microfone e saída são escolhidos nas configurações de áudio. `instscreen list` mostra monitores, janelas e webcams que o app enxerga.

## Captura de tela (portal)

- Monitores aparecem pelos conectores do Hyprland; **Uma janela** e a primeira captura abrem o seletor do portal (`xdg-desktop-portal-hyprland`).
- A seleção vira um *restore token* salvo em `~/.config/instscreen/config.json` (`screencast_tokens`); nas próximas vezes o seletor não pergunta de novo. Para zerar: **Esquecer seleções salvas**, no cartão de captura.
- **Smart Game Share** (`Ctrl+Shift+G` ou `instscreen ctl game-share`): lê a janela ativa com `hyprctl -j activewindow`, captura o monitor onde ela está e usa o áudio do app dela.
- **Webcam:** V4L2 (`/dev/video*`), listada na origem e em `instscreen list`.

## Aceleração por hardware

- **Encode:** `vah264lpenc` → `vah264enc` (GStreamer VA) → OpenH264 (software).
- **Decode (aba Assistir):** `vah264dec` quando existe, senão OpenH264. Se o VA falhar no começo, o app cai para OpenH264 sozinho.

Para forçar um caminho:

| Variável | Valores aceitos | Efeito |
|---|---|---|
| `INSTSCREEN_ENCODER` | `vaapi` (ou `va`), `software` (ou `sw`, `openh264`); qualquer outro = automático | força VA-API ou OpenH264 |
| `INSTSCREEN_DECODER` | `vaapi` (ou `va`), `openh264` (ou `software`, `sw`); qualquer outro = automático | idem, para o viewer |

```bash
INSTSCREEN_ENCODER=software instscreen
just va-smoke   # teste real do encoder/decoder VA-API (precisa de GPU)
```

Clipes MP4 (Instant Replay) não precisam de nada extra (AAC via symphonia). `gst-libav` só amplia os codecs aceitos em outros arquivos.

## Solução de problemas

- **O seletor de tela aparece toda vez.** O token não foi salvo ou foi apagado. Escolha de novo e confirme que `~/.config/instscreen/config.json` é gravável.
- **Os atalhos `global, instscreen:…` não funcionam.** App-id errado: você abriu pelo terminal. Abra pelo launcher ou `uwsm app -- instscreen` e confira com `hyprctl globalshortcuts`. Ou use os binds `instscreen ctl …`.
- **Sem aceleração por hardware.** Rode `just doctor` e `vainfo`; instale `gst-plugin-va` e `libva-utils`. Sem VA, o app usa OpenH264.
- **Tela preta.** Confirme que `xdg-desktop-portal-hyprland` está rodando e escolha a tela de novo (use **Esquecer seleções salvas** se o token estiver velho).
- **Sem áudio do app.** Rode `instscreen list` e confira se o app aparece; apps só aparecem enquanto tocam.
- **Token do servidor.** Fica protegido pelo Secret Service (keyring do desktop). Sem keyring, o dado fica em arquivo com permissão `0600`, só legível por você.

## Onde ficam os dados

Seguem o XDG (`src/platform/paths.rs`):

| O quê | Onde |
|---|---|
| Configuração e segredos (`config.json`, `servidor.json`) | `~/.config/instscreen/` |
| Dados persistentes (anexos enviados, log de conexões) | `~/.local/share/instscreen/` |
| Cache (anexos baixados) | `~/.cache/instscreen/` |
| Clipes salvos (padrão) | pasta de vídeos do XDG (`xdg-user-dir VIDEOS`), ou `~/Videos` |
| Socket de controle | `$XDG_RUNTIME_DIR/instscreen.sock` |
