//! Reusable UI components, formatting utilities, OS file dialogs, and signal/status helpers.

#![allow(dead_code)]

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontFamily, FontId, Margin, Rect, RichText, Sense, Stroke,
    pos2, vec2,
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
pub(super) fn share_button(ui: &mut egui::Ui) -> egui::Response {
    let size = 200.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(size, size), Sense::click());
    let (hover, press) = interact_anim(ui, &resp);
    let t = (hover - 0.5 * press).clamp(0.0, 1.0);
    let scale = 1.0 + 0.055 * hover - 0.05 * press;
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
        FontId::new(32.0 + 4.0 * hover, icons()),
        ink(),
    );
    p.text(
        c + vec2(0.0, 18.0 * scale),
        Align2::CENTER_CENTER,
        "Compartilhar",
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
    let (r, _) = ui.allocate_exact_size(vec2(total as f32 * 26.0 - 4.0, 8.0), Sense::hover());
    for i in 0..total {
        let s = Rect::from_min_size(r.min + vec2(i as f32 * 26.0, 0.0), vec2(22.0, 8.0));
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
            ui.label(RichText::new(text).size(11.0).color(fg).strong());
        });
}

/// Keyboard combo hint: Ctrl + Shift + L.
pub(super) fn keys_hint(ui: &mut egui::Ui, keys: &[&str]) {
    ui.horizontal(|ui| {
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

/// A channel in the channel list. Selected = raised + amber bar on the left, optional unread badge.
pub(super) fn channel_row_badge(
    ui: &mut egui::Ui,
    selected: bool,
    glyph: &str,
    name: &str,
    unread: usize,
) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
    let p = ui.painter();
    if selected || resp.hovered() {
        p.rect_filled(r, 4, s2());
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
            acc(),
        );
    }
    let family = if glyph == "#" || glyph == "@" {
        FontFamily::Proportional
    } else {
        icons()
    };
    p.text(
        r.left_center() + vec2(12.0, 0.0),
        Align2::LEFT_CENTER,
        gl(glyph),
        FontId::new(15.0, family),
        dim(),
    );
    p.text(
        r.left_center() + vec2(32.0, 0.0),
        Align2::LEFT_CENTER,
        name,
        FontId::new(14.0, semibold()),
        if selected || unread > 0 { tx() } else { mut_() },
    );
    if unread > 0 && !selected {
        let txt = if unread > 99 {
            "99+".into()
        } else {
            unread.to_string()
        };
        let g = p.layout_no_wrap(txt, FontId::new(11.0, display()), ink());
        let w = (g.size().x + 10.0).max(18.0);
        let pill =
            Rect::from_center_size(pos2(r.right() - w / 2.0 - 6.0, r.center().y), vec2(w, 16.0));
        p.rect_filled(pill, 8, acc());
        p.galley(pill.center() - g.size() / 2.0, g, ink());
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, name));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(super) fn channel_row(
    ui: &mut egui::Ui,
    selected: bool,
    glyph: &str,
    name: &str,
) -> egui::Response {
    channel_row_badge(ui, selected, glyph, name, 0)
}

/// Someone inside a voice channel: small avatar (green ring while speaking), mic state, "AO VIVO".
/// Clicking a streaming member opens their screen.
pub(super) fn voice_member(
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
        p.rect_filled(r, 4, s2());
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
        p.circle_stroke(c, 13.5, Stroke::new(1.8, ok()));
    }
    p.text(
        c + vec2(20.0, 0.0),
        Align2::LEFT_CENTER,
        name,
        FontId::new(13.0, FontFamily::Proportional),
        if speaking { tx() } else { mut_() },
    );
    let mut x = r.right() - 6.0;
    if let Some(n) = live {
        // "AO VIVO" and, once someone watches, how many.
        let text = if n > 0 {
            format!("AO VIVO · {n}")
        } else {
            "AO VIVO".to_string()
        };
        let w = if n > 0 { 70.0 } else { 50.0 };
        let pill = Rect::from_min_max(pos2(x - w, r.center().y - 8.0), pos2(x, r.center().y + 8.0));
        p.rect_filled(pill, 3, super::theme::live());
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
            gl(I_MUTED),
            FontId::new(12.0, icons()),
            super::theme::live(),
        );
        x -= 18.0;
    }
    if silenced_for_me {
        p.text(
            pos2(x, r.center().y),
            Align2::RIGHT_CENTER,
            gl("\u{E74F}"),
            FontId::new(12.0, icons()),
            dim(),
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
pub(super) fn status_color(st: &str) -> Color32 {
    match st {
        "idle" => warn(),
        "dnd" => live(),
        "inv" | "off" => dim(),
        _ => ok(),
    }
}

pub(super) fn status_label(st: &str) -> &'static str {
    match st {
        "idle" => "ausente",
        "dnd" => "não perturbe",
        "inv" => "invisível",
        "off" => "offline",
        _ => "online",
    }
}

/// A small status light at the bottom right of an avatar.
pub(super) fn status_dot(ui: &egui::Ui, face: Rect, st: &str) {
    let c = face.right_bottom() - vec2(face.width() * 0.15, face.height() * 0.15);
    let r = (face.width() * 0.17).max(4.0);
    ui.painter().circle_filled(c, r + 2.0, s1());
    ui.painter().circle_filled(c, r, status_color(st));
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

pub(super) fn fmt_size(b: u64) -> String {
    match b {
        b if b >= 1024 * 1024 => format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)),
        b if b >= 1024 => format!("{} KB", b / 1024),
        b => format!("{b} bytes"),
    }
}

/// Opens a downloaded attachment with its default app (callers only pass media/documents), or
/// shows it selected in Explorer.
#[cfg(windows)]
pub(super) fn open_path(path: &std::path::Path, select: bool) {
    let mut c = std::process::Command::new("explorer");
    if select {
        c.arg(format!("/select,{}", path.display()));
    } else {
        c.arg(path);
    }
    let _ = c.spawn();
}

/// Linux: `xdg-open` on the file; with `select`, asks the file manager to reveal it
/// (`org.freedesktop.FileManager1.ShowItems`) and falls back to opening its folder.
/// Best effort: a missing `xdg-open` is ignored. Never blocks the caller.
#[cfg(target_os = "linux")]
pub(super) fn open_path(path: &std::path::Path, select: bool) {
    if select {
        reveal_in_folder(path);
    } else {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

#[cfg(target_os = "linux")]
fn reveal_in_folder(path: &std::path::Path) {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let folder = abs.parent().unwrap_or(&abs).to_path_buf();
    let uri = crate::fileuri::path_to_file_uri(&abs);
    let _ = std::thread::Builder::new()
        .name("instscreen-reveal".into())
        .spawn(move || {
            let (tx, rx) = std::sync::mpsc::channel();
            let worker = std::thread::Builder::new()
                .name("instscreen-reveal-dbus".into())
                .spawn(move || {
                    let _ = tx.send(file_manager_show_items(&uri));
                });
            let revealed = worker.is_ok()
                && matches!(rx.recv_timeout(std::time::Duration::from_secs(2)), Ok(true));
            if !revealed {
                let _ = std::process::Command::new("xdg-open").arg(&folder).spawn();
            }
        });
}

#[cfg(target_os = "linux")]
fn file_manager_show_items(uri: &str) -> bool {
    let Ok(conn) = zbus::blocking::Connection::session() else {
        return false;
    };
    conn.call_method(
        Some("org.freedesktop.FileManager1"),
        "/org/freedesktop/FileManager1",
        Some("org.freedesktop.FileManager1"),
        "ShowItems",
        &(vec![uri], ""),
    )
    .is_ok()
}

/// Windows' own "open file" dialog.
#[cfg(windows)]
pub(super) fn pick_file() -> Option<std::path::PathBuf> {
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
pub(crate) fn split_links(text: &str) -> Vec<(bool, &str)> {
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
            out.push((false, &rest[..start + end]));
            rest = &tail[end..];
        }
    }
    if !rest.is_empty() {
        out.push((false, rest));
    }
    out
}

/// A chat message: plain text with clickable http(s) links.
pub(super) fn msg_text(ui: &mut egui::Ui, text: &str) {
    let parts = split_links(text);
    if !parts.iter().any(|p| p.0) {
        ui.add(egui::Label::new(RichText::new(text).size(14.0).color(tx())).wrap());
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for (link, piece) in parts {
            if link {
                ui.hyperlink_to(RichText::new(piece).size(14.0), piece)
                    .on_hover_text(format!("Abrir no navegador: {piece}"));
            } else {
                ui.add(egui::Label::new(RichText::new(piece).size(14.0).color(tx())).wrap());
            }
        }
    });
}

/// "dd/mm HH:MM" in the local time zone (`localtime_r` honours TZ and /etc/localtime).
#[cfg(target_os = "linux")]
pub(crate) fn local_time(unix: u64) -> String {
    let t = unix.min(i64::MAX as u64) as libc::time_t;
    // SAFETY: `tm` is a valid out-pointer and `t` a live time_t; localtime_r is thread-safe.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return String::new();
        }
        tm
    };
    format!(
        "{:02}/{:02} {:02}:{:02}",
        tm.tm_mday,
        tm.tm_mon + 1,
        tm.tm_hour,
        tm.tm_min
    )
}

#[cfg(windows)]
pub(crate) fn local_time(unix: u64) -> String {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let ticks = unix
        .saturating_add(11_644_473_600)
        .saturating_mul(10_000_000);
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
pub(super) fn signal_level(connected: bool, rtt: Option<u32>, loss: Option<f32>) -> u8 {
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

pub(super) fn signal_bars(ui: &mut egui::Ui, level: u8) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(18.0, 16.0), Sense::hover());
    let c = match level {
        0 => dim(),
        1 => warn(),
        _ => ok(),
    };
    for i in 0..3u8 {
        let h = 6.0 + i as f32 * 4.0;
        let x = r.left() + i as f32 * 6.0;
        let bar = Rect::from_min_max(pos2(x, r.bottom() - h), pos2(x + 4.0, r.bottom()));
        ui.painter()
            .rect_filled(bar, 1.5, if i < level { c } else { s3() });
    }
    resp
}

/// 60 s sparkline in `r`, scaled to its own peak.
pub(super) fn sparkline(ui: &egui::Ui, r: Rect, series: &[f32], color: Color32) {
    if series.len() < 2 {
        ui.painter()
            .hline(r.x_range(), r.bottom() - 1.0, Stroke::new(1.0, line()));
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
pub(super) fn meter(ui: &mut egui::Ui, label: &str, value: String, series: &[f32], color: Color32) {
    let (d, _) = ui.allocate_exact_size(vec2(1.0, 40.0), Sense::hover());
    ui.painter()
        .vline(d.center().x, d.y_range(), Stroke::new(1.0, line()));
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.label(muted(label, 11.5));
        ui.label(dt(value, 15.5));
    });
    let (r, _) = ui.allocate_exact_size(vec2(72.0, 28.0), Sense::hover());
    sparkline(ui, r, series, color);
}

/// Brand mark: amber tile with a monitor glyph, drawn in code like the tray icon.
pub(super) fn logo(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, 5, acc());
    let screen = Rect::from_center_size(r.center() - vec2(0.0, 2.0), vec2(14.0, 10.0));
    p.rect_stroke(screen, 2, Stroke::new(2.0, ink()), egui::StrokeKind::Middle);
    p.line_segment(
        [
            pos2(r.center().x - 3.5, r.bottom() - 6.0),
            pos2(r.center().x + 3.5, r.bottom() - 6.0),
        ],
        Stroke::new(2.0, ink()),
    );
    ui.add_space(-2.0);
    ui.label(dt("instScreen", 16.0));
}

pub(super) fn hms(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// A tab in the top bar: full bar height, amber underline when selected, status dot.
pub(super) fn tab(
    ui: &mut egui::Ui,
    selected: bool,
    label: &str,
    dot: Option<Color32>,
) -> egui::Response {
    let g = ui
        .painter()
        .layout_no_wrap(label.into(), FontId::new(14.0, semibold()), tx());
    let w = g.size().x + 32.0 + if dot.is_some() { 14.0 } else { 0.0 };
    let (r, resp) = ui.allocate_exact_size(vec2(w, ui.available_height()), Sense::click());
    let p = ui.painter();
    let c = if selected || resp.hovered() {
        tx()
    } else {
        mut_()
    };
    p.galley(pos2(r.left() + 16.0, r.center().y - g.size().y / 2.0), g, c);
    if let Some(d) = dot {
        p.circle_filled(pos2(r.right() - 20.0, r.center().y), 3.0, d);
    }
    if selected {
        p.rect_filled(
            Rect::from_min_max(pos2(r.left(), r.bottom() - 2.0), r.right_bottom()),
            0,
            acc(),
        );
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, selected, label));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A button in the call bar: icon + label (icon only when narrow); `on` = red (muted, leave).
pub(super) fn call_button(
    ui: &mut egui::Ui,
    glyph: &str,
    label: Option<&str>,
    on: bool,
) -> egui::Response {
    let text = match label {
        Some(l) => format!("{glyph}  {l}"),
        None => glyph.to_string(),
    };
    ui.add(
        egui::Button::new(rich(&text, 13.5, if on { live_tx() } else { tx() }))
            .fill(if on { live_bg() } else { s2() })
            .stroke(Stroke::new(1.0, if on { live_line() } else { line() }))
            .min_size(vec2(40.0, 40.0))
            .corner_radius(4),
    )
}

/// Icon + bold + muted facts in one row; only the bold part when narrow.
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
