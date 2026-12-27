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

use crate::rtc::{Hub, is_lan_addr};

pub use crate::relay::{Relay, RelayConfig};

/// Dual-mode page: landing when the URL has no `#s=`/`#k=`/`#t=`, viewer when it does.
/// LAN links (`http://ip:port/#t=`) still hit `/` — the fragment never reaches HTTP.
pub const VIEWER_HTML: &str = include_str!("../web/index.html");
pub const RELAY_JS: &str = include_str!("../web/relay.js");
pub const E2EE_JS: &str = include_str!("../web/e2ee.js");
pub const E2EE_TRANSFORM_JS: &str = include_str!("../web/e2ee-transform.js");
pub const SFU_JS: &str = include_str!("../web/sfu.js");
pub const TILES_JS: &str = include_str!("../web/tiles.js");

pub struct HttpServer {
    server: Option<Arc<tiny_http::Server>>,
    thread: Option<JoinHandle<()>>,
    pub port: u16,
}

#[derive(serde::Deserialize)]
pub(crate) struct OfferReq {
    /// Missing on `sfu_answer` (the viewer already has the SFU offer from the host).
    #[serde(default)]
    sdp: serde_json::Value,
    #[serde(default)]
    pub name: String,
    pub t: String,
    /// Which screen of the link ("" = the first one).
    #[serde(default)]
    pub screen: String,
    /// Any value and no `sdp`: only wants to know what screens there are now.
    #[serde(default)]
    screens: serde_json::Value,
    /// Viewer ICE failed: host should publish to the SFU (if available) and return `{relay:true}`.
    #[serde(default)]
    fallback: bool,
    /// Browser posted the SFU answer through signaling so it never has to `POST /r/:room/sfu`.
    #[serde(default)]
    pub sfu_answer: bool,
    #[serde(default, rename = "sessionId")]
    pub session_id: String,
    #[serde(default, rename = "sessionDescription")]
    session_description: serde_json::Value,
    /// `false` = this browser cannot decrypt SFrame (no encoded-transform API). Omit = unknown/old viewer.
    #[serde(default)]
    sframe: Option<bool>,
    /// After a failed relay attempt the viewer asks for a P2P answer instead.
    #[serde(default)]
    force_p2p: bool,
    /// Random id the viewer keeps while it is open, so a reconnect is not a second person.
    #[serde(default)]
    pub cid: String,
    /// 1 = understands `mk` (a media key that is not the one in the link).
    #[serde(default)]
    mk: u8,
}

impl OfferReq {
    pub fn wants_list(&self) -> bool {
        self.sdp.is_null() && !self.sfu_answer && !self.screens.is_null()
    }
}

/// Answers one request to our own web server: `(body, viewer is clearly on our network)`.
pub type LanHandler = Arc<dyn Fn(&str, bool) -> (u16, String) + Send + Sync>;

/// Constant-time compare so the token can't be guessed byte by byte.
pub fn token_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// A share with a single screen, for tests. `on_lan`: the viewer is clearly on our network.
#[cfg(test)]
pub fn handle_offer(hub: &Arc<Hub>, token: &str, body: &str, on_lan: bool) -> (u16, String) {
    answer_offer(hub, token, body, false, !on_lan)
}

#[cfg(test)]
pub fn handle_offer_ex(
    hub: &Arc<Hub>,
    token: &str,
    body: &str,
    allow_relay: bool,
) -> (u16, String) {
    answer_offer(hub, token, body, allow_relay, true)
}

/// Handles one viewer's request for one screen (shared by HTTP and relay). Returns (status, json).
/// `allow_relay` is true only for internet signaling: LAN stays P2P.
pub(crate) fn answer_offer(
    hub: &Arc<Hub>,
    token: &str,
    body: &str,
    allow_relay: bool,
    stun: bool,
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
        // Removed (or replaced by a newer attempt) in the meantime: do not let the session start.
        if !hub.has_relay_session(sid) {
            return (
                409,
                r#"{"error":"A conexão demorou demais. Tente de novo."}"#.into(),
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
    if let Some(wait) = hub.knock_with_cid(&req.name, &req.cid) {
        return (200, serde_json::json!({ "wait": wait }).to_string());
    }
    let skip_relay = req.force_p2p || req.sframe == Some(false);
    if allow_relay && !skip_relay {
        // Same door as a direct viewer, before anything is spent on them. The seat is held until
        // they are on the list.
        let _seat = match hub.admit(&req.name, &req.cid, true) {
            Ok(s) => s,
            Err(reason) => return (409, serde_json::json!({ "error": reason }).to_string()),
        };
        let n_after = hub.len() + 1;
        hub.maybe_publish_sfu(n_after, req.fallback);
        let want = hub.wants_relay() || req.fallback;
        let key = hub.rotated_media_key();
        // An older viewer cannot be told the new key: it gets a direct connection.
        let can_decrypt = key.is_none() || req.mk >= 1;
        if want && can_decrypt && hub.wait_sfu_publisher(Duration::from_secs(12)) {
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
                        // Re-check after the wait/HTTP call: the key may have rotated (locking out
                        // older mk==0 clients) or the viewer may have been kicked/stream stopped.
                        if hub.rotated_media_key().is_none() || req.mk >= 1 {
                            let note = hub.try_note_relay_viewer(&req.name, &req.cid, sid);
                            let rotated = match note {
                                Ok(k) => k,
                                Err(reason) => {
                                    return (
                                        409,
                                        serde_json::json!({ "error": reason }).to_string(),
                                    );
                                }
                            };
                            // `hb`: we always send video (a still screen repeats its last frame),
                            // so silence means the connection is dead and the viewer should come back.
                            let mut res = serde_json::json!({
                                "relay": true,
                                "sessionId": sid,
                                "sessionDescription": sd,
                                "hb": 1,
                            });
                            if let Some(k) = rotated {
                                res["mk"] = k.into();
                            }
                            return (200, res.to_string());
                        }
                    } else {
                        eprintln!("[sfu] play sem sessionDescription");
                    }
                }
                Err(e) => eprintln!("[sfu] play: {e:#}"),
            }
        }
    }
    match hub.accept_offer(&req.sdp.to_string(), &req.name, &req.cid, stun) {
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

/// Both where the request came from and the address the viewer used must be local: a router or
/// proxy that forwards visitors from the internet can show up with an address of our network.
fn came_from_lan(req: &tiny_http::Request) -> bool {
    let host = req.headers().iter().find(|h| h.field.equiv("Host"));
    req.remote_addr()
        .is_some_and(|a| is_lan_addr(&a.to_string()))
        && host.is_some_and(|h| is_lan_addr(h.value.as_str()))
}

impl HttpServer {
    /// One screen and a fixed token.
    #[cfg(test)]
    pub fn for_hub(port: u16, hub: Arc<Hub>, token: String) -> Result<Self> {
        Self::start(
            port,
            Arc::new(move |body: &str, on_lan| handle_offer(&hub, &token, body, on_lan)),
        )
    }

    pub fn start(port: u16, handler: LanHandler) -> Result<Self> {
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
                    let handler = handler.clone();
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
                                (tiny_http::Method::Get, "/tiles.js") => {
                                    (200, TILES_JS.to_string(), "text/javascript; charset=utf-8")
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
                                        let on_lan = came_from_lan(&req);
                                        let (s, b) = handler(&body, on_lan);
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
            server: Some(server),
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
        let server = self.server.take();
        if let Some(s) = &server {
            s.unblock();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        drop(server); // the last one: closes
        // It wakes its accept thread by connecting to the address it listens on, and Windows refuses
        // to connect to 0.0.0.0: without this the port stays taken until the app quits.
        let _ = std::net::TcpStream::connect_timeout(
            &(std::net::Ipv4Addr::LOCALHOST, self.port).into(),
            Duration::from_millis(200),
        );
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
        let (st, r) = super::handle_offer(&hub, "tok", &body.to_string(), true);
        assert_ne!(st, 0);
        let lan: serde_json::Value = serde_json::from_str(&r).unwrap();
        assert!(lan.get("relay").is_none());
    }

    /// Real HTTP server and a STUN server that always answers with the same public address.
    #[test]
    fn only_viewers_on_our_network_skip_stun() {
        use std::io::{Read, Write};
        let Some(ip) = if_addrs::get_if_addrs()
            .unwrap()
            .into_iter()
            .map(|i| i.ip())
            .find(|i| matches!(i, std::net::IpAddr::V4(v) if v.is_private()))
        else {
            return; // no local network here
        };
        let stun = std::net::UdpSocket::bind((ip, 0)).unwrap();
        crate::stun::set_servers(vec![stun.local_addr().unwrap().to_string()]);
        std::thread::spawn(move || {
            let mut b = [0u8; 64];
            while let Ok((_, from)) = stun.recv_from(&mut b) {
                let mut m = vec![1, 1, 0, 12, 0x21, 0x12, 0xa4, 0x42];
                m.extend_from_slice(&b[8..20]);
                // XOR-MAPPED-ADDRESS 203.0.113.9:4096
                m.extend_from_slice(&[0, 0x20, 0, 8, 0, 1, 0x31, 0x12]);
                m.extend_from_slice(&[203 ^ 0x21, 0x12, 113 ^ 0xa4, 9 ^ 0x42]);
                let _ = stun.send_to(&m, from);
            }
        });
        let hub = crate::rtc::Hub::new(4000, 0, 9, std::sync::Arc::new(|| {}));
        let mut rtc = str0m::RtcConfig::new().build(std::time::Instant::now());
        let mut api = rtc.sdp_api();
        let (kind, dir) = (
            str0m::media::MediaKind::Video,
            str0m::media::Direction::RecvOnly,
        );
        api.add_media(kind, dir, None, None, None);
        let (offer, _pending) = api.apply().unwrap();
        let body = serde_json::json!({ "sdp": offer, "name": "Ana", "t": "tok" }).to_string();
        let srv = super::HttpServer::for_hub(18887, hub.clone(), "tok".into()).unwrap();
        let post = |to: std::net::IpAddr, host: &str| {
            let mut s = std::net::TcpStream::connect((to, srv.port)).unwrap();
            write!(
                s,
                "POST /offer HTTP/1.1\r\nHost: {host}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut r = String::new();
            s.read_to_string(&mut r).unwrap();
            assert!(r.contains("typ host"), "{r}");
            r.contains("203.0.113.9")
        };
        let lan = format!("{ip}:{}", srv.port);
        assert!(!post(ip, &lan), "same network");
        assert!(post(ip, "198.51.100.7:8787"), "forwarded port");
        assert!(post(ip, "tela.example.org"), "proxy");
        let localhost = std::net::Ipv4Addr::LOCALHOST.into();
        assert!(post(localhost, &lan), "end of a tunnel");
        let (_, r) = super::handle_offer_ex(&hub, "tok", &body, true);
        assert!(r.contains("203.0.113.9"), "internet: {r}");
        hub.close_all();
        crate::stun::set_servers(vec![]);
    }

    #[test]
    fn relay_path_refuses_removed_viewers_and_a_full_room() {
        let hub = crate::rtc::Hub::new(4000, 0, 2, std::sync::Arc::new(|| {}));
        hub.test_force_relay(true);
        let ask = |name: &str, cid: &str, mk: u8| {
            let body = serde_json::json!({
                "sdp": {"type":"offer","sdp":"x"}, "name": name, "t": "tok", "cid": cid, "mk": mk,
            });
            let (st, r) = super::handle_offer_ex(&hub, "tok", &body.to_string(), true);
            (st, serde_json::from_str::<serde_json::Value>(&r).unwrap())
        };
        let (_, first) = ask("Ana", "cidana001", 1);
        assert_eq!(first["hb"], 1);
        assert!(first.get("mk").is_none(), "the link key is still the one");
        assert_eq!(ask("Bia", "cidbia001", 1).0, 200);
        let (st, r) = ask("Rui", "cidrui001", 1);
        assert_eq!(st, 409, "full");
        assert!(r["error"].as_str().unwrap().contains("cheia"));
        assert_eq!(ask("Ana", "cidana001", 1).0, 200, "a reconnect is not new");

        let ana = hub.peers().into_iter().find(|p| p.name == "Ana").unwrap();
        hub.kick(ana.id);
        let (st, r) = ask("Ana", "cidana001", 1);
        assert_eq!(st, 409);
        assert!(r["error"].as_str().unwrap().contains("removeu"));
        assert_eq!(ask("Ana 2", "cidana001", 1).0, 409, "new name, same viewer");

        let (st, r) = ask("Bia", "cidbia001", 1);
        assert_eq!(st, 200);
        assert_eq!(
            r["mk"].as_str(),
            hub.rotated_media_key().as_deref(),
            "who stays gets the new key"
        );
        // An app that does not know `mk` could not decrypt: straight to P2P (junk SDP fails there).
        let (_, r) = ask("Bia", "cidbia001", 0);
        assert!(r.get("relay").is_none());
        assert!(r["error"].as_str().unwrap().contains("SDP"));
    }

    #[test]
    fn stopping_frees_the_port() {
        let hub = crate::rtc::Hub::new(4000, 0, 2, std::sync::Arc::new(|| {}));
        let http = super::HttpServer::for_hub(48887, hub, "tok".into()).unwrap();
        let port = http.port;
        drop(http);
        let t = std::time::Instant::now();
        while std::net::TcpListener::bind(("0.0.0.0", port)).is_err() {
            assert!(t.elapsed().as_secs() < 2, "port {port} still taken");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn relay_answer_needs_a_current_session() {
        let hub = crate::rtc::Hub::new(4000, 0, 2, std::sync::Arc::new(|| {}));
        hub.test_force_relay(true);
        let ans = serde_json::json!({
            "t": "tok", "sfu_answer": true, "sessionId": "sess-test",
            "sessionDescription": { "type": "answer", "sdp": "v=0" },
        });
        let (st, _) = super::handle_offer_ex(&hub, "tok", &ans.to_string(), true);
        assert_eq!(st, 409);
    }

    /// Real host and viewers through the real Worker and SFU on this machine:
    /// `node worker/test/support/local-stack.mjs <instscreen-sfu> cargo test relay_end_to_end -- --ignored`
    #[test]
    #[ignore = "needs the local Worker + SFU stack"]
    fn relay_end_to_end() {
        use crate::viewer::{Phase, Watch};
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        let url = std::env::var("INSTSCREEN_TEST_SIGNAL").expect("run through local-stack.mjs");
        let hub = crate::rtc::Hub::new(4000, 0, 2, Arc::new(|| {}));
        let room = crate::session::Room {
            id: crate::session::random_id(10),
            token: crate::session::random_id(22),
            secret: crate::session::random_id(32),
        };
        hub.configure_sfu(
            url.clone(),
            room.id.clone(),
            room.token.clone(),
            &room.secret,
            false,
        );
        let cfg = super::RelayConfig {
            brokers: vec![],
            viewer_url: "https://example.org/".into(),
            signal_url: url.clone(),
        };
        let relay = super::Relay::start(cfg.clone(), &room, {
            let (hub, token) = (hub.clone(), room.token.clone());
            Arc::new(move |body: &str| super::handle_offer_ex(&hub, &token, body, true))
        })
        .unwrap();
        let until = |what: &str, secs: u64, ok: &dyn Fn() -> bool| {
            let t = Instant::now();
            while !ok() {
                assert!(t.elapsed() < Duration::from_secs(secs), "timeout: {what}");
                std::thread::sleep(Duration::from_millis(50));
            }
            eprintln!("[e2e] {what}: {:?}", t.elapsed());
        };
        until("host online", 10, &|| relay.connected.lock().unwrap()[0]);

        // Anyone with only the link: cannot open the relay by themselves.
        let link_auth = crate::relay::sfu_auth_token(&room.id, &room.token);
        assert!(crate::sfu::mint_play(&url, &room.id, &link_auth).is_err());

        let feeding = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let feeder = {
            let (hub, feeding) = (hub.clone(), feeding.clone());
            std::thread::spawn(move || {
                let mut au = vec![
                    0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1e, 0xd9, 0, 0, 0, 1, 0x68, 0xce,
                ];
                au.extend_from_slice(&[0x3c, 0x80, 0, 0, 1, 0x65]);
                au.extend((0..6000u32).map(|i| (i % 250) as u8 + 4));
                let au: Arc<[u8]> = au.into();
                while feeding.load(super::Relaxed) {
                    hub.send_video(au.clone(), crate::rtc::qpc_now_100ns(), true);
                    std::thread::sleep(Duration::from_millis(33));
                }
            })
        };
        let link = cfg.link(&room);
        let watch = |name: &str| {
            crate::viewer::LinkWatch::new(&link, name, vec![], url.clone(), Arc::new(|| {}))
                .and_then(|room| room.open(None, 0.0))
                .unwrap()
        };
        let names = || {
            let mut v: Vec<_> = hub.peers().into_iter().map(|p| p.name).collect();
            v.sort();
            v
        };
        let live = |w: &Watch| w.phase() == Phase::Live;

        let ana = watch("Ana");
        until("Ana live", 20, &|| live(&ana));
        assert!(hub.peers().iter().all(|p| p.delivery == "relay"));
        let bia = watch("Bia");
        until("Bia live", 20, &|| live(&bia));
        let late = watch("Rui");
        until("full room refuses Rui", 20, &|| {
            matches!(late.phase(), Phase::Ended { .. })
        });

        drop(ana);
        // The production relay waits 60 s of silence before it gives up on someone.
        until("Ana left the list", 200, &|| names() == ["Bia"]);
        let rui = watch("Rui");
        until("Rui live", 20, &|| live(&rui));

        hub.test_drop_publisher();
        until("Rui noticed the drop", 15, &|| !live(&rui));
        until("both back after republish", 30, &|| {
            live(&rui) && live(&bia)
        });

        let id = hub.peers().iter().find(|p| p.name == "Bia").unwrap().id;
        hub.kick(id);
        until("Bia is out", 30, &|| {
            matches!(bia.phase(), Phase::Ended { .. })
        });
        until("Rui back with the new key", 30, &|| live(&rui));
        assert!(hub.rotated_media_key().is_some());
        assert_eq!(names(), ["Rui"]);
        assert!(hub.peers().iter().all(|p| p.delivery == "relay"));

        drop(rui);
        feeding.store(false, super::Relaxed);
        feeder.join().unwrap();
        drop(relay);
        hub.close_all();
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
            let (_, r) = super::handle_offer(&hub, "tok", &body.to_string(), true);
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
        let srv = super::HttpServer::for_hub(18787, hub, "tok".into()).expect("bind LAN test port");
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
