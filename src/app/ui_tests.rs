//! Draws the real screens without a window: finds text that is cut off, clicks through the flows and,
//! with `INSTSCREEN_UI_SHOTS=<folder>`, saves each screen as a PNG to look at.

use super::*;
use crate::room::ShareRoom;
use eframe::egui::{Event, PointerButton, Pos2, Rect, Shape, TextureId, epaint, pos2};
use std::collections::HashMap;

const LINK: &str = "https://instscreen.com.br/#s=7Kq2mPx9Lw&k=Xr9vT4bN8cQ2hJ6mZ3wYpK";
/// The window as it opens, and the smallest it gets.
const SIZES: [(f32, f32); 2] = [(440.0, 700.0), (400.0, 560.0)];

struct Bench {
    ctx: egui::Context,
    app: App,
    size: egui::Vec2,
    time: f64,
    textures: HashMap<TextureId, egui::ColorImage>,
    shapes: Vec<epaint::ClippedShape>,
    copied: Vec<String>,
}

impl Bench {
    fn new((w, h): (f32, f32)) -> Self {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let cfg = AppConfig {
            upload_mbps: 38.8,
            ..Default::default()
        };
        let shell = Shell {
            #[cfg(target_os = "linux")]
            omarchy: omarchy::Follower::new(),
            cmd_rx: channel().1,
            tray: None,
            toggle_item: MenuItem::new("Iniciar transmissão", true, None),
            #[cfg(windows)]
            hotkeys: None,
            hotkey_status: [true; 5],
            companion: None,
        };
        let mut app = App::build(&ctx, cfg, None, shell);
        app.monitors = (0..2)
            .map(|i| Source::Monitor {
                index: i,
                name: format!("DP-{}", i + 1),
                w: 2560,
                h: 1440,
            })
            .collect();
        app.webcams = vec![Source::Webcam {
            name: "Logitech StreamCam com um nome bem comprido".into(),
            link: "cam".into(),
        }];
        app.devices = Some((
            vec![],
            vec![(
                "fone".into(),
                "Fones de ouvido (HyperX Cloud III Wireless)".into(),
            )],
        ));
        app.cfg.out_device = "fone".into();
        let mut b = Self {
            ctx,
            app,
            size: vec2(w, h),
            time: 0.0,
            textures: HashMap::new(),
            shapes: vec![],
            copied: vec![],
        };
        b.settle();
        b
    }

    fn live(size: (f32, f32), viewers: &[&str]) -> Self {
        let mut b = Self::new(size);
        let room = ShareRoom::test_live(LINK, 5);
        let s = Session::test_live(&room, &b.app.monitors[0]);
        for v in viewers {
            s.hub.test_viewer(v);
        }
        b.app.sessions.push(s);
        b.app.session_sources.push(b.app.monitors[0].clone());
        b.settle();
        b
    }

    /// Two monitors and a camera in one link.
    fn live_many(size: (f32, f32), viewers: &[&str]) -> Self {
        let mut b = Self::live(size, viewers);
        for source in [b.app.monitors[1].clone(), b.app.webcams[0].clone()] {
            let s = Session::test_live(&b.app.sessions[0].room, &source);
            if let Some(v) = viewers.first() {
                s.hub.test_viewer(v);
            }
            b.app.sessions.push(s);
            b.app.session_sources.push(source);
        }
        b.settle();
        b
    }

    fn frame(&mut self, events: Vec<Event>) {
        self.time += 0.1;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let mut frame = eframe::Frame::_new_kittest();
        let mut out = self
            .ctx
            .run_ui(input, |ui| eframe::App::ui(&mut self.app, ui, &mut frame));
        for (id, deltas) in &out.textures_delta.set {
            for d in deltas {
                let epaint::ImageData::Color(img) = &d.image;
                match d.pos {
                    None => {
                        self.textures.insert(*id, (**img).clone());
                    }
                    Some([x, y]) => {
                        let t = self.textures.get_mut(id).unwrap();
                        for row in 0..img.size[1] {
                            let to = (y + row) * t.size[0] + x;
                            t.pixels[to..to + img.size[0]].copy_from_slice(
                                &img.pixels[row * img.size[0]..(row + 1) * img.size[0]],
                            );
                        }
                    }
                }
            }
        }
        out.textures_delta.clear();
        for c in &out.platform_output.commands {
            if let egui::OutputCommand::CopyText(t) = c {
                self.copied.push(t.clone());
            }
        }
        self.shapes = out.shapes;
    }

    /// Lets sizes and animations come to rest.
    fn settle(&mut self) {
        for _ in 0..6 {
            self.frame(vec![]);
        }
    }

    /// Every text on screen: what it says, where it is, and the area it may be seen in.
    /// With a panel open, only the panel (everything after the shade behind it).
    fn texts(&self) -> Vec<(String, Rect, Rect)> {
        fn walk(s: &Shape, clip: Rect, out: &mut Vec<(String, Rect, Rect)>) {
            match s {
                Shape::Vec(v) => v.iter().for_each(|s| walk(s, clip, out)),
                Shape::Text(t) if !t.galley.text().trim().is_empty() => {
                    out.push((t.galley.text().into(), t.visual_bounding_rect(), clip));
                }
                _ => {}
            }
        }
        let screen = Rect::from_min_size(Pos2::ZERO, self.size);
        let shade = self.shapes.iter().rposition(
            |c| matches!(&c.shape, Shape::Rect(r) if r.rect == screen && !r.fill.is_opaque()),
        );
        let mut out = vec![];
        for c in &self.shapes[shade.map_or(0, |i| i + 1)..] {
            walk(&c.shape, c.clip_rect.intersect(screen), &mut out);
        }
        out
    }

    fn shows(&self, text: &str) -> bool {
        self.texts()
            .iter()
            .any(|(t, r, clip)| t.contains(text) && clip.intersects(*r))
    }

    /// What a person would call a broken screen: text cut at a side or pushed out of the window, and
    /// text painted over other text.
    fn problems(&self) -> Vec<String> {
        let screen = Rect::from_min_size(Pos2::ZERO, self.size);
        let texts = self.texts();
        let mut out = vec![];
        for (t, r, clip) in &texts {
            if r.right() > clip.right() + 1.0 || r.left() < clip.left() - 1.0 {
                out.push(format!("cut at the side: {t:?}"));
            }
            // A scroll area has its own, smaller clip: what is below its edge can be scrolled to.
            if clip.bottom() >= screen.bottom() && r.bottom() > screen.bottom() + 1.0 {
                out.push(format!("below the window: {t:?}"));
            }
        }
        for (i, (a, ra, ca)) in texts.iter().enumerate() {
            for (b, rb, cb) in &texts[i + 1..] {
                let over = ra.intersect(*ca).intersect(rb.intersect(*cb));
                if over.width() > 3.0 && over.height() > 5.0 {
                    out.push(format!("painted over each other: {a:?} and {b:?}"));
                }
            }
        }
        out
    }

    fn click(&mut self, text: &str) {
        let at = self
            .texts()
            .iter()
            .find(|(t, r, clip)| t.contains(text) && clip.contains(r.center()))
            .unwrap_or_else(|| panic!("{text:?} is not on screen: {:#?}", self.texts()))
            .1
            .center();
        self.click_at(at);
    }

    fn click_at(&mut self, pos: Pos2) {
        self.frame(vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            self.frame(vec![Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            }]);
        }
        self.frame(vec![Event::PointerGone]);
        self.settle();
    }

    fn scroll(&mut self, dy: f32) {
        let at = (self.size / 2.0).to_pos2();
        self.frame(vec![Event::PointerMoved(at)]);
        self.frame(vec![Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            source: egui::MouseWheelSource::Wheel,
            delta: vec2(0.0, dy),
            phase: egui::TouchPhase::Move,
            modifiers: Default::default(),
        }]);
        self.frame(vec![Event::PointerGone]);
        self.settle();
        self.settle();
    }

    fn shot(&self, name: &str) {
        let Some(dir) = std::env::var_os("INSTSCREEN_UI_SHOTS") else {
            return;
        };
        std::fs::create_dir_all(&dir).unwrap();
        let file = format!("{name}.png");
        std::fs::write(std::path::Path::new(&dir).join(file), self.png(2)).unwrap();
    }

    /// The frame drawn on the CPU at `k` pixels per point. No video: that part is OpenGL.
    fn png(&self, k: usize) -> Vec<u8> {
        let (w, h) = (self.size.x as usize * k, self.size.y as usize * k);
        let mut px = vec![[0f32; 3]; w * h];
        for p in self.ctx.tessellate(self.shapes.clone(), 1.0) {
            let epaint::Primitive::Mesh(m) = &p.primitive else {
                continue;
            };
            let Some(tex) = self.textures.get(&m.texture_id) else {
                continue;
            };
            let z = k as f32;
            let c = p.clip_rect;
            let x_clip =
                (c.left().max(0.0) * z) as usize..((c.right() * z).max(0.0) as usize).min(w);
            let y_clip =
                (c.top().max(0.0) * z) as usize..((c.bottom() * z).max(0.0) as usize).min(h);
            for t in m.indices.chunks(3) {
                let [a, b, c] = [0, 1, 2].map(|i| m.vertices[t[i] as usize]);
                let area = |p: Pos2, q: Pos2, r: Pos2| {
                    (q.x - p.x) * (r.y - p.y) - (q.y - p.y) * (r.x - p.x)
                };
                let flat = (a.uv == b.uv && b.uv == c.uv).then(|| sample(tex, a.uv.to_vec2()));
                let all = area(a.pos, b.pos, c.pos);
                if all == 0.0 {
                    continue;
                }
                let r = Rect::from_points(&[a.pos, b.pos, c.pos]);
                let xs = (r.left().max(0.0) * z) as usize..=(r.right().max(0.0) * z) as usize;
                let ys = (r.top().max(0.0) * z) as usize..=(r.bottom().max(0.0) * z) as usize;
                for y in ys.filter(|y| y_clip.contains(y)) {
                    for x in xs.clone().filter(|x| x_clip.contains(x)) {
                        let at = pos2((x as f32 + 0.5) / z, (y as f32 + 0.5) / z);
                        let u = area(at, b.pos, c.pos) / all;
                        let v = area(a.pos, at, c.pos) / all;
                        let s = 1.0 - u - v;
                        if u < 0.0 || v < 0.0 || s < 0.0 {
                            continue;
                        }
                        let uv = a.uv.to_vec2() * u + b.uv.to_vec2() * v + c.uv.to_vec2() * s;
                        let texel = flat.unwrap_or_else(|| sample(tex, uv));
                        let col = |i: usize| {
                            (a.color[i] as f32 * u + b.color[i] as f32 * v + c.color[i] as f32 * s)
                                * texel[i]
                                / 255.0
                        };
                        let alpha = col(3);
                        let to = &mut px[y * w + x];
                        for (i, ch) in to.iter_mut().enumerate() {
                            *ch = col(i) + *ch * (1.0 - alpha);
                        }
                    }
                }
            }
        }
        let mut raw = Vec::with_capacity(h * (w * 3 + 1));
        for row in px.chunks(w) {
            raw.push(0);
            raw.extend(
                row.iter()
                    .flatten()
                    .map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8),
            );
        }
        png(w as u32, h as u32, &raw)
    }
}

/// Bilinear, 0..=1 per channel.
fn sample(t: &egui::ColorImage, uv: egui::Vec2) -> [f32; 4] {
    let (x, y) = (uv.x * t.size[0] as f32 - 0.5, uv.y * t.size[1] as f32 - 0.5);
    let mut out = [0.0; 4];
    for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
        let (fx, fy) = (x - x.floor(), y - y.floor());
        let weight = (if dx == 1 { fx } else { 1.0 - fx }) * (if dy == 1 { fy } else { 1.0 - fy });
        let tx = (x.floor() as i64 + dx).clamp(0, t.size[0] as i64 - 1) as usize;
        let ty = (y.floor() as i64 + dy).clamp(0, t.size[1] as i64 - 1) as usize;
        for (o, c) in out.iter_mut().zip(t.pixels[ty * t.size[0] + tx].to_array()) {
            *o += c as f32 / 255.0 * weight;
        }
    }
    out
}

/// RGB rows (each with its filter byte) as an uncompressed PNG.
fn png(w: u32, h: u32, raw: &[u8]) -> Vec<u8> {
    fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let from = out.len();
        out.extend(kind);
        out.extend(data);
        let crc = out[from..].iter().fold(!0u32, |c, b| {
            (0..8).fold(c ^ *b as u32, |c, _| {
                (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg())
            })
        });
        out.extend((!crc).to_be_bytes());
    }
    let mut z = vec![0x78, 0x01];
    let blocks = raw.chunks(65535);
    let last = blocks.len() - 1;
    for (i, b) in blocks.enumerate() {
        z.push((i == last) as u8);
        z.extend((b.len() as u16).to_le_bytes());
        z.extend((!(b.len() as u16)).to_le_bytes());
        z.extend(b);
    }
    let (a, b) = raw.iter().fold((1u32, 0u32), |(a, b), v| {
        let a = (a + *v as u32) % 65521;
        (a, (b + a) % 65521)
    });
    z.extend(((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut head = [w.to_be_bytes(), h.to_be_bytes()].concat();
    head.extend([8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &head);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

fn window(i: u8, title: String) -> Source {
    #[cfg(windows)]
    let id = i.into();
    #[cfg(target_os = "linux")]
    let id = i.to_string();
    Source::Window {
        id: crate::media::capture::WindowId(id),
        title,
    }
}

type Scene = (String, Box<dyn Fn() -> Bench + Sync>);

/// Every screen a person can reach, at both sizes.
fn scenes() -> Vec<Scene> {
    const LONG: &str =
        "Um título de janela enorme, desses que o navegador põe com o nome da página";
    const EXE: &str = "um-executavel-de-nome-comprido.exe";
    let mut out: Vec<Scene> = vec![];
    for size in SIZES {
        let mut scene = |name: &str, make: Box<dyn Fn() -> Bench + Sync>| {
            out.push((format!("{name}-{}x{}", size.0, size.1), make));
        };
        let mut idle = |name: &str, f: fn(&mut App)| {
            scene(
                name,
                Box::new(move || {
                    let mut b = Bench::new(size);
                    f(&mut b.app);
                    b
                }),
            );
        };
        idle("ready", |_| {});
        idle("ready-error", |a| {
            a.error = Some(
                "Não deu para usar a placa de vídeo deste PC. Atualize o driver e tente de novo."
                    .into(),
            );
        });
        idle("ready-window", |a| {
            a.cfg.source = SourceChoice::Window(LONG.into());
            a.cfg.audio = AudioChoice::Apps(vec![EXE.into()]);
            a.cfg.private_stream = true;
        });
        idle("settings-stream", |a| a.overlay = Overlay::Settings);
        idle("settings-stream-max", |a| {
            a.overlay = Overlay::Settings;
            a.cfg.custom_kbps = 50_000;
            a.cfg.upload_mbps = 2000.0;
            a.cfg.max_viewers = 10;
        });
        idle("settings-stream-unmeasured", |a| {
            a.overlay = Overlay::Settings;
            a.cfg.upload_mbps = 0.0;
        });
        idle("settings-privacy", |a| {
            a.overlay = Overlay::Settings;
            a.settings_tab = SettingsTab::Privacy;
        });
        idle("settings-shortcuts", |a| {
            a.overlay = Overlay::Settings;
            a.settings_tab = SettingsTab::Shortcuts;
        });
        idle("settings-network", |a| {
            a.overlay = Overlay::Settings;
            a.settings_tab = SettingsTab::Network;
        });
        idle("settings-about", |a| {
            a.overlay = Overlay::Settings;
            a.settings_tab = SettingsTab::About;
        });
        idle("source", |a| a.overlay = Overlay::Source);
        idle("source-window", |a| {
            a.overlay = Overlay::Source;
            a.windows = (0..12).map(|i| window(i, format!("{i} {LONG}"))).collect();
            a.cfg.source = SourceChoice::Window(a.windows[0].label());
            a.cfg.audio = AudioChoice::Apps(vec![EXE.into()]);
        });
        idle("source-webcam", |a| {
            a.overlay = Overlay::Source;
            a.cfg.source = SourceChoice::Webcam(a.webcams[0].label());
        });
        idle("watch", |a| a.tab = Tab::Watch);
        scene("live", Box::new(move || Bench::live(size, &[])));
        scene(
            "live-viewers",
            Box::new(move || Bench::live(size, &["Rafa", "Bia", "Um nome de amigo com 24 l"])),
        );
        scene(
            "live-many",
            Box::new(move || Bench::live_many(size, &["Rafa", "Um nome de amigo com 24 l"])),
        );
        scene(
            "live-private",
            Box::new(move || {
                let b = Bench::live(size, &["Rafa"]);
                b.app.sessions[0].hub.set_private(true);
                b.app.sessions[0]
                    .hub
                    .test_knock("Um nome de amigo com 24 l");
                b
            }),
        );
        scene(
            "live-new-link",
            Box::new(move || {
                let mut b = Bench::live(size, &["Rafa"]);
                b.app.confirm_new_link = true;
                b
            }),
        );
        scene(
            "live-offline",
            Box::new(move || {
                let b = Bench::live(size, &[]);
                *b.app.sessions[0].room.test_link.lock().unwrap() = None;
                b
            }),
        );
        scene(
            "live-settings",
            Box::new(move || {
                let mut b = Bench::live(size, &[]);
                b.app.overlay = Overlay::Settings;
                b
            }),
        );
        scene(
            "live-qr",
            Box::new(move || {
                let mut b = Bench::live(size, &[]);
                b.app.qr_open = true;
                b
            }),
        );
        scene(
            "live-privacy",
            Box::new(move || {
                let mut b = Bench::live(size, &["Rafa"]);
                b.app.overlay = Overlay::Privacy;
                b
            }),
        );
    }
    out
}

#[test]
fn nothing_is_cut_off_or_painted_over() {
    let (scenes, next, bad) = (
        scenes(),
        std::sync::atomic::AtomicUsize::new(0),
        Mutex::new(vec![]),
    );
    std::thread::scope(|t| {
        for _ in 0..std::thread::available_parallelism().map_or(2, |n| n.get().min(6)) {
            t.spawn(|| {
                while let Some((name, make)) =
                    scenes.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    let mut b = make();
                    b.settle();
                    b.shot(name);
                    let mut found = b.problems();
                    // And the rest of a long page.
                    let top = b.texts();
                    b.scroll(-5000.0);
                    if b.texts() == top {
                        b.shapes.clear();
                    } else {
                        b.shot(&format!("{name}-end"));
                    }
                    found.extend(b.problems().into_iter().map(|p| format!("(scrolled) {p}")));
                    bad.lock()
                        .unwrap()
                        .extend(found.into_iter().map(|p| format!("{name}: {p}")));
                }
            });
        }
    });
    let mut bad = bad.into_inner().unwrap();
    bad.sort();
    assert!(
        bad.is_empty(),
        "{} problems:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

#[test]
fn the_main_button_is_in_reach_on_every_screen() {
    for size in SIZES {
        let mut b = Bench::new(size);
        assert!(b.shows("Compartilhar"));
        for source in [
            SourceChoice::Monitor(1),
            SourceChoice::Webcam(b.app.webcams[0].label()),
        ] {
            b.app.cfg.source = source;
            b.app.overlay = Overlay::Source;
            b.settle();
            let button = b.app.share_label();
            let (_, r, _) = b
                .texts()
                .into_iter()
                .find(|(t, ..)| t.contains(&button))
                .unwrap_or_else(|| panic!("no {button:?} at {size:?}"));
            assert!(
                r.bottom() < size.1,
                "{button:?} is under the window at {size:?}"
            );
        }
        b.click("Cancelar");
        assert!(b.app.overlay == Overlay::None);
    }
}

/// The three tabs of the source sheet each show their own list, not all of them.
#[cfg(windows)]
#[test]
fn a_source_tab_lists_only_its_own() {
    let mut b = Bench::new(SIZES[0]);
    b.app.windows = vec![window(1, "Jogo".into())];
    b.app.overlay = Overlay::Source;
    b.settle();
    assert!(b.shows("Monitor 2") && !b.shows("Jogo"));
    b.click("Janelas");
    assert!(b.shows("Jogo") && !b.shows("Monitor 2"));
    assert_eq!(b.app.cfg.source, SourceChoice::Window("Jogo".into()));
    b.click("Câmera");
    assert!(b.shows("StreamCam") && !b.shows("Jogo"));
}

#[test]
fn the_upload_speed_is_asked_once() {
    let mut b = Bench::new(SIZES[0]);
    b.app.overlay = Overlay::Settings;
    b.settle();
    let asked = b
        .texts()
        .iter()
        .filter(|(t, ..)| t.contains("upload"))
        .count();
    assert_eq!(asked, 1);
}

impl Bench {
    /// On screen right now, without scrolling.
    fn in_sight(&self, text: &str) -> bool {
        self.texts()
            .iter()
            .any(|(t, r, clip)| t.contains(text) && clip.contains_rect(*r))
    }
}

/// Stream, send the link, done: the link comes first and nothing has to be looked for.
#[test]
fn going_live_shows_the_link_first() {
    for size in SIZES {
        let mut b = Bench::live(size, &[]);
        for text in ["Copiar link", "Assistindo", "0 de 5", "Parar transmissão"] {
            assert!(b.in_sight(text), "{text:?} needs scrolling at {size:?}");
        }
        assert!(!b.shows("Prévia desligada"));
        b.click("Copiar link");
        assert_eq!(b.copied, [LINK]);
        assert!(b.shows("Link copiado!"));
    }
}

#[test]
fn a_friend_at_the_door_is_seen_and_let_in() {
    for size in SIZES {
        let mut b = Bench::live(size, &["Rafa"]);
        b.app.sessions[0].hub.set_private(true);
        b.app.sessions[0].hub.test_knock("Bia");
        b.settle();
        for text in ["Bia", "Aceitar", "Recusar", "Copiar link"] {
            assert!(b.in_sight(text), "{text:?} needs scrolling at {size:?}");
        }
        b.click("Aceitar");
        assert!(b.app.sessions[0].hub.pending().is_empty());
        assert!(b.app.sessions[0].hub.is_allowed("Bia"));
    }
}

#[test]
fn a_new_link_asks_before_cutting_friends_off() {
    let mut b = Bench::live(SIZES[1], &["Rafa"]);
    b.click("Novo link");
    assert_eq!(b.app.sessions.len(), 1, "the share ended without asking");
    assert!(b.in_sight("Trocar o link?"));
    b.click("Manter este");
    assert!(b.shows("Copiar link") && !b.shows("Trocar o link?"));
    // The same button in "Quem vê o quê" asks too.
    b.app.overlay = Overlay::Privacy;
    b.settle();
    b.click("Novo link");
    assert_eq!(b.app.sessions.len(), 1);
    assert!(b.in_sight("Trocar o link?"));
    b.app.stop();
    assert!(!b.app.confirm_new_link, "the question outlived its share");
}

/// Every screen shows the same link and the same people, and one can go without the others.
#[test]
fn several_screens_are_one_link() {
    for size in SIZES {
        let mut b = Bench::live_many(size, &["Rafa", "Bia"]);
        for i in 0..3 {
            b.app.show_share(i);
            b.settle();
            assert!(b.in_sight("7Kq2mPx9Lw"), "another link on screen {i}");
            assert!(b.in_sight("2 de 5"), "other people on screen {i}");
        }
        b.click("Copiar link");
        assert_eq!(b.copied, [LINK]);
        b.click("Parar só esta");
        assert_eq!(b.app.sessions.len(), 2);
        assert!(b.shows("Tela 2") || b.shows("Tela 2 · 1"));
        b.click("Parar tudo");
        assert!(b.app.sessions.is_empty());
    }
}

/// Whoever watches only the other screen is cut off by a new link too.
#[test]
fn a_new_link_asks_when_another_screen_is_watched() {
    let mut b = Bench::live_many(SIZES[1], &[]);
    b.app.sessions[2].hub.test_viewer("Rafa");
    b.app.show_share(0);
    b.settle();
    b.click("Novo link");
    assert!(b.in_sight("Trocar o link?"));
    let ctx = b.ctx.clone();
    b.app.new_link(&ctx); // what "Trocar o link" does
    assert_eq!(b.app.sessions.len(), 3, "the screens go on");
    assert!(b.app.sessions.iter().all(|s| s.hub.people().is_empty()));
}

#[test]
fn a_share_without_an_internet_link_says_so() {
    let mut b = Bench::live(SIZES[1], &[]);
    *b.app.sessions[0].room.test_link.lock().unwrap() = None;
    b.settle();
    assert!(b.in_sight("Sem link da internet") && b.in_sight("Tentar de novo"));
    b.click("Copiar link da rede local");
    assert!(b.copied.len() == 1 && b.shows("Copiado!"));
}

#[test]
fn esc_closes_every_panel() {
    for overlay in [Overlay::Settings, Overlay::Source, Overlay::Privacy] {
        let mut b = Bench::live(SIZES[0], &[]);
        b.app.overlay = overlay;
        b.settle();
        b.frame(vec![Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        }]);
        assert!(b.app.overlay == Overlay::None);
    }
}

/// The slider used to do nothing until the next stream.
#[test]
fn the_friend_limit_changes_while_live() {
    let mut b = Bench::live(SIZES[0], &[]);
    b.app.overlay = Overlay::Settings;
    b.settle();
    let (_, r, _) = b
        .texts()
        .into_iter()
        .find(|(t, ..)| t == "Máximo de amigos")
        .unwrap();
    b.click_at(pos2(b.size.x - 25.0, r.center().y));
    let max = b.app.cfg.max_viewers;
    assert!(max > 5, "the slider did not move");
    assert_eq!(*b.app.sessions[0].hub.door.max_peers.lock().unwrap(), max);
}
