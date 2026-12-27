//! Local companion HTTP bridge (`127.0.0.1:17879`) so `web/transmitir.html` can
//! hand off screen & camera broadcasting to the native zero-copy
//! GPU pipeline (`WGC -> D3D11 NV12 -> Media Foundation HW H.264`) without using browser codecs.
//!
//! Security model:
//! - Binds strictly to loopback (`127.0.0.1`).
//! - Restricts CORS `Origin` to the configured `viewer_url` origin and localhost/127.0.0.1.
//! - Requires explicit in-app user approval (`POST /api/pair`) to mint an ephemeral session token
//!   before listing capture sources or starting/stopping any stream (PRD N5).

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

pub const PORT: u16 = 17879;
const MAX_WORKERS: usize = 16;

#[derive(Clone, Debug, Deserialize)]
pub struct StartRequest {
    /// "monitor" | "window" | "webcam"
    pub kind: String,
    #[serde(default)]
    pub monitor: Option<usize>,
    #[serde(default)]
    pub hwnd: Option<crate::capture::WindowId>,
    #[serde(default)]
    pub webcam: Option<String>,
    #[serde(default)]
    pub preset: Option<usize>,
    /// "auto" | "system" | "off" | "app"
    #[serde(default)]
    pub audio: Option<String>,
    #[serde(default)]
    pub audio_app: Option<String>,
    #[serde(default)]
    pub cursor: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct StopRequest {
    /// Which screen (`SessionInfo::id`).
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub index: Option<usize>,
    #[serde(default)]
    pub link: Option<String>,
    #[serde(default)]
    pub all: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct SessionInfo {
    pub index: usize,
    /// Names this screen while it is on air. Several screens share one `internet_link`.
    pub id: String,
    pub label: String,
    pub kind: String,
    pub internet_link: Option<String>,
    pub lan_links: Vec<String>,
    pub viewers: usize,
    pub out_size: (u32, u32),
    pub encoder: String,
    pub fps: f32,
    pub kbps: u32,
}

/// Requests dispatched from the loopback HTTP thread to the UI/app thread.
pub enum Request {
    Pair {
        origin: String,
        reply: SyncSender<Result<String, String>>,
    },
    Sources {
        reply: SyncSender<Value>,
    },
    Sessions {
        reply: SyncSender<Vec<SessionInfo>>,
    },
    Start {
        req: StartRequest,
        reply: SyncSender<Result<SessionInfo, String>>,
    },
    Stop {
        req: StopRequest,
        reply: SyncSender<Result<(), String>>,
    },
}

pub struct CompanionServer {
    server: Arc<tiny_http::Server>,
    thread: Option<JoinHandle<()>>,
}

struct WorkerGuard(Arc<AtomicUsize>);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

/// Extracts `scheme://host[:port]` from a URL string.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host_port = rest.split(['/', '?', '#']).next()?;
    if host_port.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{}", host_port.to_ascii_lowercase()))
}

/// Checks whether a browser `Origin` header is allowed to talk to the local companion.
pub fn origin_allowed(origin: &str, trusted_viewer_origin: Option<&str>) -> bool {
    let Some(norm) = origin_of(origin) else {
        return false;
    };
    if let Some(trusted) = trusted_viewer_origin
        && norm == trusted
    {
        return true;
    }
    let Some((_, rest)) = norm.split_once("://") else {
        return false;
    };
    let host = rest.split(':').next().unwrap_or("");
    matches!(host, "localhost" | "127.0.0.1")
}

impl CompanionServer {
    pub fn start(
        viewer_url: &str,
        dispatch: impl Fn(Request) + Send + Sync + 'static,
    ) -> Result<Self> {
        let server = Arc::new(
            tiny_http::Server::http(("127.0.0.1", PORT))
                .map_err(|e| anyhow::anyhow!("companion 127.0.0.1:{PORT}: {e}"))?,
        );
        let trusted_origin = origin_of(viewer_url);
        let tokens: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let dispatch: Arc<dyn Fn(Request) + Send + Sync> = Arc::new(dispatch);
        let active = Arc::new(AtomicUsize::new(0));
        let srv = server.clone();

        let thread = std::thread::Builder::new()
            .name("instscreen-companion".into())
            .spawn(move || {
                crate::prio::below_normal("Control");
                for req in srv.incoming_requests() {
                    if active.fetch_add(1, Relaxed) >= MAX_WORKERS {
                        active.fetch_sub(1, Relaxed);
                        let _ = req.respond(
                            tiny_http::Response::from_string(r#"{"error":"ocupado"}"#)
                                .with_status_code(503),
                        );
                        continue;
                    }
                    let guard = WorkerGuard(active.clone());
                    let trusted = trusted_origin.clone();
                    let tokens = tokens.clone();
                    let dispatch = dispatch.clone();
                    let _ = std::thread::Builder::new()
                        .name("instscreen-companion-req".into())
                        .spawn(move || {
                            let _guard = guard;
                            handle_http(req, trusted.as_deref(), &tokens, &dispatch);
                        });
                }
            })?;

        Ok(Self {
            server,
            thread: Some(thread),
        })
    }
}

impl Drop for CompanionServer {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn header_val(req: &tiny_http::Request, name: &str) -> Option<String> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().to_string())
}

fn send_json(req: tiny_http::Request, status: u16, body: String, allow_origin: Option<&str>) {
    let mut resp = tiny_http::Response::from_string(body)
        .with_status_code(status)
        .with_header(
            tiny_http::Header::from_bytes("Content-Type", "application/json; charset=utf-8")
                .unwrap(),
        )
        .with_header(tiny_http::Header::from_bytes("Cache-Control", "no-store").unwrap())
        .with_header(tiny_http::Header::from_bytes("Vary", "Origin").unwrap());
    if let Some(o) = allow_origin {
        if let Ok(h) = tiny_http::Header::from_bytes("Access-Control-Allow-Origin", o) {
            resp = resp.with_header(h);
        }
        resp = resp
            .with_header(
                tiny_http::Header::from_bytes("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
                    .unwrap(),
            )
            .with_header(
                tiny_http::Header::from_bytes(
                    "Access-Control-Allow-Headers",
                    "Content-Type, X-InstScreen-Token",
                )
                .unwrap(),
            )
            .with_header(
                tiny_http::Header::from_bytes("Access-Control-Allow-Private-Network", "true")
                    .unwrap(),
            );
    }
    let _ = req.respond(resp);
}

fn read_body(req: &mut tiny_http::Request) -> Result<String, ()> {
    let mut s = String::new();
    req.as_reader()
        .take(64 * 1024)
        .read_to_string(&mut s)
        .map_err(|_| ())?;
    Ok(s)
}

fn handle_http(
    mut req: tiny_http::Request,
    trusted_origin: Option<&str>,
    tokens: &Arc<Mutex<HashSet<String>>>,
    dispatch: &Arc<dyn Fn(Request) + Send + Sync>,
) {
    let origin = header_val(&req, "Origin");
    let allowed_origin = origin
        .as_deref()
        .filter(|o| origin_allowed(o, trusted_origin))
        .map(str::to_string);

    if *req.method() == tiny_http::Method::Options {
        if let Some(o) = allowed_origin.as_deref() {
            send_json(req, 204, String::new(), Some(o));
        } else {
            send_json(req, 403, r#"{"error":"origem não permitida"}"#.into(), None);
        }
        return;
    }

    // Require an allowed Origin for cross-origin browser requests.
    if origin.is_some() && allowed_origin.is_none() {
        send_json(req, 403, r#"{"error":"origem não permitida"}"#.into(), None);
        return;
    }

    let path = req.url().split('?').next().unwrap_or("/").to_string();
    let token = header_val(&req, "X-InstScreen-Token");
    let authed = token
        .as_deref()
        .is_some_and(|t| tokens.lock().unwrap().contains(t));

    match (req.method(), path.as_str()) {
        (tiny_http::Method::Get, "/api/ping") => {
            let body = json!({
                "ok": true,
                "app": "instScreen",
                "version": env!("CARGO_PKG_VERSION"),
                "paired": authed,
            })
            .to_string();
            send_json(req, 200, body, allowed_origin.as_deref());
        }
        (tiny_http::Method::Post, "/api/pair") => {
            let Some(orig) = allowed_origin.clone() else {
                send_json(
                    req,
                    403,
                    r#"{"error":"origem do navegador obrigatória para parear"}"#.into(),
                    None,
                );
                return;
            };
            let (tx, rx) = sync_channel(1);
            dispatch(Request::Pair {
                origin: orig.clone(),
                reply: tx,
            });
            match rx.recv_timeout(Duration::from_secs(45)) {
                Ok(Ok(tok)) => {
                    tokens.lock().unwrap().insert(tok.clone());
                    send_json(
                        req,
                        200,
                        json!({ "ok": true, "token": tok }).to_string(),
                        Some(&orig),
                    );
                }
                Ok(Err(msg)) => {
                    send_json(req, 403, json!({ "error": msg }).to_string(), Some(&orig));
                }
                Err(_) => {
                    send_json(
                        req,
                        408,
                        json!({ "error": "Tempo esgotado aguardando confirmação no instScreen." })
                            .to_string(),
                        Some(&orig),
                    );
                }
            }
        }
        (tiny_http::Method::Get, "/api/sources") => {
            if !authed {
                send_json(
                    req,
                    401,
                    r#"{"error":"não autorizado"}"#.into(),
                    allowed_origin.as_deref(),
                );
                return;
            }
            let (tx, rx) = sync_channel(1);
            dispatch(Request::Sources { reply: tx });
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(v) => send_json(req, 200, v.to_string(), allowed_origin.as_deref()),
                Err(_) => send_json(
                    req,
                    504,
                    r#"{"error":"tempo esgotado"}"#.into(),
                    allowed_origin.as_deref(),
                ),
            }
        }
        (tiny_http::Method::Get, "/api/sessions") => {
            if !authed {
                send_json(
                    req,
                    401,
                    r#"{"error":"não autorizado"}"#.into(),
                    allowed_origin.as_deref(),
                );
                return;
            }
            let (tx, rx) = sync_channel(1);
            dispatch(Request::Sessions { reply: tx });
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(list) => send_json(
                    req,
                    200,
                    json!({ "ok": true, "sessions": list }).to_string(),
                    allowed_origin.as_deref(),
                ),
                Err(_) => send_json(
                    req,
                    504,
                    r#"{"error":"tempo esgotado"}"#.into(),
                    allowed_origin.as_deref(),
                ),
            }
        }
        (tiny_http::Method::Post, "/api/start") => {
            if !authed {
                send_json(
                    req,
                    401,
                    r#"{"error":"não autorizado"}"#.into(),
                    allowed_origin.as_deref(),
                );
                return;
            }
            let Ok(raw) = read_body(&mut req) else {
                send_json(
                    req,
                    400,
                    r#"{"error":"corpo inválido"}"#.into(),
                    allowed_origin.as_deref(),
                );
                return;
            };
            let Ok(start_req) = serde_json::from_str::<StartRequest>(&raw) else {
                send_json(
                    req,
                    400,
                    r#"{"error":"pedido inválido"}"#.into(),
                    allowed_origin.as_deref(),
                );
                return;
            };
            let (tx, rx) = sync_channel(1);
            dispatch(Request::Start {
                req: start_req,
                reply: tx,
            });
            match rx.recv_timeout(Duration::from_secs(20)) {
                Ok(Ok(info)) => send_json(
                    req,
                    200,
                    json!({ "ok": true, "session": info }).to_string(),
                    allowed_origin.as_deref(),
                ),
                Ok(Err(msg)) => send_json(
                    req,
                    400,
                    json!({ "error": msg }).to_string(),
                    allowed_origin.as_deref(),
                ),
                Err(_) => send_json(
                    req,
                    504,
                    r#"{"error":"tempo esgotado ao iniciar transmissão"}"#.into(),
                    allowed_origin.as_deref(),
                ),
            }
        }
        (tiny_http::Method::Post, "/api/stop") => {
            if !authed {
                send_json(
                    req,
                    401,
                    r#"{"error":"não autorizado"}"#.into(),
                    allowed_origin.as_deref(),
                );
                return;
            }
            let raw = read_body(&mut req).unwrap_or_else(|_| "{}".into());
            let stop_req = serde_json::from_str::<StopRequest>(&raw).unwrap_or(StopRequest {
                id: None,
                index: None,
                link: None,
                all: false,
            });
            let (tx, rx) = sync_channel(1);
            dispatch(Request::Stop {
                req: stop_req,
                reply: tx,
            });
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(Ok(())) => {
                    send_json(req, 200, r#"{"ok":true}"#.into(), allowed_origin.as_deref())
                }
                Ok(Err(msg)) => send_json(
                    req,
                    400,
                    json!({ "error": msg }).to_string(),
                    allowed_origin.as_deref(),
                ),
                Err(_) => send_json(
                    req,
                    504,
                    r#"{"error":"tempo esgotado"}"#.into(),
                    allowed_origin.as_deref(),
                ),
            }
        }
        _ => send_json(
            req,
            404,
            r#"{"error":"não encontrado"}"#.into(),
            allowed_origin.as_deref(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{origin_allowed, origin_of};

    #[test]
    fn origin_parsing_and_allowlist() {
        assert_eq!(
            origin_of("https://eduardotai.github.io/instscreen/"),
            Some("https://eduardotai.github.io".into())
        );
        assert_eq!(
            origin_of("http://localhost:8080/servidor.html"),
            Some("http://localhost:8080".into())
        );
        assert_eq!(origin_of("javascript:alert(1)"), None);

        let trusted = origin_of("https://eduardotai.github.io/instscreen/");
        assert!(origin_allowed(
            "https://eduardotai.github.io",
            trusted.as_deref()
        ));
        assert!(origin_allowed("http://127.0.0.1:8787", trusted.as_deref()));
        assert!(origin_allowed("http://localhost:3000", trusted.as_deref()));
        assert!(!origin_allowed(
            "https://evil.example.com",
            trusted.as_deref()
        ));
        assert!(!origin_allowed(
            "https://eduardotai.github.io.evil.com",
            trusted.as_deref()
        ));
    }
}
