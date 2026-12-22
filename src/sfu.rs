//! Client for the signaling Worker's `/r/:room/sfu` mint (the SFU's own secret stays server-side).
//! `auth` comes from [`crate::relay::sfu_auth_token`].

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::http::{parse_http, split_url};
use crate::relay::is_own_signal_url;

/// `wss://host` → `https://host`; loopback `ws://` → `http://`. None if not our Worker.
pub fn signal_http_url(ws: &str) -> Option<String> {
    if !is_own_signal_url(ws) {
        return None;
    }
    let u = ws.trim().trim_end_matches('/');
    if let Some(rest) = u.strip_prefix("wss://") {
        return Some(format!("https://{rest}"));
    }
    u.strip_prefix("ws://").map(|rest| format!("http://{rest}"))
}

pub fn sfu_url(ws: &str, room: &str) -> Option<String> {
    Some(format!("{}/r/{room}/sfu", signal_http_url(ws)?))
}

pub fn health_url(ws: &str) -> Option<String> {
    Some(format!("{}/health", signal_http_url(ws)?))
}

/// POST JSON; returns parsed object. Loopback may be `http://`; production is HTTPS.
pub fn post_json(url: &str, body: &Value) -> Result<Value> {
    request("POST", url, Some(body))
}

pub fn get_json(url: &str) -> Result<Value> {
    request("GET", url, None)
}

fn request(method: &str, url: &str, body: Option<&Value>) -> Result<Value> {
    let (https, host, port, path) = split_url(url).context("URL inválida")?;
    if https && (host == "127.0.0.1" || host == "localhost" || host == "::1") {
        bail!("https em loopback não é usado");
    }
    let payload = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: instScreen/{}\r\n\
         Accept: application/json\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        env!("CARGO_PKG_VERSION"),
        payload.len()
    );
    let addrs = (host.as_str(), port)
        .to_socket_addrs()
        .with_context(|| format!("DNS {host}"))?;
    let mut last = None;
    let mut tcp = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = Some(e),
        }
    }
    let tcp = tcp.ok_or_else(|| {
        last.map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow::anyhow!("sem conexão com o servidor de sinalização"))
    })?;
    tcp.set_read_timeout(Some(Duration::from_secs(12)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(8)))?;
    let mut raw = Vec::new();
    if https {
        let mut tls = native_tls::TlsConnector::new()?.connect(&host, tcp)?;
        tls.write_all(req.as_bytes())?;
        let _ = tls.take(512 * 1024).read_to_end(&mut raw);
    } else {
        let mut s = tcp;
        s.write_all(req.as_bytes())?;
        let _ = s.take(512 * 1024).read_to_end(&mut raw);
    }
    let (status, buf) = parse_http(&raw)?;
    let v: Value = serde_json::from_slice(&buf).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let msg = v
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("pedido recusado");
        bail!("{msg} ({status})");
    }
    Ok(v)
}

pub fn probe_sfu(signal_url: &str) -> Result<(bool, bool)> {
    let url = health_url(signal_url).context("servidor de sinalização inválido")?;
    let v = get_json(&url)?;
    Ok((
        v.get("sfu").and_then(|x| x.as_bool()).unwrap_or(false),
        v.get("budget_ok").and_then(|x| x.as_bool()).unwrap_or(true),
    ))
}

/// `answer_hash`: hash of the link-derived credential, so v0.12.7 apps can still answer.
pub fn mint_publish(
    signal_url: &str,
    room: &str,
    auth: &str,
    answer_hash: &str,
    offer: &Value,
    tracks: &[Value],
) -> Result<Value> {
    let url = sfu_url(signal_url, room).context("servidor de sinalização inválido")?;
    post_json(
        &url,
        &serde_json::json!({
            "action": "publish",
            "auth": auth,
            "answerHash": answer_hash,
            "sessionDescription": offer,
            "tracks": tracks,
        }),
    )
}

pub fn mint_play(signal_url: &str, room: &str, auth: &str) -> Result<Value> {
    let url = sfu_url(signal_url, room).context("servidor de sinalização inválido")?;
    post_json(&url, &serde_json::json!({ "action": "play", "auth": auth }))
}

/// What the relay says about our own sessions.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RelayStatus {
    pub publisher: String,
    /// (session id, state)
    pub sessions: Vec<(String, String)>,
}

pub fn status(
    signal_url: &str,
    room: &str,
    auth: &str,
    sessions: &[String],
) -> Result<RelayStatus> {
    let url = sfu_url(signal_url, room).context("servidor de sinalização inválido")?;
    let v = post_json(
        &url,
        &serde_json::json!({ "action": "status", "auth": auth, "sessions": sessions }),
    )?;
    Ok(RelayStatus {
        publisher: v["publisher"].as_str().unwrap_or_default().into(),
        sessions: v["sessions"]
            .as_object()
            .map(|m| {
                m.iter()
                    .filter_map(|(k, s)| Some((k.clone(), s.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

pub fn mint_answer(
    signal_url: &str,
    room: &str,
    auth: &str,
    session_id: &str,
    answer: &Value,
) -> Result<Value> {
    let url = sfu_url(signal_url, room).context("servidor de sinalização inválido")?;
    post_json(
        &url,
        &serde_json::json!({
            "action": "answer",
            "auth": auth,
            "sessionId": session_id,
            "sessionDescription": answer,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn signal_http_url_maps_wss_and_loopback_ws() {
        assert_eq!(
            signal_http_url("wss://sinal.instscreen.com.br"),
            Some("https://sinal.instscreen.com.br".into())
        );
        assert_eq!(
            sfu_url("wss://sinal.instscreen.com.br/", "sala1"),
            Some("https://sinal.instscreen.com.br/r/sala1/sfu".into())
        );
        assert_eq!(
            signal_http_url("ws://127.0.0.1:8788"),
            Some("http://127.0.0.1:8788".into())
        );
        assert!(signal_http_url("wss://evil.example").is_some()); // any wss is "own" per relay.rs
        assert!(signal_http_url("https://sinal.instscreen.com.br").is_none());
        assert!(signal_http_url("ws://evil.example").is_none());
    }

    #[test]
    fn post_json_loopback_and_error_status() {
        let lis = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = lis.local_addr().unwrap().port();
        thread::spawn(move || {
            for i in 0..2 {
                let (mut s, _) = lis.accept().unwrap();
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                let body = if i == 0 {
                    r#"{"ok":true,"sfu":true}"#
                } else {
                    r#"{"error":"orçamento do relé esgotado este mês"}"#
                };
                let status = if i == 0 { "200 OK" } else { "429 Too Many" };
                let resp = format!(
                    "HTTP/1.0 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let v = get_json(&format!("http://127.0.0.1:{port}/health")).unwrap();
        assert_eq!(v["sfu"], true);
        let err = post_json(
            &format!("http://127.0.0.1:{port}/r/x/sfu"),
            &serde_json::json!({"action":"play"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("orçamento"), "{err}");
    }
}
