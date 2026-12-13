//! Design tokens ("Sala de Controle"), typography, icons, egui theme, and tray/window icons.

use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, RichText, Stroke, Vec2};
use std::sync::Arc;

// ---------- design tokens: "Sala de Controle" (graphite + amber tally) ----------

/// Every color the UI draws with. `CLASSIC` is the "Sala de Controle" look; on Linux the live
/// palette can follow the Omarchy theme (see `omarchy.rs`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Palette {
    pub(super) bg: Color32,
    /// Panels: top bar, rack, channel list, transport bars.
    pub(super) s1: Color32,
    pub(super) s2: Color32,
    pub(super) s3: Color32,
    /// Text fields and the unselected segments: a step darker than the panels.
    pub(super) input: Color32,
    /// The empty "monitor" frames (preview, watch).
    pub(super) screen_bg: Color32,
    pub(super) line: Color32,
    /// Stronger border of a hovered widget.
    pub(super) line_hi: Color32,
    pub(super) tx: Color32,
    pub(super) mut_: Color32,
    pub(super) dim: Color32,
    pub(super) acc: Color32,
    pub(super) acc_hi: Color32,
    /// Text selection background.
    pub(super) sel: Color32,
    /// Text on the accent.
    pub(super) ink: Color32,
    pub(super) live: Color32,
    pub(super) live_bg: Color32,
    pub(super) live_line: Color32,
    pub(super) live_tx: Color32,
    pub(super) ok: Color32,
    pub(super) warn: Color32,
    pub(super) avatars: [Color32; 6],
    /// Dark base visuals (`false` = light base, only produced by light Omarchy themes).
    #[cfg(target_os = "linux")]
    pub(super) dark: bool,
}

pub(super) const CLASSIC: Palette = Palette {
    bg: Color32::from_rgb(0x14, 0x16, 0x19),
    s1: Color32::from_rgb(0x1B, 0x1E, 0x22),
    s2: Color32::from_rgb(0x24, 0x28, 0x2E),
    s3: Color32::from_rgb(0x30, 0x35, 0x3C),
    input: Color32::from_rgb(0x11, 0x13, 0x16),
    screen_bg: Color32::from_rgb(0x0E, 0x10, 0x12),
    line: Color32::from_rgb(0x2E, 0x32, 0x38),
    line_hi: Color32::from_rgb(0x46, 0x4C, 0x55),
    tx: Color32::from_rgb(0xEE, 0xEB, 0xE4),
    mut_: Color32::from_rgb(0xA3, 0xA0, 0x9A),
    dim: Color32::from_rgb(0x6E, 0x6C, 0x68),
    acc: Color32::from_rgb(0xF5, 0xB2, 0x3D),
    acc_hi: Color32::from_rgb(0xFF, 0xD2, 0x7A),
    sel: Color32::from_rgb(0x5C, 0x45, 0x1C),
    ink: Color32::from_rgb(0x1C, 0x14, 0x06),
    live: Color32::from_rgb(0xFF, 0x4B, 0x3E),
    live_bg: Color32::from_rgb(0x3B, 0x24, 0x26),
    live_line: Color32::from_rgb(0x82, 0x32, 0x2F),
    live_tx: Color32::from_rgb(0xFF, 0x8F, 0x86),
    ok: Color32::from_rgb(0x4F, 0xD6, 0x9C),
    warn: Color32::from_rgb(0xFF, 0xB5, 0x47),
    avatars: [
        Color32::from_rgb(0xF5, 0xB2, 0x3D),
        Color32::from_rgb(0x4F, 0xD6, 0x9C),
        Color32::from_rgb(0x7F, 0xB4, 0xFF),
        Color32::from_rgb(0xFF, 0x8A, 0x7A),
        Color32::from_rgb(0xC9, 0xA3, 0xFF),
        Color32::from_rgb(0x5F, 0xD3, 0xD9),
    ],
    #[cfg(target_os = "linux")]
    dark: true,
};

/// Linux: the live palette, one relaxed atomic word (0xRRGGBB, always opaque) per color, so
/// the Omarchy watcher thread can swap it while the UI thread reads it lock-free.
#[cfg(target_os = "linux")]
mod live {
    use super::{CLASSIC, Palette};
    use eframe::egui::Color32;
    use std::sync::atomic::{
        AtomicBool, AtomicU32, AtomicU64,
        Ordering::{Relaxed, Release},
    };

    const N: usize = 27;

    const fn pack(c: Color32) -> u32 {
        ((c.r() as u32) << 16) | ((c.g() as u32) << 8) | c.b() as u32
    }

    const fn words(p: &Palette) -> [u32; N] {
        [
            pack(p.bg),
            pack(p.s1),
            pack(p.s2),
            pack(p.s3),
            pack(p.input),
            pack(p.screen_bg),
            pack(p.line),
            pack(p.line_hi),
            pack(p.tx),
            pack(p.mut_),
            pack(p.dim),
            pack(p.acc),
            pack(p.acc_hi),
            pack(p.sel),
            pack(p.ink),
            pack(p.live),
            pack(p.live_bg),
            pack(p.live_line),
            pack(p.live_tx),
            pack(p.ok),
            pack(p.warn),
            pack(p.avatars[0]),
            pack(p.avatars[1]),
            pack(p.avatars[2]),
            pack(p.avatars[3]),
            pack(p.avatars[4]),
            pack(p.avatars[5]),
        ]
    }

    const INIT: [u32; N] = words(&CLASSIC);

    macro_rules! atoms {
        ($($i:literal)*) => { [$(AtomicU32::new(INIT[$i])),*] };
    }

    static WORDS: [AtomicU32; N] =
        atoms!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26);
    static DARK: AtomicBool = AtomicBool::new(true);
    /// Bumped on every palette swap; the UI re-applies the egui visuals when it changes.
    pub(super) static GEN: AtomicU64 = AtomicU64::new(0);

    #[inline]
    pub(super) fn get(i: usize) -> Color32 {
        let w = WORDS[i].load(Relaxed);
        Color32::from_rgb((w >> 16) as u8, (w >> 8) as u8, w as u8)
    }

    pub(super) fn is_dark() -> bool {
        DARK.load(Relaxed)
    }

    pub(super) fn set(p: &Palette) {
        for (slot, w) in WORDS.iter().zip(words(p)) {
            slot.store(w, Relaxed);
        }
        DARK.store(p.dark, Relaxed);
        GEN.fetch_add(1, Release);
    }
}

/// Linux: installs `p` as the live palette (every accessor below follows) and bumps the generation.
#[cfg(target_os = "linux")]
pub(super) fn set_palette(p: &Palette) {
    live::set(p);
}

/// Linux: changes whenever the live palette changed.
#[cfg(target_os = "linux")]
pub(super) fn palette_gen() -> u64 {
    live::GEN.load(std::sync::atomic::Ordering::Acquire)
}

/// Palette accessors. Windows: `const fn`s over [`CLASSIC`] (inlined to the same literal
/// colors as the former constants, zero runtime cost). Linux: relaxed atomic loads.
macro_rules! accessors {
    ($($name:ident = $idx:literal;)*) => {$(
        #[cfg(windows)]
        #[inline(always)]
        pub(super) const fn $name() -> Color32 {
            CLASSIC.$name
        }
        #[cfg(target_os = "linux")]
        #[inline]
        pub(super) fn $name() -> Color32 {
            live::get($idx)
        }
    )*};
}
accessors! {
    bg = 0; s1 = 1; s2 = 2; s3 = 3; input = 4; screen_bg = 5; line = 6; line_hi = 7; tx = 8;
    mut_ = 9; dim = 10; acc = 11; acc_hi = 12; sel = 13; ink = 14; live = 15; live_bg = 16;
    live_line = 17; live_tx = 18; ok = 19; warn = 20;
}

/// The six avatar fill colors.
#[cfg(windows)]
#[inline(always)]
pub(super) const fn avatars() -> [Color32; 6] {
    CLASSIC.avatars
}

#[cfg(target_os = "linux")]
#[inline]
pub(super) fn avatars() -> [Color32; 6] {
    [
        live::get(21),
        live::get(22),
        live::get(23),
        live::get(24),
        live::get(25),
        live::get(26),
    ]
}

/// Base visuals for the palette: egui's dark set (always, on Windows) or its light set.
#[cfg(windows)]
#[inline(always)]
fn base_visuals() -> egui::Visuals {
    egui::Visuals::dark()
}

#[cfg(target_os = "linux")]
fn base_visuals() -> egui::Visuals {
    if live::is_dark() {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    }
}

// Segoe Fluent Icons / MDL2 Assets code points (Windows icon font). On Linux, `gl()` / `rich()`
// translate every Segoe PUA code point into crisp Nerd Font glyphs (installed on Omarchy) when
// available, falling back to guaranteed BMP symbols covered by egui's bundled fonts.
pub(super) const I_BROADCAST: &str = "\u{E93E}";
pub(super) const I_MONITOR: &str = "\u{E7F4}";
pub(super) const I_WINDOW: &str = "\u{E737}";
pub(super) const I_WEBCAM: &str = "\u{E8B8}";
pub(super) const I_LOCK: &str = "\u{E72E}";
pub(super) const I_GEAR: &str = "\u{E713}";
pub(super) const I_EYE: &str = "\u{E890}";
pub(super) const I_BOLT: &str = "\u{E945}";
pub(super) const I_FULL: &str = "\u{E740}";
pub(super) const I_WARN: &str = "\u{E7BA}";
#[allow(dead_code)]
pub(super) const I_MIC: &str = "\u{E720}";
#[allow(dead_code)]
pub(super) const I_MUTED: &str = "\u{E74F}";

#[cfg(target_os = "linux")]
static HAS_NERD_FONT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Segoe icon text as drawable text: identity on Windows (the icon font is loaded there).
#[cfg(windows)]
pub(super) fn gl(s: &str) -> std::borrow::Cow<'_, str> {
    std::borrow::Cow::Borrowed(s)
}

/// Linux: replaces the Segoe private-use code points used by the UI with glyphs that egui's
/// bundled fonts do cover, so no icon renders as a missing-glyph box.
#[cfg(target_os = "linux")]
pub(super) fn gl(s: &str) -> std::borrow::Cow<'_, str> {
    if s.chars().any(is_icon_pua) {
        std::borrow::Cow::Owned(s.chars().map(icon_glyph).collect())
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// Is `c` in the private-use area where the Segoe icon code points live?
fn is_icon_pua(c: char) -> bool {
    ('\u{E000}'..='\u{F8FF}').contains(&c)
}

/// One Segoe code point -> its Linux stand-in (identity on Windows).
#[cfg(windows)]
fn icon_glyph(c: char) -> char {
    c
}

#[cfg(target_os = "linux")]
fn icon_glyph(c: char) -> char {
    if HAS_NERD_FONT.load(std::sync::atomic::Ordering::Relaxed) {
        return match c {
            '\u{E93E}' => '\u{F09E}', // broadcast waves (nf-fa-rss)
            '\u{E8BD}' => '\u{F075}', // chat
            '\u{E8C8}' => '\u{F0C5}', // copy
            '\u{E8A7}' => '\u{F08E}', // open in new window
            '\u{E890}' => '\u{F06E}', // view
            '\u{E774}' => '\u{F0AC}', // globe
            '\u{E737}' => '\u{F2D0}', // window
            '\u{E71B}' => '\u{F0C1}', // link
            '\u{E71A}' => '\u{F04D}', // stop
            '\u{EB9F}' => '\u{F03E}', // picture
            '\u{E9D9}' => '\u{F080}', // stats
            '\u{E76E}' => '\u{F118}', // react
            '\u{E73F}' => '\u{F066}', // leave full screen
            '\u{E716}' => '\u{F0C0}', // people
            '\u{E70F}' => '\u{F044}', // edit
            '\u{ED1A}' => '\u{F070}', // hide
            '\u{E945}' => '\u{F0E7}', // bolt
            '\u{E8D6}' => '\u{F028}', // test voice
            '\u{E8B8}' => '\u{F03D}', // webcam
            '\u{E8A5}' => '\u{F15B}', // document
            '\u{E898}' => '\u{F062}', // up
            '\u{E896}' => '\u{F019}', // download
            '\u{E7FC}' => '\u{F11B}', // game
            '\u{E7F6}' => '\u{F028}', // sound on (not deafened)
            '\u{E7F4}' => '\u{F108}', // monitor
            '\u{E7E8}' => '\u{F011}', // power / leave
            '\u{E7BA}' => '\u{F071}', // warning
            '\u{E786}' => '\u{F008}', // clip
            '\u{E77B}' => '\u{F007}', // contact
            '\u{E778}' => '\u{F095}', // hang up
            '\u{E769}' => '\u{F04C}', // pause
            '\u{E74D}' => '\u{F1F8}', // delete
            '\u{E72E}' => '\u{F023}', // lock
            '\u{E72B}' => '\u{F060}', // back
            '\u{E723}' => '\u{F0C6}', // attach
            '\u{E720}' => '\u{F130}', // microphone
            '\u{E712}' => '\u{F141}', // more
            '\u{E70D}' => '\u{F078}', // chevron down
            '\u{E767}' => '\u{F028}', // volume
            '\u{E74F}' => '\u{F131}', // muted
            '\u{E711}' => '\u{F00D}', // close
            '\u{E768}' => '\u{F04B}', // play
            '\u{E80A}' => '\u{F00A}', // grid
            '\u{E72C}' => '\u{F021}', // refresh
            '\u{E710}' => '\u{F067}', // add
            '\u{E740}' => '\u{F065}', // full screen
            '\u{E73E}' => '\u{F00C}', // check
            '\u{E713}' => '\u{F013}', // settings
            other => other,
        };
    }
    // Fallback when no Nerd Font is installed: guaranteed BMP symbols in egui's bundled fonts.
    match c {
        '\u{E93E}' => '\u{25C9}', // broadcast (fisheye)
        '\u{E8BD}' => '\u{2709}', // chat
        '\u{E8C8}' => '\u{2398}', // copy
        '\u{E8A7}' => '\u{2197}', // open in new window
        '\u{E890}' => '\u{25CE}', // view
        '\u{E774}' => '\u{25CF}', // globe
        '\u{E737}' => '\u{25A3}', // window
        '\u{E71B}' => '\u{221E}', // link
        '\u{E71A}' => '\u{25A0}', // stop
        '\u{EB9F}' => '\u{25A3}', // picture
        '\u{E9D9}' => '\u{2261}', // stats
        '\u{E76E}' => '\u{263A}', // react
        '\u{E73F}' => '\u{25A2}', // leave full screen
        '\u{E716}' => '\u{25CF}', // people
        '\u{E70F}' => '\u{270E}', // edit
        '\u{ED1A}' => '\u{2298}', // hide
        '\u{E945}' => '\u{26A1}', // bolt
        '\u{E8D6}' => '\u{266A}', // test voice
        '\u{E8B8}' => '\u{25CE}', // webcam
        '\u{E8A5}' => '\u{25A4}', // document
        '\u{E898}' => '\u{2191}', // up
        '\u{E896}' => '\u{2193}', // download
        '\u{E7FC}' => '\u{25C6}', // game
        '\u{E7F6}' => '\u{266A}', // sound on
        '\u{E7F4}' => '\u{25A2}', // monitor
        '\u{E7E8}' => '\u{2715}', // power / leave
        '\u{E7BA}' => '\u{26A0}', // warning
        '\u{E786}' => '\u{25B6}', // clip
        '\u{E77B}' => '\u{25CF}', // contact
        '\u{E778}' => '\u{260E}', // hang up
        '\u{E769}' => '\u{23F8}', // pause
        '\u{E74D}' => '\u{2715}', // delete
        '\u{E72E}' => '\u{25A0}', // lock
        '\u{E72B}' => '\u{2190}', // back
        '\u{E723}' => '\u{2295}', // attach
        '\u{E720}' => '\u{25CF}', // microphone
        '\u{E712}' => '\u{2026}', // more
        '\u{E70D}' => '\u{25BE}', // chevron down
        '\u{E767}' => '\u{266A}', // volume
        '\u{E74F}' => '\u{2715}', // muted
        '\u{E711}' => '\u{2715}', // close
        '\u{E768}' => '\u{25B6}', // play
        '\u{E80A}' => '\u{229E}', // grid
        '\u{E72C}' => '\u{21BB}', // refresh
        '\u{E710}' => '+',        // add
        '\u{E740}' => '\u{26F6}', // full screen
        '\u{E73E}' => '\u{2713}', // check
        '\u{E713}' => '\u{2699}', // settings
        other => other,
    }
}

/// Empties the working set (pages go to the standby list; nothing is lost). M5.4.
#[cfg(windows)]
pub(super) fn trim_working_set() {
    unsafe {
        let _ = windows::Win32::System::ProcessStatus::K32EmptyWorkingSet(
            windows::Win32::System::Threading::GetCurrentProcess(),
        );
    }
}

/// Linux has no working-set concept; the kernel reclaims pages on its own.
#[cfg(target_os = "linux")]
pub(super) fn trim_working_set() {}

/// 32x32 monitor glyph, tinted for the tray and window icon.
fn icon_rgba(color: [u8; 3], dot: bool) -> Vec<u8> {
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

pub(super) fn tray_icon(live: bool) -> tray_icon::Icon {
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

/// Loads the OS monospace and icon fonts into `f`; returns `(mono, icon)` availability.
/// Windows: Consolas + the Segoe icon font from the Windows fonts folder.
#[cfg(windows)]
fn system_fonts(f: &mut egui::FontDefinitions) -> (bool, bool) {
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
    (mono, icon)
}

/// Linux: loads a system monospace font and (when present, e.g. on Omarchy) a Nerd Font for
/// monochrome vector UI icons so `icon()` / `rich()` / `gl()` never show missing-glyph boxes.
#[cfg(target_os = "linux")]
fn system_fonts(f: &mut egui::FontDefinitions) -> (bool, bool) {
    let fc_path = |pattern: &str| {
        std::process::Command::new("fc-match")
            .args(["-f", "%{file}", pattern])
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| std::path::PathBuf::from(s.trim()))
    };
    // egui can only parse .ttf/.otf (not .ttc/.pcf/.woff2): skip whatever else fc-match picked.
    let usable = |p: &std::path::PathBuf| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "ttf" | "otf"))
    };
    let nerd_known = [
        "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf",
        "/usr/share/fonts/TTF/CaskaydiaMonoNerdFont-Regular.ttf",
        "/usr/share/fonts/TTF/SymbolsNerdFont-Regular.ttf",
        "/usr/share/fonts/TTF/MesloLGSNerdFont-Regular.ttf",
        "/usr/share/fonts/TTF/FiraCodeNerdFont-Regular.ttf",
    ]
    .map(std::path::PathBuf::from);
    let mono_known = [
        "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf",
        "/usr/share/fonts/TTF/CaskaydiaMonoNerdFont-Regular.ttf",
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
    ]
    .map(std::path::PathBuf::from);

    let mono_fc = fc_path("monospace");
    let mut mono_loaded = false;
    let mut icon_loaded = false;
    let mut mono_bytes_if_nerd: Option<Arc<egui::FontData>> = None;

    for path in mono_fc.into_iter().chain(mono_known).filter(usable) {
        if let Ok(b) = std::fs::read(&path) {
            let data = Arc::new(egui::FontData::from_owned(b));
            let is_nerd = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains("NerdFont"));
            if is_nerd {
                mono_bytes_if_nerd = Some(data.clone());
            }
            f.font_data.insert("mono".into(), data);
            mono_loaded = true;
            break;
        }
    }

    if let Some(data) = mono_bytes_if_nerd {
        f.font_data.insert("icons".into(), data);
        icon_loaded = true;
    } else {
        let nerd_fc = fc_path("JetBrainsMono Nerd Font").filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains("NerdFont"))
        });
        for path in nerd_fc.into_iter().chain(nerd_known).filter(usable) {
            if let Ok(b) = std::fs::read(&path) {
                f.font_data
                    .insert("icons".into(), Arc::new(egui::FontData::from_owned(b)));
                icon_loaded = true;
                break;
            }
        }
    }
    HAS_NERD_FONT.store(icon_loaded, std::sync::atomic::Ordering::Relaxed);
    (mono_loaded, icon_loaded)
}

/// Archivo (bundled, OFL) for text, its SemiExpanded Bold for titles and numbers; Consolas and
/// the Segoe icon font come from the Windows fonts folder. egui's fonts stay as fallbacks.
pub(super) fn fonts(ctx: &egui::Context) {
    let mut f = egui::FontDefinitions::default();
    for (key, bytes) in [
        (
            "ui",
            &include_bytes!("../../assets/fonts/Archivo-Regular.ttf")[..],
        ),
        (
            "sb",
            &include_bytes!("../../assets/fonts/Archivo-SemiBold.ttf")[..],
        ),
        (
            "disp",
            &include_bytes!("../../assets/fonts/ArchivoSemiExpanded-Bold.ttf")[..],
        ),
    ] {
        f.font_data
            .insert(key.into(), Arc::new(egui::FontData::from_static(bytes)));
    }
    let (mono, icon) = system_fonts(&mut f);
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
        #[cfg(target_os = "linux")]
        {
            // Also register Nerd Font as fallback in Proportional and semibold so direct `gl(...)`
            // labels render icons crisply without missing-glyph boxes.
            if let Some(prop) = f.families.get_mut(&FontFamily::Proportional) {
                prop.push("icons".into());
            }
            if let Some(sb_fam) = f.families.get_mut(&FontFamily::Name("sb".into())) {
                sb_fam.push("icons".into());
            }
        }
    }
    f.families.insert(FontFamily::Name("icons".into()), ic);
    ctx.set_fonts(f);
}

pub(super) fn icons() -> FontFamily {
    FontFamily::Name("icons".into())
}

pub(super) fn semibold() -> FontFamily {
    FontFamily::Name("sb".into())
}

/// Titles, the clocks and the meter values.
pub(super) fn display() -> FontFamily {
    FontFamily::Name("disp".into())
}

/// Button text where Private Use Area chars (icons) use the icon font and the rest is semibold.
pub(super) fn rich(text: &str, size: f32, color: Color32) -> egui::text::LayoutJob {
    let mut j = egui::text::LayoutJob::default();
    for c in text.chars() {
        let family = if is_icon_pua(c) { icons() } else { semibold() };
        j.append(
            &icon_glyph(c).to_string(),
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
pub(super) fn sb(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into()).size(size).family(semibold())
}

/// Title text (semi-expanded bold).
pub(super) fn dt(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into()).size(size).family(display())
}

pub(super) fn muted(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into()).size(size).color(mut_())
}

pub(super) fn icon(glyph: &str, size: f32, color: Color32) -> RichText {
    RichText::new(gl(glyph).into_owned())
        .family(icons())
        .size(size)
        .color(color)
}

pub(super) fn style(ctx: &egui::Context) {
    let mut v = base_visuals();
    v.panel_fill = bg();
    v.window_fill = s1();
    v.window_stroke = Stroke::new(1.0, line());
    v.extreme_bg_color = input();
    v.faint_bg_color = s2();
    v.override_text_color = Some(tx());
    v.selection.bg_fill = sel();
    v.selection.stroke = Stroke::new(1.0, acc());
    v.slider_trailing_fill = true;
    v.widgets.inactive.bg_fill = s2();
    v.widgets.inactive.weak_bg_fill = s2();
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, line());
    v.widgets.hovered.bg_fill = s3();
    v.widgets.hovered.weak_bg_fill = s3();
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, line_hi());
    v.widgets.active.bg_fill = s3();
    v.widgets.active.weak_bg_fill = s3();
    v.widgets.active.bg_stroke = Stroke::new(1.0, acc());
    v.widgets.open.bg_fill = s2();
    v.widgets.open.weak_bg_fill = s2();
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, line());
    v.hyperlink_color = acc();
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
