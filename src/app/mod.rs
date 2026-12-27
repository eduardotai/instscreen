//! Desktop UI (egui) + tray icon + global hotkeys.
//!
//! App A · Foco: one Compartilhar screen (idle / source / live / privacy / settings overlays)
//! with Assistir as a secondary action. Closing the window hides it to the tray (D10, D11).

mod companion;
#[cfg(target_os = "linux")]
mod linux_ipc;
#[cfg(target_os = "linux")]
mod omarchy;
mod settings;
mod share;
mod starting;
mod theme;
#[cfg(test)]
mod ui_tests;
mod watch;
pub(crate) mod widgets;

use anyhow::Result;
use eframe::egui::{self, Color32, Margin, RichText, Stroke, vec2};
#[cfg(windows)]
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
#[cfg(windows)]
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::audio::{self, AudioMode};
use crate::capture::{self, Source};
use crate::config::{AppConfig, AudioChoice, SourceChoice};
use crate::gpu::Gpu;
use crate::media::apps::{self as audio_apps, AudioApp};
use crate::pipeline::Preset;
use crate::relay::RelayConfig;
use crate::session::{Session, SessionConfig};
use crate::video::VideoView;
use crate::viewer::{Phase, Watch};

use starting::{Pending, PostStart, Starting};
pub use theme::window_icon;
use theme::*;
use watch::WatchLayout;
use widgets::*;

pub const TITLE: &str = "instScreen";

enum Cmd {
    Toggle,
    SmartShare,
    SaveReplay,
    Show,
    Quit,
    /// `instscreen ctl watch <link>` / a second launch with a link (Linux single instance).
    #[cfg(target_os = "linux")]
    Watch(String),
    Companion(crate::companion::Request),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tab {
    Share,
    Watch,
}

/// Panels drawn over Compartilhar. Settings is a drawer; source is a sheet; privacy a popover.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Overlay {
    None,
    Source,
    Privacy,
    Settings,
}

/// Inline audio hint after the user picks a window/app as the video source.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum AudioHint {
    #[default]
    None,
    Applied {
        label: String,
    },
    Offer {
        id: String,
        label: String,
    },
    Unavailable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsTab {
    Stream,
    Privacy,
    Shortcuts,
    Network,
    About,
}

/// One sample per second of the live share, for the sparklines.
#[derive(Clone, Copy, Default)]
#[allow(dead_code)]
pub(super) struct Sample {
    pub sent_mbps: f32,
    pub fps: f32,
    pub p99: f32,
    pub target_mbps: f32,
}

pub(super) type DeviceLists = (Vec<(String, String)>, Vec<(String, String)>);

pub(super) struct Stream {
    pub link: String,
    pub watch: Watch,
    pub view: VideoView,
    /// Individual stream volume (0.0..=1.0), multiplied by `cfg.stream_volume`.
    pub volume: f32,
    /// Individual stream mute toggle.
    pub muted: bool,
    /// The user chose the sound of this one: our "no echo" rule leaves it alone.
    pub sound_chosen: bool,
}

pub struct App {
    #[cfg(target_os = "linux")]
    omarchy: omarchy::Follower,
    /// Control socket + portal worker; attached right after construction.
    #[cfg(target_os = "linux")]
    linux: Option<linux_ipc::LinuxIpc>,
    /// A share waiting for the portal screen picker (Linux).
    #[cfg(target_os = "linux")]
    pending_share: Option<linux_ipc::PendingShare>,
    /// Always available (unlike `linux`, attached after `new` returns): wakes the UI when a
    /// share start or the portal screen picker answers.
    repaint_ctx: egui::Context,
    /// A share being opened in the background (Windows): not live yet.
    starting: Starting<(Arc<Gpu>, Session), Pending>,
    pub(super) gpu: Option<Arc<Gpu>>,
    pub(super) cfg: AppConfig,
    /// Our live shares (several screens at once); `cur` is the one Compartilhar shows.
    pub(super) sessions: Vec<Session>,
    /// Exact capture source of each live session (parallel to `sessions`, for "Novo link").
    pub(super) session_sources: Vec<Source>,
    pub(super) cur: usize,
    /// Source picker over a live share, to add one more screen.
    pub(super) adding_share: bool,
    pub(super) error: Option<String>,
    pub(super) monitors: Vec<Source>,
    pub(super) thumbs: Vec<Option<egui::TextureHandle>>,
    pub(super) windows: Vec<Source>,
    pub(super) webcams: Vec<Source>,
    pub(super) apps: Vec<AudioApp>,
    /// Last audio identity auto-applied from the video source (`None` = the user chose audio).
    pub(super) audio_from_source: Option<String>,
    /// Window title we last synced audio against, so we don't re-offer every frame.
    pub(super) audio_synced_window: Option<String>,
    pub(super) audio_hint: AudioHint,
    pub(super) discord: bool,
    cmd_rx: Receiver<Cmd>,
    tray: Option<TrayIcon>,
    tray_live: bool,
    toggle_item: MenuItem,
    #[cfg(windows)]
    _hotkeys: Option<GlobalHotKeyManager>,
    /// Per-hotkey registration status: [L (live), G (game), unused, unused, R (replay)].
    pub(super) hotkey_status: [bool; 5],
    quitting: bool,
    pub(super) measuring: Option<Receiver<Result<f32, String>>>,
    pub(super) copied: Option<(String, Instant)>,
    pub(super) qr_open: bool,
    pub(super) qr_cache: Option<(String, i32, Vec<bool>)>,
    hidden: bool,
    /// Hidden in the tray and not streaming: a helper thread hands our RAM back to Windows (M5.4).
    idle_hidden: Arc<std::sync::atomic::AtomicBool>,
    pub(super) tab: Tab,
    pub(super) overlay: Overlay,
    /// "Novo link" was clicked while friends are watching: ask before cutting them off.
    pub(super) confirm_new_link: bool,
    pub(super) settings_tab: SettingsTab,
    pub(super) hist: VecDeque<Sample>,
    hist_at: Instant,
    /// Every screen being watched; shown simultaneously in Grid mode, or `focus` big in Focus mode.
    pub(super) watches: Vec<Stream>,
    /// One per link being watched (`Stream::link`): each may bring several streams.
    pub(super) links: Vec<(String, crate::viewer::LinkWatch)>,
    pub(super) focus: usize,
    pub(super) watch_layout: WatchLayout,
    /// GL textures of closed streams, reused by the next one (they can't be freed off the GL thread).
    pub(super) spare_views: Vec<VideoView>,
    /// Our own stream, on the live page.
    pub(super) self_view: VideoView,
    /// Modal dialog over the live player to add another screen by link.
    pub(super) adding: bool,
    pub(super) adding_focus: bool,
    pub(super) add_error: Option<String>,
    pub(super) watch_link: String,
    pub(super) fullscreen: bool,
    pub(super) pip: bool,
    pub(super) show_stats: bool,
    pub(super) last_move: Instant,
    /// Background Instant Replay save notification.
    replay_msg: Arc<Mutex<Option<String>>>,
    /// On-screen notifications (text, when shown), newest last.
    pub(super) toasts: Vec<(String, Instant)>,
    /// Outputs, refreshed when entering settings.
    pub(super) devices: Option<DeviceLists>,
    /// Editable drafts for Network settings.
    pub(super) net_brokers_draft: String,
    pub(super) net_stun_draft: String,
    pub(super) net_signal_draft: String,
    pub(super) net_dirty: bool,
    /// A newer release found at startup (button in Configurações), and the install in progress.
    update: Arc<Mutex<Option<crate::update::Release>>>,
    updating: Option<Receiver<Result<(), String>>>,
    update_err: Option<String>,
    /// Local loopback bridge (`127.0.0.1:17879`) for browser pages to use the native GPU encoder.
    _companion: Option<crate::companion::CompanionServer>,
    /// Pending browser pairing consent dialog: (origin, reply channel).
    pub(super) companion_pair:
        Option<(String, std::sync::mpsc::SyncSender<Result<String, String>>)>,
}

/// What `App` gets from the system around it: the tray, the shortcuts and the browser bridge.
struct Shell {
    #[cfg(target_os = "linux")]
    omarchy: omarchy::Follower,
    cmd_rx: Receiver<Cmd>,
    tray: Option<TrayIcon>,
    toggle_item: MenuItem,
    #[cfg(windows)]
    hotkeys: Option<GlobalHotKeyManager>,
    hotkey_status: [bool; 5],
    companion: Option<crate::companion::CompanionServer>,
}

/// Pure index/selection update when stopping share `i` out of `len` shares.
/// Returns `Some((new_cur, clear_hist))` when `i < len`, or `None` if OOB.
pub(crate) fn stop_share_transition(len: usize, cur: usize, i: usize) -> Option<(usize, bool)> {
    if i >= len {
        return None;
    }
    let new_len = len - 1;
    let clear_hist = i == cur || new_len == 0;
    let next_cur = if i < cur {
        cur.saturating_sub(1)
    } else {
        cur.min(new_len.saturating_sub(1))
    };
    Some((next_cur, clear_hist))
}

/// Weighted upload allocation across active shares (proportional to connected viewers).
pub(crate) fn split_upload_shares(total: u32, counts: &[u32]) -> Vec<u32> {
    let n = counts.len().max(1) as u32;
    if total == 0 || counts.len() <= 1 {
        return vec![total; counts.len()];
    }
    let active_total: u64 = counts.iter().map(|&c| c as u64).sum();
    counts
        .iter()
        .map(|&cnt| {
            if active_total == 0 || cnt == 0 {
                total / n
            } else {
                ((total as u64 * cnt as u64) / active_total) as u32
            }
        })
        .collect()
}

pub(crate) fn should_render_player(tab: Tab, watch_count: usize, any_live: bool) -> bool {
    tab == Tab::Watch && (watch_count >= 2 || any_live)
}

pub(crate) fn is_server_link(url: &str) -> bool {
    url.to_ascii_lowercase().contains("servidor.html#")
}

const SERVIDOR_GONE: &str = "O Servidor saiu desta versão. O instScreen agora é só compartilhamento de tela. A v0.10.1 ainda está nas releases.";

fn open_gpu() -> Result<Arc<Gpu>, String> {
    Gpu::new().map(Arc::new).map_err(|e| {
        format!("Não deu para usar a placa de vídeo deste PC. Atualize o driver e tente de novo. ({e:#})")
    })
}

impl App {
    pub fn new(cc: &eframe::CreationContext, watch_link: Option<String>) -> Self {
        fonts(&cc.egui_ctx);
        #[cfg(target_os = "linux")]
        let omarchy = {
            let mut f = omarchy::Follower::new();
            f.preload(AppConfig::load().follow_omarchy_theme);
            f
        };
        style(&cc.egui_ctx);
        let (tx, cmd_rx) = channel::<Cmd>();
        let ctx = cc.egui_ctx.clone();

        let toggle_item = MenuItem::new("Iniciar transmissão", true, None);
        let open_item = MenuItem::new("Abrir instScreen", true, None);
        let quit_item = MenuItem::new("Sair", true, None);
        let menu = Menu::new();
        let _ = menu.append_items(&[
            &open_item,
            &toggle_item,
            &PredefinedMenuItem::separator(),
            &quit_item,
        ]);
        let tray = TrayIconBuilder::new()
            .with_tooltip("instScreen — parado")
            .with_icon(tray_icon(false))
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .ok();
        let ids = (
            open_item.id().clone(),
            toggle_item.id().clone(),
            quit_item.id().clone(),
        );
        let (t1, c1) = (tx.clone(), ctx.clone());
        MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
            let cmd = if e.id == ids.0 {
                Cmd::Show
            } else if e.id == ids.1 {
                Cmd::Toggle
            } else if e.id == ids.2 {
                Cmd::Quit
            } else {
                return;
            };
            let _ = t1.send(cmd);
            c1.request_repaint();
        })));
        let (t2, c2) = (tx.clone(), ctx.clone());
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            }
            | TrayIconEvent::Click {
                button: MouseButton::Left,
                ..
            } = e
            {
                let _ = t2.send(Cmd::Show);
                c2.request_repaint();
            }
        }));

        let (t4, c4) = (tx.clone(), ctx.clone());
        #[cfg(windows)]
        let (manager, hotkey_status) = {
            let (t3, c3) = (tx, ctx);
            let hk_live = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyL);
            let hk_game = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyG);
            let hk_clip = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyR);
            let manager = GlobalHotKeyManager::new().ok();
            let hotkey_status = manager
                .as_ref()
                .map(|m| {
                    [
                        m.register(hk_live).is_ok(),
                        m.register(hk_game).is_ok(),
                        false,
                        false,
                        m.register(hk_clip).is_ok(),
                    ]
                })
                .unwrap_or([false; 5]);
            let ids_hk = (hk_live.id(), hk_game.id(), hk_clip.id());
            GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
                if e.state != HotKeyState::Pressed {
                    return;
                }
                let cmd = if e.id == ids_hk.0 {
                    Cmd::Toggle
                } else if e.id == ids_hk.1 {
                    Cmd::SmartShare
                } else if e.id == ids_hk.2 {
                    Cmd::SaveReplay
                } else {
                    return;
                };
                let _ = t3.send(cmd);
                c3.request_repaint();
            }));
            (manager, hotkey_status)
        };
        #[cfg(not(windows))]
        let hotkey_status = [false; 5];

        let cfg = AppConfig::load();
        let companion = crate::companion::CompanionServer::start(&cfg.viewer_url, move |req| {
            let _ = t4.send(Cmd::Companion(req));
            c4.request_repaint();
        })
        .map_err(|e| eprintln!("[companion] {e:#}"))
        .ok();
        let server_link = watch_link.as_deref().is_some_and(is_server_link);
        let mut app = Self::build(
            &cc.egui_ctx,
            cfg,
            watch_link.as_deref().filter(|_| !server_link),
            Shell {
                #[cfg(target_os = "linux")]
                omarchy,
                cmd_rx,
                tray,
                toggle_item,
                #[cfg(windows)]
                hotkeys: manager,
                hotkey_status,
                companion,
            },
        );
        crate::audio::set_devices("", &app.cfg.out_device);
        crate::stun::set_servers(app.cfg.stun_servers.clone());
        crate::update::cleanup();
        {
            let (slot, ctx) = (app.update.clone(), cc.egui_ctx.clone());
            std::thread::spawn(move || {
                loop {
                    if let Some(r) = crate::update::check() {
                        *slot.lock().unwrap() = Some(r);
                        ctx.request_repaint();
                    }
                    std::thread::sleep(Duration::from_secs(30 * 60));
                }
            });
        }
        let idle = app.idle_hidden.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(2));
                if idle.load(std::sync::atomic::Ordering::Relaxed) {
                    trim_working_set();
                    std::thread::sleep(Duration::from_secs(28));
                }
            }
        });
        app.refresh_sources(&cc.egui_ctx);
        if std::env::var_os("INSTSCREEN_AUTOSTART").is_some() {
            app.start();
        }
        if server_link {
            app.toasts.push((SERVIDOR_GONE.into(), Instant::now()));
        } else if let Some(link) = watch_link
            && !app.cfg.viewer_name.trim().is_empty()
        {
            let _ = link;
            app.start_watch(&cc.egui_ctx);
        }
        app
    }

    /// The app's state, with nothing started yet: the UI tests drive this one too.
    fn build(ctx: &egui::Context, cfg: AppConfig, watch_link: Option<&str>, shell: Shell) -> Self {
        let net_brokers_draft = cfg.brokers.join("\n");
        let net_stun_draft = cfg.stun_servers.join("\n");
        let net_signal_draft = cfg.signal_url.clone();
        Self {
            #[cfg(target_os = "linux")]
            omarchy: shell.omarchy,
            #[cfg(target_os = "linux")]
            linux: None,
            #[cfg(target_os = "linux")]
            pending_share: None,
            repaint_ctx: ctx.clone(),
            starting: Starting::default(),
            gpu: None,
            cfg,
            sessions: vec![],
            session_sources: vec![],
            cur: 0,
            adding_share: false,
            error: None,
            monitors: vec![],
            thumbs: vec![],
            windows: vec![],
            webcams: vec![],
            apps: vec![],
            audio_from_source: None,
            audio_synced_window: None,
            audio_hint: AudioHint::None,
            discord: false,
            cmd_rx: shell.cmd_rx,
            tray: shell.tray,
            tray_live: false,
            toggle_item: shell.toggle_item,
            #[cfg(windows)]
            _hotkeys: shell.hotkeys,
            hotkey_status: shell.hotkey_status,
            quitting: false,
            measuring: None,
            copied: None,
            qr_open: false,
            qr_cache: None,
            hidden: false,
            idle_hidden: Arc::default(),
            tab: if watch_link.is_some() {
                Tab::Watch
            } else {
                Tab::Share
            },
            overlay: Overlay::None,
            confirm_new_link: false,
            settings_tab: SettingsTab::Stream,
            hist: VecDeque::with_capacity(60),
            hist_at: Instant::now(),
            watches: vec![],
            links: vec![],
            focus: 0,
            watch_layout: WatchLayout::Grid,
            spare_views: vec![],
            self_view: VideoView::default(),
            adding: false,
            adding_focus: false,
            add_error: None,
            watch_link: watch_link.unwrap_or_default().into(),
            fullscreen: false,
            pip: false,
            show_stats: false,
            last_move: Instant::now(),
            replay_msg: Arc::default(),
            toasts: vec![],
            devices: None,
            net_brokers_draft,
            net_stun_draft,
            net_signal_draft,
            net_dirty: false,
            update: Arc::default(),
            updating: None,
            update_err: None,
            _companion: shell.companion,
            companion_pair: None,
        }
    }

    pub(super) fn open_settings(&mut self) {
        self.tab = Tab::Share;
        self.overlay = Overlay::Settings;
        if self.devices.is_none() {
            self.refresh_audio_devices();
        }
        if !self.net_dirty {
            self.net_brokers_draft = self.cfg.brokers.join("\n");
            self.net_stun_draft = self.cfg.stun_servers.join("\n");
            self.net_signal_draft = self.cfg.signal_url.clone();
        }
    }

    pub(super) fn refresh_audio_devices(&mut self) {
        self.devices = Some((
            crate::audio::endpoints(false),
            crate::audio::endpoints(true),
        ));
    }

    pub(super) fn refresh_sources(&mut self, ctx: &egui::Context) {
        self.monitors = capture::monitors();
        self.thumbs = self
            .monitors
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let Source::Monitor { name, w, h, .. } = m else {
                    return None;
                };
                let (px, tw, th) = capture::monitor_thumbnail(name, *w, *h, 360)?;
                Some(ctx.load_texture(
                    format!("mon{i}"),
                    egui::ColorImage::from_rgba_unmultiplied([tw as usize, th as usize], &px),
                    egui::TextureOptions::LINEAR,
                ))
            })
            .collect();
        self.windows = capture::windows_list()
            .into_iter()
            .filter(|w| w.label() != TITLE)
            .collect();
        self.webcams = crate::webcam::list();
        let cands = audio_apps::candidates_from_pairs(
            capture::window_processes(),
            audio::session_processes(),
        );
        self.apps = audio_apps::build_audio_apps(&cands, std::process::id());
        self.discord = audio::discord_pid().is_some();
    }

    /// When the video source is a specific window, match it to per-app audio (or offer to).
    pub(super) fn sync_audio_for_source(&mut self) {
        let window = match &self.cfg.source {
            SourceChoice::Window(t) => Some(t.clone()),
            _ => None,
        };
        if self.audio_synced_window == window {
            return;
        }
        self.audio_synced_window = window.clone();
        let Some(title) = window else {
            if let Some(id) = self.audio_from_source.take()
                && audio_apps::choice_is_single_app(&self.cfg.audio, &id)
            {
                self.cfg.audio = AudioChoice::Auto;
            }
            self.audio_hint = AudioHint::None;
            return;
        };
        let (exe, pid) = self.window_audio_identity(&title);
        let cands = audio_apps::candidates_from_pairs(
            capture::window_processes(),
            audio::session_processes(),
        );
        let matched =
            audio_apps::match_window_to_app(&title, exe.as_deref(), pid, &cands, &self.apps);
        let Some(app) = matched else {
            self.audio_hint = AudioHint::Unavailable;
            return;
        };
        match audio_apps::auto_audio_action(
            &self.cfg.audio,
            self.audio_from_source.as_deref(),
            &app.id,
        ) {
            audio_apps::AutoAudioAction::Apply => {
                let label = app.display().to_string();
                self.cfg.audio = AudioChoice::Apps(vec![app.id.clone()]);
                self.audio_from_source = Some(app.id);
                self.audio_hint = AudioHint::Applied { label };
            }
            audio_apps::AutoAudioAction::Keep => {
                self.audio_hint = AudioHint::Applied {
                    label: app.display().to_string(),
                };
            }
            audio_apps::AutoAudioAction::Offer => {
                let label = app.display().to_string();
                self.audio_hint = AudioHint::Offer { id: app.id, label };
            }
        }
    }

    fn window_audio_identity(&self, title: &str) -> (Option<String>, Option<u32>) {
        if audio_apps::is_placeholder_title(title) {
            return capture::foreground_window()
                .map(|(_, exe)| (exe, None))
                .unwrap_or((None, None));
        }
        capture::window_processes()
            .into_iter()
            .find(|(_, _, t)| t == title)
            .map(|(pid, exe, _)| (Some(exe), Some(pid)))
            .unwrap_or((None, None))
    }

    pub(super) fn resolve_source(&self) -> Result<Source, String> {
        match &self.cfg.source {
            SourceChoice::Monitor(i) => self
                .monitors
                .get(*i)
                .or(self.monitors.first())
                .cloned()
                .ok_or("Nenhum monitor encontrado.".into()),
            #[cfg(target_os = "linux")]
            SourceChoice::Window(_) => Ok(capture::portal_window_source()),
            #[cfg(windows)]
            SourceChoice::Window(title) => capture::windows_list()
                .into_iter()
                .find(|w| matches!(w, Source::Window { title: t, .. } if t == title))
                .ok_or(format!("A janela \"{title}\" não está aberta.")),
            SourceChoice::Webcam(name) => self
                .webcams
                .iter()
                .find(|c| c.label() == *name)
                .or(self.webcams.first())
                .cloned()
                .ok_or("Nenhuma webcam encontrada.".into()),
        }
    }

    pub(super) fn resolve_audio(&self) -> Result<AudioMode, String> {
        Ok(match &self.cfg.audio {
            AudioChoice::Auto => AudioMode::default_auto(),
            AudioChoice::System => AudioMode::System,
            AudioChoice::Off => AudioMode::Off,
            AudioChoice::App(exe) => AudioMode::Apps(vec![app_audio(exe)?]),
            AudioChoice::Apps(exes) if exes.is_empty() => {
                return Err("Escolha pelo menos um app para o áudio.".into());
            }
            AudioChoice::Apps(exes) => AudioMode::Apps(
                exes.iter()
                    .map(|e| app_audio(e))
                    .collect::<Result<_, _>>()?,
            ),
        })
    }

    /// The quality to stream at: a preset, or its resolution with our own bitrate.
    pub(super) fn preset(&self) -> Preset {
        let p = Preset::ALL[self.cfg.preset].1;
        match self.cfg.custom_kbps {
            0 => p,
            k => Preset {
                kbps: k.clamp(500, 50_000),
                ..p
            },
        }
    }

    pub(super) fn start(&mut self) {
        let source = match self.resolve_source() {
            Ok(s) => s,
            Err(e) => return self.error = Some(e),
        };
        self.start_with_source(source);
    }

    pub(super) fn start_with_source(&mut self, source: Source) {
        #[cfg(target_os = "linux")]
        if self.begin_portal_share(&source) {
            return;
        }
        self.start_source_now(source);
    }

    /// On Windows this returns before the share is live and `poll_start` finishes it. Any other start
    /// in the meantime is ignored (button mashing).
    pub(super) fn start_source_now(&mut self, source: Source) {
        if let Some(p) = self.starting.pending_mut() {
            p.fresh = false;
            return;
        }
        self.error = None;
        let background = cfg!(windows);
        if !background && self.gpu.is_none() {
            match open_gpu() {
                Ok(g) => self.gpu = Some(g),
                Err(e) => return self.error = Some(e),
            }
        }
        let audio = match self.resolve_audio() {
            Ok(a) => a,
            Err(e) => return self.error = Some(e),
        };
        let cfg = SessionConfig {
            source: source.clone(),
            preset: self.preset(),
            audio,
            upload_kbps: (self.cfg.upload_mbps * 1000.0) as u32 / (self.sessions.len() as u32 + 1),
            max_peers: self.cfg.max_viewers,
            http_port: self.cfg.http_port,
            relay: Some(RelayConfig {
                brokers: self.cfg.brokers.clone(),
                viewer_url: self.cfg.viewer_url.clone(),
                signal_url: self.cfg.signal_url.clone(),
            }),
            stats_csv: std::env::var("INSTSCREEN_STATS_CSV").ok(),
            cursor: self.cfg.cursor,
            replay_secs: self.cfg.replay_secs,
            cancel: Arc::default(),
            // Already sharing: one more screen in the same link.
            room: self.sessions.first().map(|s| s.room.clone()),
        };
        self.cfg.save();
        let gpu = self.gpu.clone();
        let open = move |cancel| {
            let gpu = match gpu {
                Some(g) => g,
                None => open_gpu()?,
            };
            let s = Session::start(gpu.clone(), SessionConfig { cancel, ..cfg });
            s.map(|s| (gpu, s)).map_err(|e| format!("{e:#}"))
        };
        if background {
            let ctx = self.repaint_ctx.clone();
            self.starting
                .begin(Pending::new(source), open, move || ctx.request_repaint());
        } else {
            self.finish_start(source, open(Arc::default()));
        }
    }

    fn finish_start(&mut self, source: Source, opened: Result<(Arc<Gpu>, Session), String>) {
        match opened {
            Ok((gpu, s)) => {
                self.gpu = Some(gpu);
                eprintln!(
                    "[live] internet: {:?} lan: {:?}",
                    s.internet_link().as_deref().map(redact),
                    s.lan_links().iter().map(|l| redact(l)).collect::<Vec<_>>()
                );
                s.hub.set_private(self.cfg.private_stream);
                self.hist.clear();
                if !self.sessions.is_empty() {
                    let label = s.label();
                    self.toasts.push((
                        format!("{label} entrou no mesmo link. Seus amigos já podem ver."),
                        Instant::now(),
                    ));
                }
                self.sessions.push(s);
                self.session_sources.push(source);
                self.show_share(self.sessions.len() - 1);
                self.split_upload();
                self.adding_share = false;
                self.overlay = Overlay::None;
                self.tab = Tab::Share;
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Per frame: puts the share that was starting on screen, or its error.
    fn poll_start(&mut self, ctx: &egui::Context) {
        let Some((p, opened)) = self.starting.poll() else {
            return;
        };
        let before = self.sessions.len();
        self.finish_start(p.source, opened);
        match p.post {
            Some(PostStart::CopyLink { toast }) if self.sessions.len() > before => {
                // One more screen in a link they already have: nothing new to send.
                self.copy_live_link(ctx, toast.filter(|_| before == 0))
            }
            Some(PostStart::CopyLink { .. }) => self.set_window_visible(ctx, true),
            Some(PostStart::Companion { reply }) => self.companion_start_reply(before, reply),
            None => {}
        }
    }

    /// Gives up on a share that is not live yet: it never goes live, even if it is ready by now.
    pub(super) fn cancel_start(&mut self) {
        if let Some(PostStart::Companion { reply }) = self.starting.cancel().and_then(|p| p.post) {
            let _ = reply.send(Err("A transmissão foi cancelada.".into()));
        }
    }

    /// Windows half of the Linux `defer_post`: what to do when the share being opened is live.
    /// `Some(post)`: nothing is being opened (the start failed right away), act now.
    #[cfg(windows)]
    fn defer_post(&mut self, post: PostStart) -> Option<PostStart> {
        let Some(p) = self.starting.pending_mut() else {
            return Some(post);
        };
        if std::mem::take(&mut p.fresh) {
            p.post = Some(post);
        } else if let PostStart::Companion { reply } = post {
            let _ = reply.send(Err(
                "Já existe um pedido de transmissão em andamento.".into()
            ));
        }
        None
    }

    pub(super) fn copy_live_link(&mut self, ctx: &egui::Context, toast: Option<String>) {
        if let Some(link) = self.sessions.get(self.cur).and_then(|s| s.internet_link()) {
            ctx.copy_text(link.clone());
            self.copied = Some((link, Instant::now()));
            if let Some(t) = toast {
                self.toasts.push((t, Instant::now()));
            }
        }
    }

    /// A new link cuts off everyone on the old one, so it asks first when somebody is watching.
    pub(super) fn ask_new_link(&mut self, ctx: &egui::Context) {
        let watched = self
            .sessions
            .iter()
            .any(|s| s.hub.peers().iter().any(|p| p.connected));
        self.overlay = Overlay::None;
        if watched {
            self.confirm_new_link = true;
        } else {
            self.new_link(ctx);
        }
    }

    /// A new link for everything on air. The screens go on; who had the old link is out.
    pub(super) fn new_link(&mut self, ctx: &egui::Context) {
        self.confirm_new_link = false;
        let Some(s) = self.sessions.first() else {
            return;
        };
        s.room.renew();
        self.qr_open = false;
        self.copy_live_link(ctx, Some("Link novo copiado! Mande para os amigos.".into()));
    }

    pub(super) fn start_smart_game(&mut self, ctx: &egui::Context) {
        let Some((src, exe)) = capture::foreground_window() else {
            self.start();
            if self
                .defer_post(PostStart::CopyLink {
                    toast: Some("Transmissão iniciada e link copiado!".into()),
                })
                .is_none()
            {
                return;
            }
            self.copy_live_link(ctx, Some("Transmissão iniciada e link copiado!".into()));
            return;
        };
        let label = src.label();
        let prev_audio = self.cfg.audio.clone();
        if let Some(exe_name) = exe {
            self.cfg.audio = AudioChoice::Apps(vec![exe_name]);
        }
        self.start_with_source(src);
        self.cfg.audio = prev_audio;
        if self
            .defer_post(PostStart::CopyLink {
                toast: Some(format!("Transmitindo \"{label}\" · link copiado!")),
            })
            .is_none()
        {
            return;
        }
        self.copy_live_link(
            ctx,
            Some(format!("Transmitindo \"{label}\" · link copiado!")),
        );
    }

    pub(super) fn save_replay(&mut self, ctx: &egui::Context) {
        let Some(rb) = self.sessions.get(self.cur).and_then(|s| s.replay.clone()) else {
            self.toasts.push((
                "Ligue o Replay em Configurações, na aba Transmissão, para salvar clipes.".into(),
                Instant::now(),
            ));
            return;
        };
        let slot = self.replay_msg.clone();
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("instscreen-replay-save".into())
            .spawn(move || {
                let path = crate::replay::clip_output_path();
                let msg = match rb.save_mp4(&path) {
                    Ok((p, secs)) => format!(
                        "Clipe de {:.0}s salvo em {}",
                        secs,
                        p.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| p.display().to_string())
                    ),
                    Err(e) => format!("Não deu para salvar o clipe: {e}"),
                };
                *slot.lock().unwrap() = Some(msg);
                ctx.request_repaint();
            })
            .ok();
    }

    pub(super) fn set_pip(&mut self, ctx: &egui::Context, on: bool) {
        if self.pip == on {
            return;
        }
        self.pip = on;
        if on {
            if self.fullscreen {
                self.fullscreen = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                egui::WindowLevel::AlwaysOnTop,
            ));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(540.0, 320.0)));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                egui::WindowLevel::Normal,
            ));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(440.0, 700.0)));
        }
    }

    /// Stops the screen on display. The others go on with the same link.
    pub(super) fn stop(&mut self) {
        if self.sessions.len() <= 1 {
            self.cancel_start();
            self.qr_open = false;
        }
        if self.cur < self.sessions.len() {
            self.stop_share(self.cur);
        }
    }

    pub(super) fn stop_share(&mut self, i: usize) {
        let Some((next, clear_hist)) = stop_share_transition(self.sessions.len(), self.cur, i)
        else {
            return;
        };
        self.sessions.remove(i);
        if i < self.session_sources.len() {
            self.session_sources.remove(i);
        }
        self.self_view.clear();
        if clear_hist {
            self.hist.clear();
        }
        self.show_share(next);
        self.split_upload();
    }

    pub(super) fn stop_all(&mut self) {
        self.cancel_start();
        self.sessions.clear();
        self.session_sources.clear();
        self.cur = 0;
        self.hist.clear();
        self.self_view.clear();
        self.adding_share = false;
        self.confirm_new_link = false;
        self.qr_open = false;
        self.overlay = Overlay::None;
    }

    pub(super) fn show_share(&mut self, i: usize) {
        self.confirm_new_link = false;
        if i != self.cur {
            self.hist.clear();
            self.self_view.clear();
            for s in &self.sessions {
                s.set_preview(false);
            }
        }
        self.cur = i;
    }

    pub(super) fn split_upload(&self) {
        let total = (self.cfg.upload_mbps * 1000.0) as u32;
        let counts: Vec<u32> = self
            .sessions
            .iter()
            .map(|s| s.hub.peers().iter().filter(|p| p.connected).count() as u32)
            .collect();
        for (s, share) in self
            .sessions
            .iter()
            .zip(split_upload_shares(total, &counts))
        {
            *s.hub.upload_kbps.lock().unwrap() = share;
        }
    }

    pub(super) fn set_window_visible(&mut self, ctx: &egui::Context, v: bool) {
        self.hidden = !v;
        if !v {
            self.stop_all_watches(ctx);
            for s in &self.sessions {
                s.set_preview(false);
            }
            self.self_view.clear();
        }
        self.idle_hidden.store(
            !v && self.sessions.is_empty(),
            std::sync::atomic::Ordering::Relaxed,
        );
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(v));
        if v {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn sync_tray(&mut self) {
        let live = !self.sessions.is_empty();
        if live != self.tray_live {
            self.tray_live = live;
            if let Some(t) = &self.tray {
                let _ = t.set_icon(Some(tray_icon(live)));
                let _ = t.set_tooltip(Some(if live {
                    "instScreen — AO VIVO"
                } else {
                    "instScreen — parado"
                }));
            }
            self.toggle_item.set_text(if live {
                "Parar transmissão"
            } else {
                "Iniciar transmissão"
            });
        }
    }

    pub(super) fn refuse_server_link(&mut self) {
        self.toasts.push((SERVIDOR_GONE.into(), Instant::now()));
    }

    pub(super) fn copy(&mut self, ui: &egui::Ui, text: &str) {
        ui.ctx().copy_text(text.to_string());
        self.copied = Some((text.to_string(), Instant::now()));
    }

    pub(super) fn was_copied(&self, text: &str) -> bool {
        self.copied
            .as_ref()
            .is_some_and(|(t, at)| t == text && at.elapsed() < Duration::from_secs(2))
    }

    fn toasts(&mut self, ctx: &egui::Context) {
        const SHOW: Duration = Duration::from_secs(4);
        self.toasts.retain(|t| t.1.elapsed() < SHOW);
        let skip = self.toasts.len().saturating_sub(4);
        self.toasts.drain(..skip);
        if self.toasts.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(egui::Align2::RIGHT_TOP, [-16.0, 16.0])
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                for (text, _) in &self.toasts {
                    let r = egui::Frame::new()
                        .fill(s2())
                        .stroke(Stroke::new(1.0, line()))
                        .corner_radius(10)
                        .inner_margin(Margin {
                            left: 15,
                            right: 12,
                            top: 9,
                            bottom: 9,
                        })
                        .shadow(egui::Shadow {
                            offset: [0, 10],
                            blur: 30,
                            spread: 0,
                            color: Color32::from_black_alpha(120),
                        })
                        .show(ui, |ui| {
                            ui.set_max_width(300.0);
                            ui.label(RichText::new(text).color(tx()));
                        })
                        .response
                        .rect;
                    ui.painter().rect_filled(
                        egui::Rect::from_min_size(r.min, vec2(3.0, r.height())),
                        egui::CornerRadius {
                            nw: 10,
                            sw: 10,
                            ne: 0,
                            se: 0,
                        },
                        acc(),
                    );
                    ui.add_space(6.0);
                }
            });
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn handle_cmd(&mut self, ctx: &egui::Context, cmd: Cmd) {
        match cmd {
            Cmd::Toggle => {
                if !self.sessions.is_empty() || self.starting.pending() {
                    self.stop_all();
                } else {
                    self.start();
                    if self
                        .defer_post(PostStart::CopyLink {
                            toast: Some("Transmissão iniciada e link copiado!".into()),
                        })
                        .is_none()
                    {
                        return;
                    }
                    self.copy_live_link(ctx, Some("Transmissão iniciada e link copiado!".into()));
                    if self.error.is_some() {
                        self.set_window_visible(ctx, true);
                    }
                }
            }
            Cmd::SmartShare => {
                self.start_smart_game(ctx);
                if self.error.is_some() {
                    self.set_window_visible(ctx, true);
                }
            }
            Cmd::SaveReplay => self.save_replay(ctx),
            Cmd::Show => self.set_window_visible(ctx, true),
            Cmd::Quit => {
                self.quitting = true;
                if let Some((_, tx)) = self.companion_pair.take() {
                    let _ = tx.send(Err("O app foi fechado.".into()));
                }
                self.stop_all();
                self.watches.clear();
                self.links.clear();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            #[cfg(target_os = "linux")]
            Cmd::Watch(link) => self.open_link_from_ctl(ctx, link),
            Cmd::Companion(req) => self.handle_companion(ctx, req),
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        #[cfg(target_os = "linux")]
        self.omarchy.sync(ctx, self.cfg.follow_omarchy_theme);
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            self.handle_cmd(ctx, cmd);
        }
        #[cfg(target_os = "linux")]
        self.poll_linux(ctx);
        self.poll_start(ctx);
        self.sync_links(ctx);
        if let Some(msg) = self.replay_msg.lock().unwrap().take() {
            self.toasts.push((msg, Instant::now()));
        }
        if let Some(i) = self.sessions.iter().position(|s| s.is_stopped()) {
            self.error = self.sessions[i]
                .end_reason
                .lock()
                .unwrap()
                .clone()
                .or(Some("A transmissão parou.".into()));
            self.stop_share(i);
            // The device may be the reason (driver reset, GPU removed): the next start opens a new one.
            self.gpu = None;
        }
        if let Some(s) = self.sessions.get(self.cur)
            && self.hist_at.elapsed() >= Duration::from_secs(1)
        {
            self.hist_at = Instant::now();
            let snap = s.last.lock().unwrap().clone();
            let sent: u32 = s.hub.total_sent_kbps();
            self.hist.push_back(Sample {
                sent_mbps: sent as f32 / 1000.0,
                fps: snap.fps_encoded as f32,
                p99: snap.encode_p99,
                target_mbps: snap.target_kbps as f32 / 1000.0,
            });
            if self.hist.len() > 60 {
                self.hist.pop_front();
            }
            if self.sessions.len() > 1 {
                self.split_upload();
            }
        }
        if self.tab != Tab::Share {
            for s in &self.sessions {
                if s.preview_on() {
                    s.set_preview(false);
                }
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.set_window_visible(ctx, false);
        }
        if let Some(rx) = &self.measuring
            && let Ok(r) = rx.try_recv()
        {
            match r {
                Ok(mbps) => {
                    self.cfg.upload_mbps = (mbps * 10.0).round() / 10.0;
                    self.cfg.save();
                    self.split_upload();
                }
                Err(e) => self.error = Some(format!("Não deu para medir sua internet: {e}")),
            }
            self.measuring = None;
        }
        // Minimized only: a window that is covered or on another workspace may still be seen.
        let minimized = ctx.input(|i| i.viewport().minimized) == Some(true);
        for s in &self.watches {
            s.watch.set_paused(minimized);
        }
        if minimized && !self.watches.is_empty() {
            // Paused streams ask for no repaint, and not every system tells us about the restore.
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        let any_live_watch = self.watches.iter().any(|s| s.watch.phase() == Phase::Live);
        if self.fullscreen && !any_live_watch {
            self.fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if poll_update_channel(&mut self.updating, &mut self.update_err) {
            self.stop_all();
            self.stop_all_watches(ctx);
            std::process::exit(0);
        }
        self.sync_tray();
        self.idle_hidden.store(
            self.hidden && self.sessions.is_empty() && !self.starting.pending(),
            std::sync::atomic::Ordering::Relaxed,
        );
        if !self.sessions.is_empty() || self.measuring.is_some() || self.starting.pending() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let any_live = self.watches.iter().any(|s| s.watch.phase() == Phase::Live);
        let in_player = should_render_player(self.tab, self.watches.len(), any_live);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(if in_player { Color32::BLACK } else { bg() })
                    .inner_margin(Margin::ZERO),
            )
            .show(ui, |ui| {
                if in_player {
                    return self.player(ui);
                }
                if let Some(e) = self.error.clone() {
                    egui::Panel::top("error")
                        .resizable(false)
                        .frame(egui::Frame::new().inner_margin(Margin {
                            left: 16,
                            right: 16,
                            top: 12,
                            bottom: 4,
                        }))
                        .show(ui, |ui| {
                            egui::Frame::new()
                                .fill(Color32::from_rgb(0x2E, 0x26, 0x18))
                                .stroke(Stroke::new(1.0, Color32::from_rgb(0x6B, 0x52, 0x26)))
                                .corner_radius(10)
                                .inner_margin(Margin::symmetric(12, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.label(icon(I_WARN, 15.0, warn()));
                                        let room = (ui.available_width() - 80.0).max(40.0);
                                        ui.allocate_ui(vec2(room, 20.0), |ui| {
                                            ui.add(
                                                egui::Label::new(RichText::new(e).color(warn()))
                                                    .wrap(),
                                            );
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ghost(ui, "Fechar", 28.0).clicked() {
                                                    self.error = None;
                                                }
                                            },
                                        );
                                    });
                                });
                        });
                }
                match self.tab {
                    Tab::Share if !self.sessions.is_empty() => self.live(ui),
                    Tab::Share => self.ready(ui),
                    Tab::Watch => self.watch_page(ui),
                }
            });
        if self.overlay != Overlay::None
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.input(|i| i.key_pressed(egui::Key::Escape))
        {
            self.overlay = Overlay::None;
        }
        if self.tab == Tab::Share {
            match self.overlay {
                Overlay::Source => self.source_sheet(ui.ctx()),
                Overlay::Privacy => self.privacy_popover(ui.ctx()),
                Overlay::Settings => self.settings_overlay(ui.ctx()),
                Overlay::None => {}
            }
        } else if self.overlay == Overlay::Settings {
            self.settings_overlay(ui.ctx());
        }
        self.add_watch_window(ui.ctx());
        self.companion_pair_dialog(ui.ctx());
        self.toasts(ui.ctx());
    }
}

pub fn run(watch_link: Option<String>) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_app_id("instscreen")
            .with_inner_size([440.0, 700.0])
            .with_min_inner_size([400.0, 560.0])
            .with_icon(window_icon())
            .with_active(
                std::env::var_os("INSTSCREEN_AUTOSTART").is_none()
                    && std::env::var_os("INSTSCREEN_NOFOCUS").is_none(),
            ),
        ..Default::default()
    };
    #[cfg(target_os = "linux")]
    let early_ctl = linux_ipc::EarlyCtl::bind();
    eframe::run_native(
        TITLE,
        options,
        Box::new(move |cc| {
            #[allow(unused_mut)]
            let mut app = App::new(cc, watch_link);
            #[cfg(target_os = "linux")]
            app.attach_linux(&cc.egui_ctx, early_ctl);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Single consumer for the background updater channel. Returns `true` when the update succeeded
/// and the app should stop streams and exit; records errors (including unexpected thread exit).
fn poll_update_channel(
    updating: &mut Option<Receiver<Result<(), String>>>,
    update_err: &mut Option<String>,
) -> bool {
    let Some(rx) = updating.as_ref() else {
        return false;
    };
    match rx.try_recv() {
        Ok(Ok(())) => {
            *updating = None;
            true
        }
        Ok(Err(e)) => {
            *update_err = Some(e);
            *updating = None;
            false
        }
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            *update_err = Some("A atualização foi interrompida.".into());
            *updating = None;
            false
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => false,
    }
}

#[allow(dead_code)]
fn _assert_send(_: Sender<Cmd>) {}

#[cfg(test)]
mod tests {
    use super::widgets::redact;

    #[test]
    fn logs_never_carry_the_token() {
        let l = redact("https://x.github.io/instscreen/#s=abc&t=SEGREDO123&n=2");
        assert_eq!(l, "https://x.github.io/instscreen/#s=abc&t=…");
        assert_eq!(
            redact("https://instscreen.com.br/#s=abc&k=SEGREDO&t=SEGREDO"),
            "https://instscreen.com.br/#s=abc&k=…"
        );
        assert_eq!(
            redact("http://192.168.0.2:8787/"),
            "http://192.168.0.2:8787/"
        );
    }

    #[test]
    fn old_servidor_links_are_detected() {
        assert!(super::is_server_link(
            "https://instscreen.com.br/servidor.html#s=abc&t=xyz"
        ));
        assert!(super::is_server_link("https://x/SERVIDOR.HTML#s=1"));
        assert!(!super::is_server_link(
            "https://instscreen.com.br/#s=abc&t=xyz"
        ));
    }

    #[test]
    fn watch_player_renders_in_windowed_and_multi_screen_modes() {
        use super::{Tab, should_render_player};
        assert!(!should_render_player(Tab::Share, 1, true));
        assert!(!should_render_player(Tab::Watch, 0, false));
        assert!(!should_render_player(Tab::Watch, 1, false));
        assert!(should_render_player(Tab::Watch, 1, true));
        assert!(should_render_player(Tab::Watch, 2, false));
        assert!(should_render_player(Tab::Watch, 2, true));
    }

    #[test]
    fn poll_update_channel_handles_ok_err_and_disconnect() {
        use super::poll_update_channel;
        use std::sync::mpsc::channel;

        let (tx, rx) = channel();
        let mut updating = Some(rx);
        let mut err = None;
        assert!(!poll_update_channel(&mut updating, &mut err));
        assert!(updating.is_some());

        tx.send(Ok(())).unwrap();
        assert!(poll_update_channel(&mut updating, &mut err));
        assert!(updating.is_none());
        assert!(err.is_none());

        let (tx, rx) = channel();
        let mut updating = Some(rx);
        tx.send(Err("falha".into())).unwrap();
        assert!(!poll_update_channel(&mut updating, &mut err));
        assert!(updating.is_none());
        assert_eq!(err.as_deref(), Some("falha"));

        let (tx, rx) = channel::<Result<(), String>>();
        drop(tx);
        let mut updating = Some(rx);
        let mut err = None;
        assert!(!poll_update_channel(&mut updating, &mut err));
        assert!(updating.is_none());
        assert!(err.is_some());
    }
}
