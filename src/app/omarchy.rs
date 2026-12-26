//! Linux: follows the live Omarchy theme (`colors.toml`).
//!
//! `parse_colors_toml` + `palette_from` are pure (unit/property tested); [`Follower`] owns the
//! watcher thread that swaps the live palette when `omarchy theme set` rewrites the file.

use super::theme::{CLASSIC, Palette, palette_gen, set_palette};
use anyhow::{Result, anyhow, bail};
use eframe::egui::{self, Color32};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// An opaque sRGB color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Rgb(pub(super) u8, pub(super) u8, pub(super) u8);

impl Rgb {
    fn from_color32(c: Color32) -> Self {
        Rgb(c.r(), c.g(), c.b())
    }

    fn color32(self) -> Color32 {
        Color32::from_rgb(self.0, self.1, self.2)
    }
}

/// The semantic keys of an Omarchy `colors.toml` that the palette uses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct OmarchyColors {
    /// `Some(true)` for `mode = "dark"`, `Some(false)` for `"light"`.
    pub(super) dark: Option<bool>,
    pub(super) background: Option<Rgb>,
    pub(super) dark_background: Option<Rgb>,
    pub(super) darker_background: Option<Rgb>,
    pub(super) lighter_background: Option<Rgb>,
    pub(super) foreground: Option<Rgb>,
    pub(super) light_foreground: Option<Rgb>,
    pub(super) dark_foreground: Option<Rgb>,
    pub(super) muted: Option<Rgb>,
    pub(super) accent: Option<Rgb>,
    pub(super) selection: Option<Rgb>,
    pub(super) red: Option<Rgb>,
    pub(super) green: Option<Rgb>,
    pub(super) yellow: Option<Rgb>,
    pub(super) orange: Option<Rgb>,
    pub(super) blue: Option<Rgb>,
    pub(super) cyan: Option<Rgb>,
    pub(super) magenta: Option<Rgb>,
}

fn parse_hex(s: &str) -> Option<Rgb> {
    let h = s.trim().strip_prefix('#').unwrap_or(s.trim());
    if h.len() != 6 || !h.is_ascii() {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some(Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

/// Parses an Omarchy `colors.toml`. `background`, `foreground` and `accent` are required;
/// other keys (including `color0..15`) are optional or ignored. A present but malformed value
/// is an error so the caller keeps the current palette.
pub(super) fn parse_colors_toml(s: &str) -> Result<OmarchyColors> {
    let t: toml::Table = s.parse().map_err(|e| anyhow!("invalid colors.toml: {e}"))?;
    let hex = |key: &str| -> Result<Option<Rgb>> {
        match t.get(key) {
            None => Ok(None),
            Some(toml::Value::String(v)) => parse_hex(v)
                .map(Some)
                .ok_or_else(|| anyhow!("invalid hex color for `{key}`")),
            Some(_) => bail!("`{key}` is not a string"),
        }
    };
    let dark = match t.get("mode") {
        Some(toml::Value::String(m)) if m.eq_ignore_ascii_case("dark") => Some(true),
        Some(toml::Value::String(m)) if m.eq_ignore_ascii_case("light") => Some(false),
        _ => None,
    };
    let c = OmarchyColors {
        dark,
        background: hex("background")?,
        dark_background: hex("dark_background")?,
        darker_background: hex("darker_background")?,
        lighter_background: hex("lighter_background")?,
        foreground: hex("foreground")?,
        light_foreground: hex("light_foreground")?,
        dark_foreground: hex("dark_foreground")?,
        muted: hex("muted")?,
        accent: hex("accent")?,
        selection: hex("selection")?,
        red: hex("red")?,
        green: hex("green")?,
        yellow: hex("yellow")?,
        orange: hex("orange")?,
        blue: hex("blue")?,
        cyan: hex("cyan")?,
        magenta: hex("magenta")?,
    };
    if c.background.is_none() || c.foreground.is_none() || c.accent.is_none() {
        bail!("colors.toml needs `background`, `foreground` and `accent`");
    }
    Ok(c)
}

// ---------- color math ----------

const BLACK: Rgb = Rgb(0, 0, 0);
const WHITE: Rgb = Rgb(255, 255, 255);

/// `a` moved `t` (0..=1) of the way towards `b`.
fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let ch = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Rgb(ch(a.0, b.0), ch(a.1, b.1), ch(a.2, b.2))
}

fn linear(c: u8) -> f32 {
    let c = f32::from(c) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG relative luminance.
fn luminance(c: Rgb) -> f32 {
    0.2126 * linear(c.0) + 0.7152 * linear(c.1) + 0.0722 * linear(c.2)
}

/// WCAG contrast ratio (1..=21).
fn contrast(a: Rgb, b: Rgb) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// (hue in degrees 0..360, saturation 0..1, value 0..1).
fn hsv(c: Rgb) -> (f32, f32, f32) {
    let (r, g, b) = (
        f32::from(c.0) / 255.0,
        f32::from(c.1) / 255.0,
        f32::from(c.2) / 255.0,
    );
    let max = r.max(g).max(b);
    let d = max - r.min(g).min(b);
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    (h, if max == 0.0 { 0.0 } else { d / max }, max)
}

fn hue_distance(a: Rgb, b: Rgb) -> f32 {
    let d = (hsv(a).0 - hsv(b).0).abs();
    d.min(360.0 - d)
}

/// Clearly red: hue within 25 degrees of 0, saturated and not near-black.
fn is_reddish(c: Rgb) -> bool {
    let (h, s, v) = hsv(c);
    (h <= 25.0 || h >= 335.0) && s >= 0.4 && v >= 0.3
}

/// `c`, nudged towards white or black (towards the side `bg` is far from first) until it has
/// at least `min` contrast against `bg`. Always terminates with a passing color because pure
/// black or pure white reaches 4.58:1 against any background.
fn ensure_contrast(c: Rgb, bg: Rgb, min: f32) -> Rgb {
    if contrast(c, bg) >= min {
        return c;
    }
    let first = if luminance(bg) < 0.18 { WHITE } else { BLACK };
    let second = if first == WHITE { BLACK } else { WHITE };
    for target in [first, second] {
        for step in 1..=20 {
            let n = mix(c, target, step as f32 / 20.0);
            if contrast(n, bg) >= min {
                return n;
            }
        }
    }
    if contrast(WHITE, bg) >= contrast(BLACK, bg) {
        WHITE
    } else {
        BLACK
    }
}

/// Readable text on the accent: a tinted near-black or near-white, else pure black/white.
fn ink_on(acc: Rgb) -> Rgb {
    let dark = mix(acc, BLACK, 0.92);
    let light = mix(acc, WHITE, 0.95);
    let best = if contrast(dark, acc) >= contrast(light, acc) {
        dark
    } else {
        light
    };
    if contrast(best, acc) >= 4.5 {
        return best;
    }
    if contrast(BLACK, acc) >= contrast(WHITE, acc) {
        BLACK
    } else {
        WHITE
    }
}

/// The tally color: the theme's red when it really reads as red, is distinct from the accent
/// and legible on the background; otherwise the classic one, adjusted for contrast.
fn pick_live(red: Option<Rgb>, bg: Rgb, acc: Rgb) -> Rgb {
    let accent_is_grey = hsv(acc).1 < 0.15;
    if let Some(r) = red
        && is_reddish(r)
        && contrast(r, bg) >= 3.0
        && (accent_is_grey || hue_distance(r, acc) >= 25.0)
    {
        return r;
    }
    ensure_contrast(Rgb::from_color32(CLASSIC.live), bg, 3.0)
}

/// Maps Omarchy colors to the UI palette (see the mapping table in the module docs of the PR).
pub(super) fn palette_from(c: &OmarchyColors) -> Palette {
    // Required keys are guaranteed by `parse_colors_toml`; the fallbacks keep this total.
    let bg = c.background.unwrap_or(Rgb::from_color32(CLASSIC.bg));
    let fg = c.foreground.unwrap_or(Rgb::from_color32(CLASSIC.tx));
    let acc = c.accent.unwrap_or(Rgb::from_color32(CLASSIC.acc));
    let dark = c.dark.unwrap_or_else(|| luminance(bg) < 0.4);
    let toward_text = if dark { WHITE } else { BLACK };

    let s1 = mix(bg, fg, 0.06);
    let s2 = mix(bg, fg, 0.12);
    let s3 = mix(bg, fg, 0.20);
    let input = c
        .darker_background
        .filter(|d| luminance(*d) <= luminance(bg))
        .unwrap_or_else(|| mix(bg, BLACK, 0.25));
    let screen = mix(input, BLACK, if dark { 0.2 } else { 0.12 });
    let line = mix(bg, fg, 0.18);
    let line_hi = mix(bg, fg, 0.30);

    let mut_ = c
        .dark_foreground
        .filter(|m| contrast(*m, bg) >= 3.0)
        .unwrap_or_else(|| mix(bg, fg, 0.65));
    let dim = c
        .muted
        .filter(|m| contrast(*m, bg) >= 2.0)
        .unwrap_or_else(|| mix(bg, fg, 0.45));

    let acc_hi = mix(acc, toward_text, if dark { 0.3 } else { 0.2 });
    let sel = mix(bg, acc, 0.3);
    let ink = ink_on(acc);

    let live = pick_live(c.red, bg, acc);
    let live_bg = mix(bg, live, 0.15);
    let live_line = mix(bg, live, 0.40);
    let live_tx = ensure_contrast(mix(live, toward_text, 0.35), live_bg, 4.5);

    let classic = |col: Color32| Rgb::from_color32(col);
    let ok = ensure_contrast(c.green.unwrap_or(classic(CLASSIC.ok)), bg, 3.0);
    let warn = ensure_contrast(
        c.yellow
            .or(c.orange)
            .unwrap_or_else(|| classic(CLASSIC.warn)),
        bg,
        3.0,
    );

    let wanted = [c.blue, c.cyan, c.magenta, c.green, c.orange, c.yellow];
    let avatars =
        std::array::from_fn(|i| wanted[i].unwrap_or(classic(CLASSIC.avatars[i])).color32());

    Palette {
        bg: bg.color32(),
        s1: s1.color32(),
        s2: s2.color32(),
        s3: s3.color32(),
        input: input.color32(),
        screen_bg: screen.color32(),
        line: line.color32(),
        line_hi: line_hi.color32(),
        tx: fg.color32(),
        mut_: mut_.color32(),
        dim: dim.color32(),
        acc: acc.color32(),
        acc_hi: acc_hi.color32(),
        sel: sel.color32(),
        ink: ink.color32(),
        live: live.color32(),
        live_bg: live_bg.color32(),
        live_line: live_line.color32(),
        live_tx: live_tx.color32(),
        ok: ok.color32(),
        warn: warn.color32(),
        avatars,
        dark,
    }
}

// ---------- live reload ----------

const POLL: Duration = Duration::from_millis(1500);

/// Candidate `colors.toml` locations under `home`, best first.
fn candidate_paths(home: &Path) -> [PathBuf; 2] {
    [
        home.join(".local/state/omarchy/current/theme/colors.toml"),
        home.join(".config/omarchy/current/theme/colors.toml"),
    ]
}

fn content_hash(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

/// Reads the first existing candidate (following symlinks: `current/theme` is swapped by
/// `omarchy theme set`). Returns a new palette only when the *content* changed since `last`
/// and it parses; a broken file is remembered in `last` so it is not re-parsed every tick.
fn poll_paths(paths: &[PathBuf], last: &mut Option<u64>) -> Option<Palette> {
    let bytes = paths.iter().find_map(|p| std::fs::read(p).ok())?;
    let hash = content_hash(&bytes);
    if *last == Some(hash) {
        return None;
    }
    *last = Some(hash);
    let text = String::from_utf8(bytes).ok()?;
    parse_colors_toml(&text).ok().map(|c| palette_from(&c))
}

fn home_paths() -> Vec<PathBuf> {
    dirs::home_dir()
        .map(|h| candidate_paths(&h).to_vec())
        .unwrap_or_default()
}

fn watcher(ctx: egui::Context, stop: Arc<AtomicBool>, paths: Vec<PathBuf>) {
    let mut last = None;
    while !stop.load(Ordering::Acquire) {
        if let Some(p) = poll_paths(&paths, &mut last) {
            if stop.load(Ordering::Acquire) {
                break;
            }
            set_palette(&p);
            ctx.request_repaint();
        }
        let deadline = Instant::now() + POLL;
        while !stop.load(Ordering::Acquire) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::park_timeout(left);
        }
    }
}

/// Owns the watcher thread and re-applies the egui visuals when the palette changes.
pub(super) struct Follower {
    running: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
    seen_gen: u64,
}

impl Follower {
    pub(super) fn new() -> Self {
        Self {
            running: None,
            seen_gen: palette_gen(),
        }
    }

    /// Loads the current theme synchronously (no first-frame flash of the classic palette).
    pub(super) fn preload(&mut self, enabled: bool) {
        if enabled && let Some(p) = poll_paths(&home_paths(), &mut None) {
            set_palette(&p);
        }
    }

    /// Call every frame: starts/stops the watcher to match `enabled` and re-applies the visuals
    /// when the palette changed.
    pub(super) fn sync(&mut self, ctx: &egui::Context, enabled: bool) {
        match (enabled, self.running.is_some()) {
            (true, false) => {
                let stop = Arc::new(AtomicBool::new(false));
                let (c, s, paths) = (ctx.clone(), stop.clone(), home_paths());
                // A failed spawn only means the palette is not live-reloaded.
                if let Ok(h) = std::thread::Builder::new()
                    .name("instscreen-theme".into())
                    .spawn(move || watcher(c, s, paths))
                {
                    self.running = Some((stop, h));
                }
            }
            (false, true) => {
                self.stop();
                set_palette(&CLASSIC);
            }
            _ => {}
        }
        let g = palette_gen();
        if g != self.seen_gen {
            self.seen_gen = g;
            super::theme::style(ctx);
        }
    }

    fn stop(&mut self) {
        if let Some((stop, h)) = self.running.take() {
            stop.store(true, Ordering::Release);
            h.thread().unpark();
            let _ = h.join();
        }
    }
}

impl Drop for Follower {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const TOKYO: &str = r##"
mode = "dark"
accent = "#7aa2f7"
selection = "#292e42"
muted = "#414868"
splash_accent = "#a8cd76"
background = "#1a1b26"
dark_background = "#13141c"
darker_background = "#0e0e14"
lighter_background = "#24283b"
foreground = "#a9b1d6"
dark_foreground = "#565f89"
light_foreground = "#b4bee6"
red = "#f7768e"
yellow = "#e0af68"
orange = "#eb927b"
green = "#9ece6a"
cyan = "#449dab"
blue = "#7aa2f7"
magenta = "#ad8ee6"
color0 = "#32344a"
"##;

    const LATTE: &str = r##"
mode = "light"
accent = "#1e66f5"
selection = "#ccd0da"
muted = "#acb0be"
background = "#eff1f5"
darker_background = "#d7d8dc"
foreground = "#4c4f69"
dark_foreground = "#9ca0b0"
red = "#d20f39"
yellow = "#df8e1d"
green = "#40a02b"
cyan = "#179299"
blue = "#1e66f5"
magenta = "#ea76cb"
orange = "#d84e2b"
"##;

    fn assert_sane(p: &Palette) {
        let rgb = |c: Color32| Rgb::from_color32(c);
        assert!(contrast(rgb(p.live), rgb(p.bg)) >= 3.0);
    }

    #[test]
    fn dark_theme_maps() {
        let c = parse_colors_toml(TOKYO).unwrap();
        let p = palette_from(&c);
        assert!(p.dark);
        assert_eq!(p.bg, Color32::from_rgb(0x1a, 0x1b, 0x26));
        assert_eq!(p.tx, Color32::from_rgb(0xa9, 0xb1, 0xd6));
        assert_eq!(p.acc, Color32::from_rgb(0x7a, 0xa2, 0xf7));
        assert_eq!(p.input, Color32::from_rgb(0x0e, 0x0e, 0x14));
        // Surfaces get progressively lighter on a dark theme.
        let l = |c: Color32| luminance(Rgb::from_color32(c));
        assert!(l(p.bg) < l(p.s1) && l(p.s1) < l(p.s2) && l(p.s2) < l(p.s3));
        // The theme's own red is reddish, legible and far from the blue accent.
        assert_eq!(p.live, Color32::from_rgb(0xf7, 0x76, 0x8e));
        assert_eq!(p.avatars[0], Color32::from_rgb(0x7a, 0xa2, 0xf7));
        assert_sane(&p);
    }

    #[test]
    fn light_theme_maps() {
        let p = palette_from(&parse_colors_toml(LATTE).unwrap());
        assert!(!p.dark);
        let l = |c: Color32| luminance(Rgb::from_color32(c));
        assert!(l(p.bg) > l(p.s1) && l(p.s1) > l(p.s2) && l(p.s2) > l(p.s3));
        assert!(contrast(Rgb::from_color32(p.ink), Rgb::from_color32(p.acc)) >= 4.5);
        assert_sane(&p);
    }

    #[test]
    fn grey_red_falls_back_to_classic_live() {
        let t =
            "background=\"#ffffff\"\nforeground=\"#000000\"\naccent=\"#6e6e6e\"\nred=\"#2a2a2a\"\n";
        let p = palette_from(&parse_colors_toml(t).unwrap());
        assert!(is_reddish(Rgb::from_color32(p.live)));
        assert_sane(&p);
    }

    #[test]
    fn missing_optional_keys_use_derivations() {
        let t = "background = \"1A1B26\"\nforeground = \"#A9B1D6\"\naccent = \"#7AA2F7\"\n";
        let p = palette_from(&parse_colors_toml(t).unwrap());
        assert!(p.dark);
        assert_eq!(p.avatars[3], CLASSIC.avatars[3]);
        assert_eq!(p.ok, CLASSIC.ok);
        assert_sane(&p);
    }

    #[test]
    fn rejects_malformed_input() {
        assert!(parse_colors_toml("background = ").is_err());
        let bad = TOKYO.replace("#1a1b26", "#zzzzzz");
        assert!(parse_colors_toml(&bad).is_err());
        let short = TOKYO.replace("#7aa2f7\"\nselection", "#7af\"\nselection");
        assert!(parse_colors_toml(&short).is_err());
        let num = TOKYO.replace("accent = \"#7aa2f7\"", "accent = 5");
        assert!(parse_colors_toml(&num).is_err());
        assert!(parse_colors_toml("background = \"#000000\"\nforeground = \"#ffffff\"\n").is_err());
    }

    #[test]
    fn poll_follows_symlink_swap_by_content() {
        let dir = std::env::temp_dir().join(format!("instscreen-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("colors.toml"), TOKYO).unwrap();
        std::fs::write(b.join("colors.toml"), LATTE).unwrap();
        let link = dir.join("theme");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let paths = vec![dir.join("missing.toml"), link.join("colors.toml")];
        let mut last = None;
        assert!(poll_paths(&paths, &mut last).unwrap().dark);
        assert!(poll_paths(&paths, &mut last).is_none());
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&b, &link).unwrap();
        assert!(!poll_paths(&paths, &mut last).unwrap().dark);
        // A broken file keeps the palette (None) and is not re-parsed.
        std::fs::write(b.join("colors.toml"), "nope = [").unwrap();
        assert!(poll_paths(&paths, &mut last).is_none());
        assert!(poll_paths(&paths, &mut last).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn hex() -> impl Strategy<Value = String> {
        (any::<u8>(), any::<u8>(), any::<u8>())
            .prop_map(|(r, g, b)| format!("#{r:02x}{g:02X}{b:02x}"))
    }

    proptest! {
        #[test]
        fn random_themes_stay_legible(
            bg in hex(), fg in hex(), acc in hex(), red in proptest::option::of(hex()),
            green in proptest::option::of(hex()), yellow in proptest::option::of(hex()),
            dark in proptest::option::of(any::<bool>()),
        ) {
            let mut t = format!("background=\"{bg}\"\nforeground=\"{fg}\"\naccent=\"{acc}\"\n");
            if let Some(r) = red { t += &format!("red=\"{r}\"\n"); }
            if let Some(g) = green { t += &format!("green=\"{g}\"\n"); }
            if let Some(y) = yellow { t += &format!("yellow=\"{y}\"\n"); }
            if let Some(d) = dark { t += &format!("mode=\"{}\"\n", if d { "dark" } else { "light" }); }
            let c = parse_colors_toml(&t).unwrap();
            let p = palette_from(&c);
            assert_sane(&p);
            let (b, a) = (Rgb::from_color32(p.bg), Rgb::from_color32(p.acc));
            let ink = Rgb::from_color32(p.ink);
            let best = contrast(BLACK, a).max(contrast(WHITE, a));
            prop_assert!(contrast(ink, a) >= 4.5f32.min(best));
            prop_assert!(contrast(Rgb::from_color32(p.ok), b) >= 3.0);
            prop_assert!(contrast(Rgb::from_color32(p.warn), b) >= 3.0);
        }

        #[test]
        fn parser_never_panics(s in "\\PC{0,200}") {
            let _ = parse_colors_toml(&s);
        }
    }
}
