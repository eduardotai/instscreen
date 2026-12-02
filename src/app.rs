//! Desktop UI (egui) + tray icon + global hotkey. Three tabs in the top bar: "Transmitir" (ready /
//! live), "Assistir" (the native viewer) and "Servidor" (text and voice). Closing the window hides it to the tray (D10, D11).

use crate::sounds::Sound;
use anyhow::Result;
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontFamily, FontId, Margin, Rect, RichText, Sense, Stroke,
    Vec2, pos2, vec2,
};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::audio::{self, AudioMode};
use crate::capture::{self, Source};
use crate::community::Community;
use crate::config::{AppConfig, AudioChoice, SourceChoice};
use crate::gpu::Gpu;
use crate::pipeline::Preset;
use crate::relay::RelayConfig;
use crate::session::{Session, SessionConfig};
use crate::video::VideoView;
use crate::viewer::{Phase, Watch};
use crate::voice::{self, Voice};
use crate::voice_host::VoiceHost;

// ---------- design tokens: "Sala de Controle" (graphite + amber tally) ----------
const BG: Color32 = Color32::from_rgb(0x14, 0x16, 0x19);
/// Panels: top bar, rack, channel list, transport bars.
const S1: Color32 = Color32::from_rgb(0x1B, 0x1E, 0x22);
const S2: Color32 = Color32::from_rgb(0x24, 0x28, 0x2E);
const S3: Color32 = Color32::from_rgb(0x30, 0x35, 0x3C);
/// Text fields and the unselected segments: a step darker than the panels.
const INPUT: Color32 = Color32::from_rgb(0x11, 0x13, 0x16);
/// The empty "monitor" frames (preview, watch).
const SCREEN: Color32 = Color32::from_rgb(0x0E, 0x10, 0x12);
const LINE: Color32 = Color32::from_rgb(0x2E, 0x32, 0x38);
const TX: Color32 = Color32::from_rgb(0xEE, 0xEB, 0xE4);
const MUT: Color32 = Color32::from_rgb(0xA3, 0xA0, 0x9A);
const DIM: Color32 = Color32::from_rgb(0x6E, 0x6C, 0x68);
const ACC: Color32 = Color32::from_rgb(0xF5, 0xB2, 0x3D);
const ACC_HI: Color32 = Color32::from_rgb(0xFF, 0xD2, 0x7A);
/// Text on the amber accent.
const INK: Color32 = Color32::from_rgb(0x1C, 0x14, 0x06);
const LIVE: Color32 = Color32::from_rgb(0xFF, 0x4B, 0x3E);
const LIVE_BG: Color32 = Color32::from_rgb(0x3B, 0x24, 0x26);
const LIVE_LINE: Color32 = Color32::from_rgb(0x82, 0x32, 0x2F);
const LIVE_TX: Color32 = Color32::from_rgb(0xFF, 0x8F, 0x86);
const OK: Color32 = Color32::from_rgb(0x4F, 0xD6, 0x9C);
const WARN: Color32 = Color32::from_rgb(0xFF, 0xB5, 0x47);
const AVATARS: [Color32; 6] = [
    Color32::from_rgb(0xF5, 0xB2, 0x3D),
    Color32::from_rgb(0x4F, 0xD6, 0x9C),
    Color32::from_rgb(0x7F, 0xB4, 0xFF),
    Color32::from_rgb(0xFF, 0x8A, 0x7A),
    Color32::from_rgb(0xC9, 0xA3, 0xFF),
    Color32::from_rgb(0x5F, 0xD3, 0xD9),
];

// Segoe Fluent Icons / MDL2 Assets code points (Windows icon font).
const I_BROADCAST: &str = "\u{E93E}";
const I_MONITOR: &str = "\u{E7F4}";
const I_WINDOW: &str = "\u{E737}";
const I_WEBCAM: &str = "\u{E8B8}";
const I_LOCK: &str = "\u{E72E}";
const I_BOLT: &str = "\u{E945}";
const I_FULL: &str = "\u{E740}";
const I_WARN: &str = "\u{E7BA}";
const I_MIC: &str = "\u{E720}";
const I_MUTED: &str = "\u{E74F}";

pub const TITLE: &str = "instScreen";

enum Cmd {
    Toggle,
    SmartShare,
    ToggleMute,
    ToggleDeaf,
    SaveReplay,
    Show,
    Quit,
    Companion(crate::companion::Request),
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Share,
    Watch,
    Voice,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WatchLayout {
    /// Responsive grid showing every watched screen simultaneously (no switching needed).
    Grid,
    /// One focused screen large + scrollable strip of the remaining screens.
    Focus,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct GridPlan {
    cols: usize,
    rows: usize,
    cell_w: f32,
    cell_h: f32,
    scrollable: bool,
}

/// Computes an optimal responsive grid for `n` 16:9 streams inside `(avail_w, avail_h)`.
/// Maximizes rendered video area; prefers side-by-side for 2 streams on wide viewports,
/// and switches to a vertical scrollable grid if cells would shrink below readable size.
fn compute_grid(n: usize, avail_w: f32, avail_h: f32, gap: f32) -> GridPlan {
    let avail_w = avail_w.max(1.0);
    let avail_h = avail_h.max(1.0);
    if n <= 1 {
        return GridPlan {
            cols: 1,
            rows: 1,
            cell_w: avail_w,
            cell_h: avail_h,
            scrollable: false,
        };
    }
    const AR: f32 = 16.0 / 9.0;
    const MIN_W: f32 = 220.0;
    const MIN_H: f32 = 135.0;

    let mut best_cols = 1usize;
    let mut best_score = -1.0f32;
    let mut best_cw = avail_w;
    let mut best_ch = avail_h;

    for cols in 1..=n {
        let rows = n.div_ceil(cols);
        let cw = (avail_w - gap * (cols.saturating_sub(1)) as f32) / cols as f32;
        let ch = (avail_h - gap * (rows.saturating_sub(1)) as f32) / rows as f32;
        if cw <= 1.0 || ch <= 1.0 {
            continue;
        }
        let vw = cw.min(ch * AR);
        let vh = vw / AR;
        let mut score = vw * vh;
        // On widescreen viewports, 2 screens side-by-side feels much more natural than stacked.
        if n == 2 && cols == 2 && avail_w / avail_h >= 1.45 {
            score *= 1.18;
        }
        if score > best_score {
            best_score = score;
            best_cols = cols;
            best_cw = cw;
            best_ch = ch;
        }
    }

    let best_rows = n.div_ceil(best_cols);
    let is_pip_tiny = avail_w < 560.0 && avail_h < 340.0 && n <= 4;
    if !is_pip_tiny && (best_cw < MIN_W || best_ch < MIN_H) {
        let cols = (((avail_w + gap) / (MIN_W + gap)).floor() as usize).clamp(1, n);
        let rows = n.div_ceil(cols);
        let cw = ((avail_w - gap * (cols.saturating_sub(1)) as f32) / cols as f32).max(120.0);
        let ch = (cw / AR).clamp(MIN_H, 320.0);
        return GridPlan {
            cols,
            rows,
            cell_w: cw,
            cell_h: ch,
            scrollable: true,
        };
    }

    GridPlan {
        cols: best_cols,
        rows: best_rows,
        cell_w: best_cw.max(1.0),
        cell_h: best_ch.max(1.0),
        scrollable: false,
    }
}

/// Computes the cell rect for item `idx` out of `n` in `plan`, centering any partial last row.
fn grid_cell_rect(area: Rect, plan: GridPlan, n: usize, idx: usize, gap: f32) -> Rect {
    let row = idx / plan.cols;
    let col = idx % plan.cols;
    let row_items = if row + 1 == plan.rows {
        let rem = n % plan.cols;
        if rem == 0 { plan.cols } else { rem }
    } else {
        plan.cols
    };
    let row_w = row_items as f32 * plan.cell_w + (row_items.saturating_sub(1)) as f32 * gap;
    let total_h = plan.rows as f32 * plan.cell_h + (plan.rows.saturating_sub(1)) as f32 * gap;
    let x0 = area.left() + ((area.width() - row_w) * 0.5).max(0.0);
    let y0 = if plan.scrollable {
        area.top()
    } else {
        area.top() + ((area.height() - total_h) * 0.5).max(0.0)
    };
    let x = x0 + col as f32 * (plan.cell_w + gap);
    let y = y0 + row as f32 * (plan.cell_h + gap);
    Rect::from_min_size(pos2(x, y), vec2(plan.cell_w, plan.cell_h))
}

/// One sample per second of the live share, for the sparklines.
#[derive(Clone, Copy, Default)]
struct Sample {
    sent_mbps: f32,
    fps: f32,
    p99: f32,
    target_mbps: f32,
}

pub struct App {
    gpu: Option<Arc<Gpu>>,
    cfg: AppConfig,
    /// Our live shares (several screens at once); `cur` is the one the Transmitir tab shows.
    sessions: Vec<Session>,
    /// Exact capture source of each live session (parallel to `sessions`, for "Novo link").
    session_sources: Vec<Source>,
    cur: usize,
    /// Transmitir tab: the source picker over a live share, to add one more screen.
    adding_share: bool,
    error: Option<String>,
    monitors: Vec<Source>,
    thumbs: Vec<Option<egui::TextureHandle>>,
    windows: Vec<Source>,
    webcams: Vec<Source>,
    apps: Vec<String>,
    discord: bool,
    cmd_rx: Receiver<Cmd>,
    tray: Option<TrayIcon>,
    tray_live: bool,
    toggle_item: MenuItem,
    _hotkeys: Option<GlobalHotKeyManager>,
    hotkey_ok: bool,
    quitting: bool,
    measuring: Option<Receiver<Result<f32, String>>>,
    copied: Option<(String, Instant)>,
    hidden: bool,
    /// Hidden in the tray and not streaming: a helper thread hands our RAM back to Windows (M5.4).
    idle_hidden: Arc<std::sync::atomic::AtomicBool>,
    tab: Tab,
    hist: VecDeque<Sample>,
    hist_at: Instant,
    // native viewer
    /// Every screen being watched; shown simultaneously in Grid mode, or `focus` big in Focus mode.
    watches: Vec<Stream>,
    focus: usize,
    watch_layout: WatchLayout,
    /// GL textures of closed streams, reused by the next one (they can't be freed off the GL thread).
    spare_views: Vec<VideoView>,
    /// Our own stream, on the live page.
    self_view: VideoView,
    /// Modal dialog over the live player/stage to add another screen by link.
    adding: bool,
    adding_focus: bool,
    add_error: Option<String>,
    watch_link: String,
    fullscreen: bool,
    pip: bool,
    show_stats: bool,
    last_move: Instant,
    /// Background Instant Replay save notification.
    replay_msg: Arc<Mutex<Option<String>>>,
    // voice rooms
    voice: Option<Voice>,
    voice_host: Option<VoiceHost>,
    /// The server we host (None when we only joined one).
    community: Option<Arc<Mutex<Community>>>,
    server_code: String,
    sel_ch: u32,
    /// Chat message heights by seq (DMs: top bit set): (width, height, line rev), to skip laying out off-screen messages.
    chat_heights: std::collections::HashMap<u64, (f32, f32, u64)>,
    /// This frame's attachment transfers (pictures, avatars).
    tr: std::collections::HashMap<String, crate::files::Progress>,
    /// The message whose reaction picker is open, and the one whose delete waits for a 2nd click.
    react_pick: Option<u64>,
    confirm_del: Option<u64>,
    /// The edit box takes the keyboard once, when editing starts.
    edit_focus: bool,
    /// Per-channel / per-DM unsent drafts (keyed by `"ch:<id>"` or `"dm:<uid>"`).
    drafts: std::collections::HashMap<String, String>,
    /// Unread message counts per text channel and per DM peer.
    unread_ch: std::collections::HashMap<u32, usize>,
    unread_dm: std::collections::HashMap<String, usize>,
    show_settings: bool,
    edit_name: String,
    new_channel: String,
    new_channel_voice: bool,
    confirm_delete: Option<u32>,
    dc_token: String,
    dc_guild: String,
    import_rx: Option<Receiver<Result<String, String>>>,
    import_status: Arc<Mutex<String>>,
    sound_watch: crate::sounds::Watcher,
    /// On-screen notifications (text, when shown), newest last.
    toasts: Vec<(String, Instant)>,
    /// Deafened: the room is silent for us and our mic is off.
    deaf: bool,
    muted_before_deaf: bool,
    /// "Transmitir na chamada" picker open.
    go_live: bool,
    /// Microphones and outputs, listed when the audio picker opens.
    devices: Option<(Vec<(String, String)>, Vec<(String, String)>)>,
    /// Image attachment previews, by file id.
    thumb_tex: std::collections::HashMap<String, egui::TextureHandle>,
    /// The chat video playing (file id, player once downloaded, its latest picture).
    playing: Option<(
        String,
        Option<crate::clip::Clip>,
        Option<egui::TextureHandle>,
    )>,
    /// Chat video volume (0..1), kept from one clip to the next.
    video_volume: f32,
    /// A friend's screen shown in the middle of the server (instead of the chat).
    stage: bool,
    /// The stage shows our own share `i` (its preview) instead of a friend's screen.
    stage_mine: Option<usize>,
    /// The person whose DMs are open in the middle (None: a text channel), or the friends page.
    dm: Option<String>,
    friends: bool,
    friends_tab: usize,
    friend_code: String,
    /// A message being edited: (seq, is a DM, text).
    editing: Option<(u64, bool, String)>,
    /// The profile dialog (a draft until saved), and someone's profile card.
    profile_draft: Option<voice::Profile>,
    card: Option<String>,
    /// A newer release found at startup (button in the sidebar), and the install in progress.
    update: Arc<Mutex<Option<crate::update::Release>>>,
    updating: Option<Receiver<Result<(), String>>>,
    update_err: Option<String>,
    /// Local loopback bridge (`127.0.0.1:17879`) for browser pages to use the native GPU encoder.
    _companion: Option<crate::companion::CompanionServer>,
    /// Pending browser pairing consent dialog: (origin, reply channel).
    companion_pair: Option<(String, std::sync::mpsc::SyncSender<Result<String, String>>)>,
}

struct Stream {
    link: String,
    watch: Watch,
    view: VideoView,
    /// Individual stream volume (0.0..=1.0), multiplied by `cfg.stream_volume`.
    volume: f32,
    /// Individual stream mute toggle.
    muted: bool,
}

/// Empties the working set (pages go to the standby list; nothing is lost). M5.4.
fn trim_working_set() {
    unsafe {
        let _ = windows::Win32::System::ProcessStatus::K32EmptyWorkingSet(
            windows::Win32::System::Threading::GetCurrentProcess(),
        );
    }
}

fn icon_rgba(color: [u8; 3], dot: bool) -> Vec<u8> {
    // 32x32 monitor glyph; optional "live" dot. Drawn in code: no image assets to ship.
    let mut px = vec![0u8; 32 * 32 * 4];
    let mut put = |x: i32, y: i32, c: [u8; 3]| {
        if (0..32).contains(&x) && (0..32).contains(&y) {
            let i = ((y * 32 + x) * 4) as usize;
            px[i..i + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
        }
    };
    for x in 3..29 {
        for t in 0..3 {
            put(x, 5 + t, color);
            put(x, 20 + t, color);
        }
    }
    for y in 5..23 {
        for t in 0..3 {
            put(3 + t, y, color);
            put(26 + t, y, color);
        }
    }
    for y in 23..27 {
        put(15, y, color);
        put(16, y, color);
    }
    for x in 10..22 {
        put(x, 27, color);
        put(x, 28, color);
    }
    if dot {
        for y in 0..32 {
            for x in 0..32 {
                let (dx, dy) = (x - 16, y - 13);
                if dx * dx + dy * dy <= 16 {
                    put(x, y, [0xFF, 0x4B, 0x3E]);
                }
            }
        }
    }
    px
}

fn tray_icon(live: bool) -> tray_icon::Icon {
    let c = if live {
        [0xFF, 0x4B, 0x3E]
    } else {
        [0xA3, 0xA0, 0x9A]
    };
    tray_icon::Icon::from_rgba(icon_rgba(c, live), 32, 32).expect("icon")
}

pub fn window_icon() -> egui::IconData {
    egui::IconData {
        rgba: icon_rgba([0xF5, 0xB2, 0x3D], false),
        width: 32,
        height: 32,
    }
}

impl App {
    pub fn new(cc: &eframe::CreationContext, watch_link: Option<String>) -> Self {
        fonts(&cc.egui_ctx);
        style(&cc.egui_ctx);
        let (tx, cmd_rx) = channel::<Cmd>();
        let ctx = cc.egui_ctx.clone();

        // Tray + menu (D10). Handlers run on this (UI) thread's message pump; they only enqueue
        // a command and wake `logic`, which also runs while the window is hidden.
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

        // Global hotkeys (D10 + Squad Room voice + Smart Game Share + Instant Replay).
        let hk_live = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyL);
        let hk_game = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyG);
        let hk_mute = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyM);
        let hk_deaf = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyD);
        let hk_clip = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyR);
        let manager = GlobalHotKeyManager::new().ok();
        let hotkey_ok = manager
            .as_ref()
            .map(|m| {
                let ok = m.register(hk_live).is_ok();
                let _ = m.register(hk_game);
                let _ = m.register(hk_mute);
                let _ = m.register(hk_deaf);
                let _ = m.register(hk_clip);
                ok
            })
            .unwrap_or(false);
        let ids_hk = (
            hk_live.id(),
            hk_game.id(),
            hk_mute.id(),
            hk_deaf.id(),
            hk_clip.id(),
        );
        let (t4, c4) = (tx.clone(), ctx.clone());
        let (t3, c3) = (tx, ctx);
        GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
            if e.state != HotKeyState::Pressed {
                return;
            }
            let cmd = if e.id == ids_hk.0 {
                Cmd::Toggle
            } else if e.id == ids_hk.1 {
                Cmd::SmartShare
            } else if e.id == ids_hk.2 {
                Cmd::ToggleMute
            } else if e.id == ids_hk.3 {
                Cmd::ToggleDeaf
            } else if e.id == ids_hk.4 {
                Cmd::SaveReplay
            } else {
                return;
            };
            let _ = t3.send(cmd);
            c3.request_repaint();
        }));

        let is_server_link = watch_link
            .as_deref()
            .is_some_and(|l| l.to_ascii_lowercase().contains("servidor.html#"));
        let mut cfg = AppConfig::load();
        if is_server_link && let Some(l) = &watch_link {
            cfg.voice_code = l.clone();
        }
        let companion = crate::companion::CompanionServer::start(&cfg.viewer_url, move |req| {
            let _ = t4.send(Cmd::Companion(req));
            c4.request_repaint();
        })
        .map_err(|e| eprintln!("[companion] {e:#}"))
        .ok();
        let mut app = Self {
            gpu: None, // created on first start: keeps the idle tray app light (M5.4)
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
            discord: false,
            cmd_rx,
            tray,
            tray_live: false,
            toggle_item,
            _hotkeys: manager,
            hotkey_ok,
            quitting: false,
            measuring: None,
            copied: None,
            hidden: false,
            idle_hidden: Arc::default(),
            tab: if is_server_link {
                Tab::Voice
            } else if watch_link.is_some() {
                Tab::Watch
            } else {
                Tab::Share
            },
            hist: VecDeque::new(),
            hist_at: Instant::now(),
            watches: Vec::new(),
            focus: 0,
            watch_layout: WatchLayout::Grid,
            spare_views: Vec::new(),
            self_view: VideoView::default(),
            adding: false,
            adding_focus: false,
            add_error: None,
            watch_link: if is_server_link {
                String::new()
            } else {
                watch_link.clone().unwrap_or_default()
            },
            fullscreen: false,
            pip: false,
            show_stats: false,
            last_move: Instant::now(),
            replay_msg: Arc::default(),
            voice: None,
            voice_host: None,
            community: None,
            server_code: String::new(),
            sel_ch: 0,
            chat_heights: Default::default(),
            tr: Default::default(),
            react_pick: None,
            confirm_del: None,
            edit_focus: false,
            drafts: Default::default(),
            unread_ch: Default::default(),
            unread_dm: Default::default(),
            show_settings: false,
            edit_name: String::new(),
            new_channel: String::new(),
            new_channel_voice: false,
            confirm_delete: None,
            dc_token: String::new(),
            dc_guild: String::new(),
            import_rx: None,
            import_status: Arc::default(),
            sound_watch: Default::default(),
            toasts: vec![],
            deaf: false,
            muted_before_deaf: false,
            go_live: false,
            devices: None,
            thumb_tex: Default::default(),
            playing: None,
            video_volume: 1.0,
            stage: false,
            stage_mine: None,
            dm: None,
            friends: false,
            friends_tab: 0,
            friend_code: String::new(),
            editing: None,
            profile_draft: None,
            card: None,
            update: Arc::default(),
            updating: None,
            update_err: None,
            _companion: companion,
            companion_pair: None,
        };
        crate::audio::set_devices(&app.cfg.mic_device, &app.cfg.out_device);
        crate::stun::set_servers(app.cfg.stun_servers.clone());
        crate::update::cleanup();
        {
            let (slot, ctx) = (app.update.clone(), cc.egui_ctx.clone());
            // Re-checks so an app left open still learns of releases (2 req/h, far under GitHub's 60).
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
        // Test hook: start live immediately (used for screenshots/soak tests without clicking).
        if std::env::var_os("INSTSCREEN_AUTOSTART").is_some() {
            app.start();
        }
        // Test hook: open our server on its page (screenshots).
        if std::env::var_os("INSTSCREEN_AUTOSERVER").is_some() {
            app.host_voice(&cc.egui_ctx);
            app.tab = Tab::Voice;
            match std::env::var("INSTSCREEN_AUTOSERVER").as_deref() {
                Ok("settings") => app.show_settings = true,
                Ok("profile") => app.open_profile(),
                Ok("friends") => app.friends = true,
                Ok("golive") => app.go_live = true,
                Ok("share") => app.tab = Tab::Share,
                Ok("chat") => {
                    if let Some(v) = &app.voice {
                        v.post(&voice::Dest::Ch(1), "Olá! Mensagem de teste.");
                        v.post(&voice::Dest::Ch(1), "Uma segunda, com link: https://example.com");
                    }
                }
                _ => {}
            }
        }
        // Opened with a link (`instscreen <link>`) and a saved name: join right away.
        if let Some(link) = watch_link
            && !app.cfg.viewer_name.trim().is_empty()
        {
            if is_server_link {
                app.join_voice(&cc.egui_ctx, &link, None);
            } else {
                app.start_watch(&cc.egui_ctx);
            }
        }
        app
    }

    fn refresh_sources(&mut self, ctx: &egui::Context) {
        self.monitors = capture::monitors().into_iter().map(|(_, s)| s).collect();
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
        let mut apps: Vec<String> = audio::processes()
            .into_iter()
            .map(|(_, _, n)| n)
            .filter(|n| n.to_lowercase().ends_with(".exe") && !is_system_process(n))
            .collect();
        apps.sort_by_key(|a| a.to_lowercase());
        apps.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        self.apps = apps;
        self.discord = audio::discord_pid().is_some();
    }

    fn resolve_source(&self) -> Result<Source, String> {
        match &self.cfg.source {
            SourceChoice::Monitor(i) => self
                .monitors
                .get(*i)
                .or(self.monitors.first())
                .cloned()
                .ok_or("Nenhum monitor encontrado.".into()),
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

    fn webcam_choice(&mut self, ui: &mut egui::Ui) {
        let sel = matches!(self.cfg.source, SourceChoice::Webcam(_));
        let sub = if self.webcams.is_empty() {
            "Nenhuma encontrada"
        } else {
            "Sua câmera"
        };
        if source_row(ui, sel, "Webcam", sub, Thumb::Placeholder(I_WEBCAM)).clicked() && !sel {
            self.cfg.source =
                SourceChoice::Webcam(self.webcams.first().map(|c| c.label()).unwrap_or_default());
        }
    }

    /// Only shown with more than one camera to pick from.
    fn webcam_combo(&mut self, ui: &mut egui::Ui, id: &str) {
        let SourceChoice::Webcam(name) = &mut self.cfg.source else {
            return;
        };
        if self.webcams.len() < 2 {
            return;
        }
        ui.horizontal(|ui| {
            ui.label(muted("Webcam", 13.0));
            egui::ComboBox::from_id_salt(id)
                .width(ui.available_width())
                .selected_text(name.as_str())
                .show_ui(ui, |ui| {
                    for c in &self.webcams {
                        ui.selectable_value(name, c.label(), c.label());
                    }
                });
        });
    }

    fn resolve_audio(&self) -> Result<AudioMode, String> {
        Ok(match &self.cfg.audio {
            AudioChoice::Auto => AudioMode::default_auto(),
            AudioChoice::System => AudioMode::System,
            AudioChoice::Off => AudioMode::Off,
            AudioChoice::App(exe) => AudioMode::Apps(vec![app_audio(exe)?]),
            AudioChoice::Apps(exes) if exes.is_empty() => {
                return Err("Escolha pelo menos um app para o áudio.".into());
            }
            AudioChoice::Apps(exes) => {
                AudioMode::Apps(exes.iter().map(|e| app_audio(e)).collect::<Result<_, _>>()?)
            }
        })
    }

    /// The quality to stream at: a preset, or its resolution with our own bitrate.
    fn preset(&self) -> Preset {
        let p = Preset::ALL[self.cfg.preset].1;
        match self.cfg.custom_kbps {
            0 => p,
            k => Preset { kbps: k.clamp(500, 50_000), ..p },
        }
    }

    /// Starts one more share (the others keep going).
    fn start(&mut self) {
        let source = match self.resolve_source() {
            Ok(s) => s,
            Err(e) => return self.error = Some(e),
        };
        self.start_with_source(source);
    }

    fn start_with_source(&mut self, source: Source) {
        self.error = None;
        if self.gpu.is_none() {
            match Gpu::new() {
                Ok(g) => self.gpu = Some(Arc::new(g)),
                Err(e) => return self.error = Some(format!("Sem GPU compatível com D3D11: {e:#}")),
            }
        }
        let gpu = self.gpu.clone().unwrap();
        let audio = match self.resolve_audio() {
            Ok(a) => a,
            Err(e) => return self.error = Some(e),
        };
        // Sharing from a voice call: the system mix minus our own app, or friends would hear
        // their own voices back on the stream.
        let audio = match audio {
            AudioMode::System | AudioMode::SystemExcept { .. } if self.voice.is_some() => {
                AudioMode::SystemExcept {
                    pid: std::process::id(),
                    name: "instScreen".into(),
                }
            }
            a => a,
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
            }),
            stats_csv: std::env::var("INSTSCREEN_STATS_CSV").ok(),
            cursor: self.cfg.cursor,
            replay_secs: self.cfg.replay_secs,
        };
        self.cfg.save();
        match Session::start(gpu, cfg) {
            Ok(s) => {
                // Logs can end up pasted in a bug report: never the room token.
                eprintln!(
                    "[live] internet: {:?} lan: {:?}",
                    s.internet_link.as_deref().map(redact),
                    s.lan_links.iter().map(|l| redact(l)).collect::<Vec<_>>()
                );
                s.hub.set_private(self.cfg.private_stream);
                self.hist.clear();
                self.sessions.push(s);
                self.session_sources.push(source);
                self.show_share(self.sessions.len() - 1);
                self.split_upload();
                self.adding_share = false;
                self.tab = Tab::Share;
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    /// Restarts the currently focused share with a fresh room token using its original capture source.
    fn restart_current(&mut self) {
        if self.cur < self.sessions.len() {
            let src = self.session_sources[self.cur].clone();
            self.stop_share(self.cur);
            self.start_with_source(src);
        }
    }

    /// 1-click Smart Game Share: grabs the active foreground window (and binds its process audio
    /// automatically), starts streaming, and copies the share link to the clipboard.
    fn start_smart_game(&mut self, ctx: &egui::Context) {
        let Some((src, exe)) = capture::foreground_window() else {
            // No external foreground window (e.g. instScreen itself is focused): fall back to configured source.
            self.start();
            if let Some(link) = self
                .sessions
                .get(self.cur)
                .and_then(|s| s.internet_link.clone())
            {
                ctx.copy_text(link.clone());
                self.copied = Some((link, Instant::now()));
                self.toasts
                    .push(("Transmissão iniciada e link copiado!".into(), Instant::now()));
            }
            return;
        };
        let label = src.label();
        let prev_audio = self.cfg.audio.clone();
        if let Some(exe_name) = exe {
            self.cfg.audio = AudioChoice::Apps(vec![exe_name]);
        }
        self.start_with_source(src);
        self.cfg.audio = prev_audio;
        if let Some(link) = self
            .sessions
            .get(self.cur)
            .and_then(|s| s.internet_link.clone())
        {
            ctx.copy_text(link.clone());
            self.copied = Some((link, Instant::now()));
            self.toasts.push((
                format!("Transmitindo \"{label}\" · link copiado!"),
                Instant::now(),
            ));
        }
    }

    /// Saves the last N seconds of the active stream to an `.mp4` file (zero extra encode cost).
    fn save_replay(&mut self, ctx: &egui::Context) {
        let Some(rb) = self.sessions.get(self.cur).and_then(|s| s.replay.clone()) else {
            self.toasts.push((
                "Ative o Replay (30s ou 60s) em Qualidade para salvar clipes.".into(),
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

    fn toggle_mute(&mut self) {
        let Some(v) = &self.voice else { return };
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        let mic_off = v.muted.load(relaxed);
        let next_muted = !mic_off;
        v.muted.store(next_muted, relaxed);
        if !next_muted && self.deaf {
            self.deaf = false;
            v.set_volume(self.cfg.volume);
        }
        self.sound(if mic_off { Sound::Unmute } else { Sound::Mute });
    }

    fn toggle_deaf(&mut self) {
        let Some(v) = &self.voice else { return };
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        let mic_off = v.muted.load(relaxed);
        let was_deaf = self.deaf;
        self.deaf = !was_deaf;
        if self.deaf {
            self.muted_before_deaf = mic_off;
            v.set_volume(0.0);
            v.muted.store(true, relaxed);
        } else {
            v.set_volume(self.cfg.volume);
            v.muted.store(self.muted_before_deaf, relaxed);
        }
        self.sound(if was_deaf {
            Sound::Undeafen
        } else {
            Sound::Deafen
        });
    }

    fn bookmark_server(&mut self, name: &str, code: &str) {
        let code = code.trim();
        let name = name.trim();
        if code.is_empty() || name.is_empty() {
            return;
        }
        if let Some(entry) = self.cfg.saved_servers.iter_mut().find(|(_, c)| c == code) {
            if entry.0 != name {
                entry.0 = name.to_string();
                self.cfg.save();
            }
            return;
        }
        self.cfg
            .saved_servers
            .insert(0, (name.to_string(), code.to_string()));
        self.cfg.saved_servers.truncate(16);
        self.cfg.save();
    }

    fn set_pip(&mut self, ctx: &egui::Context, on: bool) {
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
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(1040.0, 680.0)));
        }
    }

    /// The shown share stops; the others keep going.
    fn stop(&mut self) {
        if self.cur < self.sessions.len() {
            self.stop_share(self.cur);
        }
    }

    fn stop_share(&mut self, i: usize) {
        self.sessions.remove(i);
        if i < self.session_sources.len() {
            self.session_sources.remove(i);
        }
        self.self_view.clear();
        self.show_share(self.cur.min(self.sessions.len().saturating_sub(1)));
        self.split_upload();
        if self.stage_mine.is_some() {
            self.stage_mine = None;
            self.stage = !self.watches.is_empty();
        }
    }

    fn stop_all(&mut self) {
        self.sessions.clear();
        self.session_sources.clear();
        self.self_view.clear();
        self.stage_mine = None;
        self.adding_share = false;
    }

    /// Shows share `i` on the Transmitir tab (only that one decodes a preview).
    fn show_share(&mut self, i: usize) {
        if i != self.cur {
            self.hist.clear();
            self.self_view.clear();
            for s in &self.sessions {
                s.set_preview(false);
            }
        }
        self.cur = i;
    }

    /// Several shares split the measured upload weighted by active connected viewers.
    fn split_upload(&self) {
        let total = (self.cfg.upload_mbps * 1000.0) as u32;
        let n = self.sessions.len().max(1) as u32;
        if total == 0 || n <= 1 {
            for s in &self.sessions {
                *s.hub.upload_kbps.lock().unwrap() = total;
            }
            return;
        }
        let counts: Vec<u32> = self
            .sessions
            .iter()
            .map(|s| s.hub.peers().iter().filter(|p| p.connected).count() as u32)
            .collect();
        let active_total: u32 = counts.iter().sum();
        for (s, &cnt) in self.sessions.iter().zip(&counts) {
            let share = if active_total == 0 || cnt == 0 {
                total / n
            } else {
                ((total as u64 * cnt as u64) / active_total as u64) as u32
            };
            *s.hub.upload_kbps.lock().unwrap() = share;
        }
    }

    fn effective_stream_vol(&self, volume: f32, muted: bool) -> f32 {
        if muted {
            0.0
        } else {
            (volume * self.cfg.stream_volume).clamp(0.0, 1.0)
        }
    }

    fn sync_watch_volumes(&self) {
        let master = self.cfg.stream_volume.clamp(0.0, 1.0);
        for s in &self.watches {
            let v = if s.muted {
                0.0
            } else {
                (s.volume * master).clamp(0.0, 1.0)
            };
            s.watch.set_volume(v);
        }
    }

    fn open_add_watch(&mut self) {
        if self.watches.iter().any(|s| s.link == self.watch_link.trim()) {
            self.watch_link.clear();
        }
        self.add_error = None;
        self.adding = true;
        self.adding_focus = true;
    }

    fn viewer_display_name(&self) -> String {
        match self.cfg.viewer_name.trim() {
            "" => "Amigo".to_string(),
            n => n.to_string(),
        }
    }

    fn start_watch(&mut self, ctx: &egui::Context) -> bool {
        let link = self.watch_link.trim().to_string();
        if let Some(i) = self.watches.iter().position(|s| s.link == link) {
            if matches!(self.watches[i].watch.phase(), Phase::Ended { .. }) {
                self.reconnect_stream(ctx, i);
            } else {
                self.set_focus(i);
            }
            self.adding = false;
            self.add_error = None;
            self.error = None;
            return true;
        }
        let name = self.viewer_display_name();
        self.cfg.save();
        let c = ctx.clone();
        let initial_vol = self.effective_stream_vol(1.0, false);
        match Watch::start(
            &link,
            &name,
            self.cfg.brokers.clone(),
            initial_vol,
            Arc::new(move || c.request_repaint()),
        ) {
            Ok(watch) => {
                let view = self.spare_views.pop().unwrap_or_default();
                view.clear();
                self.watches.push(Stream {
                    link,
                    watch,
                    view,
                    volume: 1.0,
                    muted: false,
                });
                self.set_focus(self.watches.len() - 1);
                self.adding = false;
                self.add_error = None;
                self.error = None;
                true
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if self.adding {
                    self.add_error = Some(msg);
                } else {
                    self.error = Some(msg);
                }
                false
            }
        }
    }

    /// Reconnects stream `i` in place, keeping its grid position and per-stream audio settings.
    fn reconnect_stream(&mut self, ctx: &egui::Context, i: usize) {
        let Some((link, vol, muted)) = self.watches.get(i).map(|s| (s.link.clone(), s.volume, s.muted)) else {
            return;
        };
        let name = self.viewer_display_name();
        let c = ctx.clone();
        let effective = self.effective_stream_vol(vol, muted);
        match Watch::start(
            &link,
            &name,
            self.cfg.brokers.clone(),
            effective,
            Arc::new(move || c.request_repaint()),
        ) {
            Ok(watch) => {
                if let Some(s) = self.watches.get_mut(i) {
                    s.watch = watch;
                    s.view.clear();
                }
                self.error = None;
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    /// Marks stream `i` as the focused stream without muting the other open screens.
    fn set_focus(&mut self, i: usize) {
        self.focus = i.min(self.watches.len().saturating_sub(1));
    }

    fn solo_stream(&mut self, i: usize) {
        for (j, s) in self.watches.iter_mut().enumerate() {
            s.muted = j != i;
        }
        self.sync_watch_volumes();
    }

    fn unmute_all_streams(&mut self) {
        for s in &mut self.watches {
            s.muted = false;
        }
        self.sync_watch_volumes();
    }

    fn focused(&self) -> Option<&Stream> {
        self.watches.get(self.focus)
    }

    fn close_stream(&mut self, ctx: &egui::Context, i: usize) {
        if i >= self.watches.len() {
            return;
        }
        let s = self.watches.remove(i);
        s.view.clear();
        self.spare_views.push(s.view);
        let f = if self.focus > i {
            self.focus - 1
        } else {
            self.focus
        };
        self.set_focus(f);
        if self.watches.len() <= 1 {
            self.watch_layout = WatchLayout::Grid;
        }
        if self.watches.is_empty() {
            self.adding = false;
            self.add_error = None;
            self.stage = false;
            if self.fullscreen {
                self.fullscreen = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
            if self.pip {
                self.set_pip(ctx, false);
            }
        }
    }

    /// Leaves the focused stream; the next one takes its place.
    fn stop_watch(&mut self, ctx: &egui::Context) {
        if self.focus < self.watches.len() {
            self.close_stream(ctx, self.focus);
        }
    }

    /// Leaves EVERY watched stream (used when hiding to tray, quitting, or "Parar todas").
    fn stop_all_watches(&mut self, ctx: &egui::Context) {
        while !self.watches.is_empty() {
            let s = self.watches.remove(0);
            s.view.clear();
            self.spare_views.push(s.view);
        }
        self.focus = 0;
        self.watch_layout = WatchLayout::Grid;
        self.adding = false;
        self.add_error = None;
        self.stage = false;
        if self.fullscreen {
            self.fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if self.pip {
            self.set_pip(ctx, false);
        }
    }

    /// Name of who shares `link` in the server, if we know.
    fn stream_name(&self, link: &str) -> Option<String> {
        let v = self.voice.as_ref()?;
        let st = v.state();
        for m in &st.members {
            if let Some(pos) = m.streams.iter().position(|s| s.0 == link) {
                return Some(if m.streams.len() > 1 {
                    format!("{} · Tela {}", m.name, pos + 1)
                } else {
                    m.name.clone()
                });
            }
        }
        None
    }

    /// Always-available display label for watched stream `idx`.
    fn stream_label(&self, link: &str, idx: usize) -> String {
        if let Some(n) = self.stream_name(link) {
            return n;
        }
        for (k, s) in self.sessions.iter().enumerate() {
            if s.internet_link.as_deref() == Some(link)
                || s.lan_links.iter().any(|l| l == link)
            {
                return format!("Sua tela {}", k + 1);
            }
        }
        format!("Tela {}", idx + 1)
    }

    /// All currently live streams from non-blocked members in the server: `(label, link, viewers)`.
    fn server_live_streams(&self, st: &voice::State) -> Vec<(String, String, u32)> {
        let mut out = Vec::new();
        for m in &st.members {
            if st.rel.bl.contains(&m.uid) {
                continue;
            }
            for (k, (link, viewers)) in m.streams.iter().enumerate() {
                let label = if m.streams.len() > 1 {
                    format!("{} · Tela {}", m.name, k + 1)
                } else {
                    m.name.clone()
                };
                out.push((label, link.clone(), *viewers));
            }
        }
        out
    }

    fn set_window_visible(&mut self, ctx: &egui::Context, v: bool) {
        self.hidden = !v;
        if !v {
            // Nobody watches a hidden window: stop all streams, self-previews, and chat video.
            self.stop_all_watches(ctx);
            for s in &self.sessions {
                s.set_preview(false);
            }
            self.self_view.clear();
            self.playing = None;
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

    fn voice_name(&self) -> String {
        match self.cfg.viewer_name.trim() {
            "" => "Amigo".to_string(),
            n => n.to_string(),
        }
    }

    fn host_voice(&mut self, ctx: &egui::Context) {
        self.leave_voice();
        let com = Arc::new(Mutex::new(Community::load()));
        // We host: only we can server-mute, kick, ban (and delete anyone's channel messages).
        com.lock().unwrap().owner = crate::community::uid(&self.cfg.auth);
        self.edit_name = com.lock().unwrap().name.clone();
        match VoiceHost::start_with_url(
            crate::voice_host::DEFAULT_PORT,
            self.cfg.brokers.clone(),
            self.cfg.viewer_url.clone(),
            com.clone(),
        ) {
            Ok(h) => {
                let (code, local) = (h.code(), h.local_addr());
                self.voice_host = Some(h);
                self.community = Some(com);
                self.join_voice(ctx, &code, Some(local));
            }
            Err(e) => self.error = Some(format!("Não deu para abrir o servidor: {e:#}")),
        }
    }

    /// Rotates the hosted server's invite token, invalidating old invite links immediately.
    fn rotate_server_invite(&mut self, ctx: &egui::Context) {
        let Some(com) = self.community.clone() else {
            return;
        };
        com.lock().unwrap().rotate_token();
        self.voice = None;
        self.voice_host = None;
        self.chat_heights.clear();
        self.thumb_tex.clear();
        self.playing = None;
        self.sound_watch = Default::default();
        match VoiceHost::start_with_url(
            crate::voice_host::DEFAULT_PORT,
            self.cfg.brokers.clone(),
            self.cfg.viewer_url.clone(),
            com.clone(),
        ) {
            Ok(h) => {
                let (code, local) = (h.code(), h.local_addr());
                self.voice_host = Some(h);
                self.community = Some(com);
                self.join_voice(ctx, &code, Some(local));
                self.toasts
                    .push(("Novo convite gerado (o anterior foi invalidado).".into(), Instant::now()));
            }
            Err(e) => self.error = Some(format!("Não deu para reabrir o servidor: {e:#}")),
        }
    }

    fn join_voice(&mut self, ctx: &egui::Context, code: &str, local: Option<std::net::SocketAddr>) {
        self.cfg.save();
        let c = ctx.clone();
        match Voice::join(
            code,
            &self.voice_name(),
            &self.cfg.auth,
            self.cfg.brokers.clone(),
            local,
            voice::Mic::Device,
            self.cfg.volume,
            Arc::new(move || c.request_repaint()),
            None,
        ) {
            Ok(v) => {
                v.set_profile(voice::Profile {
                    name: self.voice_name(),
                    bio: self.cfg.bio.clone(),
                    av: None,
                    st: self.cfg.status.clone(),
                });
                if std::path::Path::new(&self.cfg.avatar).is_file() {
                    v.set_avatar(self.cfg.avatar.clone().into());
                }
                v.set_audio_processing(
                    self.cfg.vad_threshold,
                    self.cfg.ptt_mode,
                    self.cfg.ptt_vk,
                    self.cfg.mic_gain,
                );
                self.voice = Some(v);
                self.server_code = code.to_string();
                self.error = None;
            }
            Err(e) => {
                self.error = Some(format!("{e:#}"));
                self.voice_host = None;
                self.community = None;
            }
        }
    }

    fn leave_voice(&mut self) {
        self.voice = None;
        self.chat_heights.clear();
        self.thumb_tex.clear();
        self.playing = None;
        self.unread_ch.clear();
        self.unread_dm.clear();
        self.drafts.clear();
        self.voice_host = None;
        self.community = None;
        self.show_settings = false;
        self.sound_watch = Default::default();
        self.deaf = false;
        self.muted_before_deaf = false;
        self.stage = false;
        self.stage_mine = None;
        self.dm = None;
        self.friends = false;
        self.editing = None;
        self.card = None;
        self.profile_draft = None;
    }

    fn sound(&self, s: crate::sounds::Sound) {
        if self.cfg.sounds {
            crate::sounds::play(s);
        }
    }

    fn copy(&mut self, ui: &egui::Ui, text: &str) {
        ui.ctx().copy_text(text.to_string());
        self.copied = Some((text.to_string(), Instant::now()));
    }

    fn was_copied(&self, text: &str) -> bool {
        self.copied
            .as_ref()
            .is_some_and(|(t, at)| t == text && at.elapsed() < Duration::from_secs(2))
    }
}

/// One app whose sound goes on the stream (its process tree), checked first.
fn app_audio(exe: &str) -> Result<(u32, String), String> {
    let pid = audio::root_pid(exe).ok_or(format!("{exe} não está aberto."))?;
    let fake = audio::adopted(pid);
    if !fake.is_empty() {
        return Err(format!(
            "O Windows confundiu o {exe} com o \"pai\" de {} (número de processo \
             reaproveitado): o áudio deles vazaria junto. Feche e abra o {exe} de novo.",
            fake.join(", ")
        ));
    }
    Ok((pid, exe.trim_end_matches(".exe").to_string()))
}

fn is_system_process(n: &str) -> bool {
    const SKIP: [&str; 14] = [
        "svchost.exe",
        "csrss.exe",
        "conhost.exe",
        "dllhost.exe",
        "runtimebroker.exe",
        "searchhost.exe",
        "sihost.exe",
        "smss.exe",
        "wininit.exe",
        "winlogon.exe",
        "services.exe",
        "lsass.exe",
        "fontdrvhost.exe",
        "instscreen.exe",
    ];
    SKIP.iter().any(|s| s.eq_ignore_ascii_case(n))
}

// ---------- look ----------

/// Archivo (bundled, OFL) for text, its SemiExpanded Bold for titles and numbers; Consolas and
/// the Segoe icon font come from the Windows fonts folder. egui's fonts stay as fallbacks.
fn fonts(ctx: &egui::Context) {
    let mut f = egui::FontDefinitions::default();
    for (key, bytes) in [
        ("ui", &include_bytes!("../assets/fonts/Archivo-Regular.ttf")[..]),
        ("sb", &include_bytes!("../assets/fonts/Archivo-SemiBold.ttf")[..]),
        ("disp", &include_bytes!("../assets/fonts/ArchivoSemiExpanded-Bold.ttf")[..]),
    ] {
        f.font_data
            .insert(key.into(), Arc::new(egui::FontData::from_static(bytes)));
    }
    let dir = std::path::PathBuf::from(std::env::var("WINDIR").unwrap_or("C:\\Windows".into()))
        .join("Fonts");
    let mut load = |key: &str, file: &str| match std::fs::read(dir.join(file)) {
        Ok(b) => {
            f.font_data
                .insert(key.into(), Arc::new(egui::FontData::from_owned(b)));
            true
        }
        Err(_) => false,
    };
    let mono = load("mono", "consola.ttf");
    let icon = load("icons", "SegoeIcons.ttf") || load("icons", "segmdl2.ttf");
    let base = f.families[&FontFamily::Proportional].clone();
    f.families
        .get_mut(&FontFamily::Proportional)
        .unwrap()
        .insert(0, "ui".into());
    if mono {
        f.families
            .get_mut(&FontFamily::Monospace)
            .unwrap()
            .insert(0, "mono".into());
    }
    for (name, first) in [("sb", "sb"), ("disp", "disp")] {
        let mut fam = base.clone();
        fam.insert(0, first.into());
        f.families.insert(FontFamily::Name(name.into()), fam);
    }
    let mut ic = base.clone();
    if icon {
        ic.insert(0, "icons".into());
    }
    f.families.insert(FontFamily::Name("icons".into()), ic);
    ctx.set_fonts(f);
}

fn icons() -> FontFamily {
    FontFamily::Name("icons".into())
}

fn semibold() -> FontFamily {
    FontFamily::Name("sb".into())
}

/// Titles, the clocks and the meter values.
fn display() -> FontFamily {
    FontFamily::Name("disp".into())
}

/// Button text where Private Use Area chars (icons) use the icon font and the rest is semibold.
fn rich(text: &str, size: f32, color: Color32) -> egui::text::LayoutJob {
    let mut j = egui::text::LayoutJob::default();
    for c in text.chars() {
        let family = if ('\u{E000}'..='\u{F8FF}').contains(&c) {
            icons()
        } else {
            semibold()
        };
        j.append(
            &c.to_string(),
            0.0,
            egui::TextFormat {
                font_id: FontId::new(size, family),
                color,
                valign: egui::Align::Center,
                ..Default::default()
            },
        );
    }
    j
}

/// Semibold text.
fn sb(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into()).size(size).family(semibold())
}

/// Title text (semi-expanded bold).
fn dt(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into()).size(size).family(display())
}

fn muted(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into()).size(size).color(MUT)
}

fn icon(glyph: &str, size: f32, color: Color32) -> RichText {
    RichText::new(glyph).family(icons()).size(size).color(color)
}

fn style(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = S1;
    v.window_stroke = Stroke::new(1.0, LINE);
    v.extreme_bg_color = INPUT;
    v.faint_bg_color = S2;
    v.override_text_color = Some(TX);
    v.selection.bg_fill = Color32::from_rgb(0x5C, 0x45, 0x1C);
    v.selection.stroke = Stroke::new(1.0, ACC);
    v.slider_trailing_fill = true;
    v.widgets.inactive.bg_fill = S2;
    v.widgets.inactive.weak_bg_fill = S2;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, LINE);
    v.widgets.hovered.bg_fill = S3;
    v.widgets.hovered.weak_bg_fill = S3;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x46, 0x4C, 0x55));
    v.widgets.active.bg_fill = S3;
    v.widgets.active.weak_bg_fill = S3;
    v.widgets.active.bg_stroke = Stroke::new(1.0, ACC);
    v.widgets.open.bg_fill = S2;
    v.widgets.open.weak_bg_fill = S2;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    v.hyperlink_color = ACC;
    for w in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
        &mut v.widgets.noninteractive,
    ] {
        w.corner_radius = CornerRadius::same(4);
    }
    v.menu_corner_radius = CornerRadius::same(6);
    v.window_corner_radius = CornerRadius::same(6);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.style_mut_of(egui::Theme::Dark, |s| {
        use egui::TextStyle::*;
        s.spacing.item_spacing = Vec2::new(10.0, 10.0);
        s.spacing.button_padding = Vec2::new(12.0, 7.0);
        s.spacing.interact_size.y = 34.0;
        s.spacing.slider_width = 140.0;
        s.text_styles = [
            (Small, FontId::proportional(12.0)),
            (Body, FontId::proportional(14.0)),
            (Button, FontId::new(13.5, semibold())),
            (Heading, FontId::new(26.0, display())),
            (Monospace, FontId::monospace(13.0)),
        ]
        .into();
    });
}

/// A rack section: muted title (+ optional note), its content, a hairline under it.
fn section<R>(
    ui: &mut egui::Ui,
    title: &str,
    note: &str,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let full = ui.max_rect().x_range();
    let r = egui::Frame::new()
        .inner_margin(Margin::symmetric(18, 16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(dt(title, 13.0).color(MUT));
                if !note.is_empty() {
                    ui.add(egui::Label::new(muted(note, 12.0).color(DIM)).truncate());
                }
            });
            add(ui)
        });
    ui.painter()
        .hline(full, r.response.rect.bottom(), Stroke::new(1.0, LINE));
    r.inner
}

/// A dark "monitor" frame: the preview and the watch page live inside one.
fn screen(ui: &egui::Ui, r: Rect, border: Stroke) {
    ui.painter().rect_filled(r, 6, SCREEN);
    ui.painter()
        .rect_stroke(r, 6, border, egui::StrokeKind::Inside);
}

/// A small label in a screen's top-left corner ("PRÉVIA", "AO VIVO").
fn screen_tag(ui: &egui::Ui, r: Rect, text: &str, fill: Color32) {
    let g = ui
        .painter()
        .layout_no_wrap(text.into(), FontId::new(11.0, display()), Color32::WHITE);
    let tag = Rect::from_min_size(r.min + vec2(12.0, 12.0), g.size() + vec2(16.0, 8.0));
    ui.painter().rect_filled(tag, 3, fill);
    ui.painter()
        .galley(tag.min + vec2(8.0, 4.0), g, Color32::WHITE);
}

enum Thumb<'a> {
    Tex(&'a egui::TextureHandle),
    Placeholder(&'a str),
}

/// A source in the rack: thumbnail, name, detail, radio. Selected = raised + amber bar.
fn source_row(
    ui: &mut egui::Ui,
    selected: bool,
    title: &str,
    sub: &str,
    thumb: Thumb,
) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 56.0), Sense::click());
    let p = ui.painter();
    if selected || resp.hovered() {
        p.rect_filled(r, 4, S2);
    }
    if selected {
        p.rect_stroke(r, 4, Stroke::new(1.0, LINE), egui::StrokeKind::Inside);
        p.rect_filled(
            Rect::from_min_size(r.left_top() + vec2(0.0, 9.0), vec2(3.0, r.height() - 18.0)),
            2,
            ACC,
        );
    }
    let th = Rect::from_min_size(r.left_top() + vec2(8.0, 7.0), vec2(74.0, 42.0));
    match thumb {
        Thumb::Tex(t) => egui::Image::new(t).corner_radius(3).paint_at(ui, th),
        Thumb::Placeholder(glyph) => {
            p.rect_filled(th, 3, S3);
            p.text(
                th.center(),
                Align2::CENTER_CENTER,
                glyph,
                FontId::new(18.0, icons()),
                DIM,
            );
        }
    }
    let x = th.right() + 12.0;
    let room = r.right() - 34.0 - x;
    let line = |text: &str, font: FontId, color: Color32| {
        let mut job = egui::text::LayoutJob::simple_singleline(text.into(), font, color);
        job.wrap = egui::text::TextWrapping::truncate_at_width(room.max(20.0));
        ui.painter().layout_job(job)
    };
    let t = line(title, FontId::new(13.5, semibold()), TX);
    let s = line(sub, FontId::proportional(12.0), MUT);
    let y = r.center().y - (t.size().y + s.size().y) / 2.0;
    ui.painter().galley(pos2(x, y), t.clone(), TX);
    ui.painter().galley(pos2(x, y + t.size().y), s, MUT);
    let dot = pos2(r.right() - 18.0, r.center().y);
    if selected {
        ui.painter().circle_filled(dot, 8.0, ACC);
        ui.painter().circle_filled(dot, 4.5, S2);
        ui.painter().circle_filled(dot, 3.0, ACC);
    } else {
        ui.painter().circle_stroke(dot, 7.5, Stroke::new(1.5, DIM));
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, title));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// How many friends fit: one slot per viewer allowed, amber when the upload covers it.
fn slots(ui: &mut egui::Ui, fit: usize, total: usize) {
    let (r, _) = ui.allocate_exact_size(vec2(total as f32 * 26.0 - 4.0, 8.0), Sense::hover());
    for i in 0..total {
        let s = Rect::from_min_size(r.min + vec2(i as f32 * 26.0, 0.0), vec2(22.0, 8.0));
        ui.painter()
            .rect_filled(s, 2, if i < fit { ACC } else { S3 });
    }
}

fn primary(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(rich(text, 14.5, INK))
            .fill(ACC)
            .stroke(Stroke::NONE)
            .min_size(vec2(0.0, 44.0))
            .corner_radius(4),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn ghost(ui: &mut egui::Ui, text: &str, h: f32) -> egui::Response {
    ui.add(
        egui::Button::new(rich(text, 13.5, TX))
            .fill(S2)
            .stroke(Stroke::new(1.0, LINE))
            .min_size(vec2(0.0, h))
            .corner_radius(4),
    )
}

/// Red-tinted button: stop, leave. `h` 44 for the main action, smaller in bars.
fn danger(ui: &mut egui::Ui, text: &str, h: f32) -> egui::Response {
    ui.add(
        egui::Button::new(rich(text, if h >= 44.0 { 14.5 } else { 13.5 }, LIVE_TX))
            .fill(LIVE_BG)
            .stroke(Stroke::new(1.0, LIVE_LINE))
            .min_size(vec2(0.0, h))
            .corner_radius(4),
    )
}

/// A toggle that reads as pressed when on (light fill).
fn toggle(ui: &mut egui::Ui, on: bool, text: &str, h: f32) -> egui::Response {
    let r = ui.add(
        egui::Button::new(rich(text, 13.5, if on { BG } else { TX }))
            .fill(if on { TX } else { S2 })
            .stroke(Stroke::new(1.0, if on { TX } else { LINE }))
            .min_size(vec2(h, h))
            .corner_radius(4),
    );
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, on, text));
    r
}

/// Segmented control: one bordered strip, equal segments, the selected one amber.
fn segmented(ui: &mut egui::Ui, labels: &[&str], sel: &mut usize) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::hover());
    let n = labels.len();
    let w = rect.width() / n as f32;
    for (i, l) in labels.iter().enumerate() {
        let r = Rect::from_min_size(rect.min + vec2(i as f32 * w, 0.0), vec2(w, rect.height()));
        let resp = ui
            .interact(r, ui.scope_id().with(("seg", labels[0], i)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let on = *sel == i;
        let (l4, r4) = (if i == 0 { 4 } else { 0 }, if i + 1 == n { 4 } else { 0 });
        let cr = CornerRadius {
            nw: l4,
            sw: l4,
            ne: r4,
            se: r4,
        };
        let fill = if on {
            ACC
        } else if resp.hovered() {
            S2
        } else {
            INPUT
        };
        let p = ui.painter();
        p.rect_filled(r, cr, fill);
        if i > 0 {
            p.vline(r.left(), r.y_range(), Stroke::new(1.0, LINE));
        }
        p.text(
            r.center(),
            Align2::CENTER_CENTER,
            *l,
            FontId::new(12.5, semibold()),
            if on {
                INK
            } else if resp.hovered() {
                TX
            } else {
                MUT
            },
        );
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, on, *l));
        if resp.clicked() {
            *sel = i;
        }
    }
    ui.painter()
        .rect_stroke(rect, 4, Stroke::new(1.0, LINE), egui::StrokeKind::Inside);
}

/// "AO VIVO" tag with a breathing dot (only shown over video, which repaints anyway).
fn live_pill(ui: &mut egui::Ui, text: &str) {
    let t = ui.input(|i| i.time) as f32;
    let a = 0.5 + 0.5 * (t * 2.6).sin();
    egui::Frame::new()
        .fill(LIVE)
        .corner_radius(3)
        .inner_margin(Margin::symmetric(9, 4))
        .show(ui, |ui| {
            ui.spacing_mut().interact_size.y = 16.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                ui.painter()
                    .circle_filled(r.center(), 2.5 + 1.5 * a, Color32::WHITE);
                ui.label(dt(text, 11.5).color(Color32::WHITE));
            });
        });
    ui.ctx().request_repaint_after(Duration::from_millis(80));
}

fn avatar_color(name: &str) -> Color32 {
    let h = name
        .bytes()
        .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    AVATARS[h as usize % AVATARS.len()]
}

fn avatar(ui: &mut egui::Ui, name: &str, size: f32) -> Rect {
    let (r, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let c = avatar_color(name);
    ui.painter()
        .circle_filled(r.center(), size / 2.0, c.gamma_multiply(0.2));
    let initial: String = name.chars().next().unwrap_or('?').to_uppercase().collect();
    ui.painter().text(
        r.center(),
        Align2::CENTER_CENTER,
        initial,
        FontId::new(size * 0.44, display()),
        c,
    );
    r
}

/// A channel in the channel list. Selected = raised + amber bar on the left, optional unread badge.
fn channel_row_badge(
    ui: &mut egui::Ui,
    selected: bool,
    glyph: &str,
    name: &str,
    unread: usize,
) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
    let p = ui.painter();
    if selected || resp.hovered() {
        p.rect_filled(r, 4, S2);
    }
    if selected {
        p.rect_filled(
            Rect::from_min_size(r.left_top(), vec2(3.0, r.height())),
            CornerRadius {
                nw: 4,
                sw: 4,
                ne: 0,
                se: 0,
            },
            ACC,
        );
    }
    let family = if glyph == "#" {
        FontFamily::Proportional
    } else {
        icons()
    };
    p.text(
        r.left_center() + vec2(12.0, 0.0),
        Align2::LEFT_CENTER,
        glyph,
        FontId::new(15.0, family),
        DIM,
    );
    p.text(
        r.left_center() + vec2(32.0, 0.0),
        Align2::LEFT_CENTER,
        name,
        FontId::new(14.0, semibold()),
        if selected || unread > 0 { TX } else { MUT },
    );
    if unread > 0 && !selected {
        let txt = if unread > 99 { "99+".into() } else { unread.to_string() };
        let g = p.layout_no_wrap(txt, FontId::new(11.0, display()), INK);
        let w = (g.size().x + 10.0).max(18.0);
        let pill = Rect::from_center_size(pos2(r.right() - w / 2.0 - 6.0, r.center().y), vec2(w, 16.0));
        p.rect_filled(pill, 8, ACC);
        p.galley(pill.center() - g.size() / 2.0, g, INK);
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, name));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn channel_row(ui: &mut egui::Ui, selected: bool, glyph: &str, name: &str) -> egui::Response {
    channel_row_badge(ui, selected, glyph, name, 0)
}

/// Someone inside a voice channel: small avatar (green ring while speaking), mic state, "AO VIVO".
/// Clicking a streaming member opens their screen.
fn voice_member(
    ui: &mut egui::Ui,
    name: &str,
    speaking: bool,
    mic_off: bool,
    live: Option<u32>,
    silenced_for_me: bool,
) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
    let p = ui.painter();
    if resp.hovered() {
        p.rect_filled(r, 4, S2);
    }
    let c = r.left_center() + vec2(42.0, 0.0);
    let col = avatar_color(name);
    p.circle_filled(c, 11.0, col.gamma_multiply(0.2));
    let initial: String = name.chars().next().unwrap_or('?').to_uppercase().collect();
    p.text(
        c,
        Align2::CENTER_CENTER,
        initial,
        FontId::new(10.0, display()),
        col,
    );
    if speaking {
        p.circle_stroke(c, 13.5, Stroke::new(1.8, OK));
    }
    p.text(
        c + vec2(20.0, 0.0),
        Align2::LEFT_CENTER,
        name,
        FontId::new(13.0, FontFamily::Proportional),
        if speaking { TX } else { MUT },
    );
    let mut x = r.right() - 6.0;
    if let Some(n) = live {
        // "AO VIVO" and, once someone watches, how many.
        let text = if n > 0 { format!("AO VIVO · {n}") } else { "AO VIVO".to_string() };
        let w = if n > 0 { 70.0 } else { 50.0 };
        let pill = Rect::from_min_max(
            pos2(x - w, r.center().y - 8.0),
            pos2(x, r.center().y + 8.0),
        );
        p.rect_filled(pill, 3, LIVE);
        p.text(
            pill.center(),
            Align2::CENTER_CENTER,
            text,
            FontId::new(9.5, display()),
            Color32::WHITE,
        );
        x -= w + 6.0;
    }
    if mic_off {
        p.text(
            pos2(x, r.center().y),
            Align2::RIGHT_CENTER,
            I_MUTED,
            FontId::new(12.0, icons()),
            LIVE,
        );
        x -= 18.0;
    }
    if silenced_for_me {
        p.text(
            pos2(x, r.center().y),
            Align2::RIGHT_CENTER,
            "\u{E74F}",
            FontId::new(12.0, icons()),
            DIM,
        );
    }
    let resp = if live.is_some() {
        resp.on_hover_text("Assistir a tela · botão direito: volume, mutar, perfil")
            .on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp.on_hover_text("Botão direito: volume, mutar, perfil")
    };
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, name));
    resp
}

/// Status color: online, away, busy, invisible/offline.
fn status_color(st: &str) -> Color32 {
    match st {
        "idle" => WARN,
        "dnd" => LIVE,
        "inv" | "off" => DIM,
        _ => OK,
    }
}

fn status_label(st: &str) -> &'static str {
    match st {
        "idle" => "ausente",
        "dnd" => "não perturbe",
        "inv" => "invisível",
        "off" => "offline",
        _ => "online",
    }
}

/// A small status light at the bottom right of an avatar.
fn status_dot(ui: &egui::Ui, face: Rect, st: &str) {
    let c = face.right_bottom() - vec2(face.width() * 0.15, face.height() * 0.15);
    let r = (face.width() * 0.17).max(4.0);
    ui.painter().circle_filled(c, r + 2.0, S1);
    ui.painter().circle_filled(c, r, status_color(st));
}

/// A centered dialog: normal-size title, padding inside (egui's default window frame is tight).
/// Fixed width clamped to the app window, scrolls when taller than it: an auto-sized
/// egui window reports the whole screen as `available_width`, so content sized from it
/// would widen the dialog past the app's edges.
fn dialog<'a>(ctx: &egui::Context, title: &str, open: &'a mut bool, width: f32) -> egui::Window<'a> {
    let screen = ctx.content_rect();
    let w = width.min(screen.width() - 80.0); // 80 = margins + the frame's 2×18 padding
    egui::Window::new(dt(title, 17.0))
        .min_width(w)
        .max_width(w)
        .max_height(screen.height() - 140.0)
        .vscroll(true)
        .open(open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .frame(
            egui::Frame::new()
                .fill(S1)
                .stroke(Stroke::new(1.0, LINE))
                .corner_radius(6)
                .inner_margin(18)
                .shadow(egui::Shadow {
                    offset: [0, 16],
                    blur: 40,
                    spread: 0,
                    color: Color32::from_black_alpha(140),
                }),
        )
}

/// A room link without its secret (`t=` and everything after it).
fn redact(link: &str) -> String {
    match link.find("t=") {
        Some(i) => format!("{}t=…", &link[..i]),
        None => link.to_string(),
    }
}

fn fmt_size(b: u64) -> String {
    match b {
        b if b >= 1024 * 1024 => format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)),
        b if b >= 1024 => format!("{} KB", b / 1024),
        b => format!("{b} bytes"),
    }
}

/// Opens a downloaded attachment with its default app (callers only pass media/documents), or
/// shows it selected in Explorer.
fn open_path(path: &std::path::Path, select: bool) {
    let mut c = std::process::Command::new("explorer");
    if select {
        c.arg(format!("/select,{}", path.display()));
    } else {
        c.arg(path);
    }
    let _ = c.spawn();
}

/// Windows' own "open file" dialog.
fn pick_file() -> Option<std::path::PathBuf> {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH};
    unsafe {
        let d: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let _ = d.SetTitle(windows::core::w!("Enviar arquivo (até 25 MB)"));
        d.Show(None).ok()?;
        let p = d.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(std::path::PathBuf::from)
    }
}

/// Splits a message into (is_link, piece). Only http(s) links: a message from someone else must
/// never launch file:, ms-settings: or other protocol handlers.
fn split_links(text: &str) -> Vec<(bool, &str)> {
    let mut out = vec![];
    let mut rest = text;
    while let Some(start) = ["https://", "http://"]
        .iter()
        .filter_map(|p| rest.find(p))
        .min()
    {
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"'))
            .unwrap_or(tail.len());
        // Sentence punctuation right after a link isn't part of it.
        let url = tail[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '\'']);
        if url
            .split_once("://")
            .is_some_and(|(_, host)| !host.is_empty())
        {
            if start > 0 {
                out.push((false, &rest[..start]));
            }
            out.push((true, url));
            rest = &tail[url.len()..];
        } else {
            out.push((false, &rest[..start + end])); // a bare "https://"
            rest = &tail[end..];
        }
    }
    if !rest.is_empty() {
        out.push((false, rest));
    }
    out
}

/// A chat message: plain text with clickable http(s) links.
fn msg_text(ui: &mut egui::Ui, text: &str) {
    let parts = split_links(text);
    if !parts.iter().any(|p| p.0) {
        ui.add(egui::Label::new(RichText::new(text).size(14.0).color(TX)).wrap());
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for (link, piece) in parts {
            if link {
                ui.hyperlink_to(RichText::new(piece).size(14.0), piece)
                    .on_hover_text(format!("Abrir no navegador: {piece}"));
            } else {
                ui.add(egui::Label::new(RichText::new(piece).size(14.0).color(TX)).wrap());
            }
        }
    });
}

fn local_time(unix: u64) -> String {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let ticks = unix
        .saturating_add(11_644_473_600)
        .saturating_mul(10_000_000); // 1601 epoch, 100 ns
    let ft = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err()
            || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err()
        {
            return String::new();
        }
    }
    format!(
        "{:02}/{:02} {:02}:{:02}",
        local.wDay, local.wMonth, local.wHour, local.wMinute
    )
}

/// 0 = connecting, 1 = bad, 2 = ok, 3 = great.
fn signal_level(connected: bool, rtt: Option<u32>, loss: Option<f32>) -> u8 {
    let (rtt, loss) = (rtt.unwrap_or(0), loss.unwrap_or(0.0));
    if !connected {
        0
    } else if loss > 5.0 || rtt > 250 {
        1
    } else if loss > 1.0 || rtt > 120 {
        2
    } else {
        3
    }
}

fn signal_bars(ui: &mut egui::Ui, level: u8) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(18.0, 16.0), Sense::hover());
    let c = match level {
        0 => DIM,
        1 => WARN,
        _ => OK,
    };
    for i in 0..3u8 {
        let h = 6.0 + i as f32 * 4.0;
        let x = r.left() + i as f32 * 6.0;
        let bar = Rect::from_min_max(pos2(x, r.bottom() - h), pos2(x + 4.0, r.bottom()));
        ui.painter()
            .rect_filled(bar, 1.5, if i < level { c } else { S3 });
    }
    resp
}

/// 60 s sparkline in `r`, scaled to its own peak.
fn sparkline(ui: &egui::Ui, r: Rect, series: &[f32], color: Color32) {
    if series.len() < 2 {
        ui.painter()
            .hline(r.x_range(), r.bottom() - 1.0, Stroke::new(1.0, LINE));
        return;
    }
    let max = series.iter().cloned().fold(0.0f32, f32::max).max(1e-3) * 1.15;
    let step = r.width() / 59.0;
    let n = series.len();
    let pts: Vec<_> = series
        .iter()
        .enumerate()
        .map(|(i, v)| {
            pos2(
                r.right() - (n - 1 - i) as f32 * step,
                r.bottom() - (v / max).clamp(0.0, 1.0) * r.height(),
            )
        })
        .collect();
    ui.painter().line(pts, Stroke::new(1.6, color));
}

/// A meter in the live transport bar: divider, label over value, sparkline.
fn meter(ui: &mut egui::Ui, label: &str, value: String, series: &[f32], color: Color32) {
    let (d, _) = ui.allocate_exact_size(vec2(1.0, 40.0), Sense::hover());
    ui.painter()
        .vline(d.center().x, d.y_range(), Stroke::new(1.0, LINE));
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.label(muted(label, 11.5));
        ui.label(dt(value, 15.5));
    });
    let (r, _) = ui.allocate_exact_size(vec2(72.0, 28.0), Sense::hover());
    sparkline(ui, r, series, color);
}

/// Brand mark: amber tile with a monitor glyph, drawn in code like the tray icon.
fn logo(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, 5, ACC);
    let screen = Rect::from_center_size(r.center() - vec2(0.0, 2.0), vec2(14.0, 10.0));
    p.rect_stroke(screen, 2, Stroke::new(2.0, INK), egui::StrokeKind::Middle);
    p.line_segment(
        [
            pos2(r.center().x - 3.5, r.bottom() - 6.0),
            pos2(r.center().x + 3.5, r.bottom() - 6.0),
        ],
        Stroke::new(2.0, INK),
    );
    ui.add_space(-2.0);
    ui.label(dt("instScreen", 16.0));
}

fn hms(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// A tab in the top bar: full bar height, amber underline when selected, status dot.
fn tab(ui: &mut egui::Ui, selected: bool, label: &str, dot: Option<Color32>) -> egui::Response {
    let g = ui
        .painter()
        .layout_no_wrap(label.into(), FontId::new(14.0, semibold()), TX);
    let w = g.size().x + 32.0 + if dot.is_some() { 14.0 } else { 0.0 };
    let (r, resp) = ui.allocate_exact_size(vec2(w, ui.available_height()), Sense::click());
    let p = ui.painter();
    let c = if selected || resp.hovered() { TX } else { MUT };
    p.galley(pos2(r.left() + 16.0, r.center().y - g.size().y / 2.0), g, c);
    if let Some(d) = dot {
        p.circle_filled(pos2(r.right() - 20.0, r.center().y), 3.0, d);
    }
    if selected {
        p.rect_filled(
            Rect::from_min_max(pos2(r.left(), r.bottom() - 2.0), r.right_bottom()),
            0,
            ACC,
        );
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, selected, label));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A button in the call bar: icon + label (icon only when narrow); `on` = red (muted, leave).
fn call_button(ui: &mut egui::Ui, glyph: &str, label: Option<&str>, on: bool) -> egui::Response {
    let text = match label {
        Some(l) => format!("{glyph}  {l}"),
        None => glyph.to_string(),
    };
    ui.add(
        egui::Button::new(rich(&text, 13.5, if on { LIVE_TX } else { TX }))
            .fill(if on { LIVE_BG } else { S2 })
            .stroke(Stroke::new(1.0, if on { LIVE_LINE } else { LINE }))
            .min_size(vec2(40.0, 40.0))
            .corner_radius(4),
    )
}

/// Icon + bold + muted facts in one row; only the bold part when narrow.
fn facts_row(ui: &mut egui::Ui, items: &[(&str, &str, &str)]) {
    let full = ui.available_width() > 720.0;
    ui.spacing_mut().item_spacing.x = 6.0;
    for (k, (g, b, s)) in items.iter().enumerate() {
        if k > 0 {
            ui.add_space(18.0);
        }
        ui.label(icon(g, 14.0, ACC));
        ui.label(sb(*b, 13.0));
        if full {
            ui.label(muted(*s, 13.0));
        }
    }
}

/// The amber glyph tile on the lobby's two halves.
fn lobby_icon(ui: &mut egui::Ui, glyph: &str) {
    let (r, _) = ui.allocate_exact_size(vec2(42.0, 42.0), Sense::hover());
    ui.painter().rect_filled(r, 6, S2);
    ui.painter().text(
        r.center(),
        Align2::CENTER_CENTER,
        glyph,
        FontId::new(19.0, icons()),
        ACC,
    );
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                Cmd::Toggle => {
                    if !self.sessions.is_empty() {
                        self.stop_all();
                    } else {
                        self.start();
                        if let Some(link) = self
                            .sessions
                            .get(self.cur)
                            .and_then(|s| s.internet_link.clone())
                        {
                            ctx.copy_text(link.clone());
                            self.copied = Some((link, Instant::now()));
                        }
                        if self.error.is_some() {
                            self.set_window_visible(ctx, true); // show what went wrong
                        }
                    }
                }
                Cmd::SmartShare => {
                    self.start_smart_game(ctx);
                    if self.error.is_some() {
                        self.set_window_visible(ctx, true);
                    }
                }
                Cmd::ToggleMute => self.toggle_mute(),
                Cmd::ToggleDeaf => self.toggle_deaf(),
                Cmd::SaveReplay => self.save_replay(ctx),
                Cmd::Show => self.set_window_visible(ctx, true),
                Cmd::Quit => {
                    self.quitting = true;
                    if let Some((_, tx)) = self.companion_pair.take() {
                        let _ = tx.send(Err("O app foi fechado.".into()));
                    }
                    self.stop_all();
                    self.watches.clear();
                    self.leave_voice();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Cmd::Companion(req) => self.handle_companion(ctx, req),
            }
        }
        if let Some(msg) = self.replay_msg.lock().unwrap().take() {
            self.toasts.push((msg, Instant::now()));
        }
        // A share that ended by itself (its window closed...): say why, keep the others.
        if let Some(i) = self.sessions.iter().position(|s| s.is_stopped()) {
            self.error = self.sessions[i]
                .end_reason
                .lock()
                .unwrap()
                .clone()
                .or(Some("A transmissão parou.".into()));
            self.stop_share(i);
        }
        if let Some(s) = self.sessions.get(self.cur) {
            if self.hist_at.elapsed() >= Duration::from_secs(1) {
                self.hist_at = Instant::now();
                let snap = s.last.lock().unwrap().clone();
                let sent: u32 = s.hub.peers().iter().map(|p| p.sent_kbps).sum();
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
        }
        // Keep self-preview decoder off whenever we are neither on Transmitir nor viewing my_stage.
        if self.tab != Tab::Share && self.stage_mine.is_none() {
            for s in &self.sessions {
                if s.preview_on() {
                    s.set_preview(false);
                }
            }
        }
        // Stop chat video playback if user navigated away from the Server tab.
        if self.tab != Tab::Voice && self.playing.is_some() {
            self.playing = None;
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            // Close button = hide to tray; "Sair" in the tray menu really quits.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.set_window_visible(ctx, false);
        }
        if let Some(rx) = &self.measuring {
            if let Ok(r) = rx.try_recv() {
                match r {
                    Ok(mbps) => {
                        self.cfg.upload_mbps = (mbps * 10.0).round() / 10.0;
                        self.cfg.save();
                    }
                    Err(e) => self.error = Some(format!("Não deu para medir o upload: {e}")),
                }
                self.measuring = None;
            }
        }
        // All streams ended while in full screen: give the window back.
        let any_live_watch = self.watches.iter().any(|s| s.watch.phase() == Phase::Live);
        if self.fullscreen && !any_live_watch {
            self.fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if let Some(v) = &self.voice {
            let st = v.state();
            if let voice::Phase::Ended(e) = st.phase {
                self.error = Some(e);
                self.leave_voice();
            } else {
                let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
                // "Não perturbe": no sounds, banners or taskbar flashing.
                let dnd = self.cfg.status == "dnd";
                for e in self.sound_watch.events(&st) {
                    // Track unread badges regardless of DND when not currently reading that channel/DM.
                    let here = match &e.dm {
                        Some(u) => self.dm.as_ref() == Some(u),
                        None => self.dm.is_none() && e.ch == Some(self.sel_ch),
                    };
                    let reading = focused && self.tab == Tab::Voice && here && !self.friends && !self.stage;
                    if !reading {
                        if let Some(u) = &e.dm {
                            *self.unread_dm.entry(u.clone()).or_insert(0) += 1;
                        } else if let Some(ch) = e.ch {
                            *self.unread_ch.entry(ch).or_insert(0) += 1;
                        }
                    }
                    if dnd {
                        continue;
                    }
                    self.sound(e.sound);
                    if !reading {
                        self.toasts.push((e.text, Instant::now()));
                    }
                    if !focused {
                        ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                            egui::UserAttentionType::Informational,
                        ));
                    }
                }
                if focused && self.tab == Tab::Voice && !self.friends && !self.stage {
                    if let Some(u) = &self.dm {
                        self.unread_dm.remove(u);
                    } else {
                        self.unread_ch.remove(&self.sel_ch);
                    }
                }
                for why in v.take_refused() {
                    self.toasts.push((why, Instant::now()));
                }
                // Our card shows "AO VIVO" (and who watches) while we share in a voice channel.
                if self.sessions.is_empty() {
                    v.set_stream(Vec::new());
                } else {
                    v.set_stream(
                        self.sessions
                            .iter()
                            .filter_map(|s| {
                                let n = s.hub.connected_count() as u32;
                                Some((s.internet_link.clone()?, n))
                            })
                            .collect(),
                    );
                }
                v.set_previews(self.cfg.link_previews);
                // Per-person volume; muted for us or blocked: silent (zero-alloc when unchanged).
                v.sync_gains(&self.cfg.gains, &self.cfg.muted_for_me, &st.rel.bl);
                // Only poll for speaking-ring decay or call timer when the window is visible.
                if !self.hidden {
                    let anyone_speaking =
                        st.me_speaking || st.members.iter().any(|m| m.speaking());
                    if anyone_speaking {
                        ctx.request_repaint_after(Duration::from_millis(120));
                    } else if st.voice_since.is_some() {
                        ctx.request_repaint_after(Duration::from_secs(1));
                    }
                }
            }
        }
        if let Some(rx) = &self.import_rx {
            if let Ok(r) = rx.try_recv() {
                *self.import_status.lock().unwrap() = match r {
                    Ok(s) => s,
                    Err(e) => format!("Não deu para importar: {e}"),
                };
                self.import_rx = None;
            }
        }
        self.sync_tray();
        self.idle_hidden.store(
            self.hidden && self.sessions.is_empty(),
            std::sync::atomic::Ordering::Relaxed,
        );
        // Keep `logic` ticking while live (also when hidden) to watch the session.
        if !self.sessions.is_empty() || self.measuring.is_some() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let any_live = self.watches.iter().any(|s| s.watch.phase() == Phase::Live);
        if !(any_live && self.fullscreen) {
            egui::Panel::top("top")
                .resizable(false)
                .exact_size(54.0)
                .frame(
                    egui::Frame::new()
                        .fill(S1)
                        .inner_margin(Margin {
                            left: 18,
                            right: 14,
                            top: 0,
                            bottom: 0,
                        })
                        .stroke(Stroke::new(1.0, LINE)),
                )
                .show(ui, |ui| self.top_bar(ui));
        }
        // In Assistir: keep the player open whenever 2+ screens are open (even if one is
        // connecting/ended) or 1 screen is live. In Servidor: full screen shows only the player.
        let in_player = (self.tab == Tab::Watch && (self.watches.len() >= 2 || any_live))
            || (self.tab == Tab::Voice && self.stage && self.fullscreen && any_live);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(if in_player { Color32::BLACK } else { BG })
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
                                .corner_radius(4)
                                .inner_margin(Margin::symmetric(12, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.label(icon(I_WARN, 15.0, WARN));
                                        let room = (ui.available_width() - 80.0).max(40.0);
                                        ui.allocate_ui(vec2(room, 20.0), |ui| {
                                            ui.add(
                                                egui::Label::new(RichText::new(e).color(WARN))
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
                    Tab::Share if !self.sessions.is_empty() && !self.adding_share => self.live(ui),
                    Tab::Share => self.ready(ui),
                    Tab::Watch => self.watch_page(ui),
                    Tab::Voice => self.voice_page(ui),
                }
            });
        self.companion_pair_dialog(ui.ctx());
        self.add_watch_window(ui.ctx());
        self.toasts(ui.ctx());
    }
}

impl App {
    fn companion_session_info(&self, idx: usize) -> Option<crate::companion::SessionInfo> {
        let s = self.sessions.get(idx)?;
        let src = self.session_sources.get(idx);
        let (label, kind) = match src {
            Some(Source::Monitor { .. }) => (src.unwrap().label(), "monitor".to_string()),
            Some(Source::Window { .. }) => (src.unwrap().label(), "window".to_string()),
            Some(Source::Webcam { .. }) => (src.unwrap().label(), "webcam".to_string()),
            None => (format!("Tela {}", idx + 1), "monitor".to_string()),
        };
        let snap = s.last.lock().unwrap().clone();
        Some(crate::companion::SessionInfo {
            index: idx,
            label,
            kind,
            internet_link: s.internet_link.clone(),
            lan_links: s.lan_links.clone(),
            viewers: s.hub.len(),
            out_size: s.out_size,
            encoder: s.encoder_name.clone(),
            fps: snap.fps_encoded as f32,
            kbps: snap.target_kbps,
        })
    }

    fn handle_companion(&mut self, ctx: &egui::Context, req: crate::companion::Request) {
        use crate::companion::Request;
        match req {
            Request::Pair { origin, reply } => {
                if let Some((_, prev)) = self.companion_pair.replace((origin, reply)) {
                    let _ = prev.send(Err("Novo pedido de pareamento substituiu o anterior.".into()));
                }
                self.set_window_visible(ctx, true);
            }
            Request::Sources { reply } => {
                self.refresh_sources(ctx);
                let monitors: Vec<serde_json::Value> = self
                    .monitors
                    .iter()
                    .filter_map(|s| match s {
                        Source::Monitor { index, w, h, .. } => Some(serde_json::json!({
                            "index": index,
                            "label": s.label(),
                            "w": w,
                            "h": h,
                        })),
                        _ => None,
                    })
                    .collect();
                let windows: Vec<serde_json::Value> = self
                    .windows
                    .iter()
                    .filter_map(|s| match s {
                        Source::Window { hwnd, title } => Some(serde_json::json!({
                            "hwnd": hwnd,
                            "title": title,
                        })),
                        _ => None,
                    })
                    .collect();
                let webcams: Vec<serde_json::Value> = self
                    .webcams
                    .iter()
                    .filter_map(|s| match s {
                        Source::Webcam { name, link } => Some(serde_json::json!({
                            "name": name,
                            "link": link,
                        })),
                        _ => None,
                    })
                    .collect();
                let presets: Vec<serde_json::Value> = Preset::ALL
                    .iter()
                    .enumerate()
                    .map(|(i, (label, p))| {
                        serde_json::json!({
                            "index": i,
                            "label": label,
                            "height": p.height,
                            "fps": p.fps,
                            "kbps": p.kbps,
                        })
                    })
                    .collect();
                let _ = reply.send(serde_json::json!({
                    "ok": true,
                    "monitors": monitors,
                    "windows": windows,
                    "webcams": webcams,
                    "apps": self.apps,
                    "presets": presets,
                    "default_preset": self.cfg.preset,
                }));
            }
            Request::Sessions { reply } => {
                let list = (0..self.sessions.len())
                    .filter_map(|i| self.companion_session_info(i))
                    .collect();
                let _ = reply.send(list);
            }
            Request::Start { req, reply } => {
                let src = match req.kind.as_str() {
                    "monitor" => {
                        let idx = req.monitor.unwrap_or(0);
                        capture::monitors()
                            .into_iter()
                            .nth(idx)
                            .map(|(_, s)| s)
                            .ok_or_else(|| format!("Monitor {} não encontrado.", idx + 1))
                    }
                    "window" => {
                        let hwnd = req.hwnd.unwrap_or(0);
                        capture::windows_list()
                            .into_iter()
                            .find(|s| matches!(s, Source::Window { hwnd: h, .. } if *h == hwnd))
                            .ok_or_else(|| "Janela não encontrada ou minimizada.".to_string())
                    }
                    "webcam" => {
                        let list = crate::webcam::list();
                        match req.webcam.as_deref().filter(|s| !s.is_empty()) {
                            Some(link) => list
                                .into_iter()
                                .find(|s| matches!(s, Source::Webcam { link: l, .. } if l == link))
                                .ok_or_else(|| "Câmera não encontrada.".to_string()),
                            None => list
                                .into_iter()
                                .next()
                                .ok_or_else(|| "Nenhuma câmera conectada.".to_string()),
                        }
                    }
                    _ => Err("Tipo de fonte inválido.".to_string()),
                };
                let source = match src {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = reply.send(Err(e));
                        return;
                    }
                };
                let prev_preset = self.cfg.preset;
                let prev_audio = self.cfg.audio.clone();
                let prev_cursor = self.cfg.cursor;
                if let Some(p) = req.preset
                    && p < Preset::ALL.len()
                {
                    self.cfg.preset = p;
                }
                if let Some(c) = req.cursor {
                    self.cfg.cursor = c;
                }
                if let Some(a) = req.audio.as_deref() {
                    self.cfg.audio = match a {
                        "off" => AudioChoice::Off,
                        "system" => AudioChoice::System,
                        "app" => match req.audio_app.as_deref().filter(|s| !s.is_empty()) {
                            Some(exe) => AudioChoice::Apps(vec![exe.to_string()]),
                            None => AudioChoice::Off,
                        },
                        _ => AudioChoice::Auto,
                    };
                }
                let before = self.sessions.len();
                self.start_with_source(source);
                self.cfg.preset = prev_preset;
                self.cfg.audio = prev_audio;
                self.cfg.cursor = prev_cursor;
                if self.sessions.len() > before {
                    let idx = self.sessions.len() - 1;
                    if let Some(info) = self.companion_session_info(idx) {
                        self.toasts.push((
                            format!("Navegador iniciou: {} (GPU nativa)", info.label),
                            Instant::now(),
                        ));
                        let _ = reply.send(Ok(info));
                    } else {
                        let _ = reply.send(Err("Sessão não disponível.".into()));
                    }
                } else {
                    let err = self
                        .error
                        .clone()
                        .unwrap_or_else(|| "Não foi possível iniciar a transmissão.".into());
                    let _ = reply.send(Err(err));
                }
            }
            Request::Stop { req, reply } => {
                if req.all {
                    self.stop_all();
                    let _ = reply.send(Ok(()));
                    return;
                }
                let target = req.index.filter(|&i| i < self.sessions.len()).or_else(|| {
                    let link = req.link.as_deref()?;
                    self.sessions
                        .iter()
                        .position(|s| s.internet_link.as_deref() == Some(link))
                });
                if let Some(i) = target {
                    self.stop_share(i);
                    let _ = reply.send(Ok(()));
                } else {
                    let _ = reply.send(Err("Transmissão não encontrada.".into()));
                }
            }
        }
    }

    fn companion_pair_dialog(&mut self, ctx: &egui::Context) {
        let Some((origin, _)) = &self.companion_pair else {
            return;
        };
        let origin = origin.clone();
        let mut decision: Option<bool> = None;
        let mut open = true;
        dialog(ctx, "Conectar navegador ao app nativo", &mut open, 440.0).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.label(
                RichText::new(format!(
                    "A página em {origin} pediu permissão para iniciar transmissões de tela e câmera usando o encoder de hardware nativo (zero-copy na GPU) do instScreen."
                ))
                .size(13.5)
                .color(TX),
            );
            ui.label(muted(
                "A permissão vale só até você fechar o instScreen. Nenhuma transmissão começa sem você clicar no navegador.",
                12.5,
            ));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if primary(ui, "Permitir nesta sessão").clicked() {
                    decision = Some(true);
                }
                if ghost(ui, "Recusar", 36.0).clicked() {
                    decision = Some(false);
                }
            });
        });
        if !open && decision.is_none() {
            decision = Some(false);
        }
        if let Some(allow) = decision
            && let Some((_, tx)) = self.companion_pair.take()
        {
            if allow {
                let tok = crate::session::random_id(32);
                let _ = tx.send(Ok(tok));
                self.toasts.push((
                    "Navegador conectado ao encoder nativo.".into(),
                    Instant::now(),
                ));
            } else {
                let _ = tx.send(Err("Permissão recusada no app.".into()));
            }
        }
    }
    /// Notification banners stacked at the top right, each for a few seconds.
    fn toasts(&mut self, ctx: &egui::Context) {
        const SHOW: Duration = Duration::from_secs(4);
        self.toasts.retain(|t| t.1.elapsed() < SHOW);
        let skip = self.toasts.len().saturating_sub(4);
        self.toasts.drain(..skip);
        if self.toasts.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(egui::Align2::RIGHT_TOP, [-16.0, 66.0])
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                for (text, _) in &self.toasts {
                    let r = egui::Frame::new()
                        .fill(S2)
                        .stroke(Stroke::new(1.0, LINE))
                        .corner_radius(4)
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
                            ui.label(RichText::new(text).color(TX));
                        })
                        .response
                        .rect;
                    ui.painter().rect_filled(
                        Rect::from_min_size(r.min, vec2(3.0, r.height())),
                        CornerRadius {
                            nw: 4,
                            sw: 4,
                            ne: 0,
                            se: 0,
                        },
                        ACC,
                    );
                    ui.add_space(6.0);
                }
            });
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    /// "Atualizar para vX": one click downloads, checks and restarts on the new version.
    fn update_button(&mut self, ui: &mut egui::Ui) {
        if let Some(rx) = &self.updating {
            match rx.try_recv() {
                Ok(Ok(())) => {
                    // The new version is already starting: close server, streams, and watches cleanly.
                    self.leave_voice();
                    self.stop_all();
                    self.stop_all_watches(ui.ctx());
                    std::process::exit(0);
                }
                Ok(Err(e)) => {
                    self.update_err = Some(e);
                    self.updating = None;
                }
                Err(_) => {
                    ui.label(muted("Baixando a nova versão…", 12.5));
                    ui.spinner();
                    ui.ctx().request_repaint_after(Duration::from_millis(200));
                    return;
                }
            }
        }
        let Some(r) = self.update.lock().unwrap().clone() else {
            return;
        };
        let mut tip = "Baixa do GitHub, confere a integridade e reabre o app. A transmissão e o servidor fecham.".to_string();
        if let Some(e) = &self.update_err {
            tip = format!("A última tentativa falhou: {e}\n\n{tip}");
        }
        let (text, c) = if self.update_err.is_some() {
            (format!("{I_WARN}  Tentar atualizar de novo"), WARN)
        } else {
            (format!("\u{E896}  Atualizar para v{}", r.version), ACC)
        };
        if ui
            .add(egui::Button::new(rich(&text, 13.0, c)).frame(false))
            .on_hover_text(tip)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            let (tx, rx) = channel();
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                let _ = tx.send(crate::update::install(&r).map_err(|e| format!("{e:#}")));
                ctx.request_repaint();
            });
            self.update_err = None;
            self.updating = Some(rx);
        }
    }

    /// Logo, the three tabs, and on the right the update button and the tally light.
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            logo(ui);
            ui.add_space(12.0);
            ui.spacing_mut().item_spacing.x = 0.0;
            let live = (!self.sessions.is_empty()).then_some(LIVE);
            if tab(ui, self.tab == Tab::Share, "Transmitir", live).clicked() {
                self.tab = Tab::Share;
            }
            let watching = (!self.watches.is_empty()).then_some(OK);
            if tab(ui, self.tab == Tab::Watch, "Assistir", watching).clicked() {
                self.tab = Tab::Watch;
            }
            let talking = self.voice.is_some().then_some(OK);
            if tab(ui, self.tab == Tab::Voice, "Servidor", talking).clicked() {
                self.tab = Tab::Voice;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                let roomy = ui.available_width() > 560.0;
                self.tally(ui, roomy);
                if roomy {
                    ui.label(
                        RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                            .size(11.5)
                            .color(DIM),
                    );
                }
                self.update_button(ui);
            });
        });
    }

    /// The status light: PRONTO, ASSISTINDO, or red AO VIVO with the time and the audience.
    /// No animation: it is on screen all the time, and a static light costs no frames.
    fn tally(&self, ui: &mut egui::Ui, roomy: bool) {
        let first = self.sessions.iter().min_by_key(|s| s.started);
        let (fill, line, dot, head, tail) = match first {
            Some(s) => {
                // Only connected viewers: offers racing over several brokers show up briefly as extra peers.
                let n: usize = self
                    .sessions
                    .iter()
                    .map(|s| s.hub.peers().iter().filter(|p| p.connected).count())
                    .sum();
                let screens = match self.sessions.len() {
                    1 => String::new(),
                    k => format!("{k} telas · "),
                };
                (
                    LIVE,
                    LIVE,
                    Color32::WHITE,
                    format!("AO VIVO  {}", hms(s.started.elapsed())),
                    match n {
                        0 => format!("{screens}ninguém assistindo ainda"),
                        1 => format!("{screens}1 assistindo"),
                        n => format!("{screens}{n} assistindo"),
                    },
                )
            }
            None if !self.watches.is_empty() => (
                INPUT,
                LINE,
                OK,
                "ASSISTINDO".to_string(),
                if self.watches.len() > 1 {
                    format!("{} telas", self.watches.len())
                } else {
                    self.focused()
                        .and_then(|s| self.stream_name(&s.link))
                        .unwrap_or_default()
                },
            ),
            None => (
                INPUT,
                LINE,
                DIM,
                "PRONTO".to_string(),
                if self.hotkey_ok {
                    "Ctrl + Shift + L inicia e para".to_string()
                } else {
                    "Atalho em uso por outro app".to_string()
                },
            ),
        };
        let live = !self.sessions.is_empty();
        egui::Frame::new()
            .fill(fill)
            .stroke(Stroke::new(1.0, line))
            .corner_radius(4)
            .inner_margin(Margin::symmetric(12, 7))
            .show(ui, |ui| {
                // The bar is right-to-left and `horizontal` inherits it: add right to left.
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 9.0;
                    if roomy && !tail.is_empty() {
                        ui.label(RichText::new(tail).size(12.5).color(if live {
                            Color32::from_rgb(0xFF, 0xE1, 0xDE)
                        } else {
                            MUT
                        }));
                    }
                    ui.label(dt(head, 12.5).color(if live { Color32::WHITE } else { TX }));
                    let (r, _) = ui.allocate_exact_size(vec2(9.0, 9.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 4.5, dot);
                });
            });
    }

    /// What the selected source is called, for the preview caption.
    fn source_caption(&self) -> (String, String) {
        match &self.cfg.source {
            SourceChoice::Monitor(i) => {
                let sub = match self.monitors.get(*i) {
                    Some(Source::Monitor { w, h, .. }) => {
                        format!("{w}×{h}{}", if *i == 0 { " · principal" } else { "" })
                    }
                    _ => "Não encontrado: escolha outro".into(),
                };
                (format!("Monitor {}", i + 1), sub)
            }
            SourceChoice::Window(t) if t.is_empty() => {
                ("Uma janela".into(), "Escolha a janela na lista".into())
            }
            SourceChoice::Window(t) => ("Uma janela".into(), t.clone()),
            SourceChoice::Webcam(n) if n.is_empty() => {
                ("Webcam".into(), "Nenhuma encontrada".into())
            }
            SourceChoice::Webcam(n) => ("Webcam".into(), n.clone()),
        }
    }

    /// Monitors, a window, the webcam: one row each, plus the window/camera lists.
    fn source_list(&mut self, ui: &mut egui::Ui, id: &str) {
        ui.spacing_mut().item_spacing.y = 2.0;
        for (i, m) in self.monitors.clone().iter().enumerate() {
            let Source::Monitor { w: mw, h: mh, .. } = m else {
                continue;
            };
            let sel = self.cfg.source == SourceChoice::Monitor(i);
            let sub = format!("{mw}×{mh}{}", if i == 0 { " · principal" } else { "" });
            let thumb = match self.thumbs.get(i).and_then(|t| t.as_ref()) {
                Some(t) => Thumb::Tex(t),
                None => Thumb::Placeholder(I_MONITOR),
            };
            if source_row(ui, sel, &format!("Monitor {}", i + 1), &sub, thumb).clicked() {
                self.cfg.source = SourceChoice::Monitor(i);
            }
        }
        let is_win = matches!(self.cfg.source, SourceChoice::Window(_));
        if source_row(
            ui,
            is_win,
            "Uma janela",
            "Só o jogo ou um app",
            Thumb::Placeholder(I_WINDOW),
        )
        .clicked()
            && !is_win
        {
            self.cfg.source =
                SourceChoice::Window(self.windows.first().map(|w| w.label()).unwrap_or_default());
        }
        if let SourceChoice::Window(title) = &mut self.cfg.source {
            ui.add_space(4.0);
            egui::ComboBox::from_id_salt((id, "win"))
                .width(ui.available_width())
                .truncate()
                .selected_text(title.as_str())
                .show_ui(ui, |ui| {
                    for wnd in &self.windows {
                        ui.selectable_value(title, wnd.label(), wnd.label());
                    }
                });
            ui.add_space(4.0);
        }
        self.webcam_choice(ui);
        self.webcam_combo(ui, id);
    }

    /// Preset (resolution + bitrate) or the resolution with our own bitrate; upload, Medir, and
    /// how many friends fit.
    fn quality(&mut self, ui: &mut egui::Ui) {
        let labels: Vec<&str> = Preset::ALL.iter().map(|(n, _)| *n).collect();
        segmented(ui, &labels, &mut self.cfg.preset);
        let preset_kbps = Preset::ALL[self.cfg.preset].1.kbps;
        ui.horizontal(|ui| {
            let mut custom = self.cfg.custom_kbps > 0;
            if ui
                .checkbox(&mut custom, "Bitrate próprio")
                .on_hover_text("Mantém a resolução e os fps do preset e usa o bitrate que você escolher.")
                .changed()
            {
                self.cfg.custom_kbps = if custom { preset_kbps } else { 0 };
            }
            if custom {
                ui.add(
                    egui::DragValue::new(&mut self.cfg.custom_kbps)
                        .range(500..=50_000)
                        .speed(50.0)
                        .suffix(" kbps"),
                );
            } else {
                ui.label(muted(format!("{:.1} Mbps do preset", preset_kbps as f32 / 1000.0), 12.5));
            }
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("Seu upload").size(13.0));
            ui.add(
                egui::DragValue::new(&mut self.cfg.upload_mbps)
                    .range(0.0..=2000.0)
                    .speed(1.0)
                    .suffix(" Mbps"),
            );
            if self.measuring.is_some() {
                ui.spinner();
                ui.label(muted("medindo…", 13.0));
            } else if ghost(ui, "Medir", 30.0)
                .on_hover_text("Mede o upload agora. O app usa para dividir a banda entre os amigos.")
                .clicked()
            {
                let (tx, rx) = channel();
                self.measuring = Some(rx);
                let ctx = ui.ctx().clone();
                std::thread::spawn(move || {
                    let _ = tx.send(
                        crate::netcheck::measure_upload_mbps().map_err(|e| e.to_string()),
                    );
                    ctx.request_repaint();
                });
            }
        });
        let per = self.preset().kbps as f32 / 1000.0;
        if self.cfg.upload_mbps > 0.0 {
            let max = self.cfg.max_viewers;
            let fits = (((self.cfg.upload_mbps * 0.7) / per).floor() as usize).min(max);
            ui.horizontal(|ui| {
                slots(ui, fits, max);
                ui.label(muted(
                    format!("Cabe {fits} de {max} amigos a {per:.1} Mbps"),
                    12.5,
                ));
            });
        } else {
            ui.label(muted(
                "Upload desconhecido: o app ajusta pela rede. Clique em Medir.",
                12.5,
            ));
        }
        ui.add_space(6.0);
        if ui
            .checkbox(&mut self.cfg.cursor, "Mostrar cursor do mouse")
            .on_hover_text("Desative se quiser ocultar a seta do mouse ao transmitir")
            .changed()
        {
            self.cfg.save();
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new("Replay (MP4)").size(13.0));
            let mut rsel = match self.cfg.replay_secs {
                0 => 0,
                1..=45 => 1,
                _ => 2,
            };
            let prev_r = rsel;
            segmented(ui, &["Desligado", "30 s", "60 s"], &mut rsel);
            if rsel != prev_r {
                self.cfg.replay_secs = [0, 30, 60][rsel];
                self.cfg.save();
            }
        })
        .response
        .on_hover_text(
            "Guarda os últimos segundos já codificados na RAM (0% de custo extra na GPU). Salve com Ctrl+Shift+R.",
        );
    }

    /// Public (anyone with the link) or private (we accept each one), and who is knocking.
    fn access(&mut self, ui: &mut egui::Ui) {
        let Some(s) = self.sessions.get(self.cur) else {
            return;
        };
        let private = s.hub.private.load(std::sync::atomic::Ordering::Relaxed);
        let mut sel = private as usize;
        segmented(ui, &["Qualquer um com o link", "Só quem eu aceitar"], &mut sel);
        if (sel == 1) != private {
            s.hub.set_private(sel == 1);
            self.cfg.private_stream = sel == 1;
            self.cfg.save();
        }
        let waiting = s.hub.pending();
        if sel == 0 {
            ui.label(muted("Quem tiver o link entra direto.", 12.5));
            return;
        }
        if waiting.is_empty() {
            ui.label(muted("Quem abrir o link aparece aqui para você aceitar ou recusar.", 12.5));
        }
        for name in waiting {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                avatar(ui, &name, 26.0);
                ui.add(egui::Label::new(sb(&name, 13.0)).truncate());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ghost(ui, "Recusar", 28.0).clicked() {
                        s.hub.answer(&name, false);
                    }
                    if ui
                        .add(
                            egui::Button::new(rich("Aceitar", 13.0, INK))
                                .fill(ACC)
                                .min_size(vec2(0.0, 28.0))
                                .corner_radius(4),
                        )
                        .clicked()
                    {
                        s.hub.answer(&name, true);
                    }
                });
            });
        }
        // The knock list changes while we look: keep checking.
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }

    fn ready(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("share-actions")
            .resizable(false)
            .exact_size(76.0)
            .frame(
                egui::Frame::new()
                    .fill(S1)
                    .stroke(Stroke::new(1.0, LINE))
                    .inner_margin(Margin::symmetric(20, 0)),
            )
            .show(ui, |ui| {
                let more = !self.sessions.is_empty();
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 18.0;
                    ui.label(dt("00:00:00", 26.0).color(DIM));
                    // The buttons keep their room; the note wraps in what is left.
                    let room = (ui.available_width() - if more { 390.0 } else { 250.0 }).max(0.0);
                    ui.allocate_ui(vec2(room, 40.0), |ui| {
                        ui.add(
                            egui::Label::new(muted(
                                if more {
                                    "Mais uma tela, com o próprio link: as outras continuam no ar."
                                } else {
                                    "O vídeo vai direto do seu PC para cada amigo, criptografado."
                                },
                                13.0,
                            ))
                            .wrap(),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = if more { "\u{E93E}  Transmitir esta também" } else { "\u{E93E}  Iniciar transmissão" };
                        if primary(ui, label)
                            .on_hover_text("Ctrl + Shift + L também inicia, copia o link e para")
                            .clicked()
                        {
                            self.start();
                        }
                        if !more
                            && ghost(ui, "\u{E7FC}  Jogo em foco", 44.0)
                                .on_hover_text(
                                    "Ctrl + Shift + G: detecta a janela/jogo em foco + áudio do processo e copia o link na hora",
                                )
                                .clicked()
                        {
                            let ctx = ui.ctx().clone();
                            self.start_smart_game(&ctx);
                        }
                        if more && ghost(ui, "Voltar", 44.0).clicked() {
                            self.adding_share = false;
                        }
                    });
                });
            });
        egui::Panel::right("share-rack")
            .resizable(false)
            .exact_size(if ui.available_width() > 900.0 { 380.0 } else { 330.0 })
            .frame(egui::Frame::new().fill(S1).stroke(Stroke::new(1.0, LINE)))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("rack")
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        section(ui, "Fonte", "", |ui| self.source_list(ui, "rack"));
                        section(ui, "Áudio", "", |ui| self.audio_picker(ui));
                        section(
                            ui,
                            "Qualidade",
                            "cai sozinha se a rede de alguém não aguentar",
                            |ui| self.quality(ui),
                        );
                    });
            });
        egui::Frame::new()
            .inner_margin(Margin::symmetric(24, 22))
            .show(ui, |ui| {
                let (title, sub) = self.source_caption();
                let r = self.monitor_rect(ui);
                screen(ui, r, Stroke::new(1.0, LINE));
                let tex = match self.cfg.source {
                    SourceChoice::Monitor(i) => self.thumbs.get(i).and_then(|t| t.clone()),
                    _ => None,
                };
                match tex {
                    Some(t) => {
                        let s = t.size_vec2();
                        let fit = crate::video::fit(r.shrink(1.0), s.x as u32, s.y as u32);
                        egui::Image::new(&t).corner_radius(5).paint_at(ui, fit);
                    }
                    None => {
                        let glyph = match self.cfg.source {
                            SourceChoice::Window(_) => I_WINDOW,
                            SourceChoice::Webcam(_) => I_WEBCAM,
                            _ => I_MONITOR,
                        };
                        ui.painter().text(
                            r.center() - vec2(0.0, 12.0),
                            Align2::CENTER_CENTER,
                            glyph,
                            FontId::new(34.0, icons()),
                            DIM,
                        );
                        ui.painter().text(
                            r.center() + vec2(0.0, 22.0),
                            Align2::CENTER_CENTER,
                            "A imagem aparece quando a transmissão começar",
                            FontId::proportional(13.0),
                            DIM,
                        );
                    }
                }
                screen_tag(ui, r, "PRÉVIA", Color32::from_rgba_unmultiplied(10, 10, 12, 210));
                ui.add_space(14.0);
                self.caption(ui, &title, &sub, |app, ui| {
                    if ghost(ui, "\u{E72C}  Atualizar fontes", 30.0)
                        .on_hover_text("Procura de novo monitores, janelas e câmeras")
                        .clicked()
                    {
                        let ctx = ui.ctx().clone();
                        app.refresh_sources(&ctx);
                    }
                });
            });
    }

    /// The biggest 16:9 rect that fits the area, leaving room for the caption under it.
    fn monitor_rect(&self, ui: &mut egui::Ui) -> Rect {
        let w = ui.available_width();
        let h = (w * 9.0 / 16.0).min(ui.available_height() - 64.0).max(120.0);
        let (r, _) = ui.allocate_exact_size(vec2(h * 16.0 / 9.0, h), Sense::hover());
        r
    }

    /// Title + detail under the monitor, an action on the right.
    fn caption(
        &mut self,
        ui: &mut egui::Ui,
        title: &str,
        sub: &str,
        action: impl FnOnce(&mut Self, &mut egui::Ui),
    ) {
        ui.horizontal(|ui| {
            let room = (ui.available_width() - 190.0).max(60.0);
            ui.allocate_ui(vec2(room, 44.0), |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.add(egui::Label::new(dt(title, 20.0)).truncate());
                    ui.add(egui::Label::new(muted(sub, 13.0)).truncate());
                });
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                action(self, ui)
            });
        });
    }

    fn live(&mut self, ui: &mut egui::Ui) {
        // One tab per screen on the air, and "+" for one more.
        egui::Panel::top("live-screens")
            .resizable(false)
            .exact_size(44.0)
            .frame(
                egui::Frame::new()
                    .fill(S1)
                    .stroke(Stroke::new(1.0, LINE))
                    .inner_margin(Margin::symmetric(16, 0)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let mut pick = None;
                    for (i, s) in self.sessions.iter().enumerate() {
                        let n = s.hub.peers().iter().filter(|p| p.connected).count();
                        let label = format!("Tela {} · {}×{} · {n} assistindo", i + 1, s.out_size.0, s.out_size.1);
                        if toggle(ui, i == self.cur, &label, 30.0).clicked() {
                            pick = Some(i);
                        }
                    }
                    if let Some(i) = pick {
                        self.show_share(i);
                    }
                    if ghost(ui, "\u{E710}  Adicionar tela", 30.0)
                        .on_hover_text("Transmitir mais um monitor, janela ou câmera ao mesmo tempo")
                        .clicked()
                    {
                        let ctx = ui.ctx().clone();
                        self.refresh_sources(&ctx);
                        self.adding_share = true;
                    }
                });
            });
        let (link, lan, peers, snap, relay, upload_kbps, max, started, size, enc) = {
            let s = &self.sessions[self.cur];
            (
                s.internet_link.clone(),
                s.lan_links.first().cloned(),
                s.hub.peers(),
                s.last.lock().unwrap().clone(),
                s.relay_status(),
                *s.hub.upload_kbps.lock().unwrap(),
                *s.hub.max_peers.lock().unwrap(),
                s.started,
                s.out_size,
                s.encoder_name.clone(),
            )
        };
        egui::Panel::bottom("live-actions")
            .resizable(false)
            .exact_size(76.0)
            .frame(
                egui::Frame::new()
                    .fill(S1)
                    .stroke(Stroke::new(1.0, LINE))
                    .inner_margin(Margin::symmetric(20, 0)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 14.0;
                    ui.label(dt(hms(started.elapsed()), 26.0).color(LIVE));
                    ui.add_space(4.0);
                    let series = |f: fn(&Sample) -> f32| self.hist.iter().map(f).collect::<Vec<f32>>();
                    let sent: u32 = peers.iter().map(|p| p.sent_kbps).sum();
                    let up = if upload_kbps > 0 {
                        format!(
                            "{:.1} / {:.0} Mbps",
                            sent as f32 / 1000.0,
                            upload_kbps as f32 / 1000.0
                        )
                    } else {
                        format!("{:.1} Mbps", sent as f32 / 1000.0)
                    };
                    let meters = [
                        ("Upload usado", up, series(|s| s.sent_mbps), ACC),
                        (
                            "Stream",
                            format!("{:.0} fps", snap.fps_encoded),
                            series(|s| s.fps),
                            OK,
                        ),
                        (
                            "Encode p99",
                            format!("{:.1} ms", snap.encode_p99),
                            series(|s| s.p99),
                            Color32::from_rgb(0x7F, 0xB4, 0xFF),
                        ),
                        (
                            "Bitrate",
                            format!("{:.1} Mbps", snap.target_kbps as f32 / 1000.0),
                            series(|s| s.target_mbps),
                            Color32::from_rgb(0xC9, 0xA3, 0xFF),
                        ),
                    ];
                    // As many meters as fit next to the stop button (~190 px each).
                    let n = ((ui.available_width() - 230.0) / 190.0).clamp(0.0, 4.0) as usize;
                    for (label, value, s, c) in meters.into_iter().take(n) {
                        meter(ui, label, value, &s, c);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = match self.sessions.len() {
                            1 => "\u{E71A}  Parar transmissão",
                            _ => "\u{E71A}  Parar esta tela",
                        };
                        if danger(ui, label, 44.0).clicked() {
                            self.stop();
                        }
                        if let Some(secs) = self
                            .sessions
                            .get(self.cur)
                            .and_then(|s| s.replay.as_ref().map(|r| r.buffered_secs()))
                        {
                            let clip_lbl = format!("\u{E786}  Clipe ({:.0}s)", secs);
                            if ghost(ui, &clip_lbl, 44.0)
                                .on_hover_text(
                                    "Salvar os últimos segundos em MP4 (Ctrl+Shift+R · zero peso no jogo)",
                                )
                                .clicked()
                            {
                                let ctx = ui.ctx().clone();
                                self.save_replay(&ctx);
                            }
                        }
                    });
                });
            });
        egui::Panel::right("live-rack")
            .resizable(false)
            .exact_size(if ui.available_width() > 900.0 { 380.0 } else { 330.0 })
            .frame(egui::Frame::new().fill(S1).stroke(Stroke::new(1.0, LINE)))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("live-rack")
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        section(ui, "Link para os amigos", "", |ui| {
                            if let Some(link) = &link {
                                let mut shown = link.clone();
                                ui.add(
                                    egui::TextEdit::singleline(&mut shown)
                                        .desired_width(f32::INFINITY)
                                        .font(egui::TextStyle::Monospace)
                                        .margin(vec2(12.0, 11.0)),
                                );
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    let label = if self.was_copied(link) {
                                        "\u{E73E}  Copiado"
                                    } else {
                                        "\u{E8C8}  Copiar link"
                                    };
                                    let w = ui.available_width() - 110.0;
                                    if ui
                                        .add_sized(vec2(w, 40.0), |ui: &mut egui::Ui| primary(ui, label))
                                        .clicked()
                                    {
                                        self.copy(ui, link);
                                    }
                                    if ghost(ui, "Novo link", 40.0)
                                        .on_hover_text("Gera um link novo e derruba quem está com o antigo")
                                        .clicked()
                                    {
                                        self.restart_current();
                                    }
                                });
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let (txt, c) = match relay {
                                    Some((c, n)) if c > 0 => {
                                        (format!("Sinalização pela internet: ok ({c}/{n})"), OK)
                                    }
                                    Some((_, n)) => {
                                        (format!("Sinalização: conectando (0/{n})"), WARN)
                                    }
                                    None => ("Sinalização pela internet desativada".to_string(), WARN),
                                };
                                let (r, _) = ui.allocate_exact_size(vec2(8.0, 16.0), Sense::hover());
                                ui.painter().circle_filled(r.center(), 3.5, c);
                                ui.label(muted(txt, 12.5));
                                if let Some(lan) = &lan {
                                    let t = if self.was_copied(lan) {
                                        "copiado!"
                                    } else {
                                        "copiar link da rede local"
                                    };
                                    if ui.link(RichText::new(t).size(12.5)).clicked() {
                                        self.copy(ui, lan);
                                    }
                                }
                            });
                            ui.label(muted("Abre no navegador ou no app, aba Assistir.", 12.5));
                        });
                        section(ui, "Quem pode entrar", "", |ui| self.access(ui));
                        section(ui, "Assistindo", &format!("{} de {}", peers.len(), max), |ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            if peers.is_empty() {
                                ui.label(muted("Ninguém ainda. Mande o link para os amigos.", 13.0));
                            }
                            let limited = peers.iter().any(|p| {
                                p.bwe_kbps
                                    .is_some_and(|b| b < snap.target_kbps.max(1) + 200)
                            });
                            let mut kick = None;
                            for (k, p) in peers.iter().enumerate() {
                                if k > 0 {
                                    let x = ui.max_rect().x_range();
                                    let y = ui.cursor().top();
                                    ui.painter().hline(x, y, Stroke::new(1.0, LINE));
                                }
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 10.0;
                                    avatar(ui, &p.name, 30.0);
                                    let lvl = signal_level(p.connected, p.rtt_ms, p.loss_pct);
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 0.0;
                                        ui.add(egui::Label::new(sb(&p.name, 13.5)).truncate());
                                        if lvl == 1 {
                                            ui.label(RichText::new("rede instável").size(12.0).color(WARN));
                                        } else {
                                            ui.label(muted(
                                                if p.connected { p.route.clone() } else { "conectando…".into() },
                                                12.0,
                                            ));
                                        }
                                    });
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        if ui
                                            .add(egui::Button::new(icon("\u{E711}", 12.0, MUT)).frame(false).min_size(vec2(28.0, 28.0)))
                                            .on_hover_text(format!("Expulsar {}", p.name))
                                            .clicked()
                                        {
                                            kick = Some(p.id);
                                        }
                                        ui.label(muted(format!("{:.1} Mbps", p.sent_kbps as f32 / 1000.0), 12.5));
                                        signal_bars(ui, lvl).on_hover_text(format!(
                                            "RTT {} · perda {}",
                                            p.rtt_ms.map(|r| format!("{r} ms")).unwrap_or("–".into()),
                                            p.loss_pct.map(|l| format!("{l:.1}%")).unwrap_or("–".into())
                                        ));
                                    });
                                });
                                ui.add_space(8.0);
                            }
                            if limited {
                                ui.add_space(6.0);
                                ui.label(RichText::new("Bitrate ajustado para a pior rede. Continua 1 encode para todos.").size(12.0).color(WARN));
                            }
                            if let Some(id) = kick {
                                self.sessions[self.cur].hub.kick(id);
                            }
                        });
                    });
            });
        egui::Frame::new()
            .inner_margin(Margin::symmetric(24, 22))
            .show(ui, |ui| {
                let s = &self.sessions[self.cur];
                let on = s.preview_on();
                let r = self.monitor_rect(ui);
                screen(ui, r, Stroke::new(3.0, LIVE));
                if on {
                    self.self_view.paint(
                        ui,
                        crate::video::fit(r.shrink(3.0), size.0, size.1),
                        s.preview.clone(),
                    );
                } else {
                    ui.painter().text(
                        r.center() - vec2(0.0, 12.0),
                        Align2::CENTER_CENTER,
                        "\u{E890}",
                        FontId::new(30.0, icons()),
                        DIM,
                    );
                    ui.painter().text(
                        r.center() + vec2(0.0, 22.0),
                        Align2::CENTER_CENTER,
                        "Prévia desligada: \"Mostrar prévia\" exibe o que os amigos veem",
                        FontId::proportional(13.0),
                        DIM,
                    );
                }
                screen_tag(ui, r, "AO VIVO", LIVE);
                ui.add_space(14.0);
                self.caption(
                    ui,
                    "Sua transmissão",
                    &format!("{}×{} · {}", size.0, size.1, enc),
                    |app, ui| {
                        let cur_on = app.cfg.cursor;
                        if toggle(ui, cur_on, "Cursor", 30.0)
                            .on_hover_text("Mostrar ou ocultar o cursor do mouse ao vivo")
                            .clicked()
                        {
                            app.cfg.cursor = !cur_on;
                            app.cfg.save();
                            if let Some(s) = app.sessions.get(app.cur) {
                                s.set_cursor(app.cfg.cursor);
                            }
                        }
                        let t = if on { "\u{ED1A}  Ocultar prévia" } else { "\u{E890}  Mostrar prévia" };
                        if ghost(ui, t, 30.0).clicked() {
                            let c = ui.ctx().clone();
                            app.sessions[app.cur]
                                .set_preview_repaint(!on, Arc::new(move || c.request_repaint()));
                        }
                    },
                );
            });
    }

    fn watch_page(&mut self, ui: &mut egui::Ui) {
        if self.watches.len() >= 2 {
            return; // multi-screen player takes the whole area (see ui())
        }
        let phase = self.focused().map(|s| s.watch.phase());
        if let Some(Phase::Live) = phase {
            return; // the player takes the whole area (see ui())
        }
        // An empty "monitor" in the middle; the form (or the spinner) sits inside it.
        let area = ui.available_rect_before_wrap().shrink(24.0);
        let w = area.width().min(820.0);
        let h = (w * 9.0 / 16.0).min(area.height() - 56.0).max(320.0);
        let top = area.top() + ((area.height() - 56.0 - h) / 2.0).max(0.0);
        let mon = Rect::from_min_size(pos2(area.center().x - w / 2.0, top), vec2(w, h));
        screen(ui, mon, Stroke::new(1.0, LINE));
        let form_w = (w - 64.0).min(560.0);
        let connecting = matches!(phase, Some(Phase::Connecting(_)));
        let est = if connecting { 170.0 } else { 250.0 };
        let inner = Rect::from_min_size(
            pos2(mon.center().x - form_w / 2.0, mon.top() + ((h - est) / 2.0).max(16.0)),
            vec2(form_w, h - 32.0),
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                if let Some(Phase::Connecting(msg)) = &phase {
                    ui.vertical_centered(|ui| {
                        ui.add(egui::Spinner::new().size(34.0).color(ACC));
                        ui.add_space(6.0);
                        ui.label(dt(msg, 19.0));
                        ui.label(muted("A conexão é direta com o PC de quem transmite, criptografada.", 13.0));
                        ui.add_space(6.0);
                        if ghost(ui, "Cancelar", 36.0).clicked() {
                            self.stop_watch(ui.ctx());
                        }
                    });
                    return;
                }
                if let Some(Phase::Ended { title, text }) = &phase {
                    egui::Frame::new()
                        .fill(LIVE_BG)
                        .stroke(Stroke::new(1.0, LIVE_LINE))
                        .corner_radius(4)
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(sb(title, 14.0).color(LIVE_TX));
                            ui.label(RichText::new(text).size(13.0).color(TX));
                        });
                    ui.add_space(4.0);
                }
                ui.label(dt("Cole o link do seu amigo", 26.0));
                ui.add_space(-6.0);
                ui.label(muted("É o mesmo link que abre no navegador.", 14.0));
                ui.add_space(4.0);
                let ready = !self.watch_link.trim().is_empty();
                let label = if matches!(phase, Some(Phase::Ended { .. })) {
                    "\u{E72C}  Tentar de novo"
                } else {
                    "\u{E768}  Assistir"
                };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.watch_link)
                            .hint_text("https://…/#s=…&t=…")
                            .font(egui::TextStyle::Monospace)
                            .desired_width(ui.available_width() - 160.0)
                            .margin(vec2(12.0, 13.0)),
                    );
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let go = ui.add_enabled_ui(ready, |ui| primary(ui, label)).inner.clicked();
                    if ready && (go || enter) {
                        self.start_watch(ui.ctx());
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(muted("Seu nome", 13.0));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.cfg.viewer_name)
                            .hint_text("Amigo")
                            .char_limit(24)
                            .desired_width(180.0),
                    );
                    ui.label(muted("aparece para quem transmite", 12.5).color(DIM));
                });
            },
        );
        let facts = Rect::from_min_size(pos2(mon.left(), mon.bottom() + 16.0), vec2(w, 24.0));
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(facts)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                facts_row(
                    ui,
                    &[
                        (I_LOCK, "Direto e criptografado", "nada passa por servidor"),
                        ("\u{E80A}", "Várias telas juntas", "grade lado a lado na mesma aba"),
                        (I_FULL, "Tela cheia", "F11 ou duplo clique"),
                    ],
                );
            },
        );
    }

    fn voice_page(&mut self, ui: &mut egui::Ui) {
        let Some(st) = self.voice.as_ref().map(|v| v.state()) else {
            return self.voice_lobby(ui);
        };
        let Some(info) = st
            .server
            .clone()
            .filter(|_| st.phase == voice::Phase::Live || st.ping_ms.is_some())
        else {
            let msg = match &st.phase {
                voice::Phase::Connecting(m) => m.clone(),
                _ => "Carregando o servidor…".into(),
            };
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.3);
                ui.add(egui::Spinner::new().size(34.0).color(ACC));
                ui.add_space(8.0);
                ui.label(dt(msg, 19.0));
                ui.label(muted(
                    "A conexão vai direto para o PC de quem hospeda, criptografada.",
                    13.0,
                ));
                ui.add_space(10.0);
                if ghost(ui, "Cancelar", 36.0).clicked() {
                    self.leave_voice();
                }
            });
            return;
        };
        if !self.server_code.is_empty() {
            let code = self.server_code.clone();
            self.bookmark_server(&info.name, &code);
        }
        if !info
            .channels
            .iter()
            .any(|c| c.id == self.sel_ch && !c.voice)
        {
            self.sel_ch = info
                .channels
                .iter()
                .find(|c| !c.voice)
                .map(|c| c.id)
                .unwrap_or(0);
        }
        // A DM with someone we just blocked closes.
        if self.dm.as_ref().is_some_and(|u| st.rel.bl.contains(u)) {
            self.dm = None;
        }
        self.tr = self.voice.as_ref().map(|v| v.transfers()).unwrap_or_default();
        // The call bar spans the whole width under the three columns.
        egui::Panel::bottom("call-bar")
            .resizable(false)
            .exact_size(64.0)
            .frame(
                egui::Frame::new()
                    .fill(S1)
                    .stroke(Stroke::new(1.0, LINE))
                    .inner_margin(Margin::symmetric(16, 0)),
            )
            .show(ui, |ui| self.call_bar(ui, &st, &info));
        if self.voice.is_none() {
            return; // left from the call bar
        }
        egui::Panel::left("channels")
            .resizable(false)
            .exact_size(236.0)
            .frame(
                egui::Frame::new()
                    .fill(S1)
                    .inner_margin(Margin::symmetric(12, 14))
                    .stroke(Stroke::new(1.0, LINE)),
            )
            .show(ui, |ui| self.channel_list(ui, &st, &info));
        // The people list needs ~200 px; it hides only when the chat would get too narrow.
        if ui.available_width() > 560.0 {
            egui::Panel::right("members")
                .resizable(false)
                .exact_size(212.0)
                .frame(
                    egui::Frame::new()
                        .fill(S1)
                        .inner_margin(Margin::symmetric(12, 14))
                        .stroke(Stroke::new(1.0, LINE)),
                )
                .show(ui, |ui| self.member_list(ui, &st));
        }
        if self.stage && (!self.watches.is_empty() || self.stage_mine.is_some()) {
            self.stage_view(ui, &st);
        } else {
            egui::Frame::new()
                .inner_margin(Margin::symmetric(20, 12))
                .show(ui, |ui| self.chat(ui, &st, &info));
        }
        self.server_settings(ui.ctx());
        self.go_live_window(ui.ctx());
        self.audio_window(ui.ctx());
        self.profile_window(ui.ctx());
        self.card_window(ui.ctx(), &st);
    }

    fn channel_list(&mut self, ui: &mut egui::Ui, st: &voice::State, info: &voice::ServerInfo) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let name = ui
                .add(
                    egui::Button::new(rich(&format!("{}  \u{E70D}", info.name), 15.5, TX))
                        .frame(false),
                )
                .on_hover_text("Opções do servidor")
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            egui::Popup::menu(&name).show(|ui| self.server_menu(ui));
            name.context_menu(|ui| self.server_menu(ui));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.community.is_some()
                    && ui
                        .add(egui::Button::new(icon("\u{E713}", 15.0, MUT)).frame(false))
                        .on_hover_text("Configurações do servidor")
                        .clicked()
                {
                    self.show_settings = !self.show_settings;
                }
            });
        });
        let code = self.server_code.clone();
        let label = if self.was_copied(&code) {
            "\u{E73E}  Código copiado"
        } else {
            "\u{E71B}  Convidar amigos"
        };
        if ui
            .add_sized(vec2(ui.available_width(), 32.0), |ui: &mut egui::Ui| {
                ghost(ui, label, 32.0)
            })
            .on_hover_text("Copia o código do servidor. O amigo cola em Servidor → Entrar.")
            .clicked()
        {
            self.copy(ui, &code);
        }
        ui.add_space(6.0);
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                // Friends, then direct messages (requests from strangers wait apart).
                let pending = st.rel.inc.len();
                let label = match pending {
                    0 => "Amigos".to_string(),
                    n => format!("Amigos · {n} pedido{}", if n > 1 { "s" } else { "" }),
                };
                if channel_row(ui, self.friends, "\u{E716}", &label).clicked() {
                    self.friends = true;
                    self.dm = None;
                    self.stage = false;
                }
                let (threads, requests) = self.dm_threads(st);
                if !requests.is_empty() {
                    let sel = self.friends && self.friends_tab == 4;
                    let label = format!("Pedidos de mensagem · {}", requests.len());
                    if channel_row(ui, sel, "\u{E8BD}", &label).clicked() {
                        (self.friends, self.friends_tab, self.dm, self.stage) = (true, 4, None, false);
                    }
                }
                if !threads.is_empty() {
                    ui.add_space(8.0);
                    ui.label(muted("Mensagens diretas", 12.0).color(DIM));
                }
                for u in threads {
                    let name = st.name_of(&u);
                    let u_cnt = self.unread_dm.get(&u).copied().unwrap_or(0);
                    let r = channel_row_badge(
                        ui,
                        self.dm.as_ref() == Some(&u) && !self.friends,
                        "@",
                        &name,
                        u_cnt,
                    );
                    if r.clicked() {
                        self.open_dm(&u);
                    }
                    let m = st.members.iter().find(|m| m.uid == u).cloned();
                    r.context_menu(|ui| self.person_menu(ui, st, &u, m.as_ref(), false));
                }
                ui.add_space(12.0);
                ui.label(muted("Canais de texto", 12.0).color(DIM));
                for c in info.channels.iter().filter(|c| !c.voice) {
                    let here = self.sel_ch == c.id && self.dm.is_none() && !self.friends;
                    let u_cnt = self.unread_ch.get(&c.id).copied().unwrap_or(0);
                    let r = channel_row_badge(ui, here, "#", &c.name, u_cnt);
                    if r.clicked() {
                        if self.sel_ch != c.id || self.dm.is_some() || self.friends || self.stage {
                            self.playing = None;
                        }
                        self.sel_ch = c.id;
                        self.unread_ch.remove(&c.id);
                        (self.dm, self.friends, self.stage) = (None, false, false);
                    }
                    r.context_menu(|ui| self.channel_menu(ui, c, false));
                }
                ui.add_space(12.0);
                ui.label(muted("Canais de voz", 12.0).color(DIM));
                for c in info.channels.iter().filter(|c| c.voice) {
                    let here = st.voice_ch == Some(c.id);
                    let r = channel_row(ui, here, "\u{E767}", &c.name).on_hover_text(if here {
                        "Você está aqui"
                    } else {
                        "Entrar na voz"
                    });
                    if r.clicked() && !here {
                        if let Some(v) = &self.voice {
                            v.set_voice(Some(c.id));
                        }
                    }
                    r.context_menu(|ui| self.channel_menu(ui, c, here));
                    if here {
                        let muted_me = self.voice.as_ref().is_some_and(|v| {
                            v.muted.load(std::sync::atomic::Ordering::Relaxed)
                        }) || st.smute.contains(&st.uid);
                        let watching: Option<u32> = (!self.sessions.is_empty()).then(|| {
                            self.sessions
                                .iter()
                                .map(|s| s.hub.peers().iter().filter(|p| p.connected).count() as u32)
                                .sum()
                        });
                        let r = voice_member(
                            ui,
                            &format!("{} (você)", self.voice_name()),
                            st.me_speaking,
                            muted_me,
                            watching,
                            false,
                        );
                        // Our own screens, right here in the server.
                        if r.clicked() && watching.is_some() {
                            self.show_mine(0);
                        }
                        r.context_menu(|ui| {
                            for i in 0..self.sessions.len() {
                                if ui.button(format!("Ver minha tela {}", i + 1)).clicked() {
                                    self.show_mine(i);
                                    ui.close();
                                }
                            }
                            if ui.button("Editar perfil").clicked() {
                                self.open_profile();
                                ui.close();
                            }
                        });
                    }
                    for m in st.members.iter().filter(|m| m.vc == Some(c.id)) {
                        let silenced = self.cfg.muted_for_me.contains(&m.uid)
                            || st.rel.bl.contains(&m.uid)
                            || self.cfg.gains.get(&m.uid) == Some(&0.0);
                        let live = m.stream().map(|_| m.streams.iter().map(|s| s.1).sum());
                        let r = voice_member(
                            ui,
                            &m.name,
                            m.speaking() && !silenced,
                            m.muted || st.smute.contains(&m.uid),
                            live,
                            silenced,
                        );
                        if r.clicked() {
                            if let Some(link) = m
                                .streams
                                .iter()
                                .map(|s| s.0.as_str())
                                .find(|l| !self.watches.iter().any(|w| w.link == *l))
                                .or_else(|| m.stream())
                            {
                                self.watch_stream(ui.ctx(), link.to_string());
                            }
                        }
                        let m = m.clone();
                        r.context_menu(|ui| {
                            self.person_menu(ui, st, &m.uid.clone(), Some(&m), false)
                        });
                    }
                }
            });
    }

    /// Our own share `i` in the middle of the server (its preview), without leaving the server.
    fn show_mine(&mut self, i: usize) {
        if i < self.sessions.len() {
            self.playing = None;
            self.show_share(i);
            self.stage_mine = Some(i);
            self.stage = true;
            self.friends = false;
        }
    }

    /// DM threads (other person's id), most recent first, and the requests among them: from
    /// people who aren't friends, when we only take DMs on request, and we never answered.
    fn dm_threads(&self, st: &voice::State) -> (Vec<String>, Vec<String>) {
        let mut seen: Vec<String> = vec![];
        for l in st.dms.iter().rev() {
            let u = l.peer(&st.uid).to_string();
            if !seen.contains(&u) && !st.rel.bl.contains(&u) {
                seen.push(u);
            }
        }
        // An open conversation with someone new is listed too.
        if let Some(u) = self.dm.as_ref().filter(|u| !seen.contains(u)) {
            seen.insert(0, u.clone());
        }
        let request = |u: &String| {
            self.cfg.dm_requests
                && !st.rel.fr.contains(u)
                && !self.cfg.dm_ok.contains(u)
                && !st.dms.iter().any(|l| l.uid == st.uid && l.to == *u)
                && self.dm.as_ref() != Some(u)
        };
        let (requests, threads) = seen.into_iter().partition(request);
        (threads, requests)
    }

    fn open_dm(&mut self, uid: &str) {
        if self.dm.as_deref() != Some(uid) {
            self.playing = None;
        }
        self.unread_dm.remove(uid);
        self.card = None;
        self.dm = Some(uid.to_string());
        (self.friends, self.stage, self.editing) = (false, false, None);
        self.tab = Tab::Voice;
    }

    fn open_profile(&mut self) {
        self.profile_draft = self.voice.as_ref().map(|v| v.profile());
    }

    /// Friends' screens (one or many simultaneously in Grid/Focus, or one of ours) in the middle
    /// of the server: a slim bar on top with a "+ Telas" picker, and the player below.
    fn stage_view(&mut self, ui: &mut egui::Ui, st: &voice::State) {
        if let Some(i) = self.stage_mine {
            return self.my_stage(ui, i);
        }
        let server_streams = self.server_live_streams(st);
        let unwatched_count = server_streams
            .iter()
            .filter(|(_, link, _)| !self.watches.iter().any(|w| w.link == *link))
            .count();
        let mut add_links: Vec<String> = Vec::new();
        let mut close_idx: Option<usize> = None;
        let mut open_link_modal = false;

        egui::Panel::top("stage-bar")
            .resizable(false)
            .exact_size(52.0)
            .frame(
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(16, 0))
                    .stroke(Stroke::new(1.0, LINE)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    let count = self.watches.len();
                    let any_live = self.watches.iter().any(|s| s.watch.phase() == Phase::Live);
                    let any_conn = self
                        .watches
                        .iter()
                        .any(|s| matches!(s.watch.phase(), Phase::Connecting(_)));
                    let txt = if count <= 1 {
                        let phase = self.focused().map(|s| s.watch.phase());
                        let who = self.focused().and_then(|s| self.stream_name(&s.link));
                        match &phase {
                            Some(Phase::Live) => {
                                live_pill(ui, "AO VIVO");
                                match who {
                                    Some(n) => format!("Tela de {n}"),
                                    None => "Assistindo a tela".to_string(),
                                }
                            }
                            Some(Phase::Ended { title, .. }) => title.clone(),
                            Some(Phase::Connecting(m)) => {
                                ui.spinner();
                                m.clone()
                            }
                            _ => {
                                ui.spinner();
                                "Conectando à tela…".to_string()
                            }
                        }
                    } else {
                        if any_live {
                            live_pill(ui, "AO VIVO");
                        } else if any_conn {
                            ui.spinner();
                        }
                        let names: Vec<String> = self
                            .watches
                            .iter()
                            .enumerate()
                            .map(|(i, s)| self.stream_label(&s.link, i))
                            .collect();
                        format!("{count} telas · {}", names.join(", "))
                    };
                    // Room for the right-side action buttons; the title truncates cleanly if needed.
                    let room = (ui.available_width() - 310.0).max(40.0);
                    ui.allocate_ui(vec2(room, 30.0), |ui| {
                        ui.add(egui::Label::new(dt(txt, 15.0)).truncate());
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if count <= 1 {
                            if ghost(ui, "\u{E711}  Parar", 30.0)
                                .on_hover_text("Parar de assistir")
                                .clicked()
                            {
                                self.stop_watch(ui.ctx());
                                self.stage = !self.watches.is_empty();
                            }
                        } else if danger(ui, "\u{E711}  Parar todas", 30.0)
                            .on_hover_text("Parar de assistir todas as telas")
                            .clicked()
                        {
                            self.stop_all_watches(ui.ctx());
                        }
                        if ghost(ui, "\u{E8BD}  Chat", 30.0)
                            .on_hover_text(
                                "Voltar ao chat. As telas continuam abertas: volte pelo banner no topo do chat",
                            )
                            .clicked()
                        {
                            self.stage = false;
                        }
                        let add_lbl = if unwatched_count > 0 {
                            format!("\u{E710}  Telas (+{unwatched_count})")
                        } else {
                            "\u{E710}  Telas".to_string()
                        };
                        let add_btn = ghost(ui, &add_lbl, 30.0)
                            .on_hover_text("Adicionar ou remover telas nesta aba");
                        egui::Popup::menu(&add_btn).show(|ui| {
                            ui.set_min_width(230.0);
                            if !server_streams.is_empty() {
                                ui.label(sb("TELAS NO SERVIDOR", 11.0).color(MUT));
                                for (label, link, viewers) in &server_streams {
                                    if let Some(idx) =
                                        self.watches.iter().position(|w| w.link == *link)
                                    {
                                        if ui
                                            .button(rich(
                                                &format!("\u{E73E}  {label} (fechar)"),
                                                13.0,
                                                OK,
                                            ))
                                            .clicked()
                                        {
                                            close_idx = Some(idx);
                                            ui.close();
                                        }
                                    } else if ui
                                        .button(rich(
                                            &format!("\u{E710}  {label} · {viewers} assistindo"),
                                            13.0,
                                            TX,
                                        ))
                                        .clicked()
                                    {
                                        add_links.push(link.clone());
                                        ui.close();
                                    }
                                }
                                if unwatched_count >= 2 {
                                    ui.separator();
                                    if ui
                                        .button(rich(
                                            &format!(
                                                "\u{E80A}  Assistir todas ao vivo (+{unwatched_count})"
                                            ),
                                            13.0,
                                            ACC_HI,
                                        ))
                                        .clicked()
                                    {
                                        for (_, link, _) in &server_streams {
                                            if !self.watches.iter().any(|w| w.link == *link) {
                                                add_links.push(link.clone());
                                            }
                                        }
                                        ui.close();
                                    }
                                }
                                ui.separator();
                            }
                            if ui
                                .button(rich("\u{E71B}  Adicionar por link…", 13.0, TX))
                                .clicked()
                            {
                                open_link_modal = true;
                                ui.close();
                            }
                        });
                    });
                });
            });

        if let Some(i) = close_idx {
            self.close_stream(ui.ctx(), i);
        }
        for link in add_links {
            self.watch_stream(ui.ctx(), link);
        }
        if open_link_modal {
            self.open_add_watch();
        }
        if self.watches.is_empty() {
            return;
        }
        egui::Frame::new().fill(Color32::BLACK).show(ui, |ui| {
            let rect = ui.available_rect_before_wrap();
            ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| self.player(ui));
            ui.allocate_rect(rect, Sense::hover());
        });
    }

    /// Our own share in the middle of the server: what friends see, plus who watches.
    fn my_stage(&mut self, ui: &mut egui::Ui, i: usize) {
        let Some(s) = self.sessions.get(i) else {
            self.stage_mine = None;
            return;
        };
        if !s.preview_on() {
            let c = ui.ctx().clone();
            s.set_preview_repaint(true, Arc::new(move || c.request_repaint()));
        }
        let watching = s.hub.connected_count();
        let (size, started, preview) = (s.out_size, s.started, s.preview.clone());
        let mut close = false;
        egui::Panel::top("my-stage-bar")
            .resizable(false)
            .exact_size(52.0)
            .frame(
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(16, 0))
                    .stroke(Stroke::new(1.0, LINE)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    live_pill(ui, &format!("AO VIVO  {}", hms(started.elapsed())));
                    let txt = format!("Sua tela {} · {watching} assistindo", i + 1);
                    let room = (ui.available_width() - 330.0).max(40.0);
                    ui.allocate_ui(vec2(room, 30.0), |ui| {
                        ui.add(egui::Label::new(dt(txt, 15.0)).truncate());
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if ghost(ui, "\u{E71A}  Parar", 30.0).on_hover_text("Parar esta transmissão").clicked() {
                            self.stop_share(i);
                            close = true;
                        }
                        if ghost(ui, "\u{E713}  Gerenciar", 30.0)
                            .on_hover_text("Link, quem pode entrar e quem assiste (aba Transmitir)")
                            .clicked()
                        {
                            self.show_share(i);
                            self.tab = Tab::Share;
                        }
                        if ghost(ui, "\u{E8BD}  Chat", 30.0).clicked() {
                            close = true;
                        }
                    });
                });
            });
        if close {
            self.stage_mine = None;
            if let Some(s) = self.sessions.get(i) {
                s.set_preview(false); // decoding our own stream costs CPU: only while shown
            }
            self.stage = false;
            return;
        }
        egui::Frame::new().fill(Color32::BLACK).show(ui, |ui| {
            let rect = ui.available_rect_before_wrap();
            self.self_view
                .paint(ui, crate::video::fit(rect, size.0, size.1), preview);
            ui.allocate_rect(rect, Sense::hover());
        });
    }

    /// Uploads in progress (or failed) above the composer.
    fn upload_status(&mut self, ui: &mut egui::Ui) {
        let Some(v) = &self.voice else { return };
        let mut ups: Vec<(String, crate::files::Progress)> = v
            .transfers()
            .into_iter()
            .filter(|(_, p)| p.upload && (p.done < 1.0 || p.error.is_some()))
            .collect();
        ups.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        let mut dismiss = None;
        for (id, p) in &ups {
            ui.horizontal(|ui| {
                ui.label(RichText::new("\u{E898}").family(icons()).color(MUT));
                match &p.error {
                    Some(e) => {
                        ui.label(
                            RichText::new(format!("{}: {e}", p.name))
                                .size(12.5)
                                .color(WARN),
                        );
                        if ui.small_button("Fechar").clicked() {
                            dismiss = Some(id.clone());
                        }
                    }
                    None => {
                        ui.label(muted(format!("Enviando {}…", p.name), 12.5));
                        ui.add(
                            egui::ProgressBar::new(p.done)
                                .desired_width(160.0)
                                .show_percentage(),
                        );
                    }
                }
            });
        }
        if let Some(id) = dismiss {
            v.forget(&id);
        }
    }

    /// A link preview (fetched by the sender's app): site, linked title, description, picture.
    fn embed_card(
        &mut self,
        ui: &mut egui::Ui,
        e: &crate::preview::Embed,
        transfers: &std::collections::HashMap<String, crate::files::Progress>,
    ) {
        egui::Frame::new()
            .fill(S1)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(8)
            .inner_margin(Margin {
                left: 14,
                right: 12,
                top: 10,
                bottom: 10,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width().min(400.0));
                let bar = ui.max_rect();
                ui.painter().rect_filled(
                    Rect::from_min_max(
                        bar.left_top() - vec2(10.0, 4.0),
                        pos2(bar.left() - 7.0, bar.bottom() + 4.0),
                    ),
                    2,
                    ACC,
                );
                ui.spacing_mut().item_spacing.y = 4.0;
                if !e.s.is_empty() {
                    ui.label(muted(&e.s, 11.5));
                }
                let title = if e.ti.is_empty() {
                    e.u.as_str()
                } else {
                    e.ti.as_str()
                };
                ui.hyperlink_to(RichText::new(title).size(14.0).strong(), &e.u)
                    .on_hover_text(format!("Abrir no navegador: {}", e.u));
                if !e.d.is_empty() {
                    ui.add(egui::Label::new(RichText::new(&e.d).size(12.5).color(MUT)).wrap());
                }
                if let Some(vid) = &e.vid {
                    ui.add_space(4.0);
                    self.embed_video(ui, e.img.as_ref(), vid, transfers);
                } else if let Some(img) = &e.img {
                    ui.add_space(4.0);
                    self.attachment(ui, img, transfers);
                }
            });
    }

    /// A video (a preview's or an attachment): poster with a play button; plays right here with
    /// player controls (pause, seek, volume, open outside).
    fn embed_video(
        &mut self,
        ui: &mut egui::Ui,
        poster: Option<&crate::files::FileRef>,
        vid: &crate::files::FileRef,
        transfers: &std::collections::HashMap<String, crate::files::Progress>,
    ) {
        let ctx = ui.ctx().clone();
        let poster = poster.and_then(|f| self.picture(&ctx, f, transfers));
        let p = transfers.get(&vid.id);
        let mut ended = false;
        if let Some((id, clip, tex)) = &mut self.playing {
            if *id == vid.id {
                if clip.is_none() {
                    if let Some(path) = p.and_then(|p| p.path.clone()) {
                        *clip = Some(crate::clip::Clip::play(path, ctx.clone(), self.video_volume));
                    }
                }
                if let Some((w, h, px)) = clip.as_ref().and_then(|c| c.take()) {
                    let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &px);
                    match tex {
                        Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                        None => {
                            *tex = Some(ctx.load_texture(
                                "video-chat",
                                img,
                                egui::TextureOptions::LINEAR,
                            ))
                        }
                    }
                }
                ended = clip.as_ref().is_some_and(|c| c.finished());
            }
        }
        // An ended clip keeps its last picture under a replay button.
        let mine = self.playing.as_ref().filter(|c| c.0 == vid.id);
        let frame = mine.and_then(|c| c.2.clone());
        let started = mine.is_some();
        let paused = mine.and_then(|c| c.1.as_ref()).is_some_and(|c| c.paused());
        let shown = frame.clone().or(poster);
        let size = shown
            .as_ref()
            .map(|t| t.size_vec2())
            .unwrap_or(vec2(320.0, 180.0));
        let k = (ui.available_width().min(360.0) / size.x).min(320.0 / size.y);
        let (rect, r) = ui.allocate_exact_size(size * k, Sense::click());
        match &shown {
            Some(t) => egui::Image::new(t).corner_radius(8).paint_at(ui, rect),
            None => {
                ui.painter().rect_filled(rect, 8, Color32::BLACK);
            }
        }
        if frame.is_none() || paused || ended {
            let c = rect.center();
            ui.painter()
                .circle_filled(c, 26.0, Color32::from_black_alpha(170));
            match p.filter(|p| started && p.path.is_none() && p.error.is_none()) {
                Some(p) => ui.painter().text(
                    c,
                    egui::Align2::CENTER_CENTER,
                    format!("{:.0}%", p.done * 100.0),
                    egui::FontId::proportional(13.0),
                    TX,
                ),
                None => ui.painter().text(
                    c + vec2(if ended { 0.0 } else { 2.0 }, 0.0),
                    egui::Align2::CENTER_CENTER,
                    if ended { "\u{E72C}" } else { "\u{E768}" },
                    egui::FontId::new(22.0, icons()),
                    TX,
                ),
            };
        }
        if let Some(err) = p
            .and_then(|p| p.error.clone())
            .or_else(|| mine.and_then(|c| c.1.as_ref()).and_then(|c| c.error()))
        {
            ui.label(RichText::new(err).size(12.0).color(WARN));
        }
        let r = r
            .on_hover_text(match (started, ended, paused) {
                (false, ..) => "Assistir aqui",
                (_, true, _) => "Ver de novo",
                (_, _, true) => "Continuar",
                _ => "Pausar",
            })
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let path = p.and_then(|p| p.path.clone());
        let toggle = started && self.video_controls(ui, rect.width(), ended, path.as_deref());
        if r.clicked() || toggle {
            if let Some((_, clip, _)) = self.playing.as_mut().filter(|_| started) {
                match clip {
                    Some(_) if ended => *clip = None, // replays from the start next frame
                    Some(c) => c.set_paused(!c.paused()),
                    None => self.playing = None, // still downloading: cancel
                }
            } else if let Some(v) = &self.voice {
                if p.is_some_and(|p| p.error.is_some()) {
                    v.forget(&vid.id);
                }
                // Our own upload has no local copy in the cache yet: download it like anyone.
                if p.is_none_or(|p| p.error.is_some() || (p.upload && p.path.is_none())) {
                    v.fetch(vid);
                }
                self.playing = Some((vid.id.clone(), None, None));
            }
        }
        if let Some(path) = path {
            r.context_menu(|ui| {
                if ui.button("Abrir no player").clicked() {
                    open_path(&path, false);
                    ui.close();
                }
            });
        }
    }

    /// The bar under the playing chat video: play/pause, position, time, volume, open outside.
    /// True when play/pause was clicked (the caller handles it like a click on the picture).
    fn video_controls(
        &mut self,
        ui: &mut egui::Ui,
        w: f32,
        ended: bool,
        path: Option<&std::path::Path>,
    ) -> bool {
        let vol = &mut self.video_volume;
        let Some(c) = self.playing.as_ref().and_then(|p| p.1.as_ref()) else {
            return false;
        };
        let (pos, dur) = c.times();
        let mut toggle = false;
        ui.horizontal(|ui| {
            ui.set_width(w);
            ui.spacing_mut().item_spacing.x = 4.0;
            let btn = |ui: &mut egui::Ui, g: &str, tip: &str| {
                ui.add(
                    egui::Button::new(icon(g, 14.0, TX))
                        .frame(false)
                        .min_size(vec2(26.0, 26.0)),
                )
                .on_hover_text(tip)
            };
            let on = !c.paused() && !ended;
            toggle = btn(
                ui,
                if on { "\u{E769}" } else { "\u{E768}" },
                if on { "Pausar" } else { "Reproduzir" },
            )
            .clicked();
            let clock = |s: f32| format!("{}:{:02}", s as u32 / 60, s as u32 % 60);
            // Room left for the timeline: total minus buttons, clock and volume.
            let fixed = 26.0 * 2.0 + 70.0 + 60.0 + if path.is_some() { 30.0 } else { 0.0 } + 4.0 * 6.0;
            ui.spacing_mut().slider_width = (ui.available_width() - fixed).max(40.0);
            let mut at = pos.min(dur);
            let seek = ui.add_enabled(
                dur > 0.0 && !ended,
                egui::Slider::new(&mut at, 0.0..=dur.max(0.1)).show_value(false),
            );
            if seek.changed() {
                c.seek(at);
            }
            ui.label(muted(format!("{} / {}", clock(pos), clock(dur)), 11.5));
            let silent = *vol == 0.0;
            if btn(
                ui,
                if silent { "\u{E74F}" } else { "\u{E767}" },
                if silent { "Ativar som" } else { "Sem som" },
            )
            .clicked()
            {
                *vol = if silent { 1.0 } else { 0.0 };
            }
            ui.spacing_mut().slider_width = 60.0;
            ui.add(egui::Slider::new(vol, 0.0..=1.0).show_value(false))
                .on_hover_text("Volume");
            c.volume.store(vol.to_bits(), std::sync::atomic::Ordering::Relaxed);
            if let Some(path) = path {
                if btn(ui, "\u{E8A7}", "Abrir no player do Windows").clicked() {
                    open_path(path, false);
                }
            }
        });
        toggle
    }

    /// Starts loading a picture (up to 10 MB) and returns it once it is here.
    fn picture(
        &mut self,
        ctx: &egui::Context,
        f: &crate::files::FileRef,
        transfers: &std::collections::HashMap<String, crate::files::Progress>,
    ) -> Option<egui::TextureHandle> {
        let v = self.voice.as_ref()?;
        let p = transfers.get(&f.id);
        // Our own finished upload has no picture yet: fetch it too (fetch() replaces that entry).
        let fetchable = p.is_none_or(|p| p.upload && p.done >= 1.0 && p.error.is_none());
        if fetchable && f.is_image() && f.size <= 10 * 1024 * 1024 {
            v.fetch(f);
        }
        let thumb = p?.thumb.clone()?;
        Some(
            self.thumb_tex
                .entry(f.id.clone())
                .or_insert_with(|| {
                    ctx.load_texture(
                        format!("anexo-{}", f.id),
                        egui::ColorImage::from_rgba_unmultiplied([thumb.0, thumb.1], &thumb.2),
                        egui::TextureOptions::LINEAR,
                    )
                })
                .clone(),
        )
    }

    /// An attachment under a message: image preview, or a file card with download/open.
    fn attachment(
        &mut self,
        ui: &mut egui::Ui,
        f: &crate::files::FileRef,
        transfers: &std::collections::HashMap<String, crate::files::Progress>,
    ) {
        // A video plays right in the chat, like a link preview's (right click: open in the player).
        if f.is_video() {
            return self.embed_video(ui, None, f, transfers);
        }
        // Pictures load by themselves; other files on click.
        let pic = self.picture(&ui.ctx().clone(), f, transfers);
        let Some(v) = &self.voice else { return };
        let p = transfers.get(&f.id);
        if let Some(tex) = pic {
            let size = tex.size_vec2();
            let k = (ui.available_width().min(360.0) / size.x)
                .min(280.0 / size.y)
                .min(1.0);
            let r = ui
                .add(
                    egui::Image::new(&tex)
                        .fit_to_exact_size(size * k)
                        .corner_radius(8)
                        .sense(Sense::click()),
                )
                .on_hover_text(format!(
                    "{} · {} · clique para abrir",
                    f.name,
                    fmt_size(f.size)
                ))
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if r.clicked() {
                if let Some(path) = p.and_then(|p| p.path.as_ref()) {
                    open_path(path, false);
                }
            }
            if let Some(path) = p.and_then(|p| p.path.clone()) {
                r.context_menu(|ui| {
                    if ui.button("Abrir").clicked() {
                        open_path(&path, false);
                        ui.close();
                    }
                    if ui.button("Mostrar na pasta").clicked() {
                        open_path(&path, true);
                        ui.close();
                    }
                });
            }
            return;
        }
        egui::Frame::new()
            .fill(S1)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(10)
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_max_width(380.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if f.is_image() { "\u{EB9F}" } else { "\u{E8A5}" })
                            .family(icons())
                            .size(22.0)
                            .color(ACC_HI),
                    );
                    ui.vertical(|ui| {
                        ui.label(sb(&f.name, 13.5));
                        ui.label(muted(fmt_size(f.size), 11.5));
                    });
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| match p {
                            None => {
                                if ghost(ui, "Baixar", 30.0).clicked() {
                                    v.fetch(f);
                                }
                            }
                            Some(p) if p.error.is_some() => {
                                ui.label(
                                    RichText::new(p.error.clone().unwrap_or_default())
                                        .size(12.0)
                                        .color(WARN),
                                );
                                if ui.small_button("Tentar de novo").clicked() {
                                    v.forget(&f.id);
                                }
                            }
                            Some(p) => match &p.path {
                                Some(path) => {
                                    if ghost(ui, "Mostrar na pasta", 30.0).clicked() {
                                        open_path(path, true);
                                    }
                                    if f.openable() && ghost(ui, "Abrir", 30.0).clicked() {
                                        open_path(path, false);
                                    }
                                }
                                None => {
                                    ui.add(
                                        egui::ProgressBar::new(p.done)
                                            .desired_width(90.0)
                                            .show_percentage(),
                                    );
                                }
                            },
                        },
                    );
                });
            });
    }

    /// Microphone and output pickers (open from the user panel). Changes apply right away.
    fn device_picker(&mut self, ui: &mut egui::Ui) {
        let Some((mics, outs)) = self.devices.clone() else {
            return;
        };
        let pick = |ui: &mut egui::Ui,
                    id: &str,
                    label: &str,
                    list: &[(String, String)],
                    cur: &mut String| {
            let name = list
                .iter()
                .find(|(i, _)| i == cur)
                .map(|(_, n)| n.clone())
                .unwrap_or_else(|| "Padrão do Windows".into());
            let mut changed = false;
            ui.label(muted(label, 11.0));
            // Device names are long: one line, cut with …, full name on hover.
            let tip = name.clone();
            egui::ComboBox::from_id_salt(id)
                .width(ui.available_width())
                .truncate()
                .selected_text(name)
                .show_ui(ui, |ui| {
                    changed |= ui
                        .selectable_value(cur, String::new(), "Padrão do Windows")
                        .changed();
                    for (i, n) in list {
                        changed |= ui.selectable_value(cur, i.clone(), n).changed();
                    }
                })
                .response
                .on_hover_text(tip);
            changed
        };
        let mic = pick(ui, "mic-dev", "Microfone", &mics, &mut self.cfg.mic_device);
        let out = pick(
            ui,
            "out-dev",
            "Saída (voz e streams)",
            &outs,
            &mut self.cfg.out_device,
        );
        if mic || out {
            crate::audio::set_devices(&self.cfg.mic_device, &self.cfg.out_device);
            self.cfg.save();
            if out {
                crate::sounds::reset_output();
            }
            if let (true, Some(v)) = (mic, &self.voice) {
                v.reopen_mic();
            }
        }
    }

    /// Audio: whole system / one app / none, what that means, and the app list.
    fn audio_picker(&mut self, ui: &mut egui::Ui) {
        let mut sel = match self.cfg.audio {
            AudioChoice::App(_) | AudioChoice::Apps(_) => 1,
            AudioChoice::Off => 2,
            _ => 0,
        };
        let before = sel;
        segmented(ui, &["Sistema", "Só alguns apps", "Sem áudio"], &mut sel);
        if sel != before {
            self.cfg.audio = match sel {
                0 => AudioChoice::Auto,
                1 => AudioChoice::Apps(self.apps.first().cloned().into_iter().collect()),
                _ => AudioChoice::Off,
            };
        }
        let hint = match sel {
            0 if self.discord => "Sistema sem o Discord: sua voz do Discord não vaza.",
            0 => "Tudo o que você ouve no PC.",
            1 => "Só o som dos apps marcados, ex.: o jogo e a música.",
            _ => "Só vídeo, sem som.",
        };
        ui.label(muted(hint, 12.5));
        if let AudioChoice::App(a) = &self.cfg.audio {
            self.cfg.audio = AudioChoice::Apps(vec![a.clone()]);
        }
        if let AudioChoice::Apps(list) = &mut self.cfg.audio {
            let shown = match list.len() {
                0 => "Escolha os apps".to_string(),
                _ => list.join(", "),
            };
            egui::ComboBox::from_id_salt(ui.make_persistent_id("apps"))
                .width(ui.available_width())
                .truncate()
                .selected_text(shown)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show_ui(ui, |ui| {
                    for a in &self.apps {
                        let mut on = list.contains(a);
                        if ui.checkbox(&mut on, a.as_str()).changed() {
                            list.retain(|x| x != a);
                            if on {
                                list.push(a.clone());
                            }
                        }
                    }
                });
        }
    }

    /// "Transmitir na chamada": pick what to show and the audio, then go live for the voice channel.
    fn go_live_window(&mut self, ctx: &egui::Context) {
        if !self.go_live {
            return;
        }
        let mut open = true;
        let mut start = false;
        let (mut view, mut stop) = (None, None);
        dialog(ctx, "Transmitir na chamada", &mut open, 520.0).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.label(muted(
                "Quem está na voz vê \"AO VIVO\" no seu nome e assiste com um clique. Dá para ter várias telas no ar.",
                13.0,
            ));
            if !self.sessions.is_empty() {
                ui.label(dt("No ar agora", 13.0).color(MUT));
                for (i, s) in self.sessions.iter().enumerate() {
                    let n = s.hub.peers().iter().filter(|p| p.connected).count();
                    ui.horizontal(|ui| {
                        live_pill(ui, &hms(s.started.elapsed()));
                        ui.label(sb(format!("Tela {} · {}×{} · {n} assistindo", i + 1, s.out_size.0, s.out_size.1), 13.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ghost(ui, "Parar", 28.0).clicked() {
                                stop = Some(i);
                            }
                            if ghost(ui, "Ver", 28.0).on_hover_text("Ver aqui no servidor").clicked() {
                                view = Some(i);
                            }
                        });
                    });
                }
                ui.separator();
                ui.label(dt("Mais uma tela", 13.0).color(MUT));
            } else {
                ui.label(dt("O que mostrar", 13.0).color(MUT));
            }
            self.source_list(ui, "go-live");
            ui.add_space(4.0);
            ui.label(dt("Áudio", 13.0).color(MUT));
            self.audio_picker(ui);
            ui.label(muted(
                "O áudio vai sem a própria chamada: ninguém ouve a própria voz de volta.",
                12.5,
            ));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let q = match self.cfg.custom_kbps {
                    0 => Preset::ALL[self.cfg.preset].0.to_string(),
                    k => format!("{} a {:.1} Mbps", Preset::ALL[self.cfg.preset].0, k as f32 / 1000.0),
                };
                ui.label(muted(format!("Qualidade {q}, a da aba Transmitir."), 12.5));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    start = primary(ui, "\u{E93E}  Transmitir").clicked();
                });
            });
        });
        if let Some(i) = stop {
            self.stop_share(i);
        }
        if let Some(i) = view {
            self.show_mine(i);
            open = false;
        }
        if start {
            self.cfg.save();
            self.start();
            self.tab = Tab::Voice;
            open = false;
        }
        self.go_live = open;
    }

    /// Right click on the server name.
    fn server_menu(&mut self, ui: &mut egui::Ui) {
        if ui
            .add(egui::Button::new(rich(
                "\u{E8C8}  Convidar amigos (copiar código)",
                13.0,
                TX,
            )))
            .clicked()
        {
            let code = self.server_code.clone();
            self.copy(ui, &code);
            ui.close();
        }
        if self.community.is_some()
            && ui
                .add(egui::Button::new(rich(
                    "\u{E713}  Configurações do servidor",
                    13.0,
                    TX,
                )))
                .clicked()
        {
            self.show_settings = true;
            ui.close();
        }
        let v = self.voice.as_ref();
        let muted_now = v.is_some_and(|v| v.muted.load(std::sync::atomic::Ordering::Relaxed));
        if ui
            .checkbox(&mut self.cfg.sounds, "Sons de notificação")
            .changed()
        {
            self.cfg.save();
        }
        if ui
            .checkbox(&mut self.cfg.link_previews, "Prévia dos meus links")
            .on_hover_text("Seu app busca título e imagem dos links que você manda. O site vê o seu IP; os amigos nunca acessam o site.")
            .changed()
        {
            self.cfg.save();
        }
        if ui
            .button(if muted_now {
                "Ligar microfone"
            } else {
                "Mutar microfone"
            })
            .clicked()
        {
            if let Some(v) = v {
                v.muted
                    .store(!muted_now, std::sync::atomic::Ordering::Relaxed);
            }
            self.sound(if muted_now {
                Sound::Unmute
            } else {
                Sound::Mute
            });
            ui.close();
        }
        ui.separator();
        let leave = if self.community.is_some() {
            "Fechar meu servidor"
        } else {
            "Sair do servidor"
        };
        if ui.button(RichText::new(leave).color(LIVE)).clicked() {
            self.leave_voice();
            ui.close();
        }
    }

    /// Right click on a channel: join/leave voice; the host can also delete it.
    fn channel_menu(&mut self, ui: &mut egui::Ui, c: &crate::community::Channel, here: bool) {
        if c.voice {
            let (label, to) = if here {
                ("Sair da voz", None)
            } else {
                ("Entrar na voz", Some(c.id))
            };
            if ui.button(label).clicked() {
                if let Some(v) = &self.voice {
                    v.set_voice(to);
                }
                ui.close();
            }
        } else if ui.button("Abrir canal").clicked() {
            self.sel_ch = c.id;
            ui.close();
        }
        let Some(com) = self.community.clone() else {
            return;
        };
        ui.separator();
        let confirm = self.confirm_delete == Some(c.id);
        let label = if confirm {
            "Confirmar: apagar canal e mensagens"
        } else {
            "Excluir canal"
        };
        if ui.button(RichText::new(label).color(LIVE)).clicked() {
            if confirm {
                let mut cm = com.lock().unwrap();
                cm.remove_channel(c.id);
                cm.save();
                self.confirm_delete = None;
                ui.close();
            } else {
                self.confirm_delete = Some(c.id); // menu stays open for the second click
            }
        }
    }

    /// Someone's menu (right click on them anywhere, or inside `card_window` when `in_card`):
    /// profile, their screens, DM, friendship, volume, mute for us, host moderation, block.
    fn person_menu(
        &mut self,
        ui: &mut egui::Ui,
        st: &voice::State,
        uid: &str,
        m: Option<&voice::Member>,
        in_card: bool,
    ) {
        ui.set_min_width(220.0);
        let name = m.map(|m| m.name.clone()).unwrap_or_else(|| st.name_of(uid));
        if !in_card {
            ui.label(sb(&name, 14.0));
        }
        if let Some(m) = m {
            if !in_card {
                ui.label(muted(status_label(&m.st), 11.5).color(status_color(&m.st)));
            }
            if !m.bio.is_empty() {
                ui.add(egui::Label::new(muted(&m.bio, 12.0)).wrap());
            }
            for (k, (link, n)) in m.streams.iter().enumerate() {
                if let Some(idx) = self.watches.iter().position(|w| w.link == *link) {
                    let t = format!("\u{E73E}  Assistindo tela {} (fechar)", k + 1);
                    if ui.add(egui::Button::new(rich(&t, 13.0, OK))).clicked() {
                        self.close_stream(ui.ctx(), idx);
                        if in_card {
                            self.card = None;
                        } else {
                            ui.close();
                        }
                    }
                } else {
                    let t = format!("{I_BROADCAST}  Assistir a tela {} · {n} assistindo", k + 1);
                    if ui.add(egui::Button::new(rich(&t, 13.0, TX))).clicked() {
                        self.watch_stream(ui.ctx(), link.clone());
                        if in_card {
                            self.card = None;
                        } else {
                            ui.close();
                        }
                    }
                }
            }
        }
        if !crate::community::is_uid(uid) || uid == st.uid {
            if m.is_some() {
                ui.label(muted("App antigo: atualize para ter perfil e mensagens diretas.", 11.5));
            }
            return;
        }
        ui.separator();
        if !in_card && ui.button("\u{E8BD}  Ver perfil").clicked() {
            self.card = Some(uid.to_string());
            ui.close();
        }
        let blocked = st.rel.bl.iter().any(|b| b == uid);
        if !blocked && ui.button("Mensagem direta").clicked() {
            self.open_dm(uid);
            if !in_card {
                ui.close();
            }
        }
        let (fr, inc, out) = (
            st.rel.fr.iter().any(|x| x == uid),
            st.rel.inc.iter().any(|x| x == uid),
            st.rel.out.iter().any(|x| x == uid),
        );
        if !blocked {
            let (label, a) = match (fr, inc, out) {
                (true, _, _) => ("Desfazer amizade", "remove"),
                (_, true, _) => ("Aceitar pedido de amizade", "accept"),
                (_, _, true) => ("Cancelar pedido de amizade", "remove"),
                _ => ("Adicionar amigo", "add"),
            };
            if ui.button(label).clicked() {
                self.voice.as_ref().unwrap().friend(a, uid);
                if in_card {
                    self.card = None;
                } else {
                    ui.close();
                }
            }
        }
        if m.is_some_and(|m| m.vc.is_some()) || self.cfg.gains.contains_key(uid) {
            ui.separator();
            ui.label(muted("Volume na chamada (só para você)", 11.5));
            let mut g = self.cfg.gains.get(uid).copied().unwrap_or(1.0);
            let r = ui.add(
                egui::Slider::new(&mut g, 0.0..=2.0)
                    .custom_formatter(|x, _| format!("{:.0}%", x * 100.0)),
            );
            if r.changed() {
                if (g - 1.0).abs() < 0.02 {
                    self.cfg.gains.remove(uid);
                } else {
                    self.cfg.gains.insert(uid.to_string(), g);
                }
            }
            if r.drag_stopped() {
                self.cfg.save();
            }
        }
        let mut mine = self.cfg.muted_for_me.iter().any(|x| x == uid);
        if ui.checkbox(&mut mine, "Mutar para mim").changed() {
            self.cfg.muted_for_me.retain(|x| x != uid);
            if mine {
                self.cfg.muted_for_me.push(uid.to_string());
            }
            self.cfg.save();
        }
        if st.owner == st.uid && !st.owner.is_empty() {
            let mut on = st.smute.iter().any(|x| x == uid);
            if ui
                .checkbox(&mut on, "Mutar no servidor")
                .on_hover_text("Ninguém ouve essa pessoa até você desmutar")
                .changed()
            {
                self.voice.as_ref().unwrap().server_mute(uid, on);
            }
            if ui
                .button(RichText::new("Expulsar do servidor").color(WARN))
                .on_hover_text("Desconecta essa pessoa agora (ela pode entrar de novo com o convite)")
                .clicked()
            {
                self.voice.as_ref().unwrap().kick(uid);
                if in_card {
                    self.card = None;
                } else {
                    ui.close();
                }
            }
            let is_banned = st.banned.iter().any(|x| x == uid);
            if ui
                .button(RichText::new(if is_banned { "Desbanir do servidor" } else { "Banir do servidor" }).color(LIVE))
                .on_hover_text("Expulsa e impede de entrar novamente até você desbanir")
                .clicked()
            {
                self.voice.as_ref().unwrap().ban(uid, !is_banned);
                if in_card {
                    self.card = None;
                } else {
                    ui.close();
                }
            }
        }
        ui.separator();
        let label = if blocked { "Desbloquear" } else { "Bloquear" };
        if ui
            .button(RichText::new(label).color(if blocked { TX } else { LIVE }))
            .on_hover_text("Bloqueado: some do chat, não te manda mensagens nem pedidos, e você não ouve a voz")
            .clicked()
        {
            self.voice.as_ref().unwrap().friend(if blocked { "unblock" } else { "block" }, uid);
            if !blocked && self.dm.as_deref() == Some(uid) {
                self.dm = None;
            }
            if in_card {
                self.card = None;
            } else {
                ui.close();
            }
        }
        if ui.button("Copiar ID").clicked() {
            ui.ctx().copy_text(uid.to_string());
            if !in_card {
                ui.close();
            }
        }
    }

    /// The call bar under the server: where you are, the call buttons with labels, volume,
    /// audio devices and leaving the server.
    fn call_bar(&mut self, ui: &mut egui::Ui, st: &voice::State, info: &voice::ServerInfo) {
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        let Some(v) = self.voice.as_ref() else { return };
        let (mic_off, echo) = (v.muted.load(relaxed), v.echo.load(relaxed));
        let vc_name = st
            .voice_ch
            .and_then(|id| info.channels.iter().find(|c| c.id == id))
            .map(|c| c.name.clone());
        // Labels only when there is room for them (the bar holds up to 5 buttons).
        let wide = ui.available_width() > 1100.0;
        let me = v.profile();
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            // Us: picture, name and status; a click edits the profile.
            let chip = ui
                .scope(|ui| {
                    ui.set_width(if wide { 170.0 } else { 46.0 });
                    ui.horizontal(|ui| {
                        let f = self.face(ui, &me.name, me.av.as_ref(), 34.0);
                        status_dot(ui, f, &me.st);
                        if wide {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                ui.add(egui::Label::new(sb(&me.name, 13.0)).truncate());
                                ui.label(muted(status_label(&me.st), 11.5));
                            });
                        }
                    });
                })
                .response
                .interact(Sense::click())
                .on_hover_text("Seu perfil: nome, foto, bio e status")
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if chip.clicked() {
                self.open_profile();
            }
            ui.add_space(6.0);
            ui.allocate_ui(vec2(if wide { 230.0 } else { 160.0 }, 44.0), |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    match &vc_name {
                        Some(name) => {
                            // How long we have been in this call.
                            let time = st.voice_since.map(|t| format!(" · {}", hms(t.elapsed()))).unwrap_or_default();
                            ui.add(
                                egui::Label::new(sb(format!("● {name}{time}"), 13.5).color(OK))
                                    .truncate(),
                            )
                            .on_hover_text("Na voz · tempo nesta chamada");
                            if st.smute.contains(&st.uid) {
                                ui.label(RichText::new("Mutado no servidor por quem hospeda").size(11.5).color(WARN));
                            } else if let Some(e) = &st.mic_error {
                                ui.add(egui::Label::new(RichText::new(e).size(11.5).color(WARN)).truncate())
                                    .on_hover_text(e);
                            } else if echo {
                                ui.label(RichText::new("Teste: você está se ouvindo").size(11.5).color(WARN));
                            } else if let Some(p) = st.ping_ms {
                                ui.add(
                                    egui::Label::new(muted(
                                        format!("ping {p} ms · ~{} ms boca-ouvido", p + voice::PIPELINE_MS),
                                        11.5,
                                    ))
                                    .truncate(),
                                )
                                .on_hover_text(
                                    "Estimativa: ping até quem hospeda + captura, frame de 10 ms, \
                                     buffer de 20 ms e saída de áudio.",
                                );
                            }
                        }
                        None => {
                            ui.label(sb("Fora da voz", 13.5).color(MUT));
                            ui.add(egui::Label::new(muted("Clique num canal de voz para entrar", 11.5)).truncate());
                        }
                    }
                });
            });
            let label = |l: &'static str| wide.then_some(l);
            if call_button(ui, if mic_off { I_MUTED } else { I_MIC }, label(if mic_off { "Ligar mic" } else { "Mutar" }), mic_off)
                .on_hover_text(if mic_off { "Ligar microfone (Ctrl+Shift+M)" } else { "Mutar microfone (Ctrl+Shift+M)" })
                .clicked()
            {
                self.toggle_mute();
            }
            let deaf = self.deaf;
            if call_button(ui, if deaf { "\u{E74F}" } else { "\u{E7F6}" }, label(if deaf { "Voltar a ouvir" } else { "Ensurdecer" }), deaf)
                .on_hover_text(if deaf { "Voltar a ouvir (Ctrl+Shift+D)" } else { "Ensurdecer: não ouvir ninguém e mutar (Ctrl+Shift+D)" })
                .clicked()
            {
                self.toggle_deaf();
            }
            let v = self.voice.as_ref().unwrap();
            if vc_name.is_some() {
                if call_button(ui, "\u{E8D6}", label("Testar voz"), echo)
                    .on_hover_text("Testar minha voz: você se ouve pelo PC de quem hospeda, com o atraso real")
                    .clicked()
                {
                    v.echo.store(!echo, relaxed);
                }
                let live = !self.sessions.is_empty();
                if call_button(ui, I_BROADCAST, label(if live { "Minhas telas" } else { "Transmitir tela" }), live)
                    .on_hover_text(if live { "Suas telas no ar: ver, parar ou adicionar mais uma" } else { "Transmitir a tela para a chamada" })
                    .clicked()
                {
                    let ctx = ui.ctx().clone();
                    self.refresh_sources(&ctx);
                    self.go_live = true;
                }
                let v = self.voice.as_ref().unwrap();
                if call_button(ui, "\u{E778}", label("Sair da voz"), true)
                    .on_hover_text("Sair da voz")
                    .clicked()
                {
                    v.set_voice(None);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let leave = if self.community.is_some() { "Fechar meu servidor" } else { "Sair do servidor" };
                if ui
                    .add(egui::Button::new(icon("\u{E7E8}", 15.0, LIVE_TX)).frame(false).min_size(vec2(30.0, 30.0)))
                    .on_hover_text(leave)
                    .clicked()
                {
                    self.leave_voice();
                    return;
                }
                let open = self.devices.is_some();
                if toggle(ui, open, "\u{E713}  Áudio", 32.0)
                    .on_hover_text("Microfone, saída e sons de notificação")
                    .clicked()
                {
                    self.devices = (!open).then(|| (crate::audio::endpoints(false), crate::audio::endpoints(true)));
                }
                ui.spacing_mut().slider_width = if wide { 110.0 } else { 70.0 };
                let r = ui
                    .add(egui::Slider::new(&mut self.cfg.volume, 0.0..=1.0).show_value(false))
                    .on_hover_text("Volume da chamada");
                if r.changed() && !self.deaf {
                    if let Some(v) = &self.voice {
                        v.set_volume(self.cfg.volume);
                    }
                }
                if r.drag_stopped() {
                    self.cfg.save();
                }
                ui.label(icon("\u{E767}", 15.0, MUT));
            });
        });
    }

    /// Microphone, output, voice gate / PTT / gain, and notification sounds ("Áudio" button).
    fn audio_window(&mut self, ctx: &egui::Context) {
        if self.devices.is_none() {
            return;
        }
        let mut open = true;
        dialog(ctx, "Áudio e voz", &mut open, 440.0).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            self.device_picker(ui);
            ui.separator();

            let mut proc_changed = false;
            ui.horizontal(|ui| {
                ui.label(RichText::new("Ganho do microfone").size(13.0));
                let mut pct = self.cfg.mic_gain * 100.0;
                let r = ui.add(egui::Slider::new(&mut pct, 0.0..=250.0).suffix("%"));
                if r.changed() {
                    self.cfg.mic_gain = pct / 100.0;
                    proc_changed = true;
                }
                if r.drag_stopped() {
                    self.cfg.save();
                }
            });

            if ui
                .checkbox(&mut self.cfg.ptt_mode, "Apertar para falar (Push-to-Talk)")
                .on_hover_text("Funciona mesmo dentro de jogos em tela cheia")
                .changed()
            {
                proc_changed = true;
                self.cfg.save();
            }
            if self.cfg.ptt_mode {
                const PTT_KEYS: [(u32, &str); 6] = [
                    (0x56, "V"),
                    (0xA4, "Alt Esquerdo"),
                    (0x14, "Caps Lock"),
                    (0x05, "Mouse 4 (lateral)"),
                    (0x06, "Mouse 5 (lateral)"),
                    (0xC0, "' / ~"),
                ];
                let cur_lbl = PTT_KEYS
                    .iter()
                    .find(|(vk, _)| *vk == self.cfg.ptt_vk)
                    .map(|(_, l)| *l)
                    .unwrap_or("V");
                ui.horizontal(|ui| {
                    ui.label(muted("Tecla PTT", 12.5));
                    egui::ComboBox::from_id_salt("ptt-key")
                        .selected_text(cur_lbl)
                        .show_ui(ui, |ui| {
                            for (vk, lbl) in PTT_KEYS {
                                if ui.selectable_value(&mut self.cfg.ptt_vk, vk, lbl).changed() {
                                    proc_changed = true;
                                    self.cfg.save();
                                }
                            }
                        });
                });
            } else {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Corte de ruído (gate)").size(13.0));
                    let mut gate = self.cfg.vad_threshold * 1000.0;
                    let r = ui
                        .add(egui::Slider::new(&mut gate, 0.0..=60.0).fixed_decimals(0))
                        .on_hover_text(
                            "0 = microfone sempre aberto. Valores entre 6 e 18 cortam ruído de fundo e economizam banda.",
                        );
                    if r.changed() {
                        self.cfg.vad_threshold = gate / 1000.0;
                        proc_changed = true;
                    }
                    if r.drag_stopped() {
                        self.cfg.save();
                    }
                });
                // Live mic RMS level meter with threshold marker.
                if let Some(v) = &self.voice {
                    let level = (v.mic_level() * 1000.0 / 60.0).clamp(0.0, 1.0);
                    let thr = (self.cfg.vad_threshold * 1000.0 / 60.0).clamp(0.0, 1.0);
                    let (bar, _) = ui.allocate_exact_size(
                        vec2(ui.available_width(), 10.0),
                        Sense::hover(),
                    );
                    ui.painter().rect_filled(bar, 3, INPUT);
                    let fill_col = if level >= thr { OK } else { DIM };
                    ui.painter().rect_filled(
                        Rect::from_min_size(bar.min, vec2(bar.width() * level, bar.height())),
                        3,
                        fill_col,
                    );
                    if thr > 0.0 {
                        let x = bar.left() + bar.width() * thr;
                        ui.painter().vline(x, bar.y_range(), Stroke::new(2.0, ACC));
                    }
                    ctx.request_repaint_after(Duration::from_millis(40));
                }
            }
            if proc_changed && let Some(v) = &self.voice {
                v.set_audio_processing(
                    self.cfg.vad_threshold,
                    self.cfg.ptt_mode,
                    self.cfg.ptt_vk,
                    self.cfg.mic_gain,
                );
            }

            ui.separator();
            if ui
                .checkbox(&mut self.cfg.sounds, "Sons de notificação (mensagens, entradas e saídas)")
                .changed()
            {
                self.cfg.save();
            }
            ui.label(muted(
                "Atalhos globais: Ctrl+Shift+M mutar · Ctrl+Shift+D ensurdecer · Ctrl+Shift+G jogo em foco · Ctrl+Shift+R clipe MP4.",
                11.5,
            ));
        });
        if !open {
            self.devices = None;
        }
    }

    /// A picture (profile photo) when we have it, else the colored initial.
    fn face(&mut self, ui: &mut egui::Ui, name: &str, av: Option<&crate::files::FileRef>, size: f32) -> Rect {
        let tr = std::mem::take(&mut self.tr);
        let tex = av.and_then(|f| self.picture(&ui.ctx().clone(), f, &tr));
        self.tr = tr;
        let Some(t) = tex else {
            return avatar(ui, name, size);
        };
        let (r, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
        // The middle square of the picture, round.
        let s = t.size_vec2();
        let (du, dv) = if s.x > s.y {
            ((1.0 - s.y / s.x) / 2.0, 0.0)
        } else {
            (0.0, (1.0 - s.x / s.y) / 2.0)
        };
        egui::Image::new(&t)
            .uv(Rect::from_min_max(pos2(du, dv), pos2(1.0 - du, 1.0 - dv)))
            .corner_radius((size / 2.0) as u8)
            .paint_at(ui, r);
        r
    }

    /// One person in the people list: picture with status light, name, a second line.
    fn person_row(
        &mut self,
        ui: &mut egui::Ui,
        name: &str,
        av: Option<&crate::files::FileRef>,
        st: &str,
        sub: &str,
        stream: Option<&str>,
    ) -> egui::Response {
        // The row's click area first, so the "Assistir" button drawn over it gets its own clicks.
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
        if resp.hovered() {
            ui.painter().rect_filled(rect.expand(2.0), 4, S2);
        }
        let mut watch = None;
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.x = 9.0;
                let f = self.face(ui, name, av, 32.0);
                status_dot(ui, f, st);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.set_max_width(ui.available_width() - if stream.is_some() { 70.0 } else { 0.0 });
                    ui.add(egui::Label::new(sb(name, 13.0)).truncate().selectable(false));
                    ui.add(egui::Label::new(muted(sub, 11.5)).truncate().selectable(false));
                });
                if let Some(link) = stream {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ghost(ui, "Assistir", 28.0).clicked() {
                            watch = Some(link.to_string());
                        }
                    });
                }
            },
        );
        if let Some(link) = watch {
            self.watch_stream(ui.ctx(), link);
        }
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    fn member_list(&mut self, ui: &mut egui::Ui, st: &voice::State) {
        let blocked = |u: &str| st.rel.bl.iter().any(|b| b == u);
        // Invisible people only show while in a voice channel (there everyone hears them anyway).
        let online: Vec<&voice::Member> = st
            .members
            .iter()
            .filter(|m| (m.st != "inv" || m.vc.is_some()) && !blocked(&m.uid))
            .collect();
        ui.label(muted(format!("Online · {}", online.len() + 1), 12.0).color(DIM));
        ui.add_space(2.0);
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                let me = self.voice.as_ref().map(|v| v.profile()).unwrap_or_default();
                let sub = match (&me.bio, st.voice_ch) {
                    (b, _) if !b.is_empty() => b.clone(),
                    (_, Some(_)) => "na voz".into(),
                    _ => status_label(&me.st).into(),
                };
                let r = self.person_row(ui, &format!("{} (você)", me.name), me.av.as_ref(), &me.st, &sub, None);
                if r.on_hover_text("Editar seu perfil").clicked() {
                    self.open_profile();
                }
                for m in online {
                    let sub = match (m.stream(), m.vc, m.bio.is_empty()) {
                        (Some(_), _, _) => "transmitindo".to_string(),
                        (None, Some(_), _) => "na voz".to_string(),
                        (_, _, false) => m.bio.clone(),
                        _ => status_label(&m.st).to_string(),
                    };
                    let next_link = m
                        .streams
                        .iter()
                        .map(|s| s.0.as_str())
                        .find(|l| !self.watches.iter().any(|w| w.link == *l))
                        .or_else(|| m.stream());
                    let r = self.person_row(ui, &m.name, m.av.as_ref(), &m.st, &sub, next_link);
                    if r.clicked() && !m.uid.is_empty() {
                        self.card = Some(m.uid.clone());
                    }
                    r.context_menu(|ui| self.person_menu(ui, st, &m.uid, Some(m), false));
                }
                // Friends who aren't visible in the online list right now.
                let away: Vec<&String> = st
                    .rel
                    .fr
                    .iter()
                    .filter(|u| {
                        !st.members
                            .iter()
                            .any(|m| m.uid == **u && (m.st != "inv" || m.vc.is_some()))
                    })
                    .collect();
                if !away.is_empty() {
                    ui.add_space(6.0);
                    ui.label(muted(format!("Amigos offline · {}", away.len()), 12.0).color(DIM));
                }
                for u in away {
                    let name = st.name_of(u);
                    let r = self.person_row(ui, &name, None, "off", "offline", None);
                    if r.clicked() {
                        self.open_dm(u);
                    }
                    r.context_menu(|ui| self.person_menu(ui, st, u, None, false));
                }
            });
    }

    fn chat(&mut self, ui: &mut egui::Ui, st: &voice::State, info: &voice::ServerInfo) {
        if self.friends {
            return self.friends_page(ui, st);
        }
        let (dest, hint, dm) = match self.dm.clone() {
            Some(u) => {
                let name = st.name_of(&u);
                self.dm_header(ui, st, &u, &name);
                (voice::Dest::Dm(u), format!("Mensagem para @{name}"), true)
            }
            None => {
                let Some(ch) = info.channels.iter().find(|c| c.id == self.sel_ch).cloned() else {
                    ui.label(muted("Este servidor não tem canais de texto.", 14.0));
                    return;
                };
                self.channel_header(ui, st, &ch.name);
                (voice::Dest::Ch(ch.id), format!("Conversar em #{}", ch.name), false)
            }
        };
        let peer = match &dest {
            voice::Dest::Dm(u) => Some(u.clone()),
            voice::Dest::Ch(_) => None,
        };
        let blocked = |u: &str| st.rel.bl.iter().any(|b| b == u);
        if let Some(u) = peer.as_ref().filter(|u| blocked(u)) {
            ui.add_space(12.0);
            ui.label(muted("Você bloqueou essa pessoa. Desbloqueie para conversar.", 13.5));
            if ghost(ui, "Desbloquear", 32.0).clicked() {
                if let Some(v) = &self.voice {
                    v.friend("unblock", u);
                }
            }
            return;
        }
        egui::Panel::bottom("composer")
            .resizable(false)
            .frame(egui::Frame::new().inner_margin(Margin {
                top: 10,
                ..Default::default()
            }))
            .show(ui, |ui| self.composer(ui, &dest, &hint));
        let lines: Vec<&voice::Line> = match &dest {
            voice::Dest::Dm(u) => st.dms.iter().filter(|l| l.peer(&st.uid) == u).collect(),
            voice::Dest::Ch(c) => st.msgs.iter().filter(|l| l.ch == *c && !blocked(&l.uid)).collect(),
        };
        let can_delete_any = !dm && !st.owner.is_empty() && st.owner == st.uid;
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .stick_to_bottom(true)
            .show_viewport(ui, |ui, view| {
                ui.set_width(ui.available_width());
                let (width, origin) = (ui.available_width(), ui.min_rect().top());
                let transfers = self.voice.as_ref().map(|v| v.transfers()).unwrap_or_default();
                if lines.is_empty() {
                    ui.add_space(12.0);
                    match &peer {
                        Some(u) => {
                            ui.label(sb(st.name_of(u), 20.0));
                            ui.label(muted("Este é o começo da conversa de vocês dois. Só vocês veem estas mensagens.", 13.0));
                        }
                        None => {
                            ui.label(sb(hint.replace("Conversar em ", "Bem-vindo a "), 20.0));
                            ui.label(muted("Este é o começo do canal.", 13.0));
                        }
                    }
                }
                let mut prev: Option<&voice::Line> = None;
                for m in lines {
                    let grouped =
                        prev.is_some_and(|p| p.uid == m.uid && m.ts.saturating_sub(p.ts) < 300);
                    prev = Some(m);
                    let key = m.seq | if dm { 1 << 63 } else { 0 };
                    let busy = self.editing.as_ref().is_some_and(|e| e.0 == m.seq && e.1 == dm)
                        || self.react_pick == Some(key);
                    // Off screen, unchanged and measured at this width: reserve its space, skip the layout.
                    let top = ui.cursor().top() - origin;
                    if let Some(&(w, h, rev)) = self.chat_heights.get(&key) {
                        let off = top + h < view.top() - 400.0 || top > view.bottom() + 400.0;
                        if w == width && rev == m.rev && off && !busy {
                            ui.allocate_space(vec2(width, h));
                            continue;
                        }
                    }
                    let y0 = ui.cursor().top();
                    self.message(ui, st, m, grouped, dm, &transfers);
                    let rect = Rect::from_min_max(pos2(ui.min_rect().left(), y0), pos2(ui.min_rect().left() + width, ui.cursor().top()));
                    let mine = m.uid == st.uid;
                    self.message_tools(ui, rect, m, dm, mine, mine || can_delete_any);
                    self.chat_heights.insert(key, (width, ui.cursor().top() - y0 - ui.spacing().item_spacing.y, m.rev));
                }
                ui.add_space(6.0);
            });
    }

    fn channel_header(&mut self, ui: &mut egui::Ui, st: &voice::State, name: &str) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("#").size(20.0).color(DIM));
            ui.label(dt(name, 16.5));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (txt, c) = match &st.phase {
                    voice::Phase::Live => (format!("Conectado · {}", st.route), OK),
                    voice::Phase::Connecting(m) | voice::Phase::Ended(m) => (m.clone(), WARN),
                };
                ui.label(muted(txt, 12.0));
                let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                ui.painter().circle_filled(r.center(), 4.0, c);
            });
        });
        ui.separator();
        // Return to already-open watched screens in 1 click.
        if !self.watches.is_empty() {
            let n = self.watches.len();
            let text = if n == 1 {
                "Você está assistindo 1 tela".to_string()
            } else {
                format!("Você está assistindo {n} telas simultaneamente")
            };
            let btn = if n == 1 {
                "\u{E768}  Voltar à tela"
            } else {
                "\u{E80A}  Voltar às telas"
            };
            if self.live_banner(ui, &text, btn) {
                self.stage = true;
                self.stage_mine = None;
            }
        }
        // Who is sharing their screen right now: one click to watch. Ours too: one click to see it.
        if !self.sessions.is_empty() {
            let n = self.sessions.len();
            let text = format!("Você está transmitindo {n} tela{}", if n > 1 { "s" } else { "" });
            if self.live_banner(ui, &text, "\u{E890}  Ver") {
                self.show_mine(0);
            }
        }
        let mut all_live_links: Vec<String> = Vec::new();
        for m in st.members.iter().filter(|m| m.stream().is_some() && !st.rel.bl.contains(&m.uid)) {
            for (link, _) in &m.streams {
                all_live_links.push(link.clone());
            }
            let watching: u32 = m.streams.iter().map(|s| s.1).sum();
            let n_screens = m.streams.len();
            let unwatched: Vec<String> = m
                .streams
                .iter()
                .map(|s| s.0.clone())
                .filter(|l| !self.watches.iter().any(|w| w.link == *l))
                .collect();
            let text = if n_screens > 1 {
                format!("{} está transmitindo {n_screens} telas · {watching} assistindo", m.name)
            } else {
                format!("{} está transmitindo a tela · {watching} assistindo", m.name)
            };
            let btn = if unwatched.is_empty() {
                "\u{E768}  Ver"
            } else if n_screens > 1 {
                "\u{E80A}  Assistir todas"
            } else if !self.watches.is_empty() {
                "\u{E710}  Assistir junto"
            } else {
                "\u{E768}  Assistir"
            };
            if self.live_banner(ui, &text, btn) {
                if unwatched.is_empty() {
                    if let Some(link) = m.stream() {
                        self.watch_stream(ui.ctx(), link.to_string());
                    }
                } else {
                    for link in unwatched {
                        self.watch_stream(ui.ctx(), link);
                    }
                }
            }
        }
        // When 2+ distinct live streams exist in the server and at least 2 aren't open yet, offer 1-click "Assistir todas".
        let unwatched_all: Vec<String> = all_live_links
            .into_iter()
            .filter(|l| !self.watches.iter().any(|w| w.link == *l))
            .collect();
        if unwatched_all.len() >= 2 {
            let text = format!(
                "{} telas ao vivo no servidor agora",
                unwatched_all.len() + self.watches.len()
            );
            if self.live_banner(ui, &text, "\u{E80A}  Assistir todas") {
                for link in unwatched_all {
                    self.watch_stream(ui.ctx(), link);
                }
            }
        }
    }

    /// A red "is live" strip with one button; true when the button was clicked.
    fn live_banner(&mut self, ui: &mut egui::Ui, text: &str, button: &str) -> bool {
        let mut clicked = false;
        egui::Frame::new()
            .fill(LIVE_BG)
            .stroke(Stroke::new(1.0, LIVE_LINE))
            .corner_radius(4)
            .inner_margin(Margin {
                left: 12,
                right: 6,
                top: 6,
                bottom: 6,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(icon(I_BROADCAST, 15.0, LIVE));
                    let btn_reserve = (button.chars().count() as f32 * 7.5 + 34.0).clamp(100.0, 170.0);
                    let room = (ui.available_width() - btn_reserve).max(30.0);
                    ui.allocate_ui(vec2(room, 30.0), |ui| {
                        ui.add(egui::Label::new(sb(text, 13.5)).truncate());
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        clicked = ui
                            .add(
                                egui::Button::new(rich(button, 13.0, INK))
                                    .fill(ACC)
                                    .min_size(vec2(0.0, 30.0))
                                    .corner_radius(4),
                            )
                            .clicked();
                    });
                });
            });
        clicked
    }

    /// The top of a DM: who, their status, friendship and the person menu; a request banner.
    fn dm_header(&mut self, ui: &mut egui::Ui, st: &voice::State, uid: &str, name: &str) {
        let m = st.members.iter().find(|m| m.uid == uid).cloned();
        ui.horizontal(|ui| {
            let f = self.face(ui, name, m.as_ref().and_then(|m| m.av.as_ref()), 30.0);
            let s = m.as_ref().map(|m| m.st.as_str()).filter(|s| *s != "inv").unwrap_or("off");
            status_dot(ui, f, s);
            ui.label(dt(name, 16.5));
            ui.label(muted(status_label(s), 12.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let more = ui.add(egui::Button::new(icon("\u{E712}", 15.0, MUT)).frame(false)).on_hover_text("Mais");
                egui::Popup::menu(&more).show(|ui| self.person_menu(ui, st, uid, m.as_ref(), false));
            });
        });
        ui.separator();
        let stranger = !st.rel.fr.iter().any(|x| x == uid) && !self.cfg.dm_ok.iter().any(|x| x == uid);
        let they_wrote = st.dms.iter().any(|l| l.uid == uid);
        let we_wrote = st.dms.iter().any(|l| l.uid == st.uid && l.to == uid);
        if self.cfg.dm_requests && stranger && they_wrote && !we_wrote {
            egui::Frame::new()
                .fill(S2)
                .corner_radius(4)
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(sb(format!("{name} não é seu amigo e quer conversar."), 13.5));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ghost(ui, "Bloquear", 28.0).clicked() {
                                if let Some(v) = &self.voice {
                                    v.friend("block", uid);
                                }
                                self.dm = None;
                            }
                            if ghost(ui, "Aceitar", 28.0).clicked() {
                                self.cfg.dm_ok.push(uid.to_string());
                                self.cfg.save();
                            }
                        });
                    });
                });
        }
    }

    /// Attach button, text field, uploads; Enter sends. Drafts are kept per channel / DM.
    fn composer(&mut self, ui: &mut egui::Ui, dest: &voice::Dest, hint: &str) {
        self.upload_status(ui);
        let dkey = match dest {
            voice::Dest::Ch(id) => format!("ch:{id}"),
            voice::Dest::Dm(u) => format!("dm:{u}"),
        };
        let mut draft = self.drafts.remove(&dkey).unwrap_or_default();
        let mut pick = false;
        let r = ui
            .horizontal(|ui| {
                pick = ui
                    .add(
                        egui::Button::new(icon("\u{E710}", 16.0, MUT))
                            .fill(S1)
                            .stroke(Stroke::new(1.0, LINE))
                            .min_size(vec2(44.0, 44.0))
                            .corner_radius(4),
                    )
                    .on_hover_text("Enviar foto, GIF, vídeo ou documento (até 25 MB). Também dá para arrastar para cá.")
                    .clicked();
                ui.add(
                    egui::TextEdit::singleline(&mut draft)
                        .hint_text(hint)
                        .char_limit(crate::community::MAX_TEXT)
                        .desired_width(f32::INFINITY)
                        .margin(vec2(14.0, 13.0)),
                )
            })
            .inner;
        let mut files: Vec<std::path::PathBuf> = ui.ctx().input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if pick {
            files.extend(pick_file());
        }
        // Ctrl+V with an image in the Windows clipboard (Win+Shift+S, PrintScreen, Copy Image)
        // encodes it to PNG via WIC and uploads directly into the chat.
        if r.has_focus()
            && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::V))
            && let Some(img_path) = crate::clipboard_img::grab_clipboard_png()
        {
            files.push(img_path);
        }
        if let Some(v) = &self.voice {
            for (k, path) in files.into_iter().enumerate() {
                // The typed text goes with the first file.
                let text = if k == 0 { std::mem::take(&mut draft) } else { String::new() };
                v.send_file(dest.clone(), path, text);
            }
        }
        if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            if let Some(v) = &self.voice {
                v.post(dest, &draft);
            }
            draft.clear();
            r.request_focus();
        }
        if !draft.is_empty() {
            self.drafts.insert(dkey, draft);
        }
    }

    /// One message: who and when (unless grouped), text (or the edit box), attachment,
    /// link preview, reactions.
    fn message(
        &mut self,
        ui: &mut egui::Ui,
        st: &voice::State,
        m: &voice::Line,
        grouped: bool,
        dm: bool,
        transfers: &std::collections::HashMap<String, crate::files::Progress>,
    ) {
        if !grouped {
            ui.add_space(8.0);
        }
        ui.horizontal_top(|ui| {
            if grouped {
                ui.add_space(46.0);
            } else {
                let av = if m.uid == st.uid {
                    self.voice.as_ref().and_then(|v| v.profile().av)
                } else {
                    st.members.iter().find(|x| x.uid == m.uid).and_then(|x| x.av.clone())
                };
                self.face(ui, &m.name, av.as_ref(), 36.0);
                ui.add_space(4.0);
            }
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                if !grouped {
                    ui.horizontal(|ui| {
                        ui.label(sb(&m.name, 14.0));
                        if m.uid.starts_with("discord:") {
                            ui.label(RichText::new("Discord").size(10.5).color(ACC_HI))
                                .on_hover_text("Mensagem importada do Discord");
                        }
                        ui.label(muted(local_time(m.ts), 11.5));
                    });
                }
                let editing = self.editing.as_ref().is_some_and(|e| e.0 == m.seq && e.1 == dm);
                if editing {
                    let (mut save, mut cancel) = (false, false);
                    if let Some((_, _, text)) = &mut self.editing {
                        let r = ui.add(
                            egui::TextEdit::singleline(text)
                                .char_limit(crate::community::MAX_TEXT)
                                .desired_width(f32::INFINITY)
                                .margin(vec2(10.0, 8.0)),
                        );
                        if std::mem::take(&mut self.edit_focus) {
                            r.request_focus();
                        }
                        save = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
                        ui.label(muted("Enter salva · Esc cancela", 11.0));
                    }
                    if save {
                        if let (Some((seq, dm, text)), Some(v)) = (self.editing.take(), &self.voice) {
                            if text.trim() != m.text {
                                v.edit(seq, dm, &text);
                            }
                        }
                    } else if cancel {
                        self.editing = None;
                    }
                } else if !m.text.is_empty() {
                    msg_text(ui, &m.text);
                }
                if m.edited && !editing {
                    ui.label(muted("(editado)", 10.5).color(DIM));
                }
                if let Some(f) = &m.file {
                    self.attachment(ui, f, transfers);
                }
                if let Some(e) = &m.embed {
                    self.embed_card(ui, e, transfers);
                }
                if !m.reacts.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        for (e, who) in &m.reacts {
                            let mine = who.contains(&st.uid);
                            let names: Vec<String> = who.iter().map(|u| st.name_of(u)).collect();
                            let r = ui
                                .add(
                                    egui::Button::new(RichText::new(format!("{e} {}", who.len())).size(13.0))
                                        .fill(if mine { ACC.gamma_multiply(0.25) } else { S2 })
                                        .stroke(Stroke::new(1.0, if mine { ACC } else { LINE }))
                                        .corner_radius(10),
                                )
                                .on_hover_text(names.join(", "));
                            if r.clicked() {
                                if let Some(v) = &self.voice {
                                    v.react(m.seq, dm, e);
                                }
                            }
                        }
                    });
                }
            });
        });
    }

    /// While the pointer is over a message: react, edit (ours), delete (ours, or any as host).
    fn message_tools(&mut self, ui: &mut egui::Ui, rect: Rect, m: &voice::Line, dm: bool, mine: bool, can_delete: bool) {
        let key = m.seq | if dm { 1 << 63 } else { 0 };
        let picking = self.react_pick == Some(key);
        if !picking && !ui.rect_contains_pointer(rect.expand2(vec2(0.0, 6.0))) {
            if self.confirm_del == Some(key) {
                self.confirm_del = None;
            }
            return;
        }
        ui.painter().rect_filled(rect.expand2(vec2(4.0, 1.0)), 4, Color32::from_white_alpha(4));
        // Painted by hand over the message: nothing here moves the chat's layout.
        let button = |ui: &mut egui::Ui, b: Rect, k: usize, text: &str, font: FontId, color: Color32| {
            let r = ui.interact(b, ui.make_persistent_id(("msg-tool", key, k)), Sense::click());
            if r.hovered() {
                ui.painter().rect_filled(b.shrink(2.0), 4, S3);
            }
            ui.painter().text(b.center(), Align2::CENTER_CENTER, text, font, color);
            r.on_hover_cursor(egui::CursorIcon::PointingHand)
        };
        if picking {
            // The reaction choices, in place of the tools.
            let w = 34.0 * crate::community::REACTIONS.len() as f32;
            let bar = Rect::from_min_size(pos2(rect.right() - w - 6.0, rect.top() - 4.0), vec2(w, 32.0));
            ui.painter().rect_filled(bar, 6, S2);
            ui.painter().rect_stroke(bar, 6, Stroke::new(1.0, LINE), egui::StrokeKind::Inside);
            for (i, e) in crate::community::REACTIONS.iter().enumerate() {
                let b = Rect::from_min_size(bar.min + vec2(i as f32 * 34.0, 0.0), vec2(34.0, 32.0));
                if button(ui, b, i, e, FontId::proportional(17.0), TX).clicked() {
                    if let Some(v) = &self.voice {
                        v.react(m.seq, dm, e);
                    }
                    self.react_pick = None;
                }
            }
            let away = !ui.rect_contains_pointer(bar.union(rect)) && ui.input(|i| i.pointer.any_click());
            if away || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.react_pick = None;
            }
            return;
        }
        let tools: Vec<(&str, &str)> = [
            Some(("\u{E76E}", "Reagir")),
            (mine && !m.uid.starts_with("discord:")).then_some(("\u{E70F}", "Editar")),
            can_delete.then_some(("\u{E74D}", "Apagar")),
        ]
        .into_iter()
        .flatten()
        .collect();
        let w = 32.0 * tools.len() as f32;
        let bar = Rect::from_min_size(pos2(rect.right() - w - 6.0, rect.top() - 4.0), vec2(w, 28.0));
        ui.painter().rect_filled(bar, 6, S2);
        ui.painter().rect_stroke(bar, 6, Stroke::new(1.0, LINE), egui::StrokeKind::Inside);
        for (i, (glyph, tip)) in tools.into_iter().enumerate() {
            let b = Rect::from_min_size(bar.min + vec2(i as f32 * 32.0, 0.0), vec2(32.0, 28.0));
            let armed = tip == "Apagar" && self.confirm_del == Some(key);
            let color = if armed { LIVE } else { MUT };
            let tip = if armed { "Clique de novo para apagar" } else { tip };
            let r = button(ui, b, 100 + i, glyph, FontId::new(14.0, icons()), color).on_hover_text(tip);
            if !r.clicked() {
                continue;
            }
            match glyph {
                "\u{E76E}" => self.react_pick = Some(key),
                "\u{E70F}" => {
                    self.editing = Some((m.seq, dm, m.text.clone()));
                    self.edit_focus = true;
                }
                _ if armed => {
                    if let Some(v) = &self.voice {
                        v.delete(m.seq, dm);
                    }
                    self.confirm_del = None;
                }
                _ => self.confirm_del = Some(key),
            }
        }
    }

    /// Friends: online, all, pending requests, blocked, DM requests; add someone by id.
    fn friends_page(&mut self, ui: &mut egui::Ui, st: &voice::State) {
        let Some(v) = self.voice.as_ref() else { return };
        ui.horizontal(|ui| {
            ui.label(icon("\u{E716}", 18.0, DIM));
            ui.label(dt("Amigos", 16.5));
        });
        ui.separator();
        let (_, requests) = self.dm_threads(st);
        let labels = [
            "Online".to_string(),
            "Todos".to_string(),
            format!("Pendentes ({})", st.rel.inc.len() + st.rel.out.len()),
            format!("Bloqueados ({})", st.rel.bl.len()),
            format!("Pedidos de mensagem ({})", requests.len()),
        ];
        let labels: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();
        segmented(ui, &labels, &mut self.friends_tab);
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(muted("Adicionar pelo ID", 13.0));
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.friend_code)
                    .hint_text("ex.: 3fa9c01b77d2")
                    .char_limit(12)
                    .font(egui::TextStyle::Monospace)
                    .desired_width(150.0),
            );
            let code = self.friend_code.trim().to_lowercase();
            let ok = crate::community::is_uid(&code) && code != st.uid;
            let go = ui.add_enabled_ui(ok, |ui| ghost(ui, "Enviar pedido", 30.0)).inner.clicked()
                || (ok && r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
            if go {
                v.friend("add", &code);
                self.friend_code.clear();
                self.toasts.push(("Pedido de amizade enviado".into(), Instant::now()));
            }
            ui.label(muted(format!("Seu ID: {}", st.uid), 12.0));
            if ui.small_button("Copiar").clicked() {
                ui.ctx().copy_text(st.uid.clone());
            }
        });
        ui.add_space(6.0);
        let online = |u: &str| st.members.iter().find(|m| m.uid == u && m.st != "inv").cloned();
        // (id, second line, buttons)
        let rows: Vec<(String, String, Vec<(&str, &str)>)> = match self.friends_tab {
            0 | 1 => st
                .rel
                .fr
                .iter()
                .filter(|u| self.friends_tab == 1 || online(u).is_some())
                .map(|u| {
                    let sub = online(u).map(|m| status_label(&m.st).to_string()).unwrap_or("offline".into());
                    (u.clone(), sub, vec![("Mensagem", "dm"), ("Desfazer amizade", "remove")])
                })
                .collect(),
            2 => st
                .rel
                .inc
                .iter()
                .map(|u| (u.clone(), "quer ser seu amigo".to_string(), vec![("Aceitar", "accept"), ("Recusar", "decline")]))
                .chain(st.rel.out.iter().map(|u| (u.clone(), "pedido enviado".to_string(), vec![("Cancelar", "remove")])))
                .collect(),
            3 => st
                .rel
                .bl
                .iter()
                .map(|u| (u.clone(), "bloqueado".to_string(), vec![("Desbloquear", "unblock")]))
                .collect(),
            _ => requests
                .iter()
                .map(|u| (u.clone(), "quer conversar".to_string(), vec![("Ver mensagem", "dm"), ("Aceitar", "ok"), ("Bloquear", "block")]))
                .collect(),
        };
        if rows.is_empty() {
            ui.add_space(20.0);
            ui.label(muted(
                match self.friends_tab {
                    0 => "Nenhum amigo online agora.",
                    1 => "Nenhum amigo ainda. Clique com o botão direito em alguém e escolha \"Adicionar amigo\", ou use o ID.",
                    2 => "Nenhum pedido pendente.",
                    3 => "Ninguém bloqueado.",
                    _ => "Nenhum pedido de mensagem.",
                },
                13.5,
            ));
        }
        let mut act: Option<(String, &str)> = None;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            for (u, sub, buttons) in &rows {
                let m = online(u);
                let name = st.name_of(u);
                ui.horizontal(|ui| {
                    let f = self.face(ui, &name, m.as_ref().and_then(|m| m.av.as_ref()), 34.0);
                    status_dot(ui, f, m.as_ref().map(|m| m.st.as_str()).unwrap_or("off"));
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.label(sb(&name, 13.5));
                        ui.label(muted(sub, 11.5));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        for (label, a) in buttons.iter().rev() {
                            if ghost(ui, label, 28.0).clicked() {
                                act = Some((u.clone(), a));
                            }
                        }
                    });
                });
                ui.separator();
            }
        });
        match act {
            Some((u, "dm")) => self.open_dm(&u),
            Some((u, "ok")) => {
                self.cfg.dm_ok.push(u.clone());
                self.cfg.save();
                self.open_dm(&u);
            }
            Some((u, a)) => {
                if let Some(v) = &self.voice {
                    v.friend(a, &u);
                }
            }
            None => {}
        }
    }

    /// Our name, picture, bio, status and who can DM us.
    fn profile_window(&mut self, ctx: &egui::Context) {
        let Some(mut p) = self.profile_draft.take() else {
            return;
        };
        let mut open = true;
        let mut save = false;
        let uid = crate::community::uid(&self.cfg.auth);
        let current = self.voice.as_ref().map(|v| v.profile()).unwrap_or_default();
        dialog(ctx, "Seu perfil", &mut open, 460.0).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.horizontal(|ui| {
                let f = self.face(ui, &p.name, current.av.as_ref(), 72.0);
                status_dot(ui, f, &p.st);
                ui.vertical(|ui| {
                    if ghost(ui, "\u{EB9F}  Trocar foto", 30.0)
                        .on_hover_text("PNG, JPG, GIF ou WebP de até 2 MB")
                        .clicked()
                    {
                        if let Some(path) = pick_file() {
                            let ok = ["png", "jpg", "jpeg", "gif", "bmp", "webp"].iter().any(|e| {
                                path.extension().is_some_and(|x| x.eq_ignore_ascii_case(e))
                            });
                            if ok {
                                self.cfg.avatar = path.display().to_string();
                                self.cfg.save();
                                if let Some(v) = &self.voice {
                                    v.set_avatar(path);
                                }
                            } else {
                                self.toasts.push(("Escolha uma imagem (PNG, JPG, GIF ou WebP).".into(), Instant::now()));
                            }
                        }
                    }
                    if current.av.is_some() && ui.small_button("Remover foto").clicked() {
                        self.cfg.avatar.clear();
                        self.cfg.save();
                        if let Some(v) = &self.voice {
                            v.set_profile(voice::Profile { av: None, ..current.clone() });
                        }
                    }
                });
            });
            ui.label(muted("Nome", 12.0));
            ui.add(egui::TextEdit::singleline(&mut p.name).char_limit(24).desired_width(f32::INFINITY));
            ui.label(muted("Bio", 12.0));
            ui.add(
                egui::TextEdit::multiline(&mut p.bio)
                    .char_limit(voice::MAX_BIO)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY)
                    .hint_text("Algo sobre você"),
            );
            ui.label(muted("Status", 12.0));
            let codes = ["on", "idle", "dnd", "inv"];
            let mut sel = codes.iter().position(|c| *c == p.st).unwrap_or(0);
            segmented(ui, &["Online", "Ausente", "Não perturbe", "Invisível"], &mut sel);
            p.st = codes[sel].to_string();
            ui.label(muted(
                match sel {
                    2 => "Sem sons nem avisos de mensagens.",
                    3 => "Você aparece offline na lista (na voz, quem está no canal ainda te vê).",
                    _ => "Todos veem você na lista de quem está online.",
                },
                12.0,
            ));
            ui.label(muted("Mensagens diretas", 12.0));
            let mut dm = self.cfg.dm_requests as usize;
            segmented(ui, &["Qualquer pessoa", "Só com pedido"], &mut dm);
            if (dm == 1) != self.cfg.dm_requests {
                self.cfg.dm_requests = dm == 1;
                self.cfg.save();
            }
            ui.label(muted(
                if dm == 1 {
                    "Mensagens de quem não é seu amigo ficam em \"Pedidos de mensagem\" até você aceitar."
                } else {
                    "Qualquer pessoa do servidor pode te mandar mensagem."
                },
                12.0,
            ));
            ui.horizontal(|ui| {
                ui.label(muted(format!("Seu ID: {uid}"), 12.0));
                if ui.small_button("Copiar").clicked() {
                    ui.ctx().copy_text(uid.clone());
                }
            });
            ui.add_space(4.0);
            save = primary(ui, "Salvar").clicked();
        });
        if save {
            self.cfg.viewer_name = crate::community::clean(&p.name, 24);
            self.cfg.bio = crate::community::clean(&p.bio.replace('\n', " "), voice::MAX_BIO);
            self.cfg.status = p.st.clone();
            self.cfg.save();
            if let Some(v) = &self.voice {
                // The picture may have changed meanwhile: keep the latest.
                v.set_profile(voice::Profile { av: v.profile().av, ..p });
            }
        } else if open {
            self.profile_draft = Some(p);
        }
    }

    /// Someone's profile: picture, status, bio and what we can do.
    fn card_window(&mut self, ctx: &egui::Context, st: &voice::State) {
        let Some(uid) = self.card.clone() else { return };
        let m = st.members.iter().find(|m| m.uid == uid).cloned();
        let name = m.as_ref().map(|m| m.name.clone()).unwrap_or_else(|| st.name_of(&uid));
        let mut open = true;
        dialog(ctx, &name, &mut open, 380.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let f = self.face(ui, &name, m.as_ref().and_then(|m| m.av.as_ref()), 64.0);
                let s = m.as_ref().map(|m| m.st.as_str()).filter(|s| *s != "inv").unwrap_or("off");
                status_dot(ui, f, s);
                ui.vertical(|ui| {
                    ui.label(sb(&name, 16.0));
                    ui.label(muted(status_label(s), 12.0).color(status_color(s)));
                    ui.label(muted(format!("ID {uid}"), 11.0).color(DIM));
                });
            });
            ui.separator();
            self.person_menu(ui, st, &uid, m.as_ref(), true);
        });
        if !open {
            self.card = None;
        }
    }


    /// Host only: name, channels and the Discord import.
    fn server_settings(&mut self, ctx: &egui::Context) {
        let Some(com) = self.community.clone() else {
            return;
        };
        let mut open = self.show_settings;
        let mut rotate = false;
        let mut unban: Option<String> = None;
        dialog(ctx, "Configurações do servidor", &mut open, 460.0)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.label(sb("Nome do servidor", 13.5));
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.edit_name).char_limit(24).desired_width(260.0));
                    if ghost(ui, "Salvar", 30.0).clicked() {
                        let n = crate::community::clean(&self.edit_name, 24);
                        if !n.is_empty() {
                            let mut c = com.lock().unwrap();
                            c.name = n;
                            c.save();
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(muted("Convite vazou? Gere um novo (invalida o anterior).", 12.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ghost(ui, "Gerar novo convite", 28.0).clicked() {
                            rotate = true;
                        }
                    });
                });
                let banned = com.lock().unwrap().banned.clone();
                if !banned.is_empty() {
                    ui.separator();
                    ui.label(sb(format!("Banidos ({})", banned.len()), 13.5));
                    let names = com.lock().unwrap().names.clone();
                    for u in banned {
                        ui.horizontal(|ui| {
                            let n = names.get(&u).cloned().unwrap_or_else(|| format!("#{u}"));
                            ui.label(format!("{n} ({u})"));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ghost(ui, "Desbanir", 26.0).clicked() {
                                    unban = Some(u.clone());
                                }
                            });
                        });
                    }
                }
                ui.separator();
                ui.label(sb("Canais", 13.5));
                let channels = com.lock().unwrap().channels.clone();
                for c in &channels {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(if c.voice { "\u{E767}" } else { "#" }).family(if c.voice { icons() } else { FontFamily::Proportional }).color(DIM));
                        ui.label(&c.name);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let confirm = self.confirm_delete == Some(c.id);
                            let label = if confirm { "Apagar canal e mensagens?" } else { "Excluir" };
                            if ui.add(egui::Button::new(RichText::new(label).size(12.0).color(LIVE)).frame(false)).clicked() {
                                if confirm {
                                    let mut cm = com.lock().unwrap();
                                    cm.remove_channel(c.id);
                                    cm.save();
                                    self.confirm_delete = None;
                                } else {
                                    self.confirm_delete = Some(c.id);
                                }
                            }
                        });
                    });
                }
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.new_channel).hint_text("novo-canal").char_limit(24).desired_width(180.0));
                    ui.checkbox(&mut self.new_channel_voice, "de voz");
                    if ghost(ui, "Criar", 30.0).clicked() {
                        let mut c = com.lock().unwrap();
                        if c.add_channel(&self.new_channel, self.new_channel_voice).is_some() {
                            c.save();
                            self.new_channel.clear();
                        }
                    }
                });
                ui.separator();
                ui.label(sb("Trazer do Discord", 13.5));
                ui.label(muted(
                    "Copia os canais e as últimas 1000 mensagens de cada canal de texto. \
                     As pessoas entram de novo pelo código; o histórico aparece com o nome de cada uma.",
                    12.5,
                ));
                ui.label(muted(
                    "1. Em discord.com/developers/applications crie um app → Bot → Reset Token e copie.\n\
                     2. Ainda em Bot, ligue \"Message Content Intent\".\n\
                     3. Em OAuth2 → URL Generator marque bot + View Channels + Read Message History, abra o link e adicione ao seu servidor.\n\
                     4. No Discord: botão direito no servidor → Copiar ID (ative o Modo Desenvolvedor).",
                    12.0,
                ));
                ui.add(egui::TextEdit::singleline(&mut self.dc_token).password(true).hint_text("Token do bot (não fica salvo)").desired_width(f32::INFINITY));
                ui.add(egui::TextEdit::singleline(&mut self.dc_guild).hint_text("ID do servidor do Discord").desired_width(f32::INFINITY));
                let busy = self.import_rx.is_some();
                if ui.add_enabled_ui(!busy, |ui| primary(ui, "Importar do Discord")).inner.clicked() {
                    let (tx, rx) = channel();
                    let (token, guild, com, status, c) = (
                        std::mem::take(&mut self.dc_token),
                        self.dc_guild.clone(),
                        com.clone(),
                        self.import_status.clone(),
                        ui.ctx().clone(),
                    );
                    std::thread::spawn(move || {
                        let set = |s: String| {
                            *status.lock().unwrap() = s;
                            c.request_repaint();
                        };
                        let key = crate::voice_host::room_key(&com.lock().unwrap().token);
                        let r = crate::discord::import(&token, &guild, &com, &key, &set)
                            .inspect(|_| com.lock().unwrap().save())
                            .map(|d| {
                                let mut s = format!("Pronto: {} canais e {} mensagens importados.", d.channels, d.msgs);
                                if !d.skipped.is_empty() {
                                    s += &format!(" Ficaram de fora: {}.", d.skipped.join(", "));
                                }
                                s
                            })
                            .map_err(|e| format!("{e:#}"));
                        let _ = tx.send(r);
                        c.request_repaint();
                    });
                    self.import_rx = Some(rx);
                }
                let status = self.import_status.lock().unwrap().clone();
                if !status.is_empty() {
                    ui.label(RichText::new(status).size(12.5).color(if busy { MUT } else { ACC_HI }));
                }
            });
        self.show_settings = open;
        if let Some(u) = unban {
            if let Some(v) = &self.voice {
                v.ban(&u, false);
            } else {
                let mut c = com.lock().unwrap();
                c.banned.retain(|x| x != &u);
                c.save();
            }
        }
        if rotate {
            self.rotate_server_invite(ctx);
        }
    }

    fn watch_stream(&mut self, ctx: &egui::Context, link: String) {
        // Already watching this screen: reconnect if ended, otherwise just bring the stage up.
        if let Some(i) = self.watches.iter().position(|s| s.link == link) {
            if matches!(self.watches[i].watch.phase(), Phase::Ended { .. }) {
                self.reconnect_stream(ctx, i);
            }
            self.set_focus(i);
            self.stage = true;
            self.stage_mine = None;
            return;
        }
        self.watch_link = link;
        if self.start_watch(ctx) {
            self.stage = true; // shown inside the server, alongside any other open screens
            self.stage_mine = None;
        }
    }

    fn voice_lobby(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("page-lobby")
            .auto_shrink(false)
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(36, 30))
                    .show(ui, |ui| {
                        let w = ui.available_width().min(980.0);
                        ui.set_max_width(w);
                        ui.spacing_mut().item_spacing.y = 8.0;
                        ui.label(dt("Servidor", 28.0));
                        ui.add_space(-6.0);
                        ui.label(muted(
                            "Canais de texto e de voz com os amigos. Um de vocês hospeda o servidor no próprio PC.",
                            14.0,
                        ));
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.label(muted("Você aparece como", 13.5));
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.viewer_name)
                                    .hint_text("Amigo")
                                    .char_limit(24)
                                    .desired_width(200.0),
                            );
                        });
                        ui.add_space(10.0);
                        let half = (w / 2.0).floor();
                        let r = egui::Frame::new()
                            .fill(S1)
                            .stroke(Stroke::new(1.0, LINE))
                            .corner_radius(6)
                            .show(ui, |ui| {
                                ui.set_width(w);
                                ui.horizontal_top(|ui| {
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    let col = |ui: &mut egui::Ui, add: &mut dyn FnMut(&mut egui::Ui)| {
                                        ui.allocate_ui_with_layout(vec2(half, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                                            egui::Frame::new()
                                                .inner_margin(Margin::symmetric(28, 26))
                                                .show(ui, |ui| {
                                                    ui.set_width(half - 56.0);
                                                    ui.spacing_mut().item_spacing.y = 10.0;
                                                    add(ui)
                                                });
                                        });
                                    };
                                    col(ui, &mut |ui| {
                                        lobby_icon(ui, "\u{E774}");
                                        ui.label(dt("Hospedar meu servidor", 19.0));
                                        ui.add(egui::Label::new(muted(
                                            "Seu PC guarda os canais e as mensagens. O código de convite não muda de um dia para o outro.",
                                            13.5,
                                        )).wrap());
                                        ui.add_space(4.0);
                                        if primary(ui, "\u{E774}  Abrir meu servidor").clicked() {
                                            self.host_voice(ui.ctx());
                                        }
                                    });
                                    col(ui, &mut |ui| {
                                        lobby_icon(ui, "\u{E71B}");
                                        ui.label(dt("Entrar num servidor", 19.0));
                                        ui.label(muted("Cole o convite que quem hospeda mandou.", 13.5));
                                        let r = ui.add(
                                            egui::TextEdit::singleline(&mut self.cfg.voice_code)
                                                .hint_text("https://…/servidor.html#s=…&t=…")
                                                .font(egui::TextStyle::Monospace)
                                                .desired_width(f32::INFINITY)
                                                .margin(vec2(12.0, 12.0)),
                                        );
                                        let code = self.cfg.voice_code.trim().to_string();
                                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                        let go = ui
                                            .add_enabled_ui(!code.is_empty(), |ui| ghost(ui, "\u{E768}  Entrar", 44.0))
                                            .inner
                                            .clicked();
                                        if !code.is_empty() && (go || enter) {
                                            self.join_voice(ui.ctx(), &code, None);
                                        }
                                    });
                                });
                            })
                            .response
                            .rect;
                        ui.painter().vline(
                            r.left() + half,
                            r.y_range().shrink(1.0),
                            Stroke::new(1.0, LINE),
                        );
                        if !self.cfg.saved_servers.is_empty() {
                            ui.add_space(12.0);
                            ui.label(sb("SALAS SALVAS", 11.5).color(MUT));
                            let mut join_code: Option<String> = None;
                            let mut remove_idx: Option<usize> = None;
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                                for (idx, (name, code)) in self.cfg.saved_servers.iter().enumerate() {
                                    egui::Frame::new()
                                        .fill(S1)
                                        .stroke(Stroke::new(1.0, LINE))
                                        .corner_radius(6)
                                        .inner_margin(Margin::symmetric(12, 8))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 8.0;
                                                ui.label(sb(name, 13.5));
                                                if ghost(ui, "Entrar", 28.0).clicked() {
                                                    join_code = Some(code.clone());
                                                }
                                                if ui
                                                    .add(
                                                        egui::Button::new(muted("×", 14.0))
                                                            .frame(false)
                                                            .min_size(vec2(22.0, 24.0)),
                                                    )
                                                    .on_hover_text("Remover dos salvos")
                                                    .clicked()
                                                {
                                                    remove_idx = Some(idx);
                                                }
                                            });
                                        });
                                }
                            });
                            if let Some(i) = remove_idx {
                                self.cfg.saved_servers.remove(i);
                                self.cfg.save();
                            }
                            if let Some(code) = join_code {
                                self.cfg.voice_code = code.clone();
                                self.join_voice(ui.ctx(), &code, None);
                            }
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            facts_row(
                                ui,
                                &[
                                    (I_LOCK, "Criptografado", "sem empresa no meio"),
                                    (I_BOLT, "Atraso mínimo", "voz em pacotes de 10 ms"),
                                    (I_MIC, "Voz em alta", "Opus 64 kbps"),
                                ],
                            );
                        });
                    });
            });
    }

    /// Full-bleed video (single screen) or simultaneous multi-screen view (Grid / Focus),
    /// with per-screen audio/close controls and an auto-hiding transport bar.
    fn player(&mut self, ui: &mut egui::Ui) {
        let count = self.watches.len();
        if count == 0 {
            return;
        }
        if self.focus >= count {
            self.focus = count - 1;
        }
        let full = ui.max_rect();
        let bar_rect = Rect::from_min_max(pos2(full.left(), full.bottom() - 60.0), full.max);

        let (moved, f11, esc, over_bar) = ui.input(|i| {
            let over = i
                .pointer
                .interact_pos()
                .is_some_and(|p| bar_rect.contains(p));
            (
                i.pointer.delta() != Vec2::ZERO
                    || i.pointer.any_pressed()
                    || i.smooth_scroll_delta != Vec2::ZERO,
                i.key_pressed(egui::Key::F11),
                i.key_pressed(egui::Key::Escape),
                over,
            )
        });
        if moved || over_bar || self.adding {
            self.last_move = Instant::now();
        }
        let show_ui = self.last_move.elapsed() < Duration::from_millis(2500) || self.adding;
        if show_ui {
            ui.ctx().request_repaint_after(Duration::from_millis(2600));
        }
        if !show_ui && self.fullscreen && !self.adding {
            ui.ctx().set_cursor_icon(egui::CursorIcon::None);
        }

        let mut actions: Vec<StreamAction> = Vec::new();
        let mut dbl_fs = false;

        if count == 1 {
            self.stream_cell(
                ui,
                0,
                full,
                show_ui,
                CellMode::Single,
                &mut actions,
                &mut dbl_fs,
            );
        } else if self.watch_layout == WatchLayout::Grid {
            const PAD: f32 = 8.0;
            const GAP: f32 = 8.0;
            let grid_area = full.shrink(PAD);
            let plan = compute_grid(count, grid_area.width(), grid_area.height(), GAP);
            if plan.scrollable {
                ui.scope_builder(egui::UiBuilder::new().max_rect(grid_area), |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("watch-grid-scroll")
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            let inner_w = ui.available_width().max(120.0);
                            let inner_plan =
                                compute_grid(count, inner_w, grid_area.height(), GAP);
                            let total_h = inner_plan.rows as f32 * inner_plan.cell_h
                                + (inner_plan.rows.saturating_sub(1)) as f32 * GAP
                                + 64.0;
                            let (content, _) =
                                ui.allocate_exact_size(vec2(inner_w, total_h), Sense::hover());
                            for i in 0..count {
                                let cell =
                                    grid_cell_rect(content, inner_plan, count, i, GAP);
                                if cell.bottom() < ui.clip_rect().top()
                                    || cell.top() > ui.clip_rect().bottom()
                                {
                                    continue;
                                }
                                self.stream_cell(
                                    ui,
                                    i,
                                    cell,
                                    show_ui,
                                    CellMode::Grid,
                                    &mut actions,
                                    &mut dbl_fs,
                                );
                            }
                        });
                });
            } else {
                for i in 0..count {
                    let cell = grid_cell_rect(grid_area, plan, count, i, GAP);
                    self.stream_cell(
                        ui,
                        i,
                        cell,
                        show_ui,
                        CellMode::Grid,
                        &mut actions,
                        &mut dbl_fs,
                    );
                }
            }
        } else {
            // Focus mode: main focused stream + clean non-overlapping scrollable strip of all other screens.
            if full.width() >= 760.0 {
                let strip_w = (full.width() * 0.22).clamp(184.0, 248.0);
                let main_rect = Rect::from_min_max(
                    full.min,
                    pos2(full.right() - strip_w - 1.0, full.bottom()),
                );
                let strip_rect = Rect::from_min_max(
                    pos2(full.right() - strip_w, full.top()),
                    full.max,
                );
                self.stream_cell(
                    ui,
                    self.focus,
                    main_rect,
                    show_ui,
                    CellMode::FocusMain,
                    &mut actions,
                    &mut dbl_fs,
                );
                ui.painter().rect_filled(strip_rect, 0, BG);
                ui.painter().vline(
                    strip_rect.left() - 0.5,
                    full.y_range(),
                    Stroke::new(1.0, LINE),
                );
                let inner = strip_rect.shrink2(vec2(8.0, 8.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("watch-strip-v")
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 8.0;
                            let tw = ui.available_width().max(120.0);
                            let th = (tw * 9.0 / 16.0).max(76.0);
                            for i in 0..count {
                                if i == self.focus {
                                    continue;
                                }
                                let (tile_rect, _) =
                                    ui.allocate_exact_size(vec2(tw, th), Sense::hover());
                                self.stream_cell(
                                    ui,
                                    i,
                                    tile_rect,
                                    show_ui,
                                    CellMode::Strip,
                                    &mut actions,
                                    &mut dbl_fs,
                                );
                            }
                            ui.add_space(60.0);
                        });
                });
            } else {
                let strip_h = 104.0;
                let strip_rect = Rect::from_min_max(
                    full.min,
                    pos2(full.right(), full.top() + strip_h),
                );
                let main_rect = Rect::from_min_max(
                    pos2(full.left(), full.top() + strip_h + 1.0),
                    full.max,
                );
                ui.painter().rect_filled(strip_rect, 0, BG);
                ui.painter().hline(
                    full.x_range(),
                    strip_rect.bottom() + 0.5,
                    Stroke::new(1.0, LINE),
                );
                let inner = strip_rect.shrink2(vec2(8.0, 6.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                    egui::ScrollArea::horizontal()
                        .id_salt("watch-strip-h")
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                let th = inner.height().max(64.0);
                                let tw = (th * 16.0 / 9.0).clamp(116.0, 180.0);
                                for i in 0..count {
                                    if i == self.focus {
                                        continue;
                                    }
                                    let (tile_rect, _) =
                                        ui.allocate_exact_size(vec2(tw, th), Sense::hover());
                                    self.stream_cell(
                                        ui,
                                        i,
                                        tile_rect,
                                        show_ui,
                                        CellMode::Strip,
                                        &mut actions,
                                        &mut dbl_fs,
                                    );
                                }
                            });
                        });
                });
                self.stream_cell(
                    ui,
                    self.focus,
                    main_rect,
                    show_ui,
                    CellMode::FocusMain,
                    &mut actions,
                    &mut dbl_fs,
                );
            }
        }

        // Bottom: global transport bar (master volume, layout toggle, add screen, stats, PiP, fullscreen, leave).
        let mut leave_all = false;
        let mut leave_one = false;
        if show_ui {
            ui.painter()
                .rect_filled(bar_rect, 0, Color32::from_rgba_unmultiplied(0x1B, 0x1E, 0x22, 240));
            ui.painter()
                .hline(bar_rect.x_range(), bar_rect.top(), Stroke::new(1.0, LINE));
            let mut b = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(bar_rect.shrink2(vec2(16.0, 10.0)))
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            b.spacing_mut().item_spacing.x = 8.0;
            let all_muted = self.cfg.stream_volume == 0.0
                || self.watches.iter().all(|s| s.muted);
            let spk = b
                .add(
                    egui::Button::new(icon(
                        if all_muted { "\u{E74F}" } else { "\u{E767}" },
                        16.0,
                        if all_muted { LIVE_TX } else { TX },
                    ))
                    .frame(false)
                    .min_size(vec2(26.0, 26.0)),
                )
                .on_hover_text(if count > 1 {
                    if all_muted {
                        "Ativar som de todas as telas"
                    } else {
                        "Mutar todas as telas"
                    }
                } else if all_muted {
                    "Ativar som"
                } else {
                    "Mutar"
                })
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if spk.clicked() {
                if all_muted {
                    if self.cfg.stream_volume == 0.0 {
                        self.cfg.stream_volume = 0.8;
                        self.cfg.save();
                    }
                    self.unmute_all_streams();
                } else {
                    for s in &mut self.watches {
                        s.muted = true;
                    }
                    self.sync_watch_volumes();
                }
            }
            b.spacing_mut().interact_size.y = 18.0;
            let narrow = bar_rect.width() < 780.0;
            b.spacing_mut().slider_width = if narrow { 72.0 } else { 124.0 };
            let mut vol = self.cfg.stream_volume * 100.0;
            let vr = b
                .add(egui::Slider::new(&mut vol, 0.0..=100.0).show_value(false))
                .on_hover_text(if count > 1 {
                    "Volume geral das telas (passe o mouse em cada tela para volume individual)"
                } else {
                    "Volume da transmissão"
                });
            if vr.changed() {
                self.cfg.stream_volume = vol / 100.0;
                self.sync_watch_volumes();
            }
            if vr.drag_stopped() {
                self.cfg.save();
            }
            if !narrow {
                if count == 1 {
                    if let Some(n) = self.stream_name(&self.watches[0].link) {
                        b.add_space(6.0);
                        b.label(dt(format!("Tela de {n}"), 14.0));
                    }
                } else {
                    b.add_space(6.0);
                    let info = match self.watch_layout {
                        WatchLayout::Grid => format!("{count} telas simultâneas"),
                        WatchLayout::Focus => format!(
                            "{} (+{})",
                            self.stream_label(&self.watches[self.focus].link, self.focus),
                            count - 1
                        ),
                    };
                    b.add(egui::Label::new(dt(info, 13.5)).truncate());
                }
            }
            b.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if count == 1 {
                    if ghost(ui, if narrow { "\u{E711}" } else { "Sair" }, 36.0)
                        .on_hover_text("Parar de assistir")
                        .clicked()
                    {
                        leave_one = true;
                    }
                } else if danger(ui, if narrow { "\u{E711}" } else { "Sair de todas" }, 36.0)
                    .on_hover_text("Parar de assistir todas as telas")
                    .clicked()
                {
                    leave_all = true;
                }
                let (fs_icon, fs_text) = if self.fullscreen {
                    ("\u{E73F}", "\u{E73F}  Sair da tela cheia")
                } else {
                    ("\u{E740}", "\u{E740}  Tela cheia")
                };
                if ghost(ui, if narrow { fs_icon } else { fs_text }, 36.0)
                    .on_hover_text("Tela cheia (F11)")
                    .clicked()
                {
                    if self.pip {
                        self.set_pip(ui.ctx(), false);
                    }
                    self.fullscreen = !self.fullscreen;
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
                }
                if toggle(
                    ui,
                    self.pip,
                    if narrow { "\u{E8A7}" } else { "\u{E8A7}  Mini janela" },
                    36.0,
                )
                .on_hover_text("Mini player flutuante sempre no topo (PiP)")
                .clicked()
                {
                    let next = !self.pip;
                    self.set_pip(ui.ctx(), next);
                }
                if count >= 2 {
                    let is_grid = self.watch_layout == WatchLayout::Grid;
                    let (ly_icon, ly_text) = if is_grid {
                        ("\u{E737}", "\u{E737}  Foco")
                    } else {
                        ("\u{E80A}", "\u{E80A}  Grade")
                    };
                    if toggle(
                        ui,
                        !is_grid,
                        if narrow { ly_icon } else { ly_text },
                        36.0,
                    )
                    .on_hover_text(if is_grid {
                        "Alternar para modo Foco (uma tela grande + faixa lateral)"
                    } else {
                        "Alternar para Grade (todas as telas lado a lado)"
                    })
                    .clicked()
                    {
                        self.watch_layout = if is_grid {
                            WatchLayout::Focus
                        } else {
                            WatchLayout::Grid
                        };
                    }
                }
                if (self.tab == Tab::Watch || self.fullscreen)
                    && ghost(ui, if narrow { "\u{E710}" } else { "\u{E710}  Mais uma tela" }, 36.0)
                        .on_hover_text("Adicionar outra tela para assistir simultaneamente")
                        .clicked()
                {
                    self.open_add_watch();
                }
                if toggle(
                    ui,
                    self.show_stats,
                    if narrow { "\u{E9D9}" } else { "\u{E9D9}  Estatísticas" },
                    36.0,
                )
                .on_hover_text("Estatísticas da conexão")
                .clicked()
                {
                    self.show_stats = !self.show_stats;
                }
            });
        }

        self.apply_stream_actions(ui.ctx(), actions);

        if esc && self.adding {
            self.adding = false;
            self.add_error = None;
        } else if dbl_fs || f11 || (esc && self.fullscreen) {
            if self.pip {
                self.set_pip(ui.ctx(), false);
            }
            self.fullscreen = if esc { false } else { !self.fullscreen };
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
        }
        if leave_all {
            self.cfg.save();
            self.stop_all_watches(ui.ctx());
        } else if leave_one {
            self.cfg.save();
            self.stop_watch(ui.ctx());
        }
    }

    fn apply_stream_actions(&mut self, ctx: &egui::Context, actions: Vec<StreamAction>) {
        // Apply close/reconnect at most once per frame to keep indices valid.
        let mut close_idx: Option<usize> = None;
        let mut reconnect_idx: Option<usize> = None;
        for a in actions {
            match a {
                StreamAction::Focus(i) => self.set_focus(i),
                StreamAction::ToggleFocusLayout(i) => {
                    self.set_focus(i);
                    self.watch_layout = if self.watch_layout == WatchLayout::Grid {
                        WatchLayout::Focus
                    } else {
                        WatchLayout::Grid
                    };
                }
                StreamAction::SetGrid => self.watch_layout = WatchLayout::Grid,
                StreamAction::ToggleMute(i) => {
                    if let Some(s) = self.watches.get_mut(i) {
                        s.muted = !s.muted;
                    }
                    self.sync_watch_volumes();
                }
                StreamAction::SetVolume(i, v) => {
                    if let Some(s) = self.watches.get_mut(i) {
                        s.volume = v.clamp(0.0, 1.0);
                        if s.volume > 0.0 && s.muted {
                            s.muted = false;
                        }
                    }
                    self.sync_watch_volumes();
                }
                StreamAction::Solo(i) => self.solo_stream(i),
                StreamAction::UnmuteAll => self.unmute_all_streams(),
                StreamAction::Reconnect(i) => reconnect_idx = Some(i),
                StreamAction::Close(i) => close_idx = Some(i),
            }
        }
        if let Some(i) = close_idx {
            self.close_stream(ctx, i);
        } else if let Some(i) = reconnect_idx {
            self.reconnect_stream(ctx, i);
        }
    }

    /// Renders a single watched stream inside `rect` (used by Single, Grid, FocusMain, and Strip).
    #[allow(clippy::too_many_arguments)]
    fn stream_cell(
        &self,
        ui: &mut egui::Ui,
        i: usize,
        rect: Rect,
        show_ui: bool,
        mode: CellMode,
        actions: &mut Vec<StreamAction>,
        dbl_fs: &mut bool,
    ) {
        let Some(s) = self.watches.get(i) else {
            return;
        };
        let count = self.watches.len();
        let phase = s.watch.phase();
        let st = s.watch.stats.lock().unwrap().clone();
        let label = self.stream_label(&s.link, i);
        let is_muted = s.muted;
        let vol = s.volume;
        let view = s.view.clone();
        let frame_slot = s.watch.frame.clone();
        let any_muted = self.watches.iter().any(|w| w.muted);

        let framed = matches!(mode, CellMode::Grid | CellMode::Strip);
        let rounding = if framed { 6 } else { 0 };
        ui.painter()
            .rect_filled(rect, rounding, if framed { SCREEN } else { Color32::BLACK });

        // Base click/double-click & context menu sensor FIRST so overlay controls on top take priority.
        let resp = ui.interact(
            rect,
            ui.scope_id().with(("stream-cell", &s.link, mode as u8)),
            Sense::click(),
        );
        let hovered = ui.rect_contains_pointer(rect);

        if phase == Phase::Live {
            let inner = if framed { rect.shrink(1.0) } else { rect };
            view.paint(ui, crate::video::fit(inner, st.w, st.h), frame_slot);
        }

        // State overlays (connecting, ended, waiting for first frame, GL error).
        match &phase {
            Phase::Connecting(msg) => {
                let compact = mode == CellMode::Strip || rect.height() < 160.0;
                let inner = rect.shrink(if compact { 8.0 } else { 18.0 });
                ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                    ui.vertical_centered(|ui| {
                        let pad = ((inner.height() - if compact { 44.0 } else { 80.0 }) * 0.5).max(4.0);
                        ui.add_space(pad);
                        ui.add(
                            egui::Spinner::new()
                                .size(if compact { 18.0 } else { 28.0 })
                                .color(ACC),
                        );
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(msg)
                                    .size(if compact { 11.5 } else { 13.5 })
                                    .color(TX),
                            )
                            .truncate(),
                        );
                    });
                });
            }
            Phase::Ended { title, text } => {
                let compact = mode == CellMode::Strip || rect.height() < 165.0;
                let inner = rect.shrink(if compact { 8.0 } else { 18.0 });
                ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                    ui.vertical_centered(|ui| {
                        let est = if compact { 54.0 } else { 116.0 };
                        ui.add_space(((inner.height() - est) * 0.5).max(4.0));
                        ui.add(
                            egui::Label::new(
                                sb(title, if compact { 12.0 } else { 14.5 }).color(LIVE_TX),
                            )
                            .truncate(),
                        );
                        if !compact && rect.width() >= 240.0 {
                            ui.add_space(2.0);
                            ui.add(
                                egui::Label::new(RichText::new(text).size(12.0).color(MUT)).wrap(),
                            );
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            let bw = if compact { 116.0 } else { 210.0 };
                            ui.add_space(((ui.available_width() - bw) * 0.5).max(0.0));
                            if ghost(
                                ui,
                                if compact { "\u{E72C}" } else { "\u{E72C}  Tentar de novo" },
                                28.0,
                            )
                            .on_hover_text("Reconectar a esta tela")
                            .clicked()
                            {
                                actions.push(StreamAction::Reconnect(i));
                            }
                            if danger(
                                ui,
                                if compact { "\u{E711}" } else { "Fechar" },
                                28.0,
                            )
                            .on_hover_text("Fechar esta tela")
                            .clicked()
                            {
                                actions.push(StreamAction::Close(i));
                            }
                        });
                    });
                });
            }
            Phase::Live => {
                if let Some(e) = view.error() {
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        e,
                        FontId::proportional(13.5),
                        WARN,
                    );
                } else if st.w == 0 {
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        "Esperando o primeiro quadro…",
                        FontId::proportional(if mode == CellMode::Strip { 11.5 } else { 14.0 }),
                        MUT,
                    );
                }
            }
        }

        // Per-mode chrome overlays.
        match mode {
            CellMode::Single | CellMode::FocusMain => {
                let mut top = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(rect.shrink(14.0))
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                if show_ui || self.show_stats || is_muted {
                    top.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if phase == Phase::Live {
                            live_pill(ui, "AO VIVO");
                        }
                        if mode == CellMode::FocusMain {
                            egui::Frame::new()
                                .fill(Color32::from_black_alpha(170))
                                .corner_radius(3)
                                .inner_margin(Margin::symmetric(8, 3))
                                .show(ui, |ui| {
                                    ui.label(sb(&label, 12.5).color(TX));
                                });
                        }
                        if is_muted {
                            egui::Frame::new()
                                .fill(LIVE_BG)
                                .stroke(Stroke::new(1.0, LIVE_LINE))
                                .corner_radius(3)
                                .inner_margin(Margin::symmetric(7, 3))
                                .show(ui, |ui| {
                                    ui.label(rich("\u{E74F}  Mudo", 11.5, LIVE_TX));
                                });
                        }
                        if !st.route.is_empty() && (show_ui || self.show_stats) {
                            egui::Frame::new()
                                .fill(Color32::from_black_alpha(150))
                                .corner_radius(3)
                                .inner_margin(Margin::symmetric(8, 3))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!("Conexão direta · {}", st.route))
                                            .size(12.5)
                                            .color(TX),
                                    );
                                });
                        }
                        if mode == CellMode::FocusMain && show_ui {
                            if ghost(ui, "\u{E80A}  Grade", 26.0)
                                .on_hover_text("Ver todas as telas lado a lado")
                                .clicked()
                            {
                                actions.push(StreamAction::SetGrid);
                            }
                            if ghost(
                                ui,
                                if is_muted { "\u{E74F}" } else { "\u{E767}" },
                                26.0,
                            )
                            .on_hover_text(if is_muted {
                                "Ativar som desta tela"
                            } else {
                                "Mutar esta tela"
                            })
                            .clicked()
                            {
                                actions.push(StreamAction::ToggleMute(i));
                            }
                            if danger(ui, "\u{E711}", 26.0)
                                .on_hover_text("Fechar apenas esta tela")
                                .clicked()
                            {
                                actions.push(StreamAction::Close(i));
                            }
                        }
                    });
                }
                if self.show_stats && phase == Phase::Live {
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(0x14, 0x16, 0x19, 225))
                        .stroke(Stroke::new(1.0, LINE))
                        .corner_radius(6)
                        .inner_margin(10)
                        .show(&mut top, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{}×{} · {:.0} fps\n{:.1} Mbps · H.264\nrtt {} · travadas {}",
                                    st.w,
                                    st.h,
                                    st.fps,
                                    st.kbps as f32 / 1000.0,
                                    st.rtt_ms.map(|r| format!("{r} ms")).unwrap_or("?".into()),
                                    st.freezes
                                ))
                                .monospace()
                                .size(12.0),
                            );
                        });
                }
            }
            CellMode::Grid => {
                // Top overlay bar inside each grid cell (never collides with the global bottom bar).
                let show_header = hovered || show_ui || is_muted || phase != Phase::Live;
                if show_header {
                    let head_rect = Rect::from_min_size(
                        rect.min + vec2(8.0, 8.0),
                        vec2((rect.width() - 16.0).max(40.0), 28.0),
                    );
                    let mut h = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(head_rect)
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    h.spacing_mut().item_spacing.x = 6.0;
                    // Left pill: status dot + stream name (+ muted glyph when muted).
                    let controls_reserve = if hovered {
                        if rect.width() >= 330.0 { 164.0 } else { 96.0 }
                    } else {
                        0.0
                    };
                    let pill_max_w = (head_rect.width() - controls_reserve - 6.0).max(60.0);
                    let dot_col = match phase {
                        Phase::Live => LIVE,
                        Phase::Connecting(_) => WARN,
                        Phase::Ended { .. } => DIM,
                    };
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(14, 16, 18, 205))
                        .stroke(Stroke::new(1.0, LINE))
                        .corner_radius(4)
                        .inner_margin(Margin::symmetric(8, 3))
                        .show(&mut h, |ui| {
                            ui.set_max_width(pill_max_w);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let (dr, _) =
                                    ui.allocate_exact_size(vec2(7.0, 7.0), Sense::hover());
                                ui.painter().circle_filled(dr.center(), 3.5, dot_col);
                                ui.add(
                                    egui::Label::new(sb(&label, 12.0).color(TX))
                                        .truncate()
                                        .selectable(false),
                                );
                                if is_muted {
                                    ui.label(icon("\u{E74F}", 11.5, LIVE_TX));
                                } else if (vol - 1.0).abs() > 0.02 {
                                    ui.label(muted(format!("{}%", (vol * 100.0).round() as u32), 10.5));
                                }
                            });
                        });
                    // Right hover controls: per-stream volume slider + mute + focus + close.
                    if hovered {
                        h.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let cell_btn = |ui: &mut egui::Ui, glyph: &str, fill: Color32, fg: Color32, tip: &str| {
                                ui.add(
                                    egui::Button::new(icon(glyph, 12.5, fg))
                                        .fill(fill)
                                        .stroke(Stroke::new(1.0, LINE))
                                        .min_size(vec2(26.0, 26.0))
                                        .corner_radius(4),
                                )
                                .on_hover_text(tip)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                            };
                            let dark_btn = Color32::from_rgba_unmultiplied(20, 22, 25, 220);
                            if cell_btn(ui, "\u{E711}", LIVE_BG, LIVE_TX, "Fechar esta tela").clicked() {
                                actions.push(StreamAction::Close(i));
                            }
                            if cell_btn(ui, "\u{E740}", dark_btn, TX, "Focar esta tela (ou dois cliques)").clicked() {
                                actions.push(StreamAction::ToggleFocusLayout(i));
                            }
                            if cell_btn(
                                ui,
                                if is_muted { "\u{E74F}" } else { "\u{E767}" },
                                if is_muted { LIVE_BG } else { dark_btn },
                                if is_muted { LIVE_TX } else { TX },
                                if is_muted { "Ativar som desta tela" } else { "Mutar esta tela" },
                            )
                            .clicked()
                            {
                                actions.push(StreamAction::ToggleMute(i));
                            }
                            if rect.width() >= 330.0 {
                                egui::Frame::new()
                                    .fill(dark_btn)
                                    .stroke(Stroke::new(1.0, LINE))
                                    .corner_radius(4)
                                    .inner_margin(Margin::symmetric(6, 3))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().slider_width = 58.0;
                                        ui.spacing_mut().interact_size.y = 16.0;
                                        let mut v = if is_muted { 0.0 } else { vol * 100.0 };
                                        if ui
                                            .add(egui::Slider::new(&mut v, 0.0..=100.0).show_value(false))
                                            .on_hover_text("Volume desta tela")
                                            .changed()
                                        {
                                            actions.push(StreamAction::SetVolume(i, v / 100.0));
                                        }
                                    });
                            }
                        });
                    }
                }
                if self.show_stats && phase == Phase::Live {
                    let stats_rect = Rect::from_min_size(
                        rect.min + vec2(8.0, 40.0),
                        vec2((rect.width() - 16.0).max(40.0), 42.0),
                    );
                    let mut st_ui = ui.new_child(egui::UiBuilder::new().max_rect(stats_rect));
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(0x14, 0x16, 0x19, 215))
                        .stroke(Stroke::new(1.0, LINE))
                        .corner_radius(4)
                        .inner_margin(Margin::symmetric(7, 4))
                        .show(&mut st_ui, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{}×{} · {:.0} fps · {:.1} Mbps · rtt {}",
                                    st.w,
                                    st.h,
                                    st.fps,
                                    st.kbps as f32 / 1000.0,
                                    st.rtt_ms.map(|r| format!("{r} ms")).unwrap_or("?".into()),
                                ))
                                .monospace()
                                .size(11.0)
                                .color(TX),
                            );
                        });
                }
            }
            CellMode::Strip => {
                // Compact name bar at bottom + hover mute/close buttons at top-right.
                let bar = Rect::from_min_max(pos2(rect.left(), rect.bottom() - 22.0), rect.max);
                ui.painter().rect_filled(
                    bar,
                    CornerRadius {
                        nw: 0,
                        ne: 0,
                        sw: 6,
                        se: 6,
                    },
                    Color32::from_rgba_unmultiplied(8, 10, 12, 185),
                );
                let text = match &phase {
                    Phase::Live => {
                        if is_muted {
                            format!("{label} · mudo")
                        } else {
                            label.clone()
                        }
                    }
                    Phase::Ended { .. } => format!("{label} · encerrada"),
                    Phase::Connecting(_) => format!("{label} · conectando…"),
                };
                let mut job = egui::text::LayoutJob::simple_singleline(
                    text,
                    FontId::proportional(11.5),
                    if is_muted { MUT } else { TX },
                );
                job.wrap = egui::text::TextWrapping::truncate_at_width((bar.width() - 14.0).max(20.0));
                let g = ui.painter().layout_job(job);
                ui.painter().galley(
                    pos2(bar.left() + 7.0, bar.center().y - g.size().y * 0.5),
                    g,
                    TX,
                );
                if hovered || is_muted {
                    let top_r = Rect::from_min_size(
                        pos2(rect.right() - 56.0, rect.top() + 4.0),
                        vec2(52.0, 22.0),
                    );
                    let mut tr = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(top_r)
                            .layout(egui::Layout::right_to_left(egui::Align::Center)),
                    );
                    tr.spacing_mut().item_spacing.x = 4.0;
                    if hovered
                        && tr
                            .add(
                                egui::Button::new(icon("\u{E711}", 10.0, LIVE_TX))
                                    .fill(Color32::from_rgba_unmultiplied(14, 16, 18, 210))
                                    .min_size(vec2(22.0, 22.0))
                                    .corner_radius(4),
                            )
                            .on_hover_text("Fechar esta tela")
                            .clicked()
                    {
                        actions.push(StreamAction::Close(i));
                    }
                    if tr
                        .add(
                            egui::Button::new(icon(
                                if is_muted { "\u{E74F}" } else { "\u{E767}" },
                                10.0,
                                if is_muted { LIVE_TX } else { TX },
                            ))
                            .fill(Color32::from_rgba_unmultiplied(14, 16, 18, 210))
                            .min_size(vec2(22.0, 22.0))
                            .corner_radius(4),
                        )
                        .on_hover_text(if is_muted { "Ativar som" } else { "Mutar" })
                        .clicked()
                    {
                        actions.push(StreamAction::ToggleMute(i));
                    }
                }
            }
        }

        // Crisp cell border painted on top.
        if framed {
            let stroke = if hovered {
                Stroke::new(1.5, ACC)
            } else if mode == CellMode::Grid && i == self.focus && show_ui {
                Stroke::new(1.0, ACC.gamma_multiply(0.55))
            } else {
                Stroke::new(1.0, LINE)
            };
            ui.painter()
                .rect_stroke(rect, 6, stroke, egui::StrokeKind::Inside);
        }

        // Context menu on every screen cell.
        resp.context_menu(|ui| {
            ui.set_min_width(210.0);
            ui.label(sb(&label, 13.5));
            ui.separator();
            if count >= 2 {
                match mode {
                    CellMode::Grid => {
                        if ui.button("\u{E740}  Focar esta tela").clicked() {
                            actions.push(StreamAction::ToggleFocusLayout(i));
                            ui.close();
                        }
                    }
                    CellMode::FocusMain => {
                        if ui.button("\u{E80A}  Voltar para grade").clicked() {
                            actions.push(StreamAction::SetGrid);
                            ui.close();
                        }
                    }
                    CellMode::Strip => {
                        if ui.button("\u{E740}  Focar esta tela").clicked() {
                            actions.push(StreamAction::Focus(i));
                            ui.close();
                        }
                        if ui.button("\u{E80A}  Voltar para grade").clicked() {
                            actions.push(StreamAction::SetGrid);
                            ui.close();
                        }
                    }
                    CellMode::Single => {}
                }
            }
            if ui
                .button(if is_muted {
                    "\u{E767}  Ativar som desta tela"
                } else {
                    "\u{E74F}  Mutar esta tela"
                })
                .clicked()
            {
                actions.push(StreamAction::ToggleMute(i));
                ui.close();
            }
            ui.horizontal(|ui| {
                ui.label(muted("Volume", 12.0));
                let mut v = if is_muted { 0.0 } else { vol * 100.0 };
                ui.spacing_mut().slider_width = 110.0;
                if ui
                    .add(egui::Slider::new(&mut v, 0.0..=100.0).show_value(false))
                    .changed()
                {
                    actions.push(StreamAction::SetVolume(i, v / 100.0));
                }
                ui.label(muted(format!("{}%", v.round() as u32), 11.5));
            });
            if count >= 2 {
                if ui.button("\u{E767}  Ouvir só esta tela").clicked() {
                    actions.push(StreamAction::Solo(i));
                    ui.close();
                }
                if any_muted && ui.button("Ativar som de todas").clicked() {
                    actions.push(StreamAction::UnmuteAll);
                    ui.close();
                }
            }
            ui.separator();
            if matches!(phase, Phase::Ended { .. })
                && ui.button("\u{E72C}  Tentar de novo").clicked()
            {
                actions.push(StreamAction::Reconnect(i));
                ui.close();
            }
            if ui
                .button(rich("\u{E711}  Fechar esta tela", 13.0, LIVE_TX))
                .clicked()
            {
                actions.push(StreamAction::Close(i));
                ui.close();
            }
        });

        // Click / double-click actions on the video surface.
        match mode {
            CellMode::Single | CellMode::FocusMain => {
                if resp.double_clicked() {
                    *dbl_fs = true;
                }
            }
            CellMode::Grid => {
                if resp.double_clicked() {
                    actions.push(StreamAction::ToggleFocusLayout(i));
                } else if resp.clicked() {
                    actions.push(StreamAction::Focus(i));
                }
            }
            CellMode::Strip => {
                if resp.clicked() {
                    actions.push(StreamAction::Focus(i));
                }
            }
        }
    }

    /// Floating modal to add another screen by link (or pick one live in the server)
    /// without hiding the screens already playing.
    fn add_watch_window(&mut self, ctx: &egui::Context) {
        if !self.adding || self.watches.is_empty() {
            return;
        }
        let mut open = true;
        let mut close_clicked = false;
        let mut submit_link = false;
        let mut pick_server_link: Option<String> = None;
        let server_streams: Vec<(String, String, u32)> = self
            .voice
            .as_ref()
            .map(|v| {
                let st = v.state();
                self.server_live_streams(&st)
            })
            .unwrap_or_default();

        dialog(ctx, "Adicionar tela", &mut open, 500.0).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.label(muted(
                "Cole o link de outra transmissão para assistir junto na mesma aba.",
                13.0,
            ));
            if let Some(err) = &self.add_error {
                egui::Frame::new()
                    .fill(Color32::from_rgb(0x2E, 0x26, 0x18))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(0x6B, 0x52, 0x26)))
                    .corner_radius(4)
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(egui::Label::new(RichText::new(err).size(12.5).color(WARN)).wrap());
                    });
            }
            let ready = !self.watch_link.trim().is_empty();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.watch_link)
                        .hint_text("https://…/#s=…&t=…")
                        .font(egui::TextStyle::Monospace)
                        .desired_width((ui.available_width() - 126.0).max(140.0))
                        .margin(vec2(10.0, 10.0)),
                );
                if std::mem::take(&mut self.adding_focus) {
                    r.request_focus();
                }
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let go = ui
                    .add_enabled_ui(ready, |ui| {
                        ui.add(
                            egui::Button::new(rich("\u{E768}  Assistir", 13.5, INK))
                                .fill(ACC)
                                .stroke(Stroke::NONE)
                                .min_size(vec2(114.0, 38.0))
                                .corner_radius(4),
                        )
                    })
                    .inner
                    .clicked();
                if ready && (go || enter) {
                    submit_link = true;
                }
            });
            if !server_streams.is_empty() {
                ui.separator();
                ui.label(sb("TELAS AO VIVO NO SERVIDOR", 11.5).color(MUT));
                for (label, link, viewers) in &server_streams {
                    let already = self.watches.iter().any(|w| w.link == *link);
                    ui.horizontal(|ui| {
                        ui.label(icon(I_BROADCAST, 14.0, LIVE));
                        ui.label(sb(label, 13.0));
                        ui.label(muted(format!("· {viewers} assistindo"), 12.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if already {
                                ui.label(rich("\u{E73E}  Aberta", 12.5, OK));
                            } else if ghost(ui, "\u{E710}  Assistir", 28.0).clicked() {
                                pick_server_link = Some(link.clone());
                            }
                        });
                    });
                }
            }
            ui.add_space(4.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ghost(ui, "Fechar", 32.0).clicked() {
                    close_clicked = true;
                }
            });
        });

        if !open || close_clicked {
            self.adding = false;
            self.add_error = None;
        }
        if let Some(link) = pick_server_link {
            self.watch_link = link;
            self.start_watch(ctx);
        } else if submit_link {
            self.start_watch(ctx);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CellMode {
    Single,
    Grid,
    FocusMain,
    Strip,
}

enum StreamAction {
    Focus(usize),
    ToggleFocusLayout(usize),
    SetGrid,
    ToggleMute(usize),
    SetVolume(usize, f32),
    Solo(usize),
    UnmuteAll,
    Reconnect(usize),
    Close(usize),
}

pub fn run(watch_link: Option<String>) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_inner_size([1040.0, 720.0])
            .with_min_inner_size([780.0, 560.0])
            .with_icon(window_icon())
            .with_active(
                std::env::var_os("INSTSCREEN_AUTOSTART").is_none()
                    && std::env::var_os("INSTSCREEN_NOFOCUS").is_none(),
            ),
        ..Default::default()
    };
    eframe::run_native(
        TITLE,
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc, watch_link)))),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

#[allow(dead_code)]
fn _assert_send(_: Sender<Cmd>) {}

#[cfg(test)]
mod tests {
    #[test]
    fn logs_never_carry_the_token() {
        let l = super::redact("https://x.github.io/instscreen/#s=abc&t=SEGREDO123&n=2");
        assert_eq!(l, "https://x.github.io/instscreen/#s=abc&t=…");
        assert_eq!(
            super::redact("http://192.168.0.2:8787/"),
            "http://192.168.0.2:8787/"
        );
    }

    #[test]
    fn links_in_messages() {
        use super::split_links as s;
        assert_eq!(s("oi"), vec![(false, "oi")]);
        assert_eq!(
            s("olha https://a.com/x?y=1, legal"),
            vec![
                (false, "olha "),
                (true, "https://a.com/x?y=1"),
                (false, ", legal")
            ]
        );
        assert_eq!(
            s("(http://b.io)"),
            vec![(false, "("), (true, "http://b.io"), (false, ")")]
        );
        assert_eq!(
            s("https:// nada"),
            vec![(false, "https://"), (false, " nada")]
        );
        assert_eq!(
            s("file:///C:/x ms-settings:privacy"),
            vec![(false, "file:///C:/x ms-settings:privacy")]
        );
        assert_eq!(
            s("a\nhttps://c.d"),
            vec![(false, "a\n"), (true, "https://c.d")]
        );
    }

    #[test]
    fn signal_levels() {
        use super::signal_level as s;
        assert_eq!(s(false, Some(10), None), 0);
        assert_eq!(s(true, Some(300), None), 1);
        assert_eq!(s(true, Some(10), Some(8.0)), 1);
        assert_eq!(s(true, Some(150), Some(0.0)), 2);
        assert_eq!(s(true, Some(20), Some(0.2)), 3);
    }

    #[test]
    fn multi_screen_grid_layout() {
        use super::{compute_grid, grid_cell_rect};
        use eframe::egui::{Rect, pos2, vec2};

        // Single screen fills the whole viewport.
        let p1 = compute_grid(1, 1280.0, 720.0, 8.0);
        assert_eq!((p1.cols, p1.rows, p1.scrollable), (1, 1, false));

        // 2 screens on widescreen: side-by-side (2x1).
        let p2_wide = compute_grid(2, 1280.0, 620.0, 8.0);
        assert_eq!((p2_wide.cols, p2_wide.rows, p2_wide.scrollable), (2, 1, false));

        // 2 screens on narrow server stage: stacked (1x2) to maximize video area.
        let p2_narrow = compute_grid(2, 560.0, 520.0, 8.0);
        assert_eq!(
            (p2_narrow.cols, p2_narrow.rows, p2_narrow.scrollable),
            (1, 2, false)
        );

        // 3 screens: 2x2 grid with the 3rd cell centered horizontally on the second row.
        let area = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 620.0));
        let p3 = compute_grid(3, area.width(), area.height(), 8.0);
        assert_eq!((p3.cols, p3.rows, p3.scrollable), (2, 2, false));
        let r0 = grid_cell_rect(area, p3, 3, 0, 8.0);
        let r1 = grid_cell_rect(area, p3, 3, 1, 8.0);
        let r2 = grid_cell_rect(area, p3, 3, 2, 8.0);
        assert!(!r0.intersects(r1));
        assert!(!r0.intersects(r2));
        assert!(!r1.intersects(r2));
        assert!((r2.center().x - area.center().x).abs() < 0.5);

        // 4 screens: 2x2, 6 screens: 3x2, 9 screens: 3x3.
        let p4 = compute_grid(4, 1280.0, 620.0, 8.0);
        assert_eq!((p4.cols, p4.rows, p4.scrollable), (2, 2, false));
        let p6 = compute_grid(6, 1280.0, 620.0, 8.0);
        assert_eq!((p6.cols, p6.rows, p6.scrollable), (3, 2, false));
        let p9 = compute_grid(9, 1280.0, 620.0, 8.0);
        assert_eq!((p9.cols, p9.rows, p9.scrollable), (3, 3, false));

        // Many screens (25): falls back to scrollable grid with readable cells and zero overlap.
        let p25 = compute_grid(25, 1280.0, 620.0, 8.0);
        assert!(p25.scrollable);
        assert!(p25.cell_w >= 220.0 && p25.cell_h >= 135.0);
        let c0 = grid_cell_rect(area, p25, 25, 0, 8.0);
        let c1 = grid_cell_rect(area, p25, 25, 1, 8.0);
        let c_next_row = grid_cell_rect(area, p25, 25, p25.cols, 8.0);
        assert!(!c0.intersects(c1));
        assert!(!c0.intersects(c_next_row));

        // Tiny PiP window with 2-4 screens stays non-scrollable.
        let pip2 = compute_grid(2, 520.0, 300.0, 8.0);
        assert!(!pip2.scrollable);
    }
}
