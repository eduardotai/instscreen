//! Signaling: how a viewer's SDP offer reaches the host. Only SDP/ICE travels here, never media.
//! - LAN: the host serves the viewer page + `POST /offer` itself (HttpServer).
//! - Internet: encrypted messages through a public MQTT-over-WebSocket broker (Relay, see relay.rs).

use anyhow::{Result, bail};
use std::net::IpAddr;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use crate::rtc::Hub;

pub use crate::relay::{Relay, RelayConfig};

pub const VIEWER_HTML: &str = include_str!("../web/index.html");
pub const RELAY_JS: &str = include_str!("../web/relay.js");

pub struct HttpServer {
    server: Arc<tiny_http::Server>,
    thread: Option<JoinHandle<()>>,
    pub port: u16,
}

#[derive(serde::Deserialize)]
struct OfferReq {
    sdp: serde_json::Value,
    #[serde(default)]
    name: String,
    t: String,
}

/// Constant-time compare so the token can't be guessed byte by byte.
pub fn token_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// Handles one signaling request (shared by HTTP and relay). Returns (status, json).
pub fn handle_offer(hub: &Arc<Hub>, token: &str, body: &str) -> (u16, String) {
    let req: OfferReq = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(_) => return (400, r#"{"error":"pedido inválido"}"#.into()),
    };
    if !token_eq(&req.t, token) {
        return (
            403,
            r#"{"error":"Link inválido ou expirado. Peça um link novo para quem transmite."}"#
                .into(),
        );
    }
    match hub.accept_offer(&req.sdp.to_string(), &req.name) {
        Ok(answer) => (200, format!(r#"{{"answer":{answer}}}"#)),
        Err(e) => (
            409,
            serde_json::json!({ "error": e.to_string() }).to_string(),
        ),
    }
}

impl HttpServer {
    pub fn start(port: u16, hub: Arc<Hub>, token: String) -> Result<Self> {
        let mut server = None;
        for p in port..port + 10 {
            if let Ok(s) = tiny_http::Server::http(("0.0.0.0", p)) {
                server = Some((s, p));
                break;
            }
        }
        let Some((server, port)) = server else {
            bail!("nenhuma porta livre entre {port} e {}", port + 9)
        };
        let server = Arc::new(server);
        let s2 = server.clone();
        let thread = std::thread::Builder::new()
            .name("instscreen-http".into())
            .spawn(move || {
                for mut req in s2.incoming_requests() {
                    let hub = hub.clone();
                    let token = token.clone();
                    std::thread::spawn(move || {
                        let path = req.url().split('?').next().unwrap_or("/").to_string();
                        let (status, body, ctype) = match (req.method(), path.as_str()) {
                            (tiny_http::Method::Get, "/" | "/index.html") => {
                                (200, VIEWER_HTML.to_string(), "text/html; charset=utf-8")
                            }
                            (tiny_http::Method::Get, "/relay.js") => {
                                (200, RELAY_JS.to_string(), "text/javascript; charset=utf-8")
                            }
                            (tiny_http::Method::Post, "/offer") => {
                                let mut body = String::new();
                                if std::io::Read::read_to_string(
                                    &mut std::io::Read::take(req.as_reader(), 256 * 1024),
                                    &mut body,
                                )
                                .is_err()
                                {
                                    (400, "{}".into(), "application/json")
                                } else {
                                    let (s, b) = handle_offer(&hub, &token, &body);
                                    (s, b, "application/json")
                                }
                            }
                            _ => (404, "não encontrado".into(), "text/plain; charset=utf-8"),
                        };
                        let resp = tiny_http::Response::from_string(body)
                            .with_status_code(status)
                            .with_header(
                                tiny_http::Header::from_bytes("Content-Type", ctype).unwrap(),
                            )
                            .with_header(
                                tiny_http::Header::from_bytes("Cache-Control", "no-store").unwrap(),
                            );
                        let _ = req.respond(resp);
                    });
                }
            })?;
        Ok(Self {
            server,
            thread: Some(thread),
            port,
        })
    }

    pub fn lan_links(&self, token: &str) -> Vec<String> {
        let mut v: Vec<String> = if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|i| match i.ip() {
                IpAddr::V4(ip) if ip.is_private() => {
                    Some(format!("http://{ip}:{}/#t={token}", self.port))
                }
                _ => None,
            })
            .collect();
        v.dedup();
        v
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn token() {
        assert!(super::token_eq("abc", "abc"));
        assert!(!super::token_eq("abc", "abd"));
        assert!(!super::token_eq("abc", "ab"));
    }
}
