//! Desktop UI (egui) + tray icon + global hotkey. Three areas in a sidebar: "Transmitir" (ready /
//! live), "Assistir" (the native viewer) and "Voz" (voice rooms). Closing the window hides it to the tray (D10, D11).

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

// ---------- design tokens (keep in sync with web/index.html :root) ----------
const BG: Color32 = Color32::from_rgb(0x0B, 0x0D, 0x12);
const SIDE: Color32 = Color32::from_rgb(0x0F, 0x12, 0x18);
const S1: Color32 = Color32::from_rgb(0x14, 0x17, 0x1F);
const S2: Color32 = Color32::from_rgb(0x1A, 0x1E, 0x28);
const S3: Color32 = Color32::from_rgb(0x23, 0x28, 0x35);
const SEL: Color32 = Color32::from_rgb(0x1D, 0x24, 0x3D);
const LINE: Color32 = Color32::from_rgb(0x25, 0x2A, 0x37);
const TX: Color32 = Color32::from_rgb(0xED, 0xEF, 0xF4);
const MUT: Color32 = Color32::from_rgb(0x98, 0xA0, 0xB3);
const DIM: Color32 = Color32::from_rgb(0x67, 0x6F, 0x82);
const ACC: Color32 = Color32::from_rgb(0x7C, 0x8C, 0xFF);
const ACC_HI: Color32 = Color32::from_rgb(0xB8, 0xC1, 0xFF);
const LIVE: Color32 = Color32::from_rgb(0xFF, 0x5A, 0x5F);
const OK: Color32 = Color32::from_rgb(0x3D, 0xDC, 0x97);
const WARN: Color32 = Color32::from_rgb(0xFF, 0xB5, 0x47);
const AVATARS: [Color32; 6] = [
    Color32::from_rgb(0x7C, 0x8C, 0xFF),
    Color32::from_rgb(0x3D, 0xDC, 0x97),
    Color32::from_rgb(0xFF, 0xB5, 0x47),
    Color32::from_rgb(0xF4, 0x72, 0xB6),
    Color32::from_rgb(0x38, 0xBD, 0xF8),
    Color32::from_rgb(0xC0, 0x84, 0xFC),
];

// Segoe Fluent Icons / MDL2 Assets code points (Windows icon font).
const I_BROADCAST: &str = "\u{E93E}";
const I_TV: &str = "\u{E7F4}";
const I_MONITOR: &str = "\u{E7F4}";
const I_WINDOW: &str = "\u{E737}";
const I_LOCK: &str = "\u{E72E}";
const I_BOLT: &str = "\u{E945}";
const I_FULL: &str = "\u{E740}";
const I_WARN: &str = "\u{E7BA}";
const I_MIC: &str = "\u{E720}";
const I_MUTED: &str = "\u{E74F}";

pub const TITLE: &str = "instScreen";

enum Cmd {
    Toggle,
    Show,
    Quit,
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Share,
    Watch,
    Voice,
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
    session: Option<Session>,
    error: Option<String>,
    monitors: Vec<Source>,
    thumbs: Vec<Option<egui::TextureHandle>>,
    windows: Vec<Source>,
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
    watch: Option<Watch>,
    watch_link: String,
    video: VideoView,
    fullscreen: bool,
    show_stats: bool,
    last_move: Instant,
    // voice rooms
    voice: Option<Voice>,
    voice_host: Option<VoiceHost>,
    /// The server we host (None when we only joined one).
    community: Option<Arc<Mutex<Community>>>,
    server_code: String,
    sel_ch: u32,
    draft: String,
    show_settings: bool,
    edit_name: String,
    new_channel: String,
    new_channel_voice: bool,
    confirm_delete: Option<u32>,
    dc_token: String,
    dc_guild: String,
    import_rx: Option<Receiver<Result<String, String>>>,
    import_status: Arc<Mutex<String>>,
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
                    put(x, y, [0xFF, 0x5A, 0x5F]);
                }
            }
        }
    }
    px
}

fn tray_icon(live: bool) -> tray_icon::Icon {
    let c = if live {
        [0xFF, 0x5A, 0x5F]
    } else {
        [0x98, 0xA0, 0xB3]
    };
    tray_icon::Icon::from_rgba(icon_rgba(c, live), 32, 32).expect("icon")
}

pub fn window_icon() -> egui::IconData {
    egui::IconData {
        rgba: icon_rgba([0x7C, 0x8C, 0xFF], false),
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

        // Global hotkey Ctrl+Shift+L (D10).
        let hk = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyL);
        let manager = GlobalHotKeyManager::new().ok();
        let hotkey_ok = manager
            .as_ref()
            .map(|m| m.register(hk).is_ok())
            .unwrap_or(false);
        let hk_id = hk.id();
        let (t3, c3) = (tx, ctx);
        GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
            if e.id == hk_id && e.state == HotKeyState::Pressed {
                let _ = t3.send(Cmd::Toggle);
                c3.request_repaint();
            }
        }));

        let mut app = Self {
            gpu: None, // created on first start: keeps the idle tray app light (M5.4)
            cfg: AppConfig::load(),
            session: None,
            error: None,
            monitors: vec![],
            thumbs: vec![],
            windows: vec![],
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
            tab: if watch_link.is_some() {
                Tab::Watch
            } else {
                Tab::Share
            },
            hist: VecDeque::new(),
            hist_at: Instant::now(),
            watch: None,
            watch_link: watch_link.clone().unwrap_or_default(),
            video: VideoView::default(),
            fullscreen: false,
            show_stats: false,
            last_move: Instant::now(),
            voice: None,
            voice_host: None,
            community: None,
            server_code: String::new(),
            sel_ch: 0,
            draft: String::new(),
            show_settings: false,
            edit_name: String::new(),
            new_channel: String::new(),
            new_channel_voice: false,
            confirm_delete: None,
            dc_token: String::new(),
            dc_guild: String::new(),
            import_rx: None,
            import_status: Arc::default(),
        };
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
            app.show_settings = std::env::var("INSTSCREEN_AUTOSERVER").as_deref() == Ok("settings");
        }
        // Opened with a link (`instscreen watch <link>`) and a saved name: join right away.
        if watch_link.is_some() && !app.cfg.viewer_name.trim().is_empty() {
            app.start_watch(&cc.egui_ctx);
        }
        app
    }

    fn refresh_sources(&mut self, ctx: &egui::Context) {
        self.monitors = capture::monitors().into_iter().map(|(_, s)| s).collect();
        self.thumbs = self
            .monitors
            .iter()
            .take(2)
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
        }
    }

    fn resolve_audio(&self) -> Result<AudioMode, String> {
        Ok(match &self.cfg.audio {
            AudioChoice::Auto => AudioMode::default_auto(),
            AudioChoice::System => AudioMode::System,
            AudioChoice::Off => AudioMode::Off,
            AudioChoice::App(exe) => {
                let pid = audio::root_pid(exe).ok_or(format!("{exe} não está aberto."))?;
                AudioMode::App {
                    pid,
                    name: exe.trim_end_matches(".exe").to_string(),
                }
            }
        })
    }

    fn start(&mut self) {
        self.error = None;
        if self.gpu.is_none() {
            match Gpu::new() {
                Ok(g) => self.gpu = Some(Arc::new(g)),
                Err(e) => return self.error = Some(format!("Sem GPU compatível com D3D11: {e:#}")),
            }
        }
        let gpu = self.gpu.clone().unwrap();
        let source = match self.resolve_source() {
            Ok(s) => s,
            Err(e) => return self.error = Some(e),
        };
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
            source,
            preset: Preset::ALL[self.cfg.preset].1,
            audio,
            upload_kbps: (self.cfg.upload_mbps * 1000.0) as u32,
            max_peers: self.cfg.max_viewers,
            http_port: self.cfg.http_port,
            relay: Some(RelayConfig {
                brokers: self.cfg.brokers.clone(),
                viewer_url: self.cfg.viewer_url.clone(),
            }),
            stats_csv: std::env::var("INSTSCREEN_STATS_CSV").ok(),
        };
        self.cfg.save();
        match Session::start(gpu, cfg) {
            Ok(s) => {
                eprintln!(
                    "[live] internet: {:?} lan: {:?}",
                    s.internet_link, s.lan_links
                );
                self.hist.clear();
                self.session = Some(s);
                self.tab = Tab::Share;
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn stop(&mut self) {
        self.session = None;
    }

    fn start_watch(&mut self, ctx: &egui::Context) {
        let name = match self.cfg.viewer_name.trim() {
            "" => "Amigo".to_string(),
            n => n.to_string(),
        };
        self.cfg.save();
        let c = ctx.clone();
        match Watch::start(
            &self.watch_link,
            &name,
            self.cfg.brokers.clone(),
            self.cfg.volume,
            Arc::new(move || c.request_repaint()),
        ) {
            Ok(w) => {
                self.watch = Some(w);
                self.error = None;
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn stop_watch(&mut self, ctx: &egui::Context) {
        self.watch = None;
        if self.fullscreen {
            self.fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
    }

    fn set_window_visible(&mut self, ctx: &egui::Context, v: bool) {
        self.hidden = !v;
        if !v {
            self.stop_watch(ctx); // nobody watches a hidden window
        }
        self.idle_hidden.store(
            !v && self.session.is_none(),
            std::sync::atomic::Ordering::Relaxed,
        );
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(v));
        if v {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn sync_tray(&mut self) {
        let live = self.session.is_some();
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
        self.edit_name = com.lock().unwrap().name.clone();
        match VoiceHost::start(
            crate::voice_host::DEFAULT_PORT,
            self.cfg.brokers.clone(),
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
        self.voice_host = None;
        self.community = None;
        self.show_settings = false;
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

/// Segoe UI (+ Semibold, Consolas) from the Windows fonts folder: native look, nothing to ship.
/// egui's built-in fonts stay as fallbacks (symbols, emoji).
fn fonts(ctx: &egui::Context) {
    let mut f = egui::FontDefinitions::default();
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
    let (ui, sb, mono) = (
        load("ui", "segoeui.ttf"),
        load("sb", "seguisb.ttf"),
        load("mono", "consola.ttf"),
    );
    let icon = load("icons", "SegoeIcons.ttf") || load("icons", "segmdl2.ttf");
    let base = f.families[&FontFamily::Proportional].clone();
    let mut semi = base.clone();
    if sb {
        semi.insert(0, "sb".into());
    } else if ui {
        semi.insert(0, "ui".into());
    }
    if ui {
        f.families
            .get_mut(&FontFamily::Proportional)
            .unwrap()
            .insert(0, "ui".into());
    }
    if mono {
        f.families
            .get_mut(&FontFamily::Monospace)
            .unwrap()
            .insert(0, "mono".into());
    }
    f.families.insert(FontFamily::Name("sb".into()), semi);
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

fn semibold() -> FontFamily {
    FontFamily::Name("sb".into())
}

/// Semibold text.
fn sb(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into()).size(size).family(semibold())
}

fn muted(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into()).size(size).color(MUT)
}

fn style(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = S1;
    v.window_stroke = Stroke::new(1.0, LINE);
    v.extreme_bg_color = S2;
    v.faint_bg_color = S2;
    v.override_text_color = Some(TX);
    v.selection.bg_fill = Color32::from_rgb(0x2B, 0x35, 0x66);
    v.selection.stroke = Stroke::new(1.0, ACC_HI);
    v.widgets.inactive.bg_fill = S2;
    v.widgets.inactive.weak_bg_fill = S2;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, LINE);
    v.widgets.hovered.bg_fill = S3;
    v.widgets.hovered.weak_bg_fill = S3;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x3A, 0x42, 0x5A));
    v.widgets.active.bg_fill = SEL;
    v.widgets.active.weak_bg_fill = SEL;
    v.widgets.active.bg_stroke = Stroke::new(1.0, ACC);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    v.hyperlink_color = ACC_HI;
    for w in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
        &mut v.widgets.noninteractive,
    ] {
        w.corner_radius = CornerRadius::same(10);
    }
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.style_mut_of(egui::Theme::Dark, |s| {
        use egui::TextStyle::*;
        s.spacing.item_spacing = Vec2::new(10.0, 10.0);
        s.spacing.button_padding = Vec2::new(14.0, 8.0);
        s.spacing.interact_size.y = 36.0;
        s.spacing.slider_width = 140.0;
        s.text_styles = [
            (Small, FontId::proportional(12.0)),
            (Body, FontId::proportional(14.5)),
            (Button, FontId::new(14.0, semibold())),
            (Heading, FontId::new(26.0, semibold())),
            (Monospace, FontId::monospace(13.5)),
        ]
        .into();
    });
}

fn card() -> egui::Frame {
    egui::Frame::new()
        .fill(S1)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(16)
        .inner_margin(18)
}

fn page_title(ui: &mut egui::Ui, title: &str, sub: &str) {
    ui.label(sb(title, 26.0));
    ui.add_space(-6.0);
    ui.label(muted(sub, 14.0));
    ui.add_space(6.0);
}

fn card_title(ui: &mut egui::Ui, title: &str, sub: &str) {
    ui.label(sb(title, 15.5));
    if !sub.is_empty() {
        ui.add_space(-6.0);
        ui.label(muted(sub, 12.5));
    }
    ui.add_space(2.0);
}

enum Thumb<'a> {
    None,
    Tex(&'a egui::TextureHandle),
    Placeholder(&'a str),
}

/// A radio "card": big target (≥44 px), selected = accent border + filled dot.
fn choice(
    ui: &mut egui::Ui,
    selected: bool,
    title: &str,
    sub: &str,
    thumb: Thumb,
    width: f32,
) -> egui::Response {
    let fill = if selected { SEL } else { S2 };
    let stroke = if selected {
        Stroke::new(1.5, ACC)
    } else {
        Stroke::new(1.0, LINE)
    };
    let r = egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(12)
        .inner_margin(10)
        .show(ui, |ui| {
            ui.set_width(width - 23.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let tw = ui.available_width();
                let th = tw * 9.0 / 16.0;
                match thumb {
                    Thumb::Tex(t) => {
                        ui.add(
                            egui::Image::new(t)
                                .fit_to_exact_size(vec2(tw, th))
                                .corner_radius(8),
                        );
                    }
                    Thumb::Placeholder(glyph) => {
                        let (rect, _) = ui.allocate_exact_size(vec2(tw, th), Sense::hover());
                        ui.painter().rect_filled(rect, 8, S3);
                        ui.painter().text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            glyph,
                            FontId::new(30.0, icons()),
                            DIM,
                        );
                    }
                    Thumb::None => {}
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let (dot, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                    ui.painter().circle_stroke(
                        dot.center(),
                        6.0,
                        Stroke::new(1.5, if selected { ACC } else { DIM }),
                    );
                    if selected {
                        ui.painter().circle_filled(dot.center(), 3.5, ACC);
                    }
                    ui.label(sb(title, 14.0).color(if selected { ACC_HI } else { TX }));
                });
                ui.add_space(-4.0);
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    ui.label(muted(sub, 12.5));
                });
            });
        })
        .response;
    let r = r
        .interact(Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, title));
    r
}

fn primary(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(rich(text, 15.0, BG))
            .fill(ACC)
            .min_size(vec2(0.0, 46.0))
            .corner_radius(12),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn ghost(ui: &mut egui::Ui, text: &str, h: f32) -> egui::Response {
    ui.add(
        egui::Button::new(rich(text, 14.0, TX))
            .fill(S2)
            .min_size(vec2(0.0, h))
            .corner_radius(10),
    )
}

fn danger(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(rich(text, 15.0, LIVE))
            .fill(Color32::from_rgb(0x2A, 0x13, 0x16))
            .stroke(Stroke::new(1.0, Color32::from_rgb(0x6B, 0x26, 0x2B)))
            .min_size(vec2(0.0, 46.0))
            .corner_radius(12),
    )
}

/// Segmented control: one row, the selected segment filled with the accent.
fn segmented(ui: &mut egui::Ui, labels: &[&str], sel: &mut usize) {
    egui::Frame::new()
        .fill(S2)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(12)
        .inner_margin(4)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (i, l) in labels.iter().enumerate() {
                    let on = *sel == i;
                    let b = egui::Button::new(sb(*l, 13.5).color(if on { BG } else { MUT }))
                        .fill(if on { ACC } else { Color32::TRANSPARENT })
                        .stroke(Stroke::NONE)
                        .corner_radius(9)
                        .min_size(vec2(0.0, 34.0));
                    let r = ui.add(b);
                    r.widget_info(|| {
                        egui::WidgetInfo::selected(egui::Role::RadioButton, true, on, *l)
                    });
                    if r.clicked() {
                        *sel = i;
                    }
                }
            });
        });
}

/// "AO VIVO" pill with a breathing dot.
fn live_pill(ui: &mut egui::Ui, text: &str) {
    let t = ui.input(|i| i.time) as f32;
    let a = 0.5 + 0.5 * (t * 2.6).sin();
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(0xFF, 0x5A, 0x5F, 28))
        .stroke(Stroke::new(
            1.0,
            Color32::from_rgba_unmultiplied(0xFF, 0x5A, 0x5F, 90),
        ))
        .corner_radius(99)
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.spacing_mut().interact_size.y = 16.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                ui.spacing_mut().interact_size.y = 16.0;
                let (r, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                ui.painter().circle_filled(
                    r.center(),
                    3.0 + 2.0 * a,
                    LIVE.gamma_multiply(0.25 * (1.0 - a)),
                );
                ui.painter().circle_filled(r.center(), 3.5, LIVE);
                ui.label(sb(text, 12.0).color(Color32::from_rgb(0xFF, 0x9C, 0x9F)));
            });
        });
    ui.ctx().request_repaint_after(Duration::from_millis(80));
}

fn avatar(ui: &mut egui::Ui, name: &str, size: f32) -> Rect {
    let (r, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let h = name
        .bytes()
        .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    let c = AVATARS[h as usize % AVATARS.len()];
    ui.painter()
        .circle_filled(r.center(), size / 2.0, c.gamma_multiply(0.22));
    let initial: String = name.chars().next().unwrap_or('?').to_uppercase().collect();
    ui.painter().text(
        r.center(),
        Align2::CENTER_CENTER,
        initial,
        FontId::new(size * 0.46, semibold()),
        c,
    );
    r
}

/// A channel in the channel list.
fn channel_row(ui: &mut egui::Ui, selected: bool, glyph: &str, name: &str) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
    let p = ui.painter();
    let fill = if selected {
        SEL
    } else if resp.hovered() {
        S2
    } else {
        Color32::TRANSPARENT
    };
    p.rect_filled(r, 8, fill);
    let family = if glyph == "#" {
        FontFamily::Proportional
    } else {
        icons()
    };
    p.text(
        r.left_center() + vec2(10.0, 0.0),
        Align2::LEFT_CENTER,
        glyph,
        FontId::new(15.0, family),
        DIM,
    );
    p.text(
        r.left_center() + vec2(30.0, 0.0),
        Align2::LEFT_CENTER,
        name,
        FontId::new(14.0, semibold()),
        if selected { TX } else { MUT },
    );
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, name));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Someone inside a voice channel: small avatar (ring while speaking), mic state, "AO VIVO".
/// Clicking a streaming member opens their screen.
fn voice_member(
    ui: &mut egui::Ui,
    name: &str,
    speaking: bool,
    mic_off: bool,
    live: bool,
) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::click());
    let p = ui.painter();
    if resp.hovered() && live {
        p.rect_filled(r, 6, S2);
    }
    let c = r.left_center() + vec2(40.0, 0.0);
    let h = name
        .bytes()
        .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    let col = AVATARS[h as usize % AVATARS.len()];
    p.circle_filled(c, 10.0, col.gamma_multiply(0.22));
    let initial: String = name.chars().next().unwrap_or('?').to_uppercase().collect();
    p.text(
        c,
        Align2::CENTER_CENTER,
        initial,
        FontId::new(10.0, semibold()),
        col,
    );
    if speaking {
        p.circle_stroke(c, 12.0, Stroke::new(2.0, OK));
    }
    p.text(
        c + vec2(18.0, 0.0),
        Align2::LEFT_CENTER,
        name,
        FontId::new(13.0, FontFamily::Proportional),
        if speaking { TX } else { MUT },
    );
    let mut x = r.right() - 6.0;
    if live {
        let pill = Rect::from_min_max(
            pos2(x - 46.0, r.center().y - 8.0),
            pos2(x, r.center().y + 8.0),
        );
        p.rect_filled(pill, 4, LIVE);
        p.text(
            pill.center(),
            Align2::CENTER_CENTER,
            "AO VIVO",
            FontId::new(9.5, semibold()),
            Color32::WHITE,
        );
        x -= 52.0;
    }
    if mic_off {
        p.text(
            pos2(x, r.center().y),
            Align2::RIGHT_CENTER,
            I_MUTED,
            FontId::new(12.0, icons()),
            LIVE,
        );
    }
    let resp = if live {
        resp.on_hover_text("Assistir a tela")
            .on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, name));
    resp
}

/// A row in the online list. Returns the stream link when "Assistir" is clicked.
fn member_row(
    ui: &mut egui::Ui,
    name: &str,
    in_voice: bool,
    stream: Option<&str>,
) -> Option<String> {
    let mut out = None;
    ui.horizontal(|ui| {
        avatar(ui, name, 30.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.label(sb(name, 13.5));
            ui.label(muted(if in_voice { "na voz" } else { "online" }, 11.5));
        });
        if let Some(link) = stream {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Assistir").clicked() {
                    out = Some(link.to_string());
                }
            });
        }
    });
    out
}

/// "dd/mm HH:MM" in the PC's time zone.
fn local_time(unix: u64) -> String {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let ticks = (unix + 11_644_473_600) * 10_000_000; // 1601 epoch, 100 ns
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

/// Stat tile with a 60 s sparkline.
fn tile(ui: &mut egui::Ui, label: &str, value: String, series: &[f32], color: Color32, w: f32) {
    egui::Frame::new()
        .fill(S1)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(14)
        .inner_margin(14)
        .show(ui, |ui| {
            ui.set_width(w - 30.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(muted(label, 12.0));
                ui.label(sb(value, 20.0));
                ui.add_space(6.0);
                let (r, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
                ui.painter()
                    .line_segment([r.left_bottom(), r.right_bottom()], Stroke::new(1.0, LINE));
                if series.len() >= 2 {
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
            });
        });
}

/// Brand mark: accent tile with a monitor glyph, drawn in code like the tray icon.
fn logo(ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::hover());
        let p = ui.painter();
        p.rect_filled(r, 9, ACC);
        let screen = Rect::from_center_size(r.center() - vec2(0.0, 2.0), vec2(16.0, 11.0));
        p.rect_stroke(screen, 2, Stroke::new(2.0, BG), egui::StrokeKind::Middle);
        p.line_segment(
            [
                pos2(r.center().x - 4.0, r.bottom() - 7.0),
                pos2(r.center().x + 4.0, r.bottom() - 7.0),
            ],
            Stroke::new(2.0, BG),
        );
        ui.add_space(2.0);
        ui.label(sb("instScreen", 18.0));
    });
}

fn hms(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

fn nav(
    ui: &mut egui::Ui,
    selected: bool,
    icon: &str,
    label: &str,
    badge: Option<(&str, Color32)>,
) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 42.0), Sense::click());
    let p = ui.painter();
    let fill = if selected {
        SEL
    } else if resp.hovered() {
        S2
    } else {
        Color32::TRANSPARENT
    };
    p.rect_filled(r, 10, fill);
    if selected {
        p.rect_filled(
            Rect::from_min_size(r.left_top() + vec2(0.0, 11.0), vec2(3.0, 20.0)),
            2,
            ACC,
        );
    }
    let c = if selected { ACC_HI } else { MUT };
    p.text(
        r.left_center() + vec2(16.0, 0.0),
        Align2::LEFT_CENTER,
        icon,
        FontId::new(16.0, icons()),
        c,
    );
    p.text(
        r.left_center() + vec2(44.0, 0.0),
        Align2::LEFT_CENTER,
        label,
        FontId::new(14.5, semibold()),
        if selected { TX } else { MUT },
    );
    if let Some((b, bc)) = badge {
        p.circle_filled(r.right_center() - vec2(16.0, 0.0), 4.0, bc);
        let _ = b;
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, selected, label));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                Cmd::Toggle => {
                    if self.session.is_some() {
                        self.stop();
                    } else {
                        self.start();
                        if self.error.is_some() {
                            self.set_window_visible(ctx, true); // show what went wrong
                        }
                    }
                }
                Cmd::Show => self.set_window_visible(ctx, true),
                Cmd::Quit => {
                    self.quitting = true;
                    self.stop();
                    self.watch = None;
                    self.leave_voice();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        if let Some(s) = &self.session {
            if s.is_stopped() {
                self.error = s
                    .end_reason
                    .lock()
                    .unwrap()
                    .clone()
                    .or(Some("A transmissão parou.".into()));
                self.session = None;
            } else if self.hist_at.elapsed() >= Duration::from_secs(1) {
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
            }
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
        // The stream ended while in full screen: give the window back.
        if self.fullscreen
            && !self
                .watch
                .as_ref()
                .is_some_and(|w| w.phase() == Phase::Live)
        {
            self.fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if let Some(v) = &self.voice {
            if let voice::Phase::Ended(e) = v.state().phase {
                self.error = Some(e);
                self.leave_voice();
            } else {
                // Our card shows "AO VIVO" while we share the screen in a voice channel.
                v.set_stream(self.session.as_ref().and_then(|s| s.internet_link.clone()));
                // Speaking rings follow the voice.
                ctx.request_repaint_after(Duration::from_millis(120));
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
            self.hidden && self.session.is_none(),
            std::sync::atomic::Ordering::Relaxed,
        );
        // Keep `logic` ticking while live (also when hidden) to watch the session.
        if self.session.is_some() || self.measuring.is_some() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let watching_live = self
            .watch
            .as_ref()
            .is_some_and(|w| w.phase() == Phase::Live);
        if !(watching_live && self.fullscreen) {
            egui::Panel::left("nav")
                .resizable(false)
                .exact_size(212.0)
                .frame(
                    egui::Frame::new()
                        .fill(SIDE)
                        .inner_margin(Margin::symmetric(14, 18))
                        .stroke(Stroke::new(1.0, LINE)),
                )
                .show(ui, |ui| self.sidebar(ui));
        }
        let in_player = self.tab == Tab::Watch && watching_live;
        let in_server = self.tab == Tab::Voice && self.voice.is_some();
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(if in_player { Color32::BLACK } else { BG })
                    .inner_margin(if in_player || in_server {
                        Margin::ZERO
                    } else {
                        Margin::symmetric(32, 26)
                    }),
            )
            .show(ui, |ui| {
                if in_player {
                    return self.player(ui);
                }
                if let Some(e) = self.error.clone() {
                    egui::Frame::new()
                        .fill(Color32::from_rgb(0x2B, 0x22, 0x14))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(0x6B, 0x4E, 0x23)))
                        .corner_radius(12)
                        .inner_margin(12)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(I_WARN).family(icons()).color(WARN));
                                ui.label(RichText::new(e).color(WARN));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("Fechar").clicked() {
                                            self.error = None;
                                        }
                                    },
                                );
                            });
                        });
                    ui.add_space(8.0);
                }
                match self.tab {
                    Tab::Share if self.session.is_some() => self.live(ui),
                    Tab::Share => self.ready(ui),
                    Tab::Watch => self.watch_page(ui),
                    Tab::Voice => self.voice_page(ui),
                }
            });
    }
}

impl App {
    fn sidebar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("side-status")
            .resizable(false)
            .frame(egui::Frame::new())
            .show(ui, |ui| {
                egui::Frame::new()
                    .fill(S1)
                    .stroke(Stroke::new(1.0, LINE))
                    .corner_radius(12)
                    .inner_margin(12)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.vertical(|ui| match &self.session {
                            Some(s) => {
                                live_pill(ui, &format!("AO VIVO · {}", hms(s.started.elapsed())));
                                let n = s.hub.len();
                                ui.label(muted(
                                    match n {
                                        0 => "Ninguém assistindo ainda".to_string(),
                                        1 => "1 amigo assistindo".to_string(),
                                        n => format!("{n} amigos assistindo"),
                                    },
                                    12.5,
                                ));
                            }
                            None => {
                                let watching = self.watch.is_some();
                                ui.horizontal(|ui| {
                                    let (r, _) =
                                        ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                                    let c = if watching { OK } else { DIM };
                                    ui.painter().circle_filled(r.center(), 4.0, c);
                                    ui.label(sb(
                                        if watching { "Assistindo" } else { "Pronto" },
                                        13.5,
                                    ));
                                });
                                ui.label(muted(
                                    if self.hotkey_ok {
                                        "Ctrl + Shift + L inicia e para"
                                    } else {
                                        "Atalho em uso por outro app"
                                    },
                                    12.0,
                                ));
                            }
                        });
                    });
                ui.label(
                    RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                        .size(11.0)
                        .color(DIM),
                );
            });
        logo(ui);
        ui.add_space(22.0);
        ui.label(muted("MENU", 11.0));
        ui.add_space(-4.0);
        let live = self.session.is_some().then_some(("", LIVE));
        if nav(ui, self.tab == Tab::Share, I_BROADCAST, "Transmitir", live).clicked() {
            self.tab = Tab::Share;
        }
        let watching = self.watch.is_some().then_some(("", OK));
        if nav(ui, self.tab == Tab::Watch, I_TV, "Assistir", watching).clicked() {
            self.tab = Tab::Watch;
        }
        let talking = self.voice.is_some().then_some(("", OK));
        if nav(ui, self.tab == Tab::Voice, I_MIC, "Servidor", talking).clicked() {
            self.tab = Tab::Voice;
        }
    }

    fn ready(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("share-actions")
            .resizable(false)
            .frame(egui::Frame::new().inner_margin(Margin {
                top: 14,
                ..Default::default()
            }))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(muted(
                        "O vídeo vai direto do seu PC para cada amigo, criptografado.",
                        12.5,
                    ));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if primary(ui, "\u{E93E}  Iniciar transmissão").clicked() {
                            self.start();
                        }
                    });
                });
            });
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                page_title(
                    ui,
                    "Transmitir",
                    "Escolha o que mostrar, o áudio e a qualidade.",
                );
                let w = ui.available_width();
                let col = ((w - 36.0 - 20.0) / 3.0).floor();

                card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        card_title(ui, "O que transmitir", "");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ghost(ui, "\u{E72C}  Atualizar", 30.0).clicked() {
                                let ctx = ui.ctx().clone();
                                self.refresh_sources(&ctx);
                            }
                        });
                    });
                    ui.horizontal_wrapped(|ui| {
                        for (i, m) in self.monitors.clone().iter().enumerate().take(2) {
                            let Source::Monitor { w: mw, h: mh, .. } = m else {
                                continue;
                            };
                            let sel = self.cfg.source == SourceChoice::Monitor(i);
                            let sub =
                                format!("{mw}×{mh}{}", if i == 0 { " · principal" } else { "" });
                            let thumb = match self.thumbs.get(i).and_then(|t| t.as_ref()) {
                                Some(t) => Thumb::Tex(t),
                                None => Thumb::Placeholder(I_MONITOR),
                            };
                            if choice(ui, sel, &format!("Monitor {}", i + 1), &sub, thumb, col)
                                .clicked()
                            {
                                self.cfg.source = SourceChoice::Monitor(i);
                            }
                        }
                        let is_win = matches!(self.cfg.source, SourceChoice::Window(_));
                        if choice(
                            ui,
                            is_win,
                            "Uma janela",
                            "Só o jogo ou um app",
                            Thumb::Placeholder(I_WINDOW),
                            col,
                        )
                        .clicked()
                            && !is_win
                        {
                            self.cfg.source = SourceChoice::Window(
                                self.windows.first().map(|w| w.label()).unwrap_or_default(),
                            );
                        }
                    });
                    if let SourceChoice::Window(title) = &mut self.cfg.source {
                        ui.horizontal(|ui| {
                            ui.label(muted("Janela", 13.0));
                            egui::ComboBox::from_id_salt("win")
                                .width(ui.available_width())
                                .selected_text(title.as_str())
                                .show_ui(ui, |ui| {
                                    for wnd in &self.windows {
                                        ui.selectable_value(title, wnd.label(), wnd.label());
                                    }
                                });
                        });
                    }
                });
                ui.add_space(4.0);

                card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    card_title(ui, "Áudio", "O que os amigos vão ouvir.");
                    ui.horizontal_wrapped(|ui| {
                        let (auto_title, auto_sub) = if self.discord {
                            ("Sistema sem o Discord", "Sua voz do Discord não vaza")
                        } else {
                            ("Todo o sistema", "Tudo que você ouve")
                        };
                        let opts: [(AudioChoice, &str, &str); 3] = [
                            (AudioChoice::Auto, auto_title, auto_sub),
                            (
                                AudioChoice::App(self.apps.first().cloned().unwrap_or_default()),
                                "Só um app",
                                "Ex.: só o jogo",
                            ),
                            (AudioChoice::Off, "Sem áudio", "Só vídeo"),
                        ];
                        for (c, t, s) in opts {
                            let sel = std::mem::discriminant(&self.cfg.audio)
                                == std::mem::discriminant(&c)
                                || (matches!(c, AudioChoice::Auto)
                                    && self.cfg.audio == AudioChoice::System);
                            if choice(ui, sel, t, s, Thumb::None, col).clicked() && !sel {
                                self.cfg.audio = c;
                            }
                        }
                    });
                    if let AudioChoice::App(exe) = &mut self.cfg.audio {
                        ui.horizontal(|ui| {
                            ui.label(muted("App", 13.0));
                            egui::ComboBox::from_id_salt("app")
                                .width(ui.available_width())
                                .selected_text(exe.as_str())
                                .show_ui(ui, |ui| {
                                    for a in &self.apps {
                                        ui.selectable_value(exe, a.clone(), a.as_str());
                                    }
                                });
                        });
                    }
                });
                ui.add_space(4.0);

                card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    card_title(
                        ui,
                        "Qualidade",
                        "Cai sozinha se a rede de algum amigo não aguentar.",
                    );
                    let labels: Vec<&str> = Preset::ALL.iter().map(|(n, _)| *n).collect();
                    segmented(ui, &labels, &mut self.cfg.preset);
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("Seu upload");
                        ui.add(
                            egui::DragValue::new(&mut self.cfg.upload_mbps)
                                .range(0.0..=2000.0)
                                .speed(1.0)
                                .suffix(" Mbps"),
                        );
                        let per = Preset::ALL[self.cfg.preset].1.kbps as f32 / 1000.0;
                        if self.cfg.upload_mbps > 0.0 {
                            let fits = ((self.cfg.upload_mbps * 0.7) / per).floor() as usize;
                            ui.label(muted(
                                format!(
                                    "cabe até {} amigo(s) a {per:.1} Mbps",
                                    fits.min(self.cfg.max_viewers)
                                ),
                                13.0,
                            ));
                        } else {
                            ui.label(muted("desconhecido: ajuste automático pela rede", 13.0));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if self.measuring.is_some() {
                                ui.spinner();
                                ui.label(muted("medindo…", 13.0));
                            } else if ghost(ui, "Medir", 32.0).clicked() {
                                let (tx, rx) = channel();
                                self.measuring = Some(rx);
                                let ctx = ui.ctx().clone();
                                std::thread::spawn(move || {
                                    let _ = tx.send(
                                        crate::netcheck::measure_upload_mbps()
                                            .map_err(|e| e.to_string()),
                                    );
                                    ctx.request_repaint();
                                });
                            }
                        });
                    });
                });
            });
    }

    fn live(&mut self, ui: &mut egui::Ui) {
        let (link, lan, peers, snap, relay, upload_kbps, max, started, size, enc) = {
            let s = self.session.as_ref().unwrap();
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
            .frame(egui::Frame::new().inner_margin(Margin {
                top: 14,
                ..Default::default()
            }))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let limited = peers.iter().any(|p| {
                        p.bwe_kbps
                            .is_some_and(|b| b < snap.target_kbps.max(1) + 200)
                    });
                    ui.label(muted(
                        if limited {
                            "Bitrate ajustado para a pior rede · 1 encode para todos"
                        } else {
                            "1 encode para todos os amigos"
                        },
                        12.5,
                    ));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if danger(ui, "\u{E71A}  Parar transmissão").clicked() {
                            self.stop();
                        }
                    });
                });
            });
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(sb("Ao vivo", 26.0));
                    ui.add_space(4.0);
                    live_pill(ui, &hms(started.elapsed()));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(muted(format!("{}×{} · {}", size.0, size.1, enc), 12.5));
                    });
                });
                ui.add_space(6.0);

                card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    card_title(
                        ui,
                        "Link para os amigos",
                        "Abre no navegador ou no app instScreen (aba Assistir). É o mesmo link.",
                    );
                    if let Some(link) = &link {
                        ui.horizontal(|ui| {
                            let mut shown = link.clone();
                            ui.add(
                                egui::TextEdit::singleline(&mut shown)
                                    .desired_width(ui.available_width() - 230.0)
                                    .font(egui::TextStyle::Monospace)
                                    .margin(vec2(12.0, 13.0)),
                            );
                            let label = if self.was_copied(link) {
                                "\u{E73E}  Copiado"
                            } else {
                                "\u{E8C8}  Copiar link"
                            };
                            if primary(ui, label).clicked() {
                                self.copy(ui, link);
                            }
                            if ghost(ui, "Novo link", 46.0)
                                .on_hover_text("Gera um link novo e derruba quem está com o antigo")
                                .clicked()
                            {
                                self.stop();
                                self.start();
                            }
                        });
                    }
                    ui.horizontal(|ui| {
                        let (txt, c) = match relay {
                            Some((c, n)) if c > 0 => {
                                (format!("Sinalização pela internet: ok ({c}/{n})"), OK)
                            }
                            Some((_, n)) => (
                                format!("Sinalização pela internet: conectando (0/{n})"),
                                WARN,
                            ),
                            None => ("Sinalização pela internet desativada".to_string(), WARN),
                        };
                        let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 3.5, c);
                        ui.label(muted(txt, 12.5));
                        if let Some(lan) = &lan {
                            ui.label(muted("·", 12.5));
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
                });
                ui.add_space(4.0);

                card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        card_title(ui, "Assistindo", "");
                        ui.label(muted(format!("{} de {}", peers.len(), max), 13.0));
                    });
                    if peers.is_empty() {
                        ui.add_space(4.0);
                        ui.label(muted("Ninguém ainda. Mande o link para os amigos.", 13.5));
                    }
                    let mut kick = None;
                    for p in &peers {
                        egui::Frame::new()
                            .fill(S2)
                            .corner_radius(12)
                            .inner_margin(Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    avatar(ui, &p.name, 30.0);
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 0.0;
                                        ui.label(sb(&p.name, 14.0));
                                        ui.label(muted(
                                            if p.connected {
                                                p.route.clone()
                                            } else {
                                                "conectando…".into()
                                            },
                                            12.0,
                                        ));
                                    });
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new("Expulsar")
                                                        .min_size(vec2(0.0, 32.0)),
                                                )
                                                .on_hover_text(format!("Expulsar {}", p.name))
                                                .clicked()
                                            {
                                                kick = Some(p.id);
                                            }
                                            ui.label(muted(
                                                format!("{:.1} Mbps", p.sent_kbps as f32 / 1000.0),
                                                13.0,
                                            ));
                                            let lvl =
                                                signal_level(p.connected, p.rtt_ms, p.loss_pct);
                                            signal_bars(ui, lvl).on_hover_text(format!(
                                                "RTT {} · perda {}",
                                                p.rtt_ms
                                                    .map(|r| format!("{r} ms"))
                                                    .unwrap_or("–".into()),
                                                p.loss_pct
                                                    .map(|l| format!("{l:.1}%"))
                                                    .unwrap_or("–".into())
                                            ));
                                            if lvl == 1 {
                                                ui.label(
                                                    RichText::new("rede instável")
                                                        .size(12.0)
                                                        .color(WARN),
                                                );
                                            }
                                        },
                                    );
                                });
                            });
                    }
                    if let Some(id) = kick {
                        self.session.as_ref().unwrap().hub.kick(id);
                    }
                });
                ui.add_space(4.0);

                let w = ui.available_width();
                let tw = ((w - 30.0) / 4.0).floor();
                let series = |f: fn(&Sample) -> f32| self.hist.iter().map(f).collect::<Vec<f32>>();
                ui.horizontal(|ui| {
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
                    tile(ui, "Upload usado", up, &series(|s| s.sent_mbps), ACC, tw);
                    tile(
                        ui,
                        "Stream",
                        format!("{:.0} fps", snap.fps_encoded),
                        &series(|s| s.fps),
                        OK,
                        tw,
                    );
                    tile(
                        ui,
                        "Encode p99",
                        format!("{:.1} ms", snap.encode_p99),
                        &series(|s| s.p99),
                        WARN,
                        tw,
                    );
                    tile(
                        ui,
                        "Bitrate",
                        format!("{:.1} Mbps", snap.target_kbps as f32 / 1000.0),
                        &series(|s| s.target_mbps),
                        Color32::from_rgb(0xC0, 0x84, 0xFC),
                        tw,
                    );
                });
            });
    }

    fn watch_page(&mut self, ui: &mut egui::Ui) {
        let phase = self.watch.as_ref().map(|w| w.phase());
        match phase {
            Some(Phase::Connecting(msg)) => {
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() * 0.3);
                    ui.add(egui::Spinner::new().size(34.0).color(ACC));
                    ui.add_space(8.0);
                    ui.label(sb(msg, 16.0));
                    ui.label(muted(
                        "A conexão é direta com o PC de quem transmite.",
                        13.0,
                    ));
                    ui.add_space(10.0);
                    if ghost(ui, "Cancelar", 38.0).clicked() {
                        self.stop_watch(ui.ctx());
                    }
                });
                return;
            }
            Some(Phase::Live) => return, // the player takes the whole area (see ui())
            _ => {}
        }
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                page_title(
                    ui,
                    "Assistir",
                    "Cole o link que seu amigo mandou. É o mesmo link que abre no navegador.",
                );
                if let Some(Phase::Ended { title, text }) = &phase {
                    egui::Frame::new()
                        .fill(Color32::from_rgb(0x24, 0x15, 0x18))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(0x5C, 0x27, 0x2D)))
                        .corner_radius(14)
                        .inner_margin(16)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(sb(title, 15.5).color(Color32::from_rgb(0xFF, 0x9C, 0x9F)));
                            ui.label(RichText::new(text).size(13.5).color(TX));
                        });
                    ui.add_space(4.0);
                }
                card().show(ui, |ui| {
                    ui.set_width(ui.available_width().min(720.0));
                    ui.label(sb("Link da transmissão", 13.5));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.watch_link)
                            .hint_text("https://…/#s=…&t=…")
                            .font(egui::TextStyle::Monospace)
                            .desired_width(f32::INFINITY)
                            .margin(vec2(12.0, 12.0)),
                    );
                    ui.add_space(4.0);
                    ui.label(sb("Seu nome", 13.5));
                    ui.add_space(-6.0);
                    ui.label(muted("Aparece para quem transmite.", 12.5));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.cfg.viewer_name)
                            .hint_text("Amigo")
                            .char_limit(24)
                            .desired_width(320.0)
                            .margin(vec2(12.0, 12.0)),
                    );
                    ui.add_space(8.0);
                    let ready = !self.watch_link.trim().is_empty();
                    let label = if matches!(phase, Some(Phase::Ended { .. })) {
                        "\u{E72C}  Tentar de novo"
                    } else {
                        "\u{E768}  Assistir"
                    };
                    if ui
                        .add_enabled_ui(ready, |ui| primary(ui, label))
                        .inner
                        .clicked()
                    {
                        self.watch = None;
                        self.start_watch(ui.ctx());
                    }
                });
                ui.add_space(8.0);
                let w = ui.available_width().min(756.0);
                let tw = ((w - 20.0) / 3.0).floor();
                ui.horizontal(|ui| {
                    for (icon, t, s) in [
                        (I_LOCK, "Direto e criptografado", "Nada passa por servidor."),
                        (
                            I_BOLT,
                            "Menos atraso",
                            "Buffer mínimo, decodificação local.",
                        ),
                        (I_FULL, "Tela cheia", "F11 ou duplo clique no vídeo."),
                    ] {
                        egui::Frame::new()
                            .fill(S1)
                            .stroke(Stroke::new(1.0, LINE))
                            .corner_radius(14)
                            .inner_margin(14)
                            .show(ui, |ui| {
                                ui.set_width(tw - 30.0);
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(icon)
                                            .family(icons())
                                            .size(18.0)
                                            .color(ACC_HI),
                                    );
                                    ui.label(sb(t, 13.5));
                                    ui.add_space(-6.0);
                                    ui.label(muted(s, 12.5));
                                });
                            });
                    }
                });
            });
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
                ui.label(sb(msg, 16.0));
                ui.label(muted(
                    "A conexão vai direto para o PC de quem hospeda, criptografada.",
                    13.0,
                ));
                ui.add_space(10.0);
                if ghost(ui, "Cancelar", 38.0).clicked() {
                    self.leave_voice();
                }
            });
            return;
        };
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
        egui::Panel::left("channels")
            .resizable(false)
            .exact_size(240.0)
            .frame(
                egui::Frame::new()
                    .fill(SIDE)
                    .inner_margin(Margin::symmetric(12, 14))
                    .stroke(Stroke::new(1.0, LINE)),
            )
            .show(ui, |ui| self.channel_list(ui, &st, &info));
        if self.voice.is_none() {
            return; // left from the user panel
        }
        if ui.available_width() > 640.0 {
            egui::Panel::right("members")
                .resizable(false)
                .exact_size(220.0)
                .frame(
                    egui::Frame::new()
                        .fill(SIDE)
                        .inner_margin(Margin::symmetric(12, 16))
                        .stroke(Stroke::new(1.0, LINE)),
                )
                .show(ui, |ui| self.member_list(ui, &st));
        }
        egui::Frame::new()
            .inner_margin(Margin::symmetric(20, 14))
            .show(ui, |ui| self.chat(ui, &st, &info));
        self.server_settings(ui.ctx());
    }

    fn channel_list(&mut self, ui: &mut egui::Ui, st: &voice::State, info: &voice::ServerInfo) {
        egui::Panel::bottom("me-panel")
            .resizable(false)
            .frame(egui::Frame::new().inner_margin(Margin {
                top: 10,
                ..Default::default()
            }))
            .show(ui, |ui| self.user_panel(ui, st, info));
        ui.horizontal(|ui| {
            ui.label(sb(&info.name, 16.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.community.is_some()
                    && ui
                        .add(
                            egui::Button::new(RichText::new("\u{E713}").family(icons()).color(MUT))
                                .frame(false),
                        )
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
            "\u{E8C8}  Convidar amigos"
        };
        if ghost(ui, label, 34.0)
            .on_hover_text("Copia o código do servidor. O amigo cola em Servidor → Entrar.")
            .clicked()
        {
            self.copy(ui, &code);
        }
        ui.add_space(10.0);
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.label(muted("CANAIS DE TEXTO", 11.0));
                for c in info.channels.iter().filter(|c| !c.voice) {
                    if channel_row(ui, self.sel_ch == c.id, "#", &c.name).clicked() {
                        self.sel_ch = c.id;
                    }
                }
                ui.add_space(10.0);
                ui.label(muted("CANAIS DE VOZ", 11.0));
                for c in info.channels.iter().filter(|c| c.voice) {
                    let here = st.voice_ch == Some(c.id);
                    if channel_row(ui, here, "\u{E767}", &c.name)
                        .on_hover_text(if here {
                            "Você está aqui"
                        } else {
                            "Entrar na voz"
                        })
                        .clicked()
                        && !here
                    {
                        if let Some(v) = &self.voice {
                            v.set_voice(Some(c.id));
                        }
                    }
                    if here {
                        let muted_me = self
                            .voice
                            .as_ref()
                            .is_some_and(|v| v.muted.load(std::sync::atomic::Ordering::Relaxed));
                        let mine = self.session.as_ref().and_then(|s| s.internet_link.clone());
                        voice_member(
                            ui,
                            &self.voice_name(),
                            st.me_speaking,
                            muted_me,
                            mine.is_some(),
                        );
                    }
                    for m in st.members.iter().filter(|m| m.vc == Some(c.id)) {
                        if voice_member(ui, &m.name, m.speaking(), m.muted, m.stream.is_some())
                            .clicked()
                        {
                            if let Some(link) = &m.stream {
                                self.watch_stream(ui.ctx(), link.clone());
                            }
                        }
                    }
                }
            });
    }

    fn user_panel(&mut self, ui: &mut egui::Ui, st: &voice::State, info: &voice::ServerInfo) {
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        let Some(v) = self.voice.as_ref() else { return };
        let (mic_off, echo) = (v.muted.load(relaxed), v.echo.load(relaxed));
        let vc_name = st
            .voice_ch
            .and_then(|id| info.channels.iter().find(|c| c.id == id))
            .map(|c| c.name.clone());
        egui::Frame::new()
            .fill(S1)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(12)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                if let Some(e) = &st.mic_error {
                    ui.label(RichText::new(e).size(12.0).color(WARN));
                }
                if let Some(name) = &vc_name {
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.0, OK);
                        ui.label(sb(format!("Na voz · {name}"), 13.0).color(OK));
                    });
                    if let Some(p) = st.ping_ms {
                        ui.label(muted(
                            format!("ping {p} ms · ~{} ms boca-ouvido", p + voice::PIPELINE_MS),
                            11.5,
                        ))
                        .on_hover_text(
                            "Estimativa: ping até quem hospeda + captura, frame de 10 ms, \
                             buffer de 20 ms e saída de áudio.",
                        );
                    }
                    if echo {
                        ui.label(RichText::new("Teste: você está se ouvindo").size(11.5).color(WARN));
                    }
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let v = self.voice.as_ref().unwrap();
                    let icon_btn = |ui: &mut egui::Ui, glyph: &str, on: bool, tip: &str| {
                        ui.add(
                            egui::Button::new(
                                RichText::new(glyph).family(icons()).size(15.0).color(if on { LIVE } else { TX }),
                            )
                            .fill(if on { Color32::from_rgb(0x2A, 0x13, 0x16) } else { S2 })
                            .min_size(vec2(34.0, 32.0))
                            .corner_radius(8),
                        )
                        .on_hover_text(tip)
                    };
                    if icon_btn(ui, if mic_off { I_MUTED } else { I_MIC }, mic_off, if mic_off { "Ligar microfone" } else { "Mutar" }).clicked() {
                        v.muted.store(!mic_off, relaxed);
                    }
                    if vc_name.is_some() {
                        if icon_btn(ui, "\u{E7F6}", echo, "Testar minha voz: você se ouve pelo PC de quem hospeda, com o atraso real").clicked() {
                            v.echo.store(!echo, relaxed);
                        }
                        let live = self.session.is_some();
                        if icon_btn(ui, I_BROADCAST, live, if live { "Parar de transmitir a tela" } else { "Transmitir a tela para a chamada" }).clicked() {
                            if live {
                                self.stop();
                            } else {
                                self.start();
                                self.tab = Tab::Voice;
                            }
                        }
                        let v = self.voice.as_ref().unwrap();
                        if icon_btn(ui, "\u{E778}", false, "Sair da voz").clicked() {
                            v.set_voice(None);
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("\u{E767}").family(icons()).color(MUT));
                    let r = ui.add(egui::Slider::new(&mut self.cfg.volume, 0.0..=1.0).show_value(false));
                    if r.changed() {
                        if let Some(v) = &self.voice {
                            v.set_volume(self.cfg.volume);
                        }
                    }
                    if r.drag_stopped() {
                        self.cfg.save();
                    }
                });
                let leave = if self.community.is_some() { "Fechar meu servidor" } else { "Sair do servidor" };
                if ui
                    .add(egui::Button::new(RichText::new(leave).size(12.5).color(LIVE)).frame(false))
                    .clicked()
                {
                    self.leave_voice();
                }
            });
    }

    fn member_list(&mut self, ui: &mut egui::Ui, st: &voice::State) {
        ui.label(muted(format!("ONLINE — {}", st.members.len() + 1), 11.0));
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                let me = self.voice_name();
                member_row(ui, &format!("{me} (você)"), st.voice_ch.is_some(), None);
                for m in &st.members {
                    if let Some(link) = member_row(ui, &m.name, m.vc.is_some(), m.stream.as_deref())
                    {
                        self.watch_stream(ui.ctx(), link);
                    }
                }
            });
    }

    fn chat(&mut self, ui: &mut egui::Ui, st: &voice::State, info: &voice::ServerInfo) {
        let Some(ch) = info.channels.iter().find(|c| c.id == self.sel_ch).cloned() else {
            ui.label(muted("Este servidor não tem canais de texto.", 14.0));
            return;
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new("#").size(20.0).color(DIM));
            ui.label(sb(&ch.name, 17.0));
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
        egui::Panel::bottom("composer")
            .resizable(false)
            .frame(egui::Frame::new().inner_margin(Margin {
                top: 10,
                ..Default::default()
            }))
            .show(ui, |ui| {
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.draft)
                        .hint_text(format!("Conversar em #{}", ch.name))
                        .char_limit(crate::community::MAX_TEXT)
                        .desired_width(f32::INFINITY)
                        .margin(vec2(14.0, 13.0)),
                );
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    if let Some(v) = &self.voice {
                        v.post(ch.id, &self.draft);
                    }
                    self.draft.clear();
                    r.request_focus();
                }
            });
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let msgs: Vec<&voice::Line> = st.msgs.iter().filter(|m| m.ch == ch.id).collect();
                if msgs.is_empty() {
                    ui.add_space(12.0);
                    ui.label(sb(format!("Bem-vindo a #{}", ch.name), 20.0));
                    ui.label(muted("Este é o começo do canal.", 13.0));
                }
                let mut prev: Option<&voice::Line> = None;
                for m in msgs {
                    let grouped =
                        prev.is_some_and(|p| p.uid == m.uid && m.ts.saturating_sub(p.ts) < 300);
                    if grouped {
                        ui.horizontal(|ui| {
                            ui.add_space(46.0);
                            ui.add(
                                egui::Label::new(RichText::new(&m.text).size(14.0).color(TX))
                                    .wrap(),
                            );
                        });
                    } else {
                        ui.add_space(8.0);
                        ui.horizontal_top(|ui| {
                            avatar(ui, &m.name, 36.0);
                            ui.add_space(4.0);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                ui.horizontal(|ui| {
                                    ui.label(sb(&m.name, 14.0));
                                    if m.uid.starts_with("discord:") {
                                        ui.label(RichText::new("Discord").size(10.5).color(ACC_HI))
                                            .on_hover_text("Mensagem importada do Discord");
                                    }
                                    ui.label(muted(local_time(m.ts), 11.5));
                                });
                                ui.add(
                                    egui::Label::new(RichText::new(&m.text).size(14.0).color(TX))
                                        .wrap(),
                                );
                            });
                        });
                    }
                    prev = Some(m);
                }
                ui.add_space(6.0);
            });
    }

    /// Host only: name, channels and the Discord import.
    fn server_settings(&mut self, ctx: &egui::Context) {
        let Some(com) = self.community.clone() else {
            return;
        };
        let mut open = self.show_settings;
        egui::Window::new("Configurações do servidor")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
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
    }

    fn watch_stream(&mut self, ctx: &egui::Context, link: String) {
        self.watch = None;
        self.watch_link = link;
        self.start_watch(ctx);
        self.tab = Tab::Watch;
    }

    fn voice_lobby(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                page_title(
                    ui,
                    "Servidor",
                    "Canais de texto e de voz com os amigos. Um de vocês hospeda o servidor no próprio PC.",
                );
                let w = ui.available_width().min(756.0);
                card().show(ui, |ui| {
                    ui.set_width(w - 38.0);
                    ui.label(sb("Seu nome", 13.5));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.cfg.viewer_name)
                            .hint_text("Amigo")
                            .char_limit(24)
                            .desired_width(320.0)
                            .margin(vec2(12.0, 12.0)),
                    );
                });
                ui.add_space(8.0);
                let half = ((w - 12.0) / 2.0).floor();
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    card().show(ui, |ui| {
                        ui.set_width(half - 38.0);
                        card_title(
                            ui,
                            "Hospedar meu servidor",
                            "Seu PC guarda os canais e as mensagens. O código de convite não muda.",
                        );
                        ui.add_space(4.0);
                        if primary(ui, "\u{E774}  Abrir meu servidor").clicked() {
                            self.host_voice(ui.ctx());
                        }
                    });
                    card().show(ui, |ui| {
                        ui.set_width(half - 38.0);
                        card_title(ui, "Entrar num servidor", "Cole o código que quem hospeda mandou.");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.voice_code)
                                .hint_text("https://…/servidor.html#s=…&t=…")
                                .font(egui::TextStyle::Monospace)
                                .desired_width(f32::INFINITY)
                                .margin(vec2(12.0, 12.0)),
                        );
                        ui.add_space(4.0);
                        let code = self.cfg.voice_code.trim().to_string();
                        if ui
                            .add_enabled_ui(!code.is_empty(), |ui| primary(ui, "\u{E768}  Entrar"))
                            .inner
                            .clicked()
                        {
                            self.join_voice(ui.ctx(), &code, None);
                        }
                    });
                });
                ui.add_space(8.0);
                let tw = ((w - 20.0) / 3.0).floor();
                ui.horizontal(|ui| {
                    for (icon, t, s) in [
                        (I_LOCK, "Criptografado", "Texto e voz cifrados entre vocês. Sem empresa no meio."),
                        (I_BOLT, "Atraso mínimo", "Voz em pacotes de 10 ms, direto entre os PCs."),
                        (I_MIC, "Voz em alta", "Opus 64 kbps com correção de perda."),
                    ] {
                        egui::Frame::new()
                            .fill(S1)
                            .stroke(Stroke::new(1.0, LINE))
                            .corner_radius(14)
                            .inner_margin(14)
                            .show(ui, |ui| {
                                ui.set_width(tw - 30.0);
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(icon)
                                            .family(icons())
                                            .size(18.0)
                                            .color(ACC_HI),
                                    );
                                    ui.label(sb(t, 13.5));
                                    ui.add_space(-6.0);
                                    ui.label(muted(s, 12.5));
                                });
                            });
                    }
                });
            });
    }

    /// Full-bleed video with auto-hiding controls.
    fn player(&mut self, ui: &mut egui::Ui) {
        let Some(w) = &self.watch else { return };
        let full = ui.max_rect();
        let st = w.stats.lock().unwrap().clone();
        let rect = crate::video::fit(full, st.w, st.h);
        let resp = ui.interact(full, ui.scope_id().with("video"), Sense::click());
        self.video.paint(ui, rect, w.frame.clone());

        let (moved, f11, esc) = ui.input(|i| {
            (
                i.pointer.delta() != Vec2::ZERO || i.pointer.any_pressed(),
                i.key_pressed(egui::Key::F11),
                i.key_pressed(egui::Key::Escape),
            )
        });
        if moved {
            self.last_move = Instant::now();
        }
        let toggle_fs = resp.double_clicked() || f11 || (esc && self.fullscreen);
        let show_ui = self.last_move.elapsed() < Duration::from_millis(2500);
        if show_ui {
            ui.ctx().request_repaint_after(Duration::from_millis(2600));
        }
        if !show_ui && self.fullscreen {
            ui.ctx().set_cursor_icon(egui::CursorIcon::None);
        }
        if let Some(e) = self.video.error() {
            ui.painter().text(
                full.center(),
                Align2::CENTER_CENTER,
                e,
                FontId::proportional(15.0),
                WARN,
            );
        } else if st.w == 0 {
            ui.painter().text(
                full.center(),
                Align2::CENTER_CENTER,
                "Esperando o primeiro quadro…",
                FontId::proportional(15.0),
                MUT,
            );
        }

        // top: live badge + stats
        let mut top = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(full.shrink(16.0))
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        if show_ui || self.show_stats {
            top.horizontal(|ui| {
                live_pill(ui, "AO VIVO");
                if !st.route.is_empty() {
                    ui.label(muted(format!("Conexão direta · {}", st.route), 12.5));
                }
            });
        }
        if self.show_stats {
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(11, 13, 18, 215))
                .stroke(Stroke::new(1.0, LINE))
                .corner_radius(10)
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

        // bottom: controls
        let mut leave = false;
        if show_ui {
            let bar = Rect::from_min_max(pos2(full.left(), full.bottom() - 76.0), full.max);
            ui.painter()
                .rect_filled(bar, 0, Color32::from_rgba_unmultiplied(5, 6, 8, 170));
            let mut b = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(bar.shrink2(vec2(18.0, 16.0)))
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            b.label(
                RichText::new(if self.cfg.volume == 0.0 {
                    "\u{E74F}"
                } else {
                    "\u{E767}"
                })
                .family(icons())
                .size(16.0),
            );
            b.spacing_mut().interact_size.y = 18.0;
            let mut vol = self.cfg.volume * 100.0;
            if b.add(
                egui::Slider::new(&mut vol, 0.0..=100.0)
                    .show_value(false)
                    .trailing_fill(true),
            )
            .on_hover_text("Volume")
            .changed()
            {
                self.cfg.volume = vol / 100.0;
                w.set_volume(self.cfg.volume);
            }
            b.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ghost(ui, "Sair", 38.0).clicked() {
                    leave = true;
                }
                if ghost(
                    ui,
                    if self.fullscreen {
                        "\u{E73F}  Sair da tela cheia"
                    } else {
                        "\u{E740}  Tela cheia"
                    },
                    38.0,
                )
                .clicked()
                {
                    self.fullscreen = !self.fullscreen;
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
                }
                if ui
                    .add(
                        egui::Button::selectable(self.show_stats, "Estatísticas")
                            .min_size(vec2(0.0, 38.0)),
                    )
                    .clicked()
                {
                    self.show_stats = !self.show_stats;
                }
            });
        }
        if toggle_fs {
            self.fullscreen = if esc { false } else { !self.fullscreen };
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
        }
        if leave {
            self.cfg.save();
            self.stop_watch(ui.ctx());
        }
    }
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
    fn signal_levels() {
        use super::signal_level as s;
        assert_eq!(s(false, Some(10), None), 0);
        assert_eq!(s(true, Some(300), None), 1);
        assert_eq!(s(true, Some(10), Some(8.0)), 1);
        assert_eq!(s(true, Some(150), Some(0.0)), 2);
        assert_eq!(s(true, Some(20), Some(0.2)), 3);
    }
}
