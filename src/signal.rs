//! Signaling: how a viewer's SDP offer reaches the host. Only SDP/ICE travels here, never media.
//! - LAN: the host serves the viewer page + `POST /offer` itself (HttpServer).
//! - Internet: encrypted messages through the Cloudflare Worker (Durable Object room), with public
//!   MQTT-over-WebSocket brokers as fallback (Relay, see relay.rs).

use anyhow::{Result, bail};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::rtc::Hub;

pub use crate::relay::{Relay, RelayConfig};

/// Dual-mode page: landing when the URL has no `#s=`/`#k=`/`#t=`, viewer when it does.
/// LAN links (`http://ip:port/#t=`) still hit `/` — the fragment never reaches HTTP.
pub const VIEWER_HTML: &str = include_str!("../web/index.html");
pub const RELAY_JS: &str = include_str!("../web/relay.js");
pub const E2EE_JS: &str = include_str!("../web/e2ee.js");
pub const E2EE_TRANSFORM_JS: &str = include_str!("../web/e2ee-transform.js");
pub const SFU_JS: &str = include_str!("../web/sfu.js");

pub struct HttpServer {
    server: Arc<tiny_http::Server>,
    thread: Option<JoinHandle<()>>,
    pub port: u16,
}

#[derive(serde::Deserialize)]
struct OfferReq {
    /// Missing on `sfu_answer` (the viewer already has the SFU offer from the host).
    #[serde(default)]
    sdp: serde_json::Value,
    #[serde(default)]
    name: String,
    t: String,
    /// Viewer ICE failed: host should publish to the SFU (if available) and return `{relay:true}`.
    #[serde(default)]
    fallback: bool,
    /// Browser posted the SFU answer through signaling so it never has to `POST /r/:room/sfu`.
    #[serde(default)]
    sfu_answer: bool,
    #[serde(default, rename = "sessionId")]
    session_id: String,
    #[serde(default, rename = "sessionDescription")]
    session_description: serde_json::Value,
    /// `false` = this browser cannot decrypt SFrame (no encoded-transform API). Omit = unknown/old viewer.
    #[serde(default)]
    sframe: Option<bool>,
    /// After a failed relay attempt the viewer asks for a P2P answer instead.
    #[serde(default)]
    force_p2p: bool,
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
/// `allow_relay` is true only for internet signaling: LAN stays P2P.
pub fn handle_offer(hub: &Arc<Hub>, token: &str, body: &str) -> (u16, String) {
    handle_offer_ex(hub, token, body, false)
}

pub fn handle_offer_ex(
    hub: &Arc<Hub>,
    token: &str,
    body: &str,
    allow_relay: bool,
) -> (u16, String) {
    let req: OfferReq = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(_) => return (400, r#"{"error":"pedido inválido"}"#.into()),
    };
    if !token_eq(&req.t, token) {
        return (
            403,
            r#"{"error":"Esse link não vale mais. Peça um link novo para quem transmite."}"#.into(),
        );
    }
    if req.sfu_answer {
        if !allow_relay {
            return (400, r#"{"error":"relé só na internet"}"#.into());
        }
        let sid = req.session_id.trim();
        if sid.is_empty() || !req.session_description.is_object() {
            return (
                400,
                r#"{"error":"sessionId e sessionDescription obrigatórios"}"#.into(),
            );
        }
        return match hub.mint_answer_session(sid, &req.session_description) {
            Ok(_) => (200, r#"{"ok":true}"#.into()),
            Err(e) => (
                502,
                serde_json::json!({ "error": e.to_string() }).to_string(),
            ),
        };
    }
    if req.sdp.is_null() {
        return (400, r#"{"error":"pedido inválido"}"#.into());
    }
    if let Some(wait) = hub.knock(&req.name) {
        return (200, serde_json::json!({ "wait": wait }).to_string());
    }
    let skip_relay = req.force_p2p || req.sframe == Some(false);
    if allow_relay && !skip_relay {
        let n_after = hub.len() + 1;
        hub.maybe_publish_sfu(n_after, req.fallback);
        let want = hub.wants_relay() || req.fallback;
        if want && hub.wait_sfu_publisher(Duration::from_secs(12)) {
            match hub.mint_play_session() {
                Ok(minted) => {
                    let sid = minted
                        .get("sessionId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let sd = minted.get("sessionDescription").cloned();
                    if !sid.is_empty()
                        && sd
                            .as_ref()
                            .is_some_and(|v| v.get("sdp").and_then(|s| s.as_str()).is_some())
                    {
                        hub.note_relay_viewer(&req.name);
                        return (
                            200,
                            serde_json::json!({
                                "relay": true,
                                "sessionId": sid,
                                "sessionDescription": sd,
                            })
                            .to_string(),
                        );
                    }
                    eprintln!("[sfu] play sem sessionDescription");
                }
                Err(e) => eprintln!("[sfu] play: {e:#}"),
            }
        }
    }
    match hub.accept_offer(&req.sdp.to_string(), &req.name) {
        Ok(answer) => {
            if allow_relay {
                hub.maybe_publish_sfu(hub.len(), false);
            }
            (200, format!(r#"{{"answer":{answer}}}"#))
        }
        Err(e) => (
            409,
            serde_json::json!({ "error": e.to_string() }).to_string(),
        ),
    }
}

const MAX_HTTP_WORKERS: usize = 32;

struct WorkerGuard(Arc<AtomicUsize>);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

impl HttpServer {
    pub fn start(port: u16, hub: Arc<Hub>, token: String) -> Result<Self> {
        let last_port = port.saturating_add(9);
        let mut server = None;
        for p in port..=last_port {
            if let Ok(s) = tiny_http::Server::http(("0.0.0.0", p)) {
                server = Some((s, p));
                break;
            }
        }
        let Some((server, port)) = server else {
            bail!("nenhuma porta livre entre {port} e {last_port}")
        };
        let server = Arc::new(server);
        let s2 = server.clone();
        let active = Arc::new(AtomicUsize::new(0));
        let thread = std::thread::Builder::new()
            .name("instscreen-http".into())
            .spawn(move || {
                for mut req in s2.incoming_requests() {
                    if active.fetch_add(1, Relaxed) >= MAX_HTTP_WORKERS {
                        active.fetch_sub(1, Relaxed);
                        let resp = tiny_http::Response::from_string(
                            r#"{"error":"muitos pedidos simultâneos"}"#,
                        )
                        .with_status_code(503);
                        let _ = req.respond(resp);
                        continue;
                    }
                    let hub = hub.clone();
                    let token = token.clone();
                    let guard = WorkerGuard(active.clone());
                    let _ = std::thread::Builder::new()
                        .name("instscreen-http-req".into())
                        .spawn(move || {
                            let _guard = guard;
                            let path = req.url().split('?').next().unwrap_or("/").to_string();
                            let (status, body, ctype) = match (req.method(), path.as_str()) {
                                (tiny_http::Method::Get, "/" | "/index.html") => {
                                    (200, VIEWER_HTML.to_string(), "text/html; charset=utf-8")
                                }
                                (tiny_http::Method::Get, "/relay.js") => {
                                    (200, RELAY_JS.to_string(), "text/javascript; charset=utf-8")
                                }
                                (tiny_http::Method::Get, "/e2ee.js") => {
                                    (200, E2EE_JS.to_string(), "text/javascript; charset=utf-8")
                                }
                                (tiny_http::Method::Get, "/e2ee-transform.js") => (
                                    200,
                                    E2EE_TRANSFORM_JS.to_string(),
                                    "text/javascript; charset=utf-8",
                                ),
                                (tiny_http::Method::Get, "/sfu.js") => {
                                    (200, SFU_JS.to_string(), "text/javascript; charset=utf-8")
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
                                    tiny_http::Header::from_bytes("Cache-Control", "no-store")
                                        .unwrap(),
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
        v.sort();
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

    #[test]
    fn internet_offer_can_return_relay_instead_of_p2p() {
        let hub = crate::rtc::Hub::new(4000, 0, 5, std::sync::Arc::new(|| {}));
        hub.test_force_relay(true);
        let body = serde_json::json!({
            "sdp": {"type":"offer","sdp":"x"},
            "name": "Ana",
            "t": "tok"
        });
        let (st, r) = super::handle_offer_ex(&hub, "tok", &body.to_string(), true);
        assert_eq!(st, 200);
        let v: serde_json::Value = serde_json::from_str(&r).unwrap();
        assert_eq!(v["relay"], true);
        assert_eq!(v["sessionId"], "sess-test");
        assert_eq!(v["sessionDescription"]["type"], "offer");
        assert!(
            v["sessionDescription"]["sdp"].as_str().is_some(),
            "host must mint play SDP so the browser never POSTs /sfu"
        );
        let peers = hub.peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].delivery, "relay");
        assert_eq!(peers[0].route, crate::rtc::RELAY_ROUTE);
        let again = super::handle_offer_ex(&hub, "tok", &body.to_string(), true);
        assert_eq!(again.0, 200);
        assert_eq!(hub.peers().len(), 1, "reconnect must not duplicate mito");
        let ans = serde_json::json!({
            "t": "tok",
            "sfu_answer": true,
            "sessionId": "sess-test",
            "sessionDescription": { "type": "answer", "sdp": "v=0" },
        });
        let (st, r) = super::handle_offer_ex(&hub, "tok", &ans.to_string(), true);
        assert_eq!(st, 200);
        let ok: serde_json::Value = serde_json::from_str(&r).unwrap();
        assert_eq!(ok["ok"], true);
        // LAN path never relays even if the SFU is up.
        let (st, r) = super::handle_offer(&hub, "tok", &body.to_string());
        assert_ne!(st, 0);
        let lan: serde_json::Value = serde_json::from_str(&r).unwrap();
        assert!(lan.get("relay").is_none());
    }

    #[test]
    fn internet_offer_stays_p2p_when_sfu_publisher_cannot_start() {
        let hub = crate::rtc::Hub::new(4000, 0, 5, std::sync::Arc::new(|| {}));
        hub.test_mark_sfu_ready();
        let body = serde_json::json!({
            "sdp": {"type":"offer","sdp":"x"},
            "name": "Ana",
            "t": "tok"
        });
        let (st, r) = super::handle_offer_ex(&hub, "tok", &body.to_string(), true);
        assert_eq!(st, 409);
        let v: serde_json::Value = serde_json::from_str(&r).unwrap();
        assert!(v.get("relay").is_none());
        assert!(v["error"].as_str().unwrap().contains("SDP"));
    }

    #[test]
    fn browser_without_sframe_or_force_p2p_skips_relay() {
        let hub = crate::rtc::Hub::new(4000, 0, 5, std::sync::Arc::new(|| {}));
        hub.test_force_relay(true);
        let no_sframe = serde_json::json!({
            "sdp": {"type":"offer","sdp":"x"},
            "name": "Opera",
            "t": "tok",
            "sframe": false
        });
        let (st, r) = super::handle_offer_ex(&hub, "tok", &no_sframe.to_string(), true);
        assert_eq!(st, 409);
        let v: serde_json::Value = serde_json::from_str(&r).unwrap();
        assert!(v.get("relay").is_none());
        assert!(hub.peers().is_empty());

        let force = serde_json::json!({
            "sdp": {"type":"offer","sdp":"x"},
            "name": "mito",
            "t": "tok",
            "force_p2p": true
        });
        let (st, r) = super::handle_offer_ex(&hub, "tok", &force.to_string(), true);
        assert_eq!(st, 409);
        let v: serde_json::Value = serde_json::from_str(&r).unwrap();
        assert!(v.get("relay").is_none());
    }

    #[test]
    fn private_stream_waits_for_the_streamer() {
        let hub = crate::rtc::Hub::new(4000, 0, 5, std::sync::Arc::new(|| {}));
        let ask = |name: &str| {
            let body =
                serde_json::json!({ "sdp": {"type":"offer","sdp":"x"}, "name": name, "t": "tok" });
            let (_, r) = super::handle_offer(&hub, "tok", &body.to_string());
            serde_json::from_str::<serde_json::Value>(&r).unwrap()
        };
        // Public: straight to the offer (this junk one fails there, not at the door).
        assert!(ask("Ana")["wait"].is_null());
        hub.set_private(true);
        assert!(ask("Ana")["wait"].is_string(), "private: wait at the door");
        assert!(ask("Bia")["wait"].is_string());
        assert_eq!(hub.pending(), ["Ana", "Bia"]);
        hub.answer("Ana", true);
        hub.answer("Bia", false);
        assert!(hub.pending().is_empty());
        let a = ask("Ana");
        assert!(
            a["wait"].is_null() && a["error"].as_str().unwrap().contains("SDP"),
            "accepted: in"
        );
        assert!(
            ask("Bia")["error"]
                .as_str()
                .unwrap()
                .contains("não liberou"),
            "refused: told so"
        );
        hub.set_private(false);
        assert!(ask("Rui")["wait"].is_null(), "public again: anyone");
    }

    #[test]
    fn pages_index_is_dual_mode_landing_and_viewer() {
        let html = super::VIEWER_HTML;
        assert!(
            html.contains(r#"dataset.mode = landing ? "landing" : "viewer""#),
            "root page must pick landing vs viewer from the hash"
        );
        assert!(
            html.contains(r#"p.get("t") || p.get("k") || p.get("s")"#),
            "share links (#s= / #k= / #t=) must open the viewer"
        );
        assert!(html.contains(r#"id="landing""#), "marketing landing");
        assert!(html.contains(r#"id="joinForm""#), "viewer join form");
        assert!(
            html.contains(r#"src="relay.js""#) || html.contains("relay.js"),
            "relative relay.js (github.io/instscreen/ and domain root)"
        );
        assert!(
            !html.contains("href=\"/instscreen/") && !html.contains("src=\"/instscreen/"),
            "no root-relative /instscreen/ paths — they break the custom domain root"
        );
        assert!(
            html.contains(r#"content="https://instscreen.com.br/og.png""#),
            "og:image must be the custom domain (github.io 301s; many crawlers skip image redirects)"
        );
        assert!(
            !html.contains("eduardotai.github.io/instscreen/og.png"),
            "do not point social cards at the github.io URL"
        );
        assert!(
            html.contains(r#"type="application/ld+json""#),
            "JSON-LD for the public landing (crawlers; LAN ignores it)"
        );
        assert!(
            html.contains("compartilhar tela com um link"),
            "static <title> must be crawlable without JS"
        );
    }

    #[test]
    fn lan_http_still_serves_index_and_relay_at_root() {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        let hub = crate::rtc::Hub::new(4000, 0, 5, std::sync::Arc::new(|| {}));
        let srv = super::HttpServer::start(18787, hub, "tok".into()).expect("bind LAN test port");
        let get = |path: &str| -> (u16, String, String) {
            let mut s = None;
            for i in 0..30 {
                match TcpStream::connect(("127.0.0.1", srv.port)) {
                    Ok(c) => {
                        s = Some(c);
                        break;
                    }
                    Err(_) if i + 1 < 30 => {
                        std::thread::sleep(std::time::Duration::from_millis(20))
                    }
                    Err(e) => panic!("connect LAN test server: {e}"),
                }
            }
            let mut s = s.expect("connect");
            write!(s, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).unwrap();
            let raw = String::from_utf8_lossy(&buf);
            let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
            let status = head
                .split_whitespace()
                .nth(1)
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            let ctype = head
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("content-type:"))
                .unwrap_or("")
                .to_string();
            (status, ctype, body.to_string())
        };
        let (st, ctype, body) = get("/");
        assert_eq!(st, 200);
        assert!(ctype.to_ascii_lowercase().contains("text/html"));
        assert!(
            body.contains(r#"id="joinForm""#),
            "viewer still in the exe page"
        );
        assert!(
            body.contains(r#"dataset.mode = landing ? "landing" : "viewer""#),
            "LAN /#t= still selects viewer in the browser"
        );
        let (st, _, body) = get("/index.html");
        assert_eq!(st, 200);
        assert!(body.contains(r#"id="joinForm""#));
        let (st, ctype, body) = get("/relay.js");
        assert_eq!(st, 200);
        assert!(ctype.to_ascii_lowercase().contains("javascript"));
        assert!(body.contains("BROKERS"));
        let (st, _, body) = get("/e2ee.js");
        assert_eq!(st, 200);
        assert!(body.contains("instscreen-sframe-v1"));
        let (st, _, body) = get("/e2ee-transform.js");
        assert_eq!(st, 200);
        assert!(body.contains("onrtctransform"));
        let (st, _, body) = get("/sfu.js");
        assert_eq!(st, 200);
        assert!(body.contains("instscreenSfu"));
        assert!(body.contains("DIRECT_SLOTS"));
        let (st, _, _) = get("/landing.css");
        assert_eq!(
            st, 404,
            "exe does not serve landing assets; LAN links have #t= so the viewer never asks for them"
        );
        let _ = srv;
    }
}
