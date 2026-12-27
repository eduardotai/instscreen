//! "Assistir" tab: link entry form, full-bleed player, and simultaneous multi-screen grid.
//! Grid shows every watched screen at once; Focus is one large screen plus a strip of the rest.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Margin, Rect, RichText, Sense, Stroke, Vec2, pos2,
    vec2,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::theme::*;
use super::widgets::*;
use super::{App, Stream, Tab};
use crate::room::ScreenInfo;
use crate::viewer::{LinkWatch, Phase, Watch, with_sound};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum WatchLayout {
    /// Responsive grid showing every watched screen simultaneously (no switching needed).
    Grid,
    /// One focused screen large + scrollable strip of the remaining screens.
    Focus,
}

#[derive(Clone, Copy)]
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

impl App {
    fn effective_stream_vol(&self, volume: f32, muted: bool) -> f32 {
        if muted {
            0.0
        } else {
            (volume * self.cfg.stream_volume).clamp(0.0, 1.0)
        }
    }

    pub(super) fn sync_watch_volumes(&self) {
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

    pub(super) fn open_add_watch(&mut self) {
        if self
            .watches
            .iter()
            .any(|s| s.link == self.watch_link.trim())
        {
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

    pub(super) fn start_watch(&mut self, ctx: &egui::Context) -> bool {
        let link = self.watch_link.trim().to_string();
        if super::is_server_link(&link) {
            self.refuse_server_link();
            return false;
        }
        if let Some(i) = self.watches.iter().position(|s| s.link == link) {
            if matches!(self.watches[i].watch.phase(), Phase::Ended { .. }) {
                self.reconnect_stream(ctx, i);
            } else {
                self.set_focus(i);
            }
            // The link again brings back the screens closed one by one.
            if let Some((_, room)) = self.links.iter_mut().find(|(l, _)| *l == link) {
                room.reopen_closed();
            }
            self.adding = false;
            self.add_error = None;
            self.error = None;
            return true;
        }
        self.cfg.save();
        match self.open_stream(ctx, &link, None) {
            Ok(()) => {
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

    /// What we keep about `link`, started now if it is the first time.
    fn link_watch(&mut self, ctx: &egui::Context, link: &str) -> anyhow::Result<&mut LinkWatch> {
        let i = match self.links.iter().position(|(l, _)| l == link) {
            Some(i) => i,
            None => {
                let c = ctx.clone();
                let w = LinkWatch::new(
                    link,
                    &self.viewer_display_name(),
                    self.cfg.brokers.clone(),
                    self.cfg.signal_url.clone(),
                    Arc::new(move || c.request_repaint()),
                )?;
                self.links.push((link.to_string(), w));
                self.links.len() - 1
            }
        };
        Ok(&mut self.links[i].1)
    }

    /// Adds one screen of `link` to what is on display (None: the first one there is).
    fn open_stream(
        &mut self,
        ctx: &egui::Context,
        link: &str,
        screen: Option<&ScreenInfo>,
    ) -> anyhow::Result<()> {
        let volume = self.effective_stream_vol(1.0, false);
        let watch = self.link_watch(ctx, link)?.open(screen, volume)?;
        let view = self.spare_views.pop().unwrap_or_default();
        view.clear();
        self.watches.push(Stream {
            link: link.to_string(),
            watch,
            view,
            volume: 1.0,
            muted: false,
            sound_chosen: false,
        });
        self.quiet_repeats(link);
        Ok(())
    }

    /// Per frame: opens the screens that joined a link we are watching, closes the ones that left.
    pub(super) fn sync_links(&mut self, ctx: &egui::Context) {
        self.links
            .retain(|(l, _)| self.watches.iter().any(|s| s.link == *l));
        for i in 0..self.links.len() {
            let (link, room) = &mut self.links[i];
            let link = link.clone();
            let open: Vec<&Watch> = self
                .watches
                .iter()
                .filter(|s| s.link == link)
                .map(|s| &s.watch)
                .collect();
            let new = room.fresh(open);
            for screen in &new {
                if let Err(e) = self.open_stream(ctx, &link, Some(screen)) {
                    eprintln!("[watch] tela nova: {e:#}");
                }
            }
            // The last one stays, to say why there is nothing to see.
            while let Some(gone) = self.stream_off_air(i) {
                self.close_stream(ctx, gone);
                self.quiet_repeats(&link);
            }
        }
    }

    fn stream_off_air(&self, i: usize) -> Option<usize> {
        let (link, room) = self.links.get(i)?;
        if self.watches.iter().filter(|s| s.link == *link).count() < 2 {
            return None;
        }
        self.watches.iter().position(|s| {
            let id = s.watch.info().id;
            s.link == *link && !id.is_empty() && !room.on_air(&id)
        })
    }

    /// Screens of one link often carry the same sound: only one of them plays it, unless the user
    /// says otherwise.
    fn quiet_repeats(&mut self, link: &str) {
        let mine: Vec<usize> = (0..self.watches.len())
            .filter(|&i| self.watches[i].link == link)
            .collect();
        let sounds: Vec<String> = mine
            .iter()
            .map(|&i| self.watches[i].watch.info().sound)
            .collect();
        let sounds: Vec<&str> = sounds.iter().map(String::as_str).collect();
        for (&i, on) in mine.iter().zip(with_sound(&sounds)) {
            let s = &mut self.watches[i];
            if !s.sound_chosen {
                s.muted = !on;
            }
        }
        self.sync_watch_volumes();
    }

    /// Reconnects stream `i` in place, keeping its grid position and per-stream audio settings.
    fn reconnect_stream(&mut self, ctx: &egui::Context, i: usize) {
        let Some((link, vol, muted, screen)) = self
            .watches
            .get(i)
            .map(|s| (s.link.clone(), s.volume, s.muted, s.watch.info()))
        else {
            return;
        };
        let effective = self.effective_stream_vol(vol, muted);
        let opened = self.link_watch(ctx, &link).and_then(|room| {
            // That screen may be over while others go on.
            let same = (!screen.id.is_empty() && room.on_air(&screen.id)).then_some(&screen);
            room.open(same, effective)
        });
        match opened {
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
    pub(super) fn set_focus(&mut self, i: usize) {
        self.focus = i.min(self.watches.len().saturating_sub(1));
    }

    fn solo_stream(&mut self, i: usize) {
        for (j, s) in self.watches.iter_mut().enumerate() {
            s.muted = j != i;
            s.sound_chosen = true;
        }
        self.sync_watch_volumes();
    }

    fn unmute_all_streams(&mut self) {
        for s in &mut self.watches {
            s.muted = false;
            s.sound_chosen = false;
        }
        // All of them, except the same sound twice.
        let links: Vec<String> = self.links.iter().map(|(l, _)| l.clone()).collect();
        for link in links {
            self.quiet_repeats(&link);
        }
        self.sync_watch_volumes();
    }

    pub(super) fn focused(&self) -> Option<&Stream> {
        self.watches.get(self.focus)
    }

    pub(super) fn close_stream(&mut self, ctx: &egui::Context, i: usize) {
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
    pub(super) fn stop_watch(&mut self, ctx: &egui::Context) {
        if self.focus < self.watches.len() {
            self.close_stream(ctx, self.focus);
        }
    }

    /// Leaves EVERY watched stream (used when hiding to tray, quitting, or "Parar todas").
    pub(super) fn stop_all_watches(&mut self, ctx: &egui::Context) {
        while !self.watches.is_empty() {
            let s = self.watches.remove(0);
            s.view.clear();
            self.spare_views.push(s.view);
        }
        self.focus = 0;
        self.watch_layout = WatchLayout::Grid;
        self.adding = false;
        self.add_error = None;
        if self.fullscreen {
            self.fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if self.pip {
            self.set_pip(ctx, false);
        }
    }

    /// Always-available display label for watched stream `idx`.
    pub(super) fn stream_label(&self, idx: usize) -> String {
        let Some(s) = self.watches.get(idx) else {
            return String::new();
        };
        let label = match s.watch.info().label {
            l if l.is_empty() => format!("Tela {}", idx + 1),
            l => l,
        };
        let mine = self.sessions.first().is_some_and(|own| {
            own.internet_link().as_deref() == Some(s.link.as_str())
                || own.lan_links().contains(&s.link)
        });
        if mine {
            format!("{label} (sua)")
        } else {
            label
        }
    }

    pub(super) fn watch_page(&mut self, ui: &mut egui::Ui) {
        if self.watches.len() >= 2 {
            return; // multi-screen player takes the whole area (see ui())
        }
        let phase = self.focused().map(|s| s.watch.phase());
        if let Some(Phase::Live) = phase {
            return; // the player takes the whole area (see ui())
        }
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            if ghost(ui, "← Compartilhar", 28.0).clicked() {
                self.tab = Tab::Share;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                if ui
                    .add(
                        egui::Button::new(icon(I_GEAR, 14.0, mut_()))
                            .fill(s2())
                            .min_size(vec2(28.0, 28.0))
                            .corner_radius(8),
                    )
                    .clicked()
                {
                    self.open_settings();
                }
            });
        });
        // An empty "monitor" in the middle; the form (or the spinner) sits inside it.
        let narrow = ui.available_width() < 620.0;
        let area = ui
            .available_rect_before_wrap()
            .shrink(if narrow { 18.0 } else { 24.0 });
        let w = area.width().min(820.0);
        let h = (w * 9.0 / 16.0).min(area.height() - 56.0).max(320.0);
        let top = area.top() + ((area.height() - 56.0 - h) / 2.0).max(0.0);
        let mon = Rect::from_min_size(pos2(area.center().x - w / 2.0, top), vec2(w, h));
        screen(ui, mon, Stroke::new(1.0, line()));
        let form_w = (w - if narrow { 40.0 } else { 64.0 }).min(560.0);
        let connecting = matches!(phase, Some(Phase::Connecting(_)));
        let est = if connecting { 170.0 } else { 250.0 };
        let inner = Rect::from_min_size(
            pos2(
                mon.center().x - form_w / 2.0,
                mon.top() + ((h - est) / 2.0).max(16.0),
            ),
            vec2(form_w, h - 32.0),
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                if let Some(Phase::Connecting(msg)) = &phase {
                    ui.vertical_centered(|ui| {
                        ui.add(egui::Spinner::new().size(34.0).color(acc()));
                        ui.add_space(6.0);
                        ui.label(dt(msg, 19.0));
                        ui.label(muted(
                            "Leva alguns segundos. A conexão é protegida pela chave do link.",
                            13.0,
                        ));
                        ui.add_space(6.0);
                        if ghost(ui, "Cancelar", 36.0).clicked() {
                            self.stop_watch(ui.ctx());
                        }
                    });
                    return;
                }
                if let Some(Phase::Ended { title, text }) = &phase {
                    egui::Frame::new()
                        .fill(live_bg())
                        .stroke(Stroke::new(1.0, live_line()))
                        .corner_radius(4)
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(sb(title, 14.0).color(live_tx()));
                            ui.label(RichText::new(text).size(13.0).color(tx()));
                        });
                    ui.add_space(4.0);
                }
                ui.label(dt(
                    "Cole o link do seu amigo",
                    if narrow { 20.0 } else { 26.0 },
                ));
                ui.add_space(-6.0);
                ui.label(muted("É o mesmo link que abre no navegador.", 14.0));
                ui.add_space(4.0);
                let ready = !self.watch_link.trim().is_empty();
                let label = if matches!(phase, Some(Phase::Ended { .. })) {
                    "\u{E72C}  Tentar de novo"
                } else {
                    "\u{E768}  Assistir"
                };
                let row = if narrow {
                    egui::Layout::top_down(egui::Align::Min)
                } else {
                    egui::Layout::left_to_right(egui::Align::Center)
                };
                ui.allocate_ui_with_layout(vec2(ui.available_width(), 44.0), row, |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.watch_link)
                            .hint_text("https://…/#s=…&k=…")
                            .font(egui::TextStyle::Monospace)
                            .desired_width(ui.available_width() - if narrow { 24.0 } else { 160.0 })
                            .margin(vec2(12.0, 13.0)),
                    );
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let go = ui
                        .add_enabled_ui(ready, |ui| primary(ui, label))
                        .inner
                        .clicked();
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
                });
                caption(ui, "Seu nome aparece para quem transmite.");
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
                        (I_LOCK, "Vídeo protegido", "só quem tem o link consegue ver"),
                        (
                            "\u{E80A}",
                            "Várias telas juntas",
                            "lado a lado, na mesma janela",
                        ),
                        (I_FULL, "Tela cheia", "F11 ou duplo clique"),
                    ],
                );
            },
        );
    }

    #[allow(dead_code)]
    pub(super) fn watch_stream(&mut self, ctx: &egui::Context, link: String) {
        // Already watching this screen: reconnect if ended, otherwise just bring the stage up.
        if let Some(i) = self.watches.iter().position(|s| s.link == link) {
            if matches!(self.watches[i].watch.phase(), Phase::Ended { .. }) {
                self.reconnect_stream(ctx, i);
            }
            self.set_focus(i);
            return;
        }
        self.watch_link = link;
        let _ = self.start_watch(ctx);
    }

    /// Full-bleed video (single screen) or simultaneous multi-screen view (Grid / Focus),
    /// with per-screen audio/close controls and an auto-hiding transport bar.
    pub(super) fn player(&mut self, ui: &mut egui::Ui) {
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
                            let inner_plan = compute_grid(count, inner_w, grid_area.height(), GAP);
                            let total_h = inner_plan.rows as f32 * inner_plan.cell_h
                                + (inner_plan.rows.saturating_sub(1)) as f32 * GAP
                                + 64.0;
                            let (content, _) =
                                ui.allocate_exact_size(vec2(inner_w, total_h), Sense::hover());
                            for i in 0..count {
                                let cell = grid_cell_rect(content, inner_plan, count, i, GAP);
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
                let main_rect =
                    Rect::from_min_max(full.min, pos2(full.right() - strip_w - 1.0, full.bottom()));
                let strip_rect =
                    Rect::from_min_max(pos2(full.right() - strip_w, full.top()), full.max);
                self.stream_cell(
                    ui,
                    self.focus,
                    main_rect,
                    show_ui,
                    CellMode::FocusMain,
                    &mut actions,
                    &mut dbl_fs,
                );
                ui.painter().rect_filled(strip_rect, 0, bg());
                ui.painter().vline(
                    strip_rect.left() - 0.5,
                    full.y_range(),
                    Stroke::new(1.0, line()),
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
                let strip_rect =
                    Rect::from_min_max(full.min, pos2(full.right(), full.top() + strip_h));
                let main_rect =
                    Rect::from_min_max(pos2(full.left(), full.top() + strip_h + 1.0), full.max);
                ui.painter().rect_filled(strip_rect, 0, bg());
                ui.painter().hline(
                    full.x_range(),
                    strip_rect.bottom() + 0.5,
                    Stroke::new(1.0, line()),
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
            ui.painter().rect_filled(
                bar_rect,
                0,
                Color32::from_rgba_unmultiplied(0x1B, 0x1E, 0x22, 240),
            );
            ui.painter()
                .hline(bar_rect.x_range(), bar_rect.top(), Stroke::new(1.0, line()));
            let mut b = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(bar_rect.shrink2(vec2(16.0, 10.0)))
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            b.spacing_mut().item_spacing.x = 8.0;
            let all_muted = self.cfg.stream_volume == 0.0 || self.watches.iter().all(|s| s.muted);
            let spk = b
                .add(
                    egui::Button::new(icon(
                        if all_muted { "\u{E74F}" } else { "\u{E767}" },
                        16.0,
                        if all_muted { live_tx() } else { tx() },
                    ))
                    .frame(false)
                    .min_size(vec2(26.0, 26.0)),
                )
                .on_hover_text(if count > 1 {
                    if all_muted {
                        "Ativar som de todas as telas"
                    } else {
                        "Silenciar todas as telas"
                    }
                } else if all_muted {
                    "Ativar som"
                } else {
                    "Silenciar"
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
                        s.sound_chosen = true;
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
                    b.add_space(6.0);
                    b.label(dt(self.stream_label(0), 14.0));
                } else {
                    b.add_space(6.0);
                    let info = match self.watch_layout {
                        WatchLayout::Grid => format!("{count} telas ao mesmo tempo"),
                        WatchLayout::Focus => {
                            format!("{} (+{})", self.stream_label(self.focus), count - 1)
                        }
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
                    if narrow {
                        "\u{E8A7}"
                    } else {
                        "\u{E8A7}  Mini janela"
                    },
                    36.0,
                )
                .on_hover_text("Janelinha que fica por cima dos outros programas")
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
                    if toggle(ui, !is_grid, if narrow { ly_icon } else { ly_text }, 36.0)
                        .on_hover_text(if is_grid {
                            "Uma tela grande e as outras ao lado"
                        } else {
                            "Todas as telas lado a lado"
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
                    && ghost(
                        ui,
                        if narrow {
                            "\u{E710}"
                        } else {
                            "\u{E710}  Mais uma tela"
                        },
                        36.0,
                    )
                    .on_hover_text("Assistir mais uma tela ao mesmo tempo")
                    .clicked()
                {
                    self.open_add_watch();
                }
                if toggle(
                    ui,
                    self.show_stats,
                    if narrow {
                        "\u{E9D9}"
                    } else {
                        "\u{E9D9}  Estatísticas"
                    },
                    36.0,
                )
                .on_hover_text("Detalhes da imagem e da conexão")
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
                        s.sound_chosen = true;
                    }
                    self.sync_watch_volumes();
                }
                StreamAction::SetVolume(i, v) => {
                    if let Some(s) = self.watches.get_mut(i) {
                        s.volume = v.clamp(0.0, 1.0);
                        s.sound_chosen = true;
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
        let label = self.stream_label(i);
        let is_muted = s.muted;
        let vol = s.volume;
        let view = s.view.clone();
        let frame_slot = s.watch.frame.clone();
        let any_muted = self.watches.iter().any(|w| w.muted);

        let framed = matches!(mode, CellMode::Grid | CellMode::Strip);
        let rounding = if framed { 6 } else { 0 };
        ui.painter().rect_filled(
            rect,
            rounding,
            if framed { screen_bg() } else { Color32::BLACK },
        );

        // Base click/double-click & context menu sensor FIRST so overlay controls on top take priority.
        let resp = ui.interact(
            rect,
            ui.scope_id()
                .with(("stream-cell", &s.link, s.watch.info().id, mode as u8)),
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
                        let pad =
                            ((inner.height() - if compact { 44.0 } else { 80.0 }) * 0.5).max(4.0);
                        ui.add_space(pad);
                        ui.add(
                            egui::Spinner::new()
                                .size(if compact { 18.0 } else { 28.0 })
                                .color(acc()),
                        );
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(msg)
                                    .size(if compact { 11.5 } else { 13.5 })
                                    .color(tx()),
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
                                sb(title, if compact { 12.0 } else { 14.5 }).color(live_tx()),
                            )
                            .truncate(),
                        );
                        if !compact && rect.width() >= 240.0 {
                            ui.add_space(2.0);
                            ui.add(
                                egui::Label::new(RichText::new(text).size(12.0).color(mut_()))
                                    .wrap(),
                            );
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            let bw = if compact { 116.0 } else { 210.0 };
                            ui.add_space(((ui.available_width() - bw) * 0.5).max(0.0));
                            if ghost(
                                ui,
                                if compact {
                                    "\u{E72C}"
                                } else {
                                    "\u{E72C}  Tentar de novo"
                                },
                                28.0,
                            )
                            .on_hover_text("Reconectar a esta tela")
                            .clicked()
                            {
                                actions.push(StreamAction::Reconnect(i));
                            }
                            if danger(ui, if compact { "\u{E711}" } else { "Fechar" }, 28.0)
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
                        warn(),
                    );
                } else if st.w == 0 {
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        "Esperando a imagem…",
                        FontId::proportional(if mode == CellMode::Strip { 11.5 } else { 14.0 }),
                        mut_(),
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
                                    ui.label(sb(&label, 12.5).color(tx()));
                                });
                        }
                        if is_muted {
                            egui::Frame::new()
                                .fill(live_bg())
                                .stroke(Stroke::new(1.0, live_line()))
                                .corner_radius(3)
                                .inner_margin(Margin::symmetric(7, 3))
                                .show(ui, |ui| {
                                    ui.label(rich("\u{E74F}  Mudo", 11.5, live_tx()));
                                });
                        }
                        if !st.route.is_empty() && (show_ui || self.show_stats) {
                            egui::Frame::new()
                                .fill(Color32::from_black_alpha(150))
                                .corner_radius(3)
                                .inner_margin(Margin::symmetric(8, 3))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "Protegido · {}",
                                            friendly_route(&st.route)
                                        ))
                                        .size(12.5)
                                        .color(tx()),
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
                            if ghost(ui, if is_muted { "\u{E74F}" } else { "\u{E767}" }, 26.0)
                                .on_hover_text(if is_muted {
                                    "Ativar som desta tela"
                                } else {
                                    "Silenciar esta tela"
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
                        .stroke(Stroke::new(1.0, line()))
                        .corner_radius(6)
                        .inner_margin(10)
                        .show(&mut top, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{}×{} · {:.0} fps\n{:.1} Mbps · H.264\nping {} · travadas {}",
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
                        Phase::Live => live(),
                        Phase::Connecting(_) => warn(),
                        Phase::Ended { .. } => dim(),
                    };
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(14, 16, 18, 205))
                        .stroke(Stroke::new(1.0, line()))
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
                                    egui::Label::new(sb(&label, 12.0).color(tx()))
                                        .truncate()
                                        .selectable(false),
                                );
                                if is_muted {
                                    ui.label(icon("\u{E74F}", 11.5, live_tx()));
                                } else if (vol - 1.0).abs() > 0.02 {
                                    ui.label(muted(
                                        format!("{}%", (vol * 100.0).round() as u32),
                                        10.5,
                                    ));
                                }
                            });
                        });
                    // Right hover controls: per-stream volume slider + mute + focus + close.
                    if hovered {
                        h.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let cell_btn = |ui: &mut egui::Ui,
                                            glyph: &str,
                                            fill: Color32,
                                            fg: Color32,
                                            tip: &str| {
                                ui.add(
                                    egui::Button::new(icon(glyph, 12.5, fg))
                                        .fill(fill)
                                        .stroke(Stroke::new(1.0, line()))
                                        .min_size(vec2(26.0, 26.0))
                                        .corner_radius(4),
                                )
                                .on_hover_text(tip)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                            };
                            let dark_btn = Color32::from_rgba_unmultiplied(20, 22, 25, 220);
                            if cell_btn(ui, "\u{E711}", live_bg(), live_tx(), "Fechar esta tela")
                                .clicked()
                            {
                                actions.push(StreamAction::Close(i));
                            }
                            if cell_btn(
                                ui,
                                "\u{E740}",
                                dark_btn,
                                tx(),
                                "Focar esta tela (ou dois cliques)",
                            )
                            .clicked()
                            {
                                actions.push(StreamAction::ToggleFocusLayout(i));
                            }
                            if cell_btn(
                                ui,
                                if is_muted { "\u{E74F}" } else { "\u{E767}" },
                                if is_muted { live_bg() } else { dark_btn },
                                if is_muted { live_tx() } else { tx() },
                                if is_muted {
                                    "Ativar som desta tela"
                                } else {
                                    "Silenciar esta tela"
                                },
                            )
                            .clicked()
                            {
                                actions.push(StreamAction::ToggleMute(i));
                            }
                            if rect.width() >= 330.0 {
                                egui::Frame::new()
                                    .fill(dark_btn)
                                    .stroke(Stroke::new(1.0, line()))
                                    .corner_radius(4)
                                    .inner_margin(Margin::symmetric(6, 3))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().slider_width = 58.0;
                                        ui.spacing_mut().interact_size.y = 16.0;
                                        let mut v = if is_muted { 0.0 } else { vol * 100.0 };
                                        if ui
                                            .add(
                                                egui::Slider::new(&mut v, 0.0..=100.0)
                                                    .show_value(false),
                                            )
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
                        .stroke(Stroke::new(1.0, line()))
                        .corner_radius(4)
                        .inner_margin(Margin::symmetric(7, 4))
                        .show(&mut st_ui, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{}×{} · {:.0} fps · {:.1} Mbps · ping {}",
                                    st.w,
                                    st.h,
                                    st.fps,
                                    st.kbps as f32 / 1000.0,
                                    st.rtt_ms.map(|r| format!("{r} ms")).unwrap_or("?".into()),
                                ))
                                .monospace()
                                .size(11.0)
                                .color(tx()),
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
                    if is_muted { mut_() } else { tx() },
                );
                job.wrap =
                    egui::text::TextWrapping::truncate_at_width((bar.width() - 14.0).max(20.0));
                let g = ui.painter().layout_job(job);
                ui.painter().galley(
                    pos2(bar.left() + 7.0, bar.center().y - g.size().y * 0.5),
                    g,
                    tx(),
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
                                egui::Button::new(icon("\u{E711}", 10.0, live_tx()))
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
                                if is_muted { live_tx() } else { tx() },
                            ))
                            .fill(Color32::from_rgba_unmultiplied(14, 16, 18, 210))
                            .min_size(vec2(22.0, 22.0))
                            .corner_radius(4),
                        )
                        .on_hover_text(if is_muted { "Ativar som" } else { "Silenciar" })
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
                Stroke::new(1.5, acc())
            } else if mode == CellMode::Grid && i == self.focus && show_ui {
                Stroke::new(1.0, acc().gamma_multiply(0.55))
            } else {
                Stroke::new(1.0, line())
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
                        if ui
                            .button(gl("\u{E740}  Focar esta tela").into_owned())
                            .clicked()
                        {
                            actions.push(StreamAction::ToggleFocusLayout(i));
                            ui.close();
                        }
                    }
                    CellMode::FocusMain => {
                        if ui
                            .button(gl("\u{E80A}  Voltar para grade").into_owned())
                            .clicked()
                        {
                            actions.push(StreamAction::SetGrid);
                            ui.close();
                        }
                    }
                    CellMode::Strip => {
                        if ui
                            .button(gl("\u{E740}  Focar esta tela").into_owned())
                            .clicked()
                        {
                            actions.push(StreamAction::Focus(i));
                            ui.close();
                        }
                        if ui
                            .button(gl("\u{E80A}  Voltar para grade").into_owned())
                            .clicked()
                        {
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
                    "\u{E74F}  Silenciar esta tela"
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
                if ui
                    .button(gl("\u{E767}  Ouvir só esta tela").into_owned())
                    .clicked()
                {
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
                && ui
                    .button(gl("\u{E72C}  Tentar de novo").into_owned())
                    .clicked()
            {
                actions.push(StreamAction::Reconnect(i));
                ui.close();
            }
            if ui
                .button(rich("\u{E711}  Fechar esta tela", 13.0, live_tx()))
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
    pub(super) fn add_watch_window(&mut self, ctx: &egui::Context) {
        if !self.adding || self.watches.is_empty() {
            return;
        }
        let mut open = true;
        let mut close_clicked = false;
        let mut submit_link = false;
        dialog(ctx, "Adicionar tela", &mut open, 500.0).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.label(muted(
                "Cole o link de outra transmissão para assistir às duas juntas.",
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
                        ui.add(
                            egui::Label::new(RichText::new(err).size(12.5).color(warn())).wrap(),
                        );
                    });
            }
            let ready = !self.watch_link.trim().is_empty();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.watch_link)
                        .hint_text("https://…/#s=…&k=…")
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
                            egui::Button::new(rich("\u{E768}  Assistir", 13.5, ink()))
                                .fill(acc())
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
        if submit_link {
            self.start_watch(ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{compute_grid, grid_cell_rect};
    use eframe::egui::{Rect, pos2, vec2};

    #[test]
    fn multi_screen_grid_layout() {
        // Single screen fills the whole viewport.
        let p1 = compute_grid(1, 1280.0, 720.0, 8.0);
        assert_eq!((p1.cols, p1.rows, p1.scrollable), (1, 1, false));

        // 2 screens on widescreen: side-by-side (2x1).
        let p2_wide = compute_grid(2, 1280.0, 620.0, 8.0);
        assert_eq!(
            (p2_wide.cols, p2_wide.rows, p2_wide.scrollable),
            (2, 1, false)
        );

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
