# Backlog de melhorias

Prioridade = impacto × risco × alinhamento com o PRD. Status: feito / aberto / descartado.

| Data | Área | Título | Compl. | Status |
|------|------|--------|--------|--------|
| 2026-11-28 | Servidor / confiabilidade | `servidor.json` ilegível não é mais sobrescrito | P | feito `afb6460` |
| 2026-11-28 | Servidor / UX | Sons de notificação (mensagem, entrar/sair, mutar, ensurdecer) + botão ensurdecer | P | feito `ae7d642` |
| 2026-11-28 | Servidor / UX | Menus de botão direito: servidor, canal, membro | P | feito `b27e2e7` |
| 2026-11-28 | Servidor / áudio | Escolher microfone e saída (troca ao vivo) | M | feito `98f96f8` |
| 2026-11-28 | Servidor / stream | Escolher tela/janela ao transmitir na chamada + faixa "Assistir" | P | feito `e2c062d` |
| 2026-11-28 | Servidor / chat | Links clicáveis (app e navegador), só http(s) | P | feito `66995b6` |
| 2026-11-28 | Servidor / chat | Anexos até 25 MB, cifrados, com prévia de foto (WIC) | G | feito `7107d12` |
| 2026-11-28 | Servidor / chat | Prévia de links buscada por quem envia | M | feito `3b3106e` |
| 2026-11-28 | Servidor / web | Anexos e prévias no navegador (`servidor.html` + web_bridge) | M | feito (UI overhaul) |
| 2026-11-28 | Servidor / import | Import do Discord baixa os anexos (os links da CDN expiram) | M | feito (UI overhaul) |
| 2026-11-28 | Servidor / chat | Colar imagem da área de transferência (Ctrl+V) | P | aberto |
| 2026-11-28 | Servidor / anexos | Ritmo adaptativo (hoje fixo em ~400 pedaços/s, ~3 Mbit/s) | M | aberto |
| 2026-11-28 | Segurança | Teto de 8 envios simultâneos + expiração de envios parados (60 s) | P | feito `593b904` |
| 2026-11-28 | Segurança | Prévia automática de fotos = decodificação WIC de arquivo de terceiros sem clique | M | feito: WIC em processo filho (`instscreen thumb`) com timeout + opção `auto_load_images` |
| 2026-11-28 | Privacidade | Token da sala fora do log de início da transmissão | P | feito `b6fa407` |
| 2026-11-28 | Privacidade | Tópico MQTT com o id da sala em claro (quem assina `instscreen/#` vê quando salas aleatórias estão ativas) | M | feito: tópico v2 = hash diário (UTC), v1 aceito como fallback |
| 2026-11-28 | Visual | Cortes e sobreposições (lobby, painel de voz, player estreito, janelas, textos longos, tamanho mínimo) | M | feito `4f30998` |
| 2026-11-28 | Confiabilidade | config.json com BOM ou ilegível não apaga mais a identidade (auth) | P | feito `40a002a` |
| 2026-11-28 | Servidor / moderação | Expulsar e banir membro (host) | M | aberto, prioridade 1 |
| 2026-11-28 | Servidor / UX | Volume por pessoa e "silenciar para mim" | M | aberto, prioridade 2 |
| 2026-11-28 | Servidor / UX | Perfil: nome, cor do avatar, mic/saída, sons | M | aberto, prioridade 3 |
| 2026-11-28 | Servidor / stream | Assistir a stream dentro da aba Servidor (sem trocar de aba) | G | feito `4f30998` |
| 2026-11-28 | Visual | Passada de estilo na aba Servidor (estados vazios, hover, foco, cores dos tokens) | M | aberto |
| 2026-11-28 | Servidor / voz | Salvar o histórico fora da thread de encaminhamento de voz | M | feito `12b7b5e` |
| 2026-11-28 | Segurança | Limite de taxa de `post` por membro (rajada 10, 2/s) | P | feito `593b904` |
| 2026-11-28 | Servidor / import | Import do Discord que falha no meio deixa canais pela metade | P | feito `61c6e68` |
| 2026-11-28 | Crypto | Ligar o cabeçalho (versão, tipo, sala) ao AEAD como AAD | M | feito: v2 no relay e na voz, v1 aceito como fallback |
| 2026-11-28 | Servidor / web | Sons, ensurdecer e faixa "Assistir" também em `web/servidor.html` | P | aberto |
| 2026-12-02 | Visual / UX | Aba Configurações (Perfil & Privacidade, Áudio & Voz, Transmissão & Replay, Atalhos & Rede); modal do servidor em abas; Canais × Social na barra lateral | G | feito (UI overhaul) |
| 2026-12-02 | Código | `src/app.rs` dividido em `src/app/*`; clippy `-D warnings` no CI | M | feito (UI overhaul) |
| 2026-12-19 | Segurança / Worker | Autenticação HMAC derivada da chave da sala para `role=host` e endpoints SFU (`publish`/`play`/`answer`), vínculo `sessionId`→sala e rate limit por IP/sala | M | feito |
| 2026-12-19 | Segurança / E2EE | E2EE de vídeo fail-closed em `src/media/e2ee.rs` (descarta frame malformado e pede keyframe em vez de enviar em claro) + `serde_json >= 1.0.157` | P | feito |
| 2026-12-19 | CI / Docs | `permissions: contents: read` em `ci.yml`, testes web em `pages.yml` antes do deploy e requisitos Rust >= 1.95 / GStreamer >= 1.28 em `AGENTS.md` | P | feito |

## Feito

### Sons de notificação (`src/sounds.rs`)
- Notas senoidais curtas geradas em código, tocadas com `PlaySoundW` (assíncrono, buffer estático). Nenhum arquivo nem dependência nova, e nada no caminho de captura/encode.
- `Watcher` compara estados seguidos e só toca o que é novo. O histórico que já existia ao entrar, e as mensagens da própria pessoa, ficam em silêncio. Tem teste.
- Ensurdecer: volume 0 mais microfone mutado. O slider de volume não desfaz isso.
- **Limitação:** o som vai para a saída padrão do Windows, não para a escolhida no app. Se a pessoa transmite com o áudio de "todo o sistema", o som de notificação entra na stream (igual ao Discord).

### Dispositivos de áudio (`audio::endpoints`, `audio::open_device`)
- Lista os endpoints ativos com o nome amigável do Windows. A escolha fica em `config.json` (`mic_device`, `out_device`).
- Microfone: `Voice::reopen_mic` reabre a captura na hora. Saída: `OUT_GEN` faz todos os players (voz e streams) reabrirem no novo dispositivo, sem reconectar.
- Se o dispositivo escolhido sumiu, cai no padrão do Windows.

### Transmitir na chamada
- O botão de transmitir da voz abre um seletor (monitores com miniatura ou uma janela) antes de começar. Preset e áudio continuam sendo os da aba Transmitir.
- Quem está transmitindo aparece numa faixa no topo do chat, com botão "Assistir".

### Anexos (`src/files.rs`, `src/thumb.rs`)
- Pedaços de 1000 bytes, cada um cifrado com a chave da sala e amarrado a (id, índice). O host confere cada pedaço antes de gravar e guarda só os cifrados. Nome e tamanho vão dentro da mensagem cifrada. Cota de 2 GB, e os mais antigos saem primeiro.
- Ritmo fixo de ~400 pedaços/s e um download por vez, para não disputar o upload do host com a voz ou a stream. Um arquivo de 3 MB leva ~8 s em cada sentido.
- Segurança: só mídia e documentos ganham "Abrir"; todo download recebe Mark-of-the-Web (ZoneId=3); o nome do arquivo nunca vira caminho.
- Testado de ponta a ponta por UDP real (`voz-host --send ARQUIVO`): o hash do arquivo baixado bate com o original.
- **Limitações:** o navegador ainda não envia nem vê anexos (só o texto). Vídeo não toca dentro do chat: abre no player padrão.

### Prévia de links (`src/preview.rs`)
- Só o app de quem envia busca o site. A prévia (site, título, descrição, imagem como anexo) segue cifrada logo abaixo da mensagem. Fica desligada na ponte do navegador, que exporia o IP do host. Opção "Prévia dos meus links" no menu do servidor.
- **Limitação:** páginas que montam as meta tags via JavaScript, ou que bloqueiam bots, ficam sem prévia. Charset diferente de UTF-8 pode trocar acentos.

## Aberto: design proposto

### Tópico MQTT revela atividade (M, risco baixo)
- `relay::topic_host` usa `instscreen/v1/<id da sala>/h`. Nos brokers públicos qualquer um pode assinar `instscreen/#` e ver quando uma sala está ativa e quantos viewers entram. O conteúdo é cifrado e o id não dá acesso nem identifica ninguém, mas o convite de um servidor é fixo, então a atividade dele fica ligável ao longo do tempo.
- **Proposta:** tópico = hash(token, dia), que muda todo dia e só quem tem o link sabe calcular. Muda o formato no fio: app e `web/relay.js` precisam mudar juntos (`v2`).


### Decodificar fotos de terceiros sem clique (M)
- **Problema:** fotos de até 10 MB baixam e são decodificadas sozinhas (`thumb::decode`, WIC no próprio processo do app). Um bug num decodificador do Windows viraria ataque sem clique (o Discord tem o mesmo risco, mas decodifica em outro processo).
- **Proposta:** decodificar num processo filho de baixa integridade (`instscreen.exe thumb <arquivo>`, que devolve o RGBA pelo stdout), com timeout. Alternativa simples: opção "Carregar fotos sozinho" e, quando desligada, a prévia só aparece depois de um clique.
- **Risco:** um processo extra por foto (só na hora de baixar). Nada no caminho da stream.


### Expulsar e banir (prioridade 1, M)
- **Problema:** o host não tem como tirar alguém. Quem tem o código entra para sempre.
- **Proposta:**
  1. O `Forwarder` ganha `kick(addr)` e uma lista de bloqueio por `uid`, guardada no `servidor.json` (só ids, nenhum dado pessoal).
  2. O host fica sabendo o `uid` de cada membro pelo `post` (já chega lá) e pelo HELLO.
  3. Banir = bloquear o uid e, opcionalmente, **trocar o token da sala**. Esse é o único jeito forte, porque quem tem o token tem a chave E2E. O app oferece "Gerar novo código de convite", e os amigos recebem o novo código por fora.
  4. Menu de botão direito no membro: Expulsar / Banir (só para o host).
- **Risco:** só expulsar não basta contra alguém mal-intencionado (pode voltar com outro `auth`). A troca de token é o que resolve. Deixar isso claro na interface.

### Volume por pessoa (prioridade 2, M)
- O mixer em `playback.rs` já separa as fontes por `id` (ssrc). Basta um ganho por fonte (`HashMap<u32, f32>`), aplicado em `mix`, e um slider no menu de botão direito do membro. Salvar por `uid` na config.

### Perfil (prioridade 3, M)
- Hoje o nome vem de `viewer_name`. Proposta: um painel "Perfil" (clique no próprio avatar) com nome, cor do avatar (vai cifrada no HELLO), dispositivos, sons e "copiar meu id".

### Assistir dentro do Servidor (G)
- Hoje "Assistir" troca para a aba Assistir. Mostrar o vídeo na coluna do chat (como no Discord) exige reaproveitar o `VideoView` do `viewer.rs` dentro do layout do Servidor, com alternância entre chat e vídeo. Não mexe no caminho do host, só no viewer.

### Salvar o histórico fora da thread de voz (M) — feito
- **Problema:** `Host::request` (`src/voice_host.rs`) chama `Community::handle` → `save()`, que reescreve o JSON inteiro e chama DPAPI. Isso roda na thread UDP que encaminha a voz e segura o lock. Com um histórico grande, cada mensagem atrasa a voz de todos por alguns ms.
- **Proposta:** uma flag "sujo" mais uma thread que salva no máximo uma vez por segundo, e salvar também no `Drop` do `VoiceHost`. **Risco:** perder até ~1 s de mensagens num crash.

### Limite de taxa de `post` (P)
- **Feito.** Um membro (ou um navegador via web_bridge) pode inundar `post`. Cada um grava no disco e é repassado a todos. Proposta: no máximo ~5 posts/s por `uid`, contados no `Community`.

### Import do Discord pela metade (P) — feito
- `discord::import_from` adiciona canais antes de baixar as mensagens. Se der erro no meio, os canais ficam na memória (e vão para o disco no próximo `save`), e tentar de novo os duplica. Proposta: montar tudo num `Community` temporário e só mesclar se der certo.

### Cabeçalho no AEAD (M)
- `relay::seal` não autentica `[versão][tipo][sala]`. Um membro pode trocar o tipo de um pacote cifrado. Ninguém de fora tem a chave, então o impacto é baixo. Muda o formato no fio e exige `VERSION = 2` para app e página juntos.
- Nonce aleatório de 96 bits com uma chave por sala: o limite de ~2³² pacotes equivale a meses de voz contínua com 25 pessoas.
