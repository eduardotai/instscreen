//! Linux integration glue: control socket (`instscreen ctl`), XDG portal shortcuts and the
//! non-blocking portal file chooser. Everything arrives on channels polled once per frame; the
//! worker threads call `request_repaint` so a hidden/idle window still wakes up.

use super::{App, Cmd};
use crate::capture::{self, Source};
use crate::config::AudioChoice;
use crate::ctl::{self, CtlCommand, SharedStatus, StatusSnapshot};
use crate::portal::{Portal, PortalEvent, PortalStream, ScreencastError};
use eframe::egui;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Control server bound before the window exists, so a second launch finds it immediately.
pub(super) struct EarlyCtl {
    rx: Receiver<CtlCommand>,
    server: Option<ctl::Server>,
    status: SharedStatus,
    ctx_slot: Arc<Mutex<Option<egui::Context>>>,
}

impl EarlyCtl {
    pub(super) fn bind() -> Self {
        let (tx, rx) = channel();
        let status = SharedStatus::default();
        let ctx_slot: Arc<Mutex<Option<egui::Context>>> = Arc::default();
        let slot = ctx_slot.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(c) = slot.lock().ok().and_then(|g| g.clone()) {
                c.request_repaint();
            }
        });
        let server = match ctl::Server::start(ctl::default_socket_path(), tx, wake, status.clone())
        {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("[ctl] socket de controle indisponível: {e}");
                None
            }
        };
        Self {
            rx,
            server,
            status,
            ctx_slot,
        }
    }
}

pub(super) struct LinuxIpc {
    ctl_rx: Receiver<CtlCommand>,
    _ctl: Option<ctl::Server>,
    status: SharedStatus,
    status_at: Instant,
    _portal: Portal,
    portal_rx: Receiver<PortalEvent>,
    /// Triggers the compositor assigned to our portal shortcuts, `(id, description)`.
    pub(super) triggers: Vec<(String, String)>,
    /// Why the portal shortcuts are unavailable, when they are.
    pub(super) unavailable: Option<String>,
}

impl LinuxIpc {
    pub(super) fn new(ctx: &egui::Context, early: EarlyCtl) -> Self {
        if let Ok(mut g) = early.ctx_slot.lock() {
            *g = Some(ctx.clone());
        }
        let (tx, portal_rx) = channel();
        let c = ctx.clone();
        let portal = Portal::start(tx, move || c.request_repaint());
        Self {
            ctl_rx: early.rx,
            _ctl: early.server,
            status: early.status,
            status_at: Instant::now() - Duration::from_secs(1),
            _portal: portal,
            portal_rx,
            triggers: vec![],
            unavailable: None,
        }
    }
}

fn cmd_for(c: CtlCommand) -> Option<Cmd> {
    Some(match c {
        CtlCommand::ToggleLive => Cmd::Toggle,
        CtlCommand::GameShare => Cmd::SmartShare,
        CtlCommand::Replay => Cmd::SaveReplay,
        CtlCommand::Show => Cmd::Show,
        CtlCommand::Quit => Cmd::Quit,
        CtlCommand::Watch(link) => Cmd::Watch(link),
        // Voice-room commands (mute / deafen / PTT) were removed with Servidor.
        CtlCommand::ToggleMute
        | CtlCommand::ToggleDeafen
        | CtlCommand::PttDown
        | CtlCommand::PttUp
        | CtlCommand::Status => return None,
    })
}

/// Index into `App::hotkey_status` for a portal shortcut id: [live, game, mute, deafen, replay].
fn hotkey_slot(id: &str) -> Option<usize> {
    Some(match id {
        "toggle-live" => 0,
        "game-share" => 1,
        "toggle-mute" => 2,
        "toggle-deafen" => 3,
        "replay" => 4,
        _ => return None,
    })
}

impl App {
    pub(super) fn attach_linux(&mut self, ctx: &egui::Context, early: EarlyCtl) {
        self.linux = Some(LinuxIpc::new(ctx, early));
    }

    /// Drains ctl/portal channels, finishes file picks and refreshes the `status` snapshot.
    pub(super) fn poll_linux(&mut self, ctx: &egui::Context) {
        let mut cmds: Vec<Cmd> = vec![];
        if let Some(l) = &mut self.linux {
            while let Ok(c) = l.ctl_rx.try_recv() {
                cmds.extend(cmd_for(c));
            }
            while let Ok(ev) = l.portal_rx.try_recv() {
                match ev {
                    PortalEvent::ShortcutActivated(id) => {
                        if let Ok(c) = ctl::parse_command(&id) {
                            cmds.extend(cmd_for(c));
                        }
                    }
                    PortalEvent::ShortcutsBound(list) => {
                        let mut st = [false; 5];
                        for (id, _) in &list {
                            if let Some(i) = hotkey_slot(id) {
                                st[i] = true;
                            }
                        }
                        self.hotkey_status = st;
                        self.hotkey_ok = st[0];
                        l.unavailable = None;
                        l.triggers = list;
                    }
                    PortalEvent::ShortcutsUnavailable(why) => {
                        self.hotkey_status = [false; 5];
                        self.hotkey_ok = false;
                        l.unavailable = Some(why);
                    }
                }
            }
            if l.status_at.elapsed() >= Duration::from_millis(500) {
                l.status_at = Instant::now();
                let snap = StatusSnapshot {
                    live: !self.sessions.is_empty(),
                    viewers: self.sessions.iter().map(|s| s.hub.peers().len()).sum(),
                    muted: false,
                    deafened: false,
                };
                if let Ok(mut g) = l.status.lock() {
                    *g = snap;
                }
            }
        }
        for c in cmds {
            self.handle_cmd(ctx, c);
        }
        self.poll_pending_share(ctx);
    }

    /// Opens `link` from `instscreen ctl watch <link>` (or a second launch with a link).
    pub(super) fn open_link_from_ctl(&mut self, ctx: &egui::Context, link: String) {
        if super::is_server_link(&link) {
            self.refuse_server_link();
        } else {
            self.tab = super::Tab::Watch;
            self.watch_link = link;
            if !self.cfg.viewer_name.trim().is_empty() {
                self.start_watch(ctx);
            }
        }
        self.set_window_visible(ctx, true);
    }
}

/// What to do once a deferred share has actually started (or failed).
pub(super) enum PostStart {
    /// Copy the new share's link, with an optional toast.
    CopyLink { toast: Option<String> },
    /// Answer the browser companion's start request.
    Companion {
        before: usize,
        reply: SyncSender<Result<crate::companion::SessionInfo, String>>,
    },
}

/// A share waiting for the portal picker. The UI never blocks on it: `poll_pending_share` checks
/// the receiver once per frame.
pub(super) struct PendingShare {
    rx: Receiver<Result<PortalStream, ScreencastError>>,
    source: Source,
    /// True until the call that created it registered its post-start action.
    fresh: bool,
    /// Preset / audio / cursor as the caller had set them (the companion and Smart Game Share
    /// override them temporarily around `start_with_source`).
    preset: usize,
    audio: AudioChoice,
    cursor: bool,
    posts: Vec<PostStart>,
}

impl App {
    /// Linux half of `start_with_source`: asks the portal for the screen / window and returns
    /// `true` when the start was taken over (request issued, or one is already pending and this
    /// call is ignored). `false`: nothing to ask the portal for, start synchronously.
    pub(super) fn begin_portal_share(&mut self, source: &Source) -> bool {
        if self.pending_share.is_some() {
            return true;
        }
        let Some(req) = capture::screencast_request(&self.cfg, source, self.cfg.cursor) else {
            return false;
        };
        capture::clear_portal_stream();
        let ctx = self.repaint_ctx.clone();
        let rx = crate::portal::start_screencast(req, move || ctx.request_repaint());
        self.error = None;
        self.pending_share = Some(PendingShare {
            rx,
            source: source.clone(),
            fresh: true,
            preset: self.cfg.preset,
            audio: self.cfg.audio.clone(),
            cursor: self.cfg.cursor,
            posts: vec![],
        });
        true
    }

    /// Registers what to do when the pending share finishes. `None`: consumed (the caller must
    /// not act now). `Some(post)`: nothing is pending, the start was synchronous, act now. A
    /// duplicate request (button mashing) is dropped; a duplicate companion request is refused.
    pub(super) fn defer_post(&mut self, post: PostStart) -> Option<PostStart> {
        let Some(p) = &mut self.pending_share else {
            return Some(post);
        };
        if p.fresh {
            p.fresh = false;
            p.posts.push(post);
        } else if let PostStart::Companion { reply, .. } = post {
            let _ = reply.send(Err(
                "Já existe um pedido de transmissão em andamento.".into()
            ));
        }
        None
    }

    /// Per frame: completes the pending share when the portal answered.
    pub(super) fn poll_pending_share(&mut self, ctx: &egui::Context) {
        let answer = match &self.pending_share {
            None => return,
            Some(p) => match p.rx.try_recv() {
                Ok(a) => a,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err(ScreencastError::Failed(
                    "o portal de captura não respondeu".into(),
                )),
            },
        };
        let Some(p) = self.pending_share.take() else {
            return;
        };
        let stream = match answer {
            Ok(s) => s,
            Err(e) => {
                let msg = match e {
                    // The user dismissed the picker: back to idle, nothing to report.
                    ScreencastError::Cancelled => "Seleção de tela cancelada.".to_string(),
                    other => {
                        self.error = Some(other.to_string());
                        self.set_window_visible(ctx, true);
                        other.to_string()
                    }
                };
                for post in p.posts {
                    if let PostStart::Companion { reply, .. } = post {
                        let _ = reply.send(Err(msg.clone()));
                    }
                }
                return;
            }
        };
        capture::absorb_stream(&mut self.cfg, &p.source, &stream);
        capture::stash_portal_stream(stream);
        let current = (
            self.cfg.preset,
            std::mem::replace(&mut self.cfg.audio, p.audio),
            self.cfg.cursor,
        );
        self.cfg.preset = p.preset;
        self.cfg.cursor = p.cursor;
        let before = self.sessions.len();
        self.start_source_now(p.source);
        // A start that failed before reaching the pipeline must not leave a stale stream behind.
        capture::clear_portal_stream();
        self.cfg.preset = current.0;
        self.cfg.audio = current.1;
        self.cfg.cursor = current.2;
        let started = self.sessions.len() > before;
        for post in p.posts {
            match post {
                PostStart::CopyLink { toast } if started => {
                    if let Some(link) = self
                        .sessions
                        .get(self.cur)
                        .and_then(|s| s.internet_link.clone())
                    {
                        ctx.copy_text(link.clone());
                        self.copied = Some((link, Instant::now()));
                        if let Some(t) = toast {
                            self.toasts.push((t, Instant::now()));
                        }
                    }
                }
                PostStart::CopyLink { .. } => {}
                PostStart::Companion { before, reply } => {
                    self.companion_start_reply(before, reply);
                }
            }
        }
        if self.error.is_some() {
            self.set_window_visible(ctx, true);
        }
    }
}
