//! Discord migration: copies a Discord server's text/voice channels and recent messages into the
//! hosted server, through the official API with a bot the owner adds to their Discord server.
//! The bot token is used for this import only and never saved.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Mutex;
use std::time::Duration;

use crate::community::{Community, seal_text};

/// shortcut: newest 1000 messages per channel; raise it (it's only API calls) if people need more.
const MAX_PER_CHANNEL: usize = 1000;
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

#[derive(Debug)]
pub struct Imported {
    pub channels: usize,
    pub msgs: usize,
    pub skipped: Vec<String>,
}

/// One request/response on an open connection.
fn exchange(s: &mut (impl Read + Write), token: &str, path: &str) -> Result<Vec<u8>> {
    write!(
        s,
        "GET /api/v10{path} HTTP/1.1\r\nHost: discord.com\r\nAuthorization: Bot {token}\r\n\
         User-Agent: DiscordBot (https://github.com, 1.0)\r\nAccept-Encoding: identity\r\n\
         Connection: close\r\n\r\n"
    )?;
    let mut raw = vec![];
    // Servers may close without TLS close_notify: keep what arrived.
    if let Err(e) = s.read_to_end(&mut raw) {
        if raw.is_empty() {
            return Err(e.into());
        }
    }
    Ok(raw)
}

/// GET on the Discord API: (status, JSON body). Waits out rate limits by itself.
/// `local`: a plain-HTTP stand-in for discord.com (tests).
fn get(local: Option<SocketAddr>, token: &str, path: &str) -> Result<(u16, Value)> {
    for _ in 0..8 {
        let raw = match local {
            None => {
                let tcp = TcpStream::connect(("discord.com", 443))
                    .context("sem conexão com o Discord")?;
                tcp.set_read_timeout(Some(Duration::from_secs(30)))?;
                let mut tls = native_tls::TlsConnector::new()?.connect("discord.com", tcp)?;
                exchange(&mut tls, token, path)?
            }
            Some(a) => exchange(&mut TcpStream::connect(a)?, token, path)?,
        };
        let (status, body) = parse_http(&raw)?;
        let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if status == 429 {
            let wait = json["retry_after"].as_f64().unwrap_or(1.0).clamp(0.1, 60.0);
            std::thread::sleep(Duration::from_secs_f64(wait));
            continue;
        }
        return Ok((status, json));
    }
    bail!("o Discord está limitando os pedidos; tente de novo em alguns minutos")
}

/// Status and body of an HTTP/1.1 response (plain or chunked).
fn parse_http(raw: &[u8]) -> Result<(u16, Vec<u8>)> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("resposta HTTP inválida")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .context("resposta HTTP sem status")?;
    let mut body = &raw[split + 4..];
    if !head.contains("transfer-encoding: chunked") {
        return Ok((status, body.to_vec()));
    }
    let mut out = vec![];
    loop {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .context("chunk inválido")?;
        let size_hex = String::from_utf8_lossy(&body[..line_end]);
        let size = usize::from_str_radix(size_hex.split(';').next().unwrap_or("").trim(), 16)
            .context("chunk inválido")?;
        if size == 0 {
            return Ok((status, out));
        }
        let start = line_end + 2;
        let chunk = body.get(start..start + size).context("chunk cortado")?;
        out.extend_from_slice(chunk);
        body = body.get(start + size + 2..).unwrap_or(&[]);
    }
}

fn snowflake_secs(id: &str) -> u64 {
    id.parse::<u64>()
        .map(|n| ((n >> 22) + DISCORD_EPOCH_MS) / 1000)
        .unwrap_or(0)
}

/// (author id, author name, text) of a regular message or reply; None for joins, pins...
fn message(m: &Value) -> Option<(String, String, String)> {
    if !matches!(m["type"].as_u64(), Some(0 | 19)) {
        return None;
    }
    let a = &m["author"];
    let name = a["global_name"]
        .as_str()
        .or(a["username"].as_str())
        .unwrap_or("Discord")
        .to_string();
    let mut text = m["content"].as_str().unwrap_or("").to_string();
    for at in m["attachments"].as_array().into_iter().flatten() {
        if let Some(url) = at["url"].as_str() {
            text.push_str(if text.is_empty() { "" } else { "\n" });
            text.push_str(url);
        }
    }
    if text.trim().is_empty() {
        return None;
    }
    Some((a["id"].as_str().unwrap_or("").to_string(), name, text))
}

/// Splits text into pieces whose JSON form stays small enough to seal into one packet.
fn chunks(text: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    for c in text.chars() {
        let cur = out.last_mut().unwrap();
        cur.push(c);
        if serde_json::to_string(cur).map(|j| j.len()).unwrap_or(0) > 400 {
            cur.pop();
            out.push(c.to_string());
        }
    }
    out.retain(|s| !s.is_empty());
    out
}

/// Copies the Discord server into `com`, sealing every message with the room `key`.
/// The caller saves `com` afterwards.
pub fn import(
    token: &str,
    guild: &str,
    com: &Mutex<Community>,
    key: &[u8; 32],
    progress: &dyn Fn(String),
) -> Result<Imported> {
    import_from(None, token, guild, com, key, progress)
}

fn import_from(
    local: Option<SocketAddr>,
    token: &str,
    guild: &str,
    com: &Mutex<Community>,
    key: &[u8; 32],
    progress: &dyn Fn(String),
) -> Result<Imported> {
    let token = token.trim();
    let guild = guild.trim();
    // Both go into an HTTP request: no spaces or line breaks can sneak in.
    if token.is_empty() || !token.chars().all(|c| c.is_ascii_graphic()) {
        bail!("Token do bot inválido.");
    }
    if guild.is_empty() || !guild.chars().all(|c| c.is_ascii_digit()) {
        bail!(
            "O ID do servidor do Discord é só números (Discord: botão direito no servidor → Copiar ID)."
        );
    }
    progress("Lendo os canais…".into());
    let (status, list) = get(local, token, &format!("/guilds/{guild}/channels"))?;
    match status {
        200 => {}
        401 => bail!("Token do bot inválido."),
        403 | 404 => bail!("O bot não está nesse servidor do Discord (ou o ID está errado)."),
        s => bail!("O Discord respondeu {s}."),
    }
    let mut channels: Vec<&Value> = list
        .as_array()
        .context("lista de canais inválida")?
        .iter()
        .filter(|c| matches!(c["type"].as_u64(), Some(0 | 2 | 5)))
        .collect();
    channels.sort_by_key(|c| c["position"].as_i64().unwrap_or(0));

    let mut done = Imported {
        channels: 0,
        msgs: 0,
        skipped: vec![],
    };
    for c in channels {
        let name = c["name"].as_str().unwrap_or("canal");
        let voice = c["type"].as_u64() == Some(2);
        let Some(ch) = com.lock().unwrap().add_channel(name, voice) else {
            done.skipped.push(format!("{name} (limite de canais)"));
            continue;
        };
        done.channels += 1;
        if voice {
            continue;
        }
        let cid = c["id"].as_str().unwrap_or("");
        let mut all: Vec<Value> = vec![];
        let mut before = String::new();
        while all.len() < MAX_PER_CHANNEL {
            progress(format!("#{name}: {} mensagens…", all.len()));
            let page = if before.is_empty() {
                format!("/channels/{cid}/messages?limit=100")
            } else {
                format!("/channels/{cid}/messages?limit=100&before={before}")
            };
            let (status, v) = get(local, token, &page)?;
            if status != 200 {
                done.skipped.push(format!("#{name} (o bot não pode ler)"));
                break;
            }
            let batch = v.as_array().cloned().unwrap_or_default();
            let Some(last) = batch.last() else { break };
            before = last["id"].as_str().unwrap_or("").to_string();
            let n = batch.len();
            all.extend(batch);
            if n < 100 {
                break;
            }
        }
        let mut c = com.lock().unwrap();
        for m in all.iter().rev() {
            let Some((author, who, text)) = message(m) else {
                continue;
            };
            let ts = snowflake_secs(m["id"].as_str().unwrap_or(""));
            for part in chunks(&text) {
                let sealed = seal_text(key, &who, &part);
                if c.append(ch, &format!("discord:{author}"), &sealed, 0, ts)
                    .is_some()
                {
                    done.msgs += 1;
                }
            }
        }
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_plain_and_chunked() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n[1]";
        assert_eq!(parse_http(plain).unwrap(), (200, b"[1]".to_vec()));
        let chunked =
            b"HTTP/1.1 429 Too Many\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3;x=1\r\n:1}\r\n0\r\n\r\n";
        assert_eq!(parse_http(chunked).unwrap(), (429, b"{\"a\":1}".to_vec()));
        assert!(parse_http(b"lixo").is_err());
    }

    #[test]
    fn messages_and_time() {
        // Discord's own example snowflake: 2016-04-30 11:18:25 UTC.
        assert_eq!(snowflake_secs("175928847299117063"), 1_462_015_105);
        let m = serde_json::json!({
            "type": 0, "content": "oi", "author": {"id": "9", "username": "bia", "global_name": "Bia"},
            "attachments": [{"url": "https://cdn/x.png"}]
        });
        assert_eq!(
            message(&m),
            Some(("9".into(), "Bia".into(), "oi\nhttps://cdn/x.png".into()))
        );
        assert!(message(&serde_json::json!({"type": 7, "content": "entrou"})).is_none());
        let parts = chunks(&"a\"".repeat(500));
        assert!(parts.len() > 2 && parts.concat() == "a\"".repeat(500));
        for p in &parts {
            let sealed = seal_text(&[1; 32], &"N".repeat(24), p);
            assert_eq!(
                crate::community::open_text(&[1; 32], &sealed).unwrap().1,
                *p,
                "no piece is cut"
            );
        }
    }

    /// The whole import against a local stand-in for the Discord API: auth header, paging,
    /// a rate limit, a channel the bot can't read, ordering and sealing.
    #[test]
    fn imports_from_a_fake_discord() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let msg = |id: u64, who: &str, text: &str| {
            serde_json::json!({"id": id.to_string(), "type": 0, "content": text,
                "author": {"id": who, "username": who}, "attachments": []})
        };
        std::thread::spawn(move || {
            let mut limited = false;
            for req in server.incoming_requests() {
                let auth_ok = req
                    .headers()
                    .iter()
                    .any(|h| h.field.equiv("Authorization") && h.value == "Bot tok.en");
                let url = req.url().to_string();
                let (code, body) = if !auth_ok {
                    (401, serde_json::json!({"message": "401"}))
                } else if url == "/api/v10/guilds/123/channels" {
                    (
                        200,
                        serde_json::json!([
                            {"id": "12", "type": 0, "name": "secreto", "position": 3},
                            {"id": "10", "type": 0, "name": "geral-dc", "position": 1},
                            {"id": "11", "type": 2, "name": "Call", "position": 2},
                            {"id": "13", "type": 4, "name": "categoria", "position": 0},
                        ]),
                    )
                } else if url == "/api/v10/channels/10/messages?limit=100" && !limited {
                    limited = true;
                    (429, serde_json::json!({"retry_after": 0.05}))
                } else if url == "/api/v10/channels/10/messages?limit=100" {
                    // newest first, like Discord: ids 300 down to 201
                    (
                        200,
                        serde_json::Value::Array(
                            (201..=300)
                                .rev()
                                .map(|i| msg(i << 22, "ana", &format!("m{i}")))
                                .collect(),
                        ),
                    )
                } else if url.starts_with("/api/v10/channels/10/messages?limit=100&before=") {
                    (
                        200,
                        serde_json::Value::Array(
                            (101..=200)
                                .rev()
                                .map(|i| msg(i << 22, "beto", &format!("m{i}")))
                                .take(50)
                                .collect(),
                        ),
                    )
                } else {
                    (403, serde_json::json!({"message": "Missing Access"}))
                };
                let _ = req.respond(
                    tiny_http::Response::from_string(body.to_string()).with_status_code(code),
                );
            }
        });
        let com = Mutex::new(Community::default());
        let key = [5u8; 32];
        let bad = import_from(Some(addr), "outro", "123", &com, &key, &|_| {});
        assert!(bad.unwrap_err().to_string().contains("Token"));
        let done = import_from(Some(addr), "tok.en", "123", &com, &key, &|_| {}).unwrap();
        assert_eq!(done.channels, 3, "text + voice channels, no categories");
        assert_eq!(done.msgs, 150);
        assert_eq!(
            done.skipped,
            vec!["#secreto (o bot não pode ler)".to_string()]
        );
        let c = com.lock().unwrap();
        let names: Vec<&str> = c.channels.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["geral", "Voz", "geral-dc", "Call", "secreto"]);
        let first = crate::community::open_text(&key, &c.msgs[0].sealed).unwrap();
        let last = crate::community::open_text(&key, &c.msgs[149].sealed).unwrap();
        assert_eq!(first, ("beto".into(), "m151".into()), "oldest first");
        assert_eq!(last, ("ana".into(), "m300".into()));
        assert_eq!(c.msgs[0].uid, "discord:beto");
        assert_eq!(
            c.msgs[0].ts,
            ((151u64 << 22 >> 22) + DISCORD_EPOCH_MS) / 1000
        );
        assert!(
            !serde_json::to_string(&c.msgs).unwrap().contains("m300"),
            "stored sealed"
        );
    }
}
