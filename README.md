<img src="assets/icon.svg" width="64" height="64" alt="">

# instScreen

Compartilhamento de tela e áudio entre amigos, feito em Rust para **não pesar no jogo**.
O vídeo vai **direto do seu PC para cada amigo (P2P)**, criptografado, sem servidor de mídia e com custo zero.

- Captura sem hook nem injeção (Windows.Graphics.Capture): seguro com anti-cheat.
- O frame fica na GPU e vai direto para o encoder de hardware (AMF, NVENC ou QuickSync), sem cópia para a CPU.
- **1 encode para todos os amigos**, com até 5 viewers.
- Os amigos assistem **pelo navegador**, só abrindo o link, ou **pelo próprio app** (aba Assistir), com o mesmo link.
- Áudio do sistema **sem a voz do Discord**, ou só o áudio de um app.
- **Servidor próprio com canais de texto e de voz** (aba Servidor), hospedado no PC de um dos amigos: sem empresa no meio, tudo cifrado, voz em pacotes de 10 ms, transmissão de tela dentro da chamada e importação do Discord.

Documentação do projeto: [PRD.md](PRD.md) (requisitos) e [METRICS.md](METRICS.md) (metas e medições).

## Usar

1. Abra `instscreen.exe`.
2. Escolha **o que transmitir** (monitor ou janela), o **áudio** e a **qualidade**.
3. Clique em **Iniciar transmissão** ou aperte **Ctrl + Shift + L**.
4. Clique em **Copiar** e mande o link para os amigos.

### Assistir pelo app (opcional)

Quem tem o `instscreen.exe` pode assistir sem navegador: abra a aba **Assistir**, cole o link e clique em **Assistir**. É o mesmo link da página; quem transmite não precisa mudar nada. Tela cheia com **F11** ou duplo clique.

Também dá para abrir direto pelo terminal: `instscreen watch "<link>"`.

O app fica no ícone da bandeja. O ícone fica vermelho enquanto está transmitindo. Fechar a janela só a esconde; para sair, use **Sair** no menu da bandeja.

**Dica:** em **Seu upload**, clique em **medir**. O app usa esse valor para dividir a banda entre os amigos e recusar um amigo a mais quando o upload não comporta.

### Servidor (texto e voz)

1. Quem hospeda abre a aba **Servidor** e clica em **Abrir meu servidor**. O PC dele guarda os canais e as mensagens em `%APPDATA%\instScreen\servidor.json`, e o código de convite não muda entre um dia e outro.
2. Ele clica em **Convidar amigos** e manda o link (`https://…/servidor.html#s=…&t=…`).
3. Quem tem o app cola o link em **Servidor → Entrar**. Quem não tem só abre o link no navegador (Chrome, Edge, Firefox ou celular): entra com texto e voz, sem instalar nada. Quem entra recebe o histórico.

- **Texto:** clique num canal com `#` e escreva embaixo. A mensagem é reenviada até quem hospeda confirmar, então nada se perde se a rede piscar.
- **Voz:** clique num canal de voz para entrar. O microfone só abre dentro de um canal de voz, e você só ouve quem está no mesmo canal.
- **Botões do painel embaixo, à esquerda:** mutar, testar minha voz (você se ouve passando pelo PC de quem hospeda, com o atraso real), transmitir a tela para a chamada, sair da voz.
- **Transmitir a tela na chamada:** usa as escolhas da aba Transmitir. O áudio vai sem a própria chamada, para ninguém ouvir a própria voz de volta. Os amigos veem **AO VIVO** no seu nome; um clique abre a sua tela na aba Assistir.
- **Configurações** (engrenagem, só quem hospeda): nome do servidor, criar e excluir canais, trazer do Discord.
- **Criptografia de ponta a ponta no texto:** cada mensagem é cifrada no app de quem escreve (AES-256-GCM, chave da sala). O `servidor.json` guarda só as caixas cifradas, e o token da sala fica protegido pelo DPAPI do Windows (só a conta do Windows de quem hospeda consegue ler).
- **Pelo navegador:** a página fala WebRTC (DTLS) com o PC de quem hospeda, e o app de quem hospeda faz o papel de cliente dessa pessoa: decifra para ela, recebe o microfone dela e devolve a mistura da chamada. Na voz pelo navegador, cancelamento de eco e supressão de ruído vêm do próprio navegador.
- **Identidade:** cada app tem uma chave secreta no `config.json`; no navegador, ela fica no armazenamento local da página. Quem hospeda recebe essa chave cifrada e mostra só um id derivado dela, então ninguém consegue postar com o seu id.
- Quem hospeda precisa deixar o app aberto (pode ficar na bandeja). Fechando o servidor, todos saem; ao reabrir, tudo volta.

### Trazer um servidor do Discord

Na engrenagem do servidor, em **Trazer do Discord**:

1. Em [discord.com/developers/applications](https://discord.com/developers/applications) crie um app, abra **Bot**, clique em **Reset Token** e copie o token.
2. Ainda em **Bot**, ligue **Message Content Intent**.
3. Em **OAuth2 → URL Generator**, marque `bot` e as permissões **View Channels** e **Read Message History**, abra o link gerado e adicione o bot ao seu servidor do Discord.
4. No Discord, com o Modo Desenvolvedor ligado, clique com o botão direito no servidor e escolha **Copiar ID**.
5. Cole o token e o ID e clique em **Importar do Discord**.

O import copia os canais de texto e de voz e as últimas 1000 mensagens de cada canal de texto, com o nome de quem escreveu e um selo "Discord". Anexos viram links. O token é usado só nessa importação e não fica salvo. As contas não migram: cada pessoa entra de novo pelo código.

Se ninguém conseguir entrar no servidor, vale o mesmo do item abaixo. Uma terceira saída é abrir a **porta UDP 47800** no roteador de quem hospeda, apontando para o PC dele.

### O amigo não consegue conectar?

Sem servidor intermediário (TURN), algumas combinações de rede não se conectam: os dois lados sem IPv6 e atrás de CGNAT restritivo. A página do amigo mostra o motivo. O que costuma resolver:

1. **Ativar o IPv6 no roteador**, de um dos dois lados.
2. Testar outra rede (ex.: o roteador do celular).

## Baixar

O `instscreen.exe` pronto fica em [Releases](https://github.com/eduardotai/instscreen/releases/latest). É um arquivo único, sem instalação.

## Compilar

Requisitos: Rust estável (MSVC) e Windows 10 2004 ou superior. Não precisa de cmake nem de nenhum SDK extra.

```
cargo build --release
target\release\instscreen.exe
```

### Linha de comando (sem interface)

```
instscreen list                                     # monitores e janelas
instscreen bench --monitor 0 --seconds 30 --out t.h264 --stats-csv cp0.csv   # CP0: captura+encode
instscreen serve --monitor 0 [--window TITULO] [--height 1080 --fps 60 --kbps 6000]
                 [--upload-kbps 40000] [--max-viewers 5] [--no-audio | --audio-system | --audio-app jogo.exe]
                 [--no-internet] [--viewer-url URL] [--stats-csv f.csv] [--seconds N]
instscreen relay-test "<link de internet>"          # testa a sinalização pelos 3 brokers
instscreen watch "<link>"                           # abre o app já na aba Assistir
instscreen watch-test "<link>" [--name N] [--seconds 10]   # viewer nativo sem janela: imprime fps/kbps/rtt
instscreen voz-host [--tone] [--name N] [--say TEXTO] [--seconds N]      # abre o seu servidor sem janela e imprime o código
instscreen voz "<código>" [--tone] [--name N] [--say TEXTO] [--seconds N] # entra num servidor e no 1º canal de voz;
                                                                          # --tone manda um tom no lugar do microfone
```

Com `serve`, o stdin aceita os comandos `kick NOME` e `stop`.

## Como funciona

```
Seu PC: WGC -> textura D3D11 -> conversão NV12 na GPU -> encoder H.264 de hardware --+
        WASAPI loopback -> Opus ------------------------------------------------------+-> str0m (WebRTC) -> N amigos (P2P)
Sinalização (só SDP, cifrado AES-256-GCM): rede local = HTTP do próprio app;
                                           internet = brokers MQTT públicos via WebSocket.
Página do viewer: web/index.html (servida pelo app na rede local e pelo GitHub Pages na internet).
Página do servidor: web/servidor.html (GitHub Pages). Sinalização MQTT compartilhada: web/relay.js.
Viewer nativo (aba Assistir): mesma sinalização -> str0m -> decoder H.264 do Windows (Media Foundation)
                              -> NV12 -> shader na GPU (egui/OpenGL); Opus -> WASAPI com buffer de ~60 ms.
Voz: microfone WASAPI -> Opus 10 ms (64 kbps, FEC) -> AES-256-GCM -> UDP -> PC de quem hospeda
     (só repassa, nunca decodifica) -> cada amigo: um decoder e um buffer de 20 ms por pessoa, mixados.
     Encontrar o PC de quem hospeda: STUN + troca de endereços cifrada pelos brokers MQTT + furo de NAT.
Texto: pedidos cifrados (AES-256-GCM, chave da sala) pelo mesmo UDP; quem hospeda numera as mensagens
       (servidor.json, só caixas cifradas) e cada amigo busca o que falta (sync) e reenvia o que mandou
       até aparecer no histórico.
Navegador: WebRTC (data channel + 1 trilha Opus) até o PC de quem hospeda -> um cliente de voz dentro do
           app de quem hospeda entra no servidor por ele (src/web_bridge.rs).
```

- O token da sala vai no `#` do link, que o navegador nunca envia a servidor nenhum. A chave da criptografia sai desse token.
- Quem foi expulso não consegue voltar com o mesmo nome durante a transmissão.
- Os brokers e a URL da página estão em `%APPDATA%\instScreen\config.json`. Uma VPS futura (PRD §7.1) entra só trocando esses campos.

## Publicar a página do viewer (uma vez)

O link de internet aponta para `https://eduardotai.github.io/instscreen/`. Para ele funcionar:

1. Envie o repositório para o GitHub (`eduardotai/instscreen`).
2. Em **Settings → Pages**, coloque **Source** em **GitHub Actions**. O workflow `.github/workflows/pages.yml` publica a pasta `web/`.

Para usar outro endereço, troque `viewer_url` no `config.json`.
