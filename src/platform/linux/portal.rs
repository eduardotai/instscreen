//! XDG desktop portal worker: GlobalShortcuts and FileChooser on one `instscreen-portal` thread.
//!
//! The thread runs a plain `async_io::block_on` (no tokio). The App talks to it through channels:
//! requests go in over an `async_channel`, events and file-chooser answers come back over std
//! channels, each followed by a repaint callback. Nothing here blocks the UI thread.
//!
//! ScreenCast sessions are independent of the worker loop: each `start_screencast` call gets its
//! own `instscreen-screencast` thread that owns the `Session<Screencast>` for its whole life, so
//! a picker that stays open for minutes never delays shortcuts, file picks or other sessions, and
//! CLI paths (`bench`, `serve`) can use it without an App or the shortcuts worker.

use ashpd::desktop::file_chooser::SelectedFiles;
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use futures_lite::StreamExt;
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};

/// Shortcut ids; they double as `instscreen ctl` command names (except `ptt`).
const SHORTCUTS: [(&str, &str, Option<&str>); 6] = [
    (
        "toggle-live",
        "Iniciar ou parar transmissão",
        Some("CTRL+SHIFT+L"),
    ),
    (
        "game-share",
        "Compartilhar o jogo em foco",
        Some("CTRL+SHIFT+G"),
    ),
    (
        "replay",
        "Salvar Instant Replay em MP4",
        Some("CTRL+SHIFT+R"),
    ),
    (
        "toggle-mute",
        "Mutar ou ligar o microfone",
        Some("CTRL+SHIFT+M"),
    ),
    (
        "toggle-deafen",
        "Ensurdecer ou ouvir novamente",
        Some("CTRL+SHIFT+D"),
    ),
    ("ptt", "Apertar para falar", None),
];

#[derive(Debug)]
pub enum PortalEvent {
    ShortcutActivated(String),
    /// `(id, trigger description)` of every shortcut the compositor accepted.
    ShortcutsBound(Vec<(String, String)>),
    ShortcutsUnavailable(String),
}

#[allow(dead_code)]
enum Request {
    PickFile {
        title: String,
        reply: Sender<Option<PathBuf>>,
    },
}

pub struct Portal {
    #[allow(dead_code)]
    requests: async_channel::Sender<Request>,
}

impl Portal {
    /// Spawns the worker. `repaint` is called after every event / answer.
    pub fn start(
        events: Sender<PortalEvent>,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> Portal {
        let (requests, rx) = async_channel::unbounded::<Request>();
        let repaint: Arc<dyn Fn() + Send + Sync> = Arc::new(repaint);
        let spawned = std::thread::Builder::new()
            .name("instscreen-portal".into())
            .spawn(move || {
                async_io::block_on(futures_lite::future::zip(
                    shortcuts_task(events, repaint.clone()),
                    request_loop(rx, repaint),
                ));
            });
        if let Err(e) = spawned {
            eprintln!("[portal] não deu para criar a thread: {e}");
        }
        Portal { requests }
    }

    /// Opens the portal file chooser; the receiver yields once with the chosen path (or `None`).
    #[allow(dead_code)]
    pub fn pick_file(&self, title: &str) -> Receiver<Option<PathBuf>> {
        let (reply, rx) = channel();
        let sent = self.requests.try_send(Request::PickFile {
            title: title.to_string(),
            reply: reply.clone(),
        });
        if sent.is_err() {
            let _ = reply.send(None);
        }
        rx
    }
}

async fn request_loop(rx: async_channel::Receiver<Request>, repaint: Arc<dyn Fn() + Send + Sync>) {
    while let Ok(req) = rx.recv().await {
        match req {
            Request::PickFile { title, reply } => {
                let path = pick_file(&title).await;
                let _ = reply.send(path);
                repaint();
            }
        }
    }
}

async fn pick_file(title: &str) -> Option<PathBuf> {
    let req = SelectedFiles::open_file()
        .title(title)
        .modal(true)
        .multiple(false)
        .send()
        .await
        .map_err(|e| eprintln!("[portal] FileChooser: {e}"))
        .ok()?;
    let files = req.response().ok()?;
    files
        .uris()
        .first()
        .and_then(|u| super::fileuri::file_uri_to_path(u.as_str()))
}

enum Edge {
    Down(String),
    Up(String),
}

async fn shortcuts_task(events: Sender<PortalEvent>, repaint: Arc<dyn Fn() + Send + Sync>) {
    let send = |ev: PortalEvent| {
        let _ = events.send(ev);
        repaint();
    };
    if let Err(reason) = shortcuts_session(&send).await {
        send(PortalEvent::ShortcutsUnavailable(reason));
    }
}

async fn shortcuts_session(send: &dyn Fn(PortalEvent)) -> Result<(), String> {
    let err = |what: &str, e: ashpd::Error| format!("{what}: {e}");
    let proxy = GlobalShortcuts::new()
        .await
        .map_err(|e| err("portal GlobalShortcuts indisponível", e))?;
    let session = proxy
        .create_session(Default::default())
        .await
        .map_err(|e| err("create_session", e))?;
    let activated = proxy
        .receive_activated()
        .await
        .map_err(|e| err("receive_activated", e))?
        .map(|a| Edge::Down(a.shortcut_id().to_string()));
    let deactivated = proxy
        .receive_deactivated()
        .await
        .map_err(|e| err("receive_deactivated", e))?
        .map(|d| Edge::Up(d.shortcut_id().to_string()));
    let shortcuts: Vec<NewShortcut> = SHORTCUTS
        .iter()
        .map(|(id, desc, trigger)| NewShortcut::new(*id, *desc).preferred_trigger(*trigger))
        .collect();
    let bound = proxy
        .bind_shortcuts(&session, &shortcuts, None, Default::default())
        .await
        .map_err(|e| err("bind_shortcuts", e))?
        .response()
        .map_err(|e| err("bind_shortcuts", e))?;
    send(PortalEvent::ShortcutsBound(
        bound
            .shortcuts()
            .iter()
            .map(|s| (s.id().to_string(), s.trigger_description().to_string()))
            .collect(),
    ));
    let mut stream = Box::pin(futures_lite::stream::or(activated, deactivated));
    while let Some(edge) = stream.next().await {
        match edge {
            Edge::Down(id) if id == "ptt" => {}
            Edge::Up(id) if id == "ptt" => {}
            Edge::Down(id) => send(PortalEvent::ShortcutActivated(id)),
            // Only `ptt` cares about releases, and it is handled above.
            Edge::Up(_) => {}
        }
    }
    let _ = session.close().await;
    Err("o portal encerrou a sessão de atalhos".into())
}

// ---------------------------------------------------------------------------------------------
// ScreenCast
// ---------------------------------------------------------------------------------------------

/// What the portal picker offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortalKind {
    Monitor,
    Window,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreencastRequest {
    pub kind: PortalKind,
    /// Cursor drawn into the stream (portal `Embedded`) or hidden. Fixed for the session.
    pub cursor: bool,
    /// Token of an earlier pick: when the portal still honours it, no picker is shown.
    pub restore_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreencastError {
    /// The user dismissed the picker: a clean cancel, not an error to show.
    Cancelled,
    /// No portal / no ScreenCast backend on this session.
    Unavailable(String),
    Failed(String),
}

impl std::fmt::Display for ScreencastError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Seleção de tela cancelada."),
            Self::Unavailable(m) | Self::Failed(m) => f.write_str(m),
        }
    }
}

/// One granted screen / window stream. Dropping it closes the portal session (the compositor
/// stops its "sharing" indicator); drop it only after the PipeWire consumer reached `Null`.
pub struct PortalStream {
    pub session_id: u64,
    /// PipeWire remote for this session. `pipewiresrc` duplicates it (`fcntl(F_DUPFD_CLOEXEC)`,
    /// libgstpipewire imports `fcntl64`), so we keep ours open until the pipeline is down.
    pub fd: OwnedFd,
    pub node_id: u32,
    pub size: Option<(u32, u32)>,
    pub position: Option<(i32, i32)>,
    pub kind: Option<PortalKind>,
    /// Rotated token for the next start; `None` when the portal does not persist.
    pub restore_token: Option<String>,
    /// Set when the portal closed the session (the user stopped sharing from the compositor).
    pub closed: Arc<AtomicBool>,
}

impl Drop for PortalStream {
    fn drop(&mut self) {
        close_screencast(self.session_id);
    }
}

type SessionMap = Mutex<HashMap<u64, async_channel::Sender<()>>>;

fn sessions() -> &'static SessionMap {
    static SESSIONS: OnceLock<SessionMap> = OnceLock::new();
    SESSIONS.get_or_init(Default::default)
}

/// Asks the session thread to close its portal session. Idempotent; never blocks.
pub fn close_screencast(session_id: u64) {
    let tx = sessions()
        .lock()
        .ok()
        .and_then(|mut m| m.remove(&session_id));
    if let Some(tx) = tx {
        let _ = tx.try_send(());
    }
}

/// Maps a portal error to our three outcomes (pure, so it is unit-tested).
pub(crate) fn classify_error(e: &ashpd::Error) -> ScreencastError {
    use ashpd::desktop::ResponseError;
    match e {
        ashpd::Error::Response(ResponseError::Cancelled) => ScreencastError::Cancelled,
        ashpd::Error::PortalNotFound(_) => ScreencastError::Unavailable(
            "O portal de captura de tela não está instalado (xdg-desktop-portal-hyprland).".into(),
        ),
        ashpd::Error::Zbus(z) => {
            let text = z.to_string();
            if text.contains("ServiceUnknown") || text.contains("NameHasNoOwner") {
                ScreencastError::Unavailable(
                    "O portal de captura de tela não está em execução.".into(),
                )
            } else {
                ScreencastError::Failed(format!("Portal de captura: {text}"))
            }
        }
        other => ScreencastError::Failed(format!("Portal de captura: {other}")),
    }
}

/// Starts a ScreenCast session and returns immediately; the receiver yields exactly once, when
/// the user picked something (or the restore token made the picker unnecessary), cancelled, or
/// the portal failed. `repaint` runs after the answer is queued.
pub fn start_screencast(
    req: ScreencastRequest,
    repaint: impl Fn() + Send + 'static,
) -> Receiver<Result<PortalStream, ScreencastError>> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let (reply, rx) = channel();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (close_tx, close_rx) = async_channel::unbounded::<()>();
    if let Ok(mut m) = sessions().lock() {
        m.insert(id, close_tx);
    }
    let thread_reply = reply.clone();
    let spawned = std::thread::Builder::new()
        .name("instscreen-screencast".into())
        .spawn(move || {
            async_io::block_on(run_screencast(id, req, close_rx, thread_reply, &repaint));
            if let Ok(mut m) = sessions().lock() {
                m.remove(&id);
            }
        });
    if let Err(e) = spawned {
        if let Ok(mut m) = sessions().lock() {
            m.remove(&id);
        }
        let _ = reply.send(Err(ScreencastError::Failed(format!(
            "não deu para criar a thread do portal: {e}"
        ))));
    }
    rx
}

async fn run_screencast(
    id: u64,
    req: ScreencastRequest,
    close_rx: async_channel::Receiver<()>,
    reply: Sender<Result<PortalStream, ScreencastError>>,
    repaint: &(dyn Fn() + Send),
) {
    let closed = Arc::new(AtomicBool::new(false));
    let (_proxy, session, stream) = match negotiate(id, &req, &closed).await {
        Ok(x) => x,
        Err(e) => {
            let _ = reply.send(Err(classify_error(&e)));
            repaint();
            return;
        }
    };
    let mut signal = match session.receive_closed().await {
        Ok(s) => Box::pin(s),
        Err(e) => {
            let _ = reply.send(Err(classify_error(&e)));
            repaint();
            let _ = session.close().await;
            return;
        }
    };
    // Dropping `stream` (receiver gone) enqueues a close command, which ends the wait below.
    let _ = reply.send(Ok(stream));
    repaint();
    let portal_closed = async {
        signal.next().await;
        true
    };
    let local_close = async {
        let _ = close_rx.recv().await;
        false
    };
    if futures_lite::future::or(portal_closed, local_close).await {
        closed.store(true, Ordering::Relaxed);
        repaint();
    }
    let _ = session.close().await;
}

async fn negotiate(
    id: u64,
    req: &ScreencastRequest,
    closed: &Arc<AtomicBool>,
) -> Result<
    (
        ashpd::desktop::screencast::Screencast,
        ashpd::desktop::Session<ashpd::desktop::screencast::Screencast>,
        PortalStream,
    ),
    ashpd::Error,
> {
    use ashpd::desktop::screencast::{
        CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
        StartCastOptions,
    };
    use ashpd::desktop::{CreateSessionOptions, PersistMode};
    use ashpd::enumflags2::BitFlags;
    let proxy = Screencast::new().await?;
    let session = proxy
        .create_session(CreateSessionOptions::default())
        .await?;
    let wanted: BitFlags<SourceType> = match req.kind {
        PortalKind::Monitor => SourceType::Monitor.into(),
        PortalKind::Window => SourceType::Window.into(),
    };
    let picked = async {
        proxy
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(if req.cursor {
                        CursorMode::Embedded
                    } else {
                        CursorMode::Hidden
                    })
                    .set_sources(wanted)
                    .set_multiple(false)
                    .set_persist_mode(PersistMode::ExplicitlyRevoked)
                    .set_restore_token(req.restore_token.as_deref()),
            )
            .await?
            .response()?;
        let streams = proxy
            .start(&session, None, StartCastOptions::default())
            .await?
            .response()?;
        let first = streams.streams().first().ok_or(ashpd::Error::ParseError(
            "o portal não devolveu nenhum fluxo",
        ))?;
        let fd = proxy
            .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
            .await?;
        let positive = |(w, h): (i32, i32)| (w > 0 && h > 0).then_some((w as u32, h as u32));
        Ok::<_, ashpd::Error>(PortalStream {
            session_id: id,
            fd,
            node_id: first.pipe_wire_node_id(),
            size: first.size().and_then(positive),
            position: first.position(),
            kind: first.source_type().map(|t| {
                if t == SourceType::Window {
                    PortalKind::Window
                } else {
                    PortalKind::Monitor
                }
            }),
            restore_token: streams.restore_token().map(str::to_string),
            closed: closed.clone(),
        })
    }
    .await;
    match picked {
        Ok(stream) => Ok((proxy, session, stream)),
        Err(e) => {
            let _ = session.close().await;
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ashpd::desktop::ResponseError;

    #[test]
    fn cancel_is_a_clean_cancel() {
        let e = ashpd::Error::Response(ResponseError::Cancelled);
        assert_eq!(classify_error(&e), ScreencastError::Cancelled);
    }

    #[test]
    fn other_errors_are_failures() {
        for e in [
            ashpd::Error::Response(ResponseError::Other),
            ashpd::Error::NoResponse,
            ashpd::Error::ParseError("x"),
        ] {
            assert!(
                matches!(classify_error(&e), ScreencastError::Failed(_)),
                "{e}"
            );
        }
        let missing = ashpd::Error::Zbus(zbus::Error::Failure(
            "org.freedesktop.DBus.Error.ServiceUnknown: nope".into(),
        ));
        assert!(matches!(
            classify_error(&missing),
            ScreencastError::Unavailable(_)
        ));
    }

    #[test]
    fn closing_an_unknown_session_is_a_noop() {
        close_screencast(u64::MAX);
        close_screencast(u64::MAX);
    }
}
