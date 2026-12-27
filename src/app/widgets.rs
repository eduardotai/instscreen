//! Reusable UI components, formatting utilities, OS file dialogs, and signal/status helpers.

#![allow(dead_code)]

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Margin, Rect, RichText, Sense, Stroke, pos2, vec2,
};
use std::time::Duration;

use super::theme::*;
use crate::audio;

/// One app whose sound goes on the stream (its process tree), checked first.
pub(super) fn app_audio(exe: &str) -> Result<(u32, String), String> {
    #[cfg(windows)]
    let pid = audio::root_pid(exe).ok_or(format!("{exe} não está aberto."))?;
    // Linux: the picker lists PipeWire stream names, which can differ from the /proc process name
    // (flatpak, wrappers), so a missing process is not an error: pid 0 means "match by name".
    #[cfg(target_os = "linux")]
    let pid = audio::root_pid(exe).unwrap_or(0);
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

/// 0..=1 hover and press amounts. `animate_bool_with_time` only requests a repaint while easing,
/// so idle CPU stays at the normal UI rate.
pub(super) fn interact_anim(ui: &egui::Ui, resp: &egui::Response) -> (f32, f32) {
    let hover = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("hov"), resp.hovered(), 0.14);
    let press = ui.ctx().animate_bool_with_time(
        resp.id.with("prs"),
        resp.is_pointer_button_down_on(),
        0.08,
    );
    (hover, press)
}

pub(super) fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let u = 1.0 - t;
    Color32::from_rgba_unmultiplied(
        (a.r() as f32 * u + b.r() as f32 * t).round() as u8,
        (a.g() as f32 * u + b.g() as f32 * t).round() as u8,
        (a.b() as f32 * u + b.b() as f32 * t).round() as u8,
        (a.a() as f32 * u + b.a() as f32 * t).round() as u8,
    )
}

/// The idle-screen circular "Compartilhar" button: scale, glow ring and press shrink.
pub(super) fn share_button(ui: &mut egui::Ui, starting: bool, size: f32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(size, size), Sense::click());
    let (hover, press) = interact_anim(ui, &resp);
    let t = (hover - 0.5 * press).clamp(0.0, 1.0);
    let scale = size / 200.0 * (1.0 + 0.055 * hover - 0.05 * press);
    let c = rect.center();
    let p = ui.painter();
    let glow_a = (32.0 + 78.0 * hover) as u8;
    p.circle_filled(
        c,
        (88.0 + 14.0 * hover) * scale,
        Color32::from_rgba_unmultiplied(245, 178, 61, glow_a),
    );
    p.circle_stroke(
        c,
        82.0 * scale + 4.0 + 6.0 * hover,
        Stroke::new(
            1.5 + 1.8 * hover,
            mix(
                Color32::from_rgba_unmultiplied(245, 178, 61, 70),
                acc_hi(),
                t,
            ),
        ),
    );
    let fill = mix(
        mix(acc(), acc_hi(), 0.4 * hover),
        Color32::from_rgb(0xC4, 0x8A, 0x1E),
        0.28 * press,
    );
    p.circle_filled(c, 80.0 * scale, fill);
    p.text(
        c - vec2(0.0, 14.0 * scale),
        Align2::CENTER_CENTER,
        gl(I_MONITOR),
        FontId::new(size * 0.16 + 4.0 * hover, icons()),
        ink(),
    );
    p.text(
        c + vec2(0.0, 18.0 * scale),
        Align2::CENTER_CENTER,
        if starting {
            "Iniciando…"
        } else {
            "Compartilhar"
        },
        FontId::new(15.0 + 0.8 * hover, display()),
        ink(),
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A rack section: muted title (+ optional note), its content, a hairline under it.
pub(super) fn section<R>(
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
                ui.label(dt(title, 13.0).color(mut_()));
                if !note.is_empty() {
                    ui.add(egui::Label::new(muted(note, 12.0).color(dim())).truncate());
                }
            });
            add(ui)
        });
    ui.painter()
        .hline(full, r.response.rect.bottom(), Stroke::new(1.0, line()));
    r.inner
}

/// A dark "monitor" frame: the preview and the watch page live inside one.
pub(super) fn screen(ui: &egui::Ui, r: Rect, border: Stroke) {
    ui.painter().rect_filled(r, 6, screen_bg());
    ui.painter()
        .rect_stroke(r, 6, border, egui::StrokeKind::Inside);
}

/// A small label in a screen's top-left corner ("PRÉVIA", "AO VIVO").
pub(super) fn screen_tag(ui: &egui::Ui, r: Rect, text: &str, fill: Color32) {
    let g = ui
        .painter()
        .layout_no_wrap(text.into(), FontId::new(11.0, display()), Color32::WHITE);
    let tag = Rect::from_min_size(r.min + vec2(12.0, 12.0), g.size() + vec2(16.0, 8.0));
    ui.painter().rect_filled(tag, 3, fill);
    ui.painter()
        .galley(tag.min + vec2(8.0, 4.0), g, Color32::WHITE);
}

pub(super) enum Thumb<'a> {
    Tex(&'a egui::TextureHandle),
    Placeholder(&'a str),
}

/// A source in the rack: thumbnail, name, detail, radio. Selected = raised + amber bar.
pub(super) fn source_row(
    ui: &mut egui::Ui,
    selected: bool,
    title: &str,
    sub: &str,
    thumb: Thumb,
) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 56.0), Sense::click());
    let (hover, press) = interact_anim(ui, &resp);
    let p = ui.painter();
    if selected || hover > 0.01 {
        let a = if selected {
            255
        } else {
            (hover * 255.0).round() as u8
        };
        p.rect_filled(
            r,
            4,
            Color32::from_rgba_unmultiplied(s2().r(), s2().g(), s2().b(), a),
        );
    }
    if press > 0.01 && !selected {
        p.rect_stroke(
            r,
            4,
            Stroke::new(1.0 * press, mix(line(), acc(), press)),
            egui::StrokeKind::Inside,
        );
    }
    if selected {
        p.rect_stroke(r, 4, Stroke::new(1.0, line()), egui::StrokeKind::Inside);
        p.rect_filled(
            Rect::from_min_size(r.left_top() + vec2(0.0, 9.0), vec2(3.0, r.height() - 18.0)),
            2,
            acc(),
        );
    }
    let th = Rect::from_min_size(r.left_top() + vec2(8.0, 7.0), vec2(74.0, 42.0));
    match thumb {
        Thumb::Tex(t) => egui::Image::new(t).corner_radius(3).paint_at(ui, th),
        Thumb::Placeholder(glyph) => {
            p.rect_filled(th, 3, s3());
            p.text(
                th.center(),
                Align2::CENTER_CENTER,
                gl(glyph),
                FontId::new(18.0, icons()),
                dim(),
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
    let t = line(title, FontId::new(13.5, semibold()), tx());
    let s = line(sub, FontId::proportional(12.0), mut_());
    let y = r.center().y - (t.size().y + s.size().y) / 2.0;
    ui.painter().galley(pos2(x, y), t.clone(), tx());
    ui.painter().galley(pos2(x, y + t.size().y), s, mut_());
    let dot = pos2(r.right() - 18.0, r.center().y);
    if selected {
        ui.painter().circle_filled(dot, 8.0, acc());
        ui.painter().circle_filled(dot, 4.5, s2());
        ui.painter().circle_filled(dot, 3.0, acc());
    } else {
        ui.painter()
            .circle_stroke(dot, 7.5, Stroke::new(1.5, dim()));
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, title));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// How many friends fit: one slot per viewer allowed, amber when the upload covers it.
pub(super) fn slots(ui: &mut egui::Ui, fit: usize, total: usize) {
    let step = ((ui.available_width() + 4.0) / total.max(1) as f32).min(26.0);
    let (r, _) = ui.allocate_exact_size(vec2(total as f32 * step - 4.0, 8.0), Sense::hover());
    for i in 0..total {
        let s = Rect::from_min_size(r.min + vec2(i as f32 * step, 0.0), vec2(step - 4.0, 8.0));
        ui.painter()
            .rect_filled(s, 2, if i < fit { acc() } else { s3() });
    }
}

pub(super) fn primary(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let id = ui.next_auto_id();
    let prev = ui.ctx().read_response(id);
    let h = ui.ctx().animate_bool_with_time(
        id.with("hov"),
        prev.as_ref().is_some_and(|r| r.hovered()),
        0.12,
    );
    let p = ui.ctx().animate_bool_with_time(
        id.with("prs"),
        prev.as_ref().is_some_and(|r| r.is_pointer_button_down_on()),
        0.08,
    );
    ui.add(
        egui::Button::new(rich(text, 14.5, ink()))
            .fill(mix(acc(), acc_hi(), h * (1.0 - 0.4 * p)))
            .stroke(Stroke::NONE)
            .min_size(vec2(0.0, 44.0))
            .corner_radius(4),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(super) fn ghost(ui: &mut egui::Ui, text: &str, h: f32) -> egui::Response {
    let id = ui.next_auto_id();
    let prev = ui.ctx().read_response(id);
    let hover = ui.ctx().animate_bool_with_time(
        id.with("hov"),
        prev.as_ref().is_some_and(|r| r.hovered()),
        0.12,
    );
    let resp = ui.add(
        egui::Button::new(rich(text, 13.5, mix(tx(), acc_hi(), 0.35 * hover)))
            .fill(mix(s2(), s3(), hover))
            .stroke(Stroke::new(1.0, mix(line(), line_hi(), hover)))
            .min_size(vec2(0.0, h))
            .corner_radius(4),
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Red-tinted button: stop, leave. `h` 44 for the main action, smaller in bars.
pub(super) fn danger(ui: &mut egui::Ui, text: &str, h: f32) -> egui::Response {
    let id = ui.next_auto_id();
    let prev = ui.ctx().read_response(id);
    let hover = ui.ctx().animate_bool_with_time(
        id.with("hov"),
        prev.as_ref().is_some_and(|r| r.hovered()),
        0.12,
    );
    ui.add(
        egui::Button::new(rich(
            text,
            if h >= 44.0 { 14.5 } else { 13.5 },
            mix(live_tx(), Color32::WHITE, 0.25 * hover),
        ))
        .fill(mix(live_bg(), live(), 0.12 * hover))
        .stroke(Stroke::new(1.0, mix(live_line(), live(), hover)))
        .min_size(vec2(0.0, h))
        .corner_radius(4),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Small print under a setting. Always wraps: a long line in a row would push the panel wider.
pub(super) fn caption(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(muted(text, 12.0)).wrap());
}

/// iOS-style switch used on Foco rows.
pub(super) fn switch(ui: &mut egui::Ui, on: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(36.0, 20.0), Sense::click());
    let fill = if on { acc() } else { s3() };
    ui.painter().rect_filled(rect, 10, fill);
    let x = if on {
        rect.right() - 10.0
    } else {
        rect.left() + 10.0
    };
    ui.painter().circle_filled(
        egui::pos2(x, rect.center().y),
        7.0,
        if on { ink() } else { tx() },
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Small status chip (Cifrado, Privado).
pub(super) fn chip(ui: &mut egui::Ui, text: &str, fg: Color32, fill: Color32) {
    egui::Frame::new()
        .fill(fill)
        .corner_radius(24)
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(rich(text, 11.0, fg));
        });
}

/// Keyboard combo hint: Ctrl + Shift + L.
pub(super) fn keys_hint(ui: &mut egui::Ui, keys: &[&str]) {
    ui.horizontal(|ui| {
        ui.spacing_mut().interact_size.y = 20.0;
        ui.spacing_mut().item_spacing.x = 3.0;
        for (i, k) in keys.iter().enumerate() {
            if i > 0 {
                ui.label(muted("+", 10.0).color(dim()));
            }
            egui::Frame::new()
                .fill(s3())
                .stroke(Stroke::new(1.0, line()))
                .corner_radius(4)
                .inner_margin(Margin::symmetric(5, 2))
                .show(ui, |ui| {
                    ui.label(RichText::new(*k).size(10.5).monospace().color(tx()));
                });
        }
    });
}

/// A toggle that reads as pressed when on (light fill).
pub(super) fn toggle(ui: &mut egui::Ui, on: bool, text: &str, h: f32) -> egui::Response {
    let r = ui.add(
        egui::Button::new(rich(text, 13.5, if on { bg() } else { tx() }))
            .fill(if on { tx() } else { s2() })
            .stroke(Stroke::new(1.0, if on { tx() } else { line() }))
            .min_size(vec2(h, h))
            .corner_radius(4),
    );
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, on, text));
    r
}

/// Segmented control: one bordered strip, equal segments, the selected one amber.
pub(super) fn segmented(ui: &mut egui::Ui, labels: &[&str], sel: &mut usize) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::hover());
    let n = labels.len();
    let w = rect.width() / n as f32;
    for (i, l) in labels.iter().enumerate() {
        let r = Rect::from_min_size(rect.min + vec2(i as f32 * w, 0.0), vec2(w, rect.height()));
        let resp = ui
            .interact(r, ui.scope_id().with(("seg", labels[0], i)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let on = *sel == i;
        let (hover, press) = interact_anim(ui, &resp);
        let (l4, r4) = (if i == 0 { 4 } else { 0 }, if i + 1 == n { 4 } else { 0 });
        let cr = CornerRadius {
            nw: l4,
            sw: l4,
            ne: r4,
            se: r4,
        };
        let fill = if on {
            mix(acc(), acc_hi(), 0.2 * press)
        } else {
            mix(input(), s2(), hover)
        };
        let p = ui.painter();
        p.rect_filled(r, cr, fill);
        if i > 0 {
            p.vline(r.left(), r.y_range(), Stroke::new(1.0, line()));
        }
        p.text(
            r.center(),
            Align2::CENTER_CENTER,
            *l,
            FontId::new(12.5, semibold()),
            if on { ink() } else { mix(mut_(), tx(), hover) },
        );
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, on, *l));
        if resp.clicked() {
            *sel = i;
        }
    }
    ui.painter()
        .rect_stroke(rect, 4, Stroke::new(1.0, line()), egui::StrokeKind::Inside);
}

/// "AO VIVO" tag with a breathing dot (only shown over video, which repaints anyway).
pub(super) fn live_pill(ui: &mut egui::Ui, text: &str) {
    let t = ui.input(|i| i.time) as f32;
    let a = 0.5 + 0.5 * (t * 2.6).sin();
    egui::Frame::new()
        .fill(live())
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

pub(super) fn avatar_color(name: &str) -> Color32 {
    let h = name
        .bytes()
        .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    avatars()[h as usize % avatars().len()]
}

pub(super) fn avatar(ui: &mut egui::Ui, name: &str, size: f32) -> Rect {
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

/// Clamps a modal dialog's width and max height so it never overflows the app window (`f54ed3c`).
pub(crate) fn dialog_bounds(width: f32, screen_w: f32, screen_h: f32) -> (f32, f32) {
    let w = width.min((screen_w - 80.0).max(160.0));
    let h = (screen_h - 140.0).max(160.0);
    (w, h)
}

/// A centered dialog: normal-size title, padding inside.
pub(super) fn dialog<'a>(
    ctx: &egui::Context,
    title: &str,
    open: &'a mut bool,
    width: f32,
) -> egui::Window<'a> {
    let screen = ctx.content_rect();
    let (w, h) = dialog_bounds(width, screen.width(), screen.height());
    egui::Window::new(dt(title, 17.0))
        .min_width(w)
        .max_width(w)
        .max_height(h)
        .vscroll(true)
        .open(open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .frame(
            egui::Frame::new()
                .fill(s1())
                .stroke(Stroke::new(1.0, line()))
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

/// A room link without its secret (`k=` / `t=` and everything after it).
pub(crate) fn redact(link: &str) -> String {
    let k = link.find("k=");
    let t = link.find("t=");
    match (k, t) {
        (Some(i), Some(j)) => {
            let i = i.min(j);
            format!("{}{}…", &link[..i], &link[i..i + 2])
        }
        (Some(i), None) => format!("{}k=…", &link[..i]),
        (None, Some(i)) => format!("{}t=…", &link[..i]),
        (None, None) => link.to_string(),
    }
}

pub(super) fn hms(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Plain-language name for a `PeerInfo::route` / `WatchStats::route` label. The technical labels
/// stay as they are because `connections.csv` records them.
pub(super) fn friendly_route(route: &str) -> &'static str {
    match route {
        "" => "conectado",
        "rede local" => "direto na rede local",
        r if r == crate::rtc::RELAY_ROUTE => "via servidor",
        _ => "direto",
    }
}

pub(super) fn facts_row(ui: &mut egui::Ui, items: &[(&str, &str, &str)]) {
    let full = ui.available_width() > 720.0;
    ui.spacing_mut().item_spacing.x = 6.0;
    for (k, (g, b, s)) in items.iter().enumerate() {
        if k > 0 {
            ui.add_space(18.0);
        }
        ui.label(icon(g, 14.0, acc()));
        ui.label(sb(*b, 13.0));
        if full {
            ui.label(muted(*s, 13.0));
        }
    }
}

/// The amber glyph tile on the lobby's two halves.
pub(super) fn lobby_icon(ui: &mut egui::Ui, glyph: &str) {
    let (r, _) = ui.allocate_exact_size(vec2(42.0, 42.0), Sense::hover());
    ui.painter().rect_filled(r, 6, s2());
    ui.painter().text(
        r.center(),
        Align2::CENTER_CENTER,
        gl(glyph),
        FontId::new(19.0, icons()),
        acc(),
    );
}
