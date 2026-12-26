//! "Transmitir" tab: ready view (source, audio, quality, capture/replay) and live control room.

use eframe::egui::{self, Align2, Color32, FontId, Margin, Rect, RichText, Sense, Stroke, vec2};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Duration;

use super::theme::*;
use super::widgets::*;
use super::{App, PostStart};
use crate::capture::Source;
use crate::config::{AudioChoice, SourceChoice};
use crate::pipeline::Preset;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SignalHealth {
    Healthy,
    Degraded { up: usize, total: usize },
    Reconnecting { total: usize },
}

fn signal_health(signal: Option<(usize, usize)>) -> SignalHealth {
    match signal {
        Some((0, n)) if n > 0 => SignalHealth::Reconnecting { total: n },
        Some((c, n)) if n > 0 && c < n => SignalHealth::Degraded { up: c, total: n },
        _ => SignalHealth::Healthy,
    }
}

/// Live-room copy for the preview badge. `signal` is Worker/MQTT broker health, not the SFU.
fn live_route_badge(
    connected: usize,
    relay_viewers: usize,
    signal: Option<(usize, usize)>,
) -> String {
    let base = if connected == 0 {
        "Pronto para receber amigos"
    } else if relay_viewers > 0 {
        "Via servidor · protegido"
    } else {
        "Direto · protegido"
    };
    match signal_health(signal) {
        SignalHealth::Reconnecting { .. } => format!("{base} · reconectando…"),
        SignalHealth::Degraded { .. } => format!("{base} · conexão instável"),
        SignalHealth::Healthy => base.into(),
    }
}

/// "1 amigo", "3 amigos".
fn friends(n: usize) -> String {
    format!("{n} {}", if n == 1 { "amigo" } else { "amigos" })
}

/// Encodes `text` into a square QR module grid `(size, modules)` for crisp egui painting.
fn encode_qr_grid(text: &str) -> Option<(i32, Vec<bool>)> {
    if text.is_empty() {
        return None;
    }
    let qr = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium).ok()?;
    let size = qr.size();
    let mut modules = Vec::with_capacity((size * size) as usize);
    for y in 0..size {
        for x in 0..size {
            modules.push(qr.get_module(x, y));
        }
    }
    Some((size, modules))
}

fn live_entrega_caption(
    connected: usize,
    relay_viewers: usize,
    max: usize,
    fps: f32,
    mbps: f32,
) -> String {
    if relay_viewers > 0 {
        let direct = connected.saturating_sub(relay_viewers);
        format!(
            "{relay_viewers} via servidor, {direct} direto. Ninguém no caminho vê sua tela. {fps:.0} fps · {mbps:.1} Mbps"
        )
    } else {
        format!(
            "Cabem até {}. O vídeo vai protegido e ninguém no caminho vê sua tela. {fps:.0} fps · {mbps:.1} Mbps",
            friends(max)
        )
    }
}

fn live_privacy_head(n: usize, relay_viewers: usize) -> String {
    if relay_viewers > 0 {
        format!(
            "Esta transmissão · {} ({relay_viewers} via servidor)",
            friends(n)
        )
    } else {
        format!("Esta transmissão · {}", friends(n))
    }
}

impl App {
    /// True while the portal screen picker is open for a share (Linux only).
    fn share_pending(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.pending_share.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// What the selected source is called, for the preview caption.
    pub(super) fn source_caption(&self) -> (String, String) {
        match &self.cfg.source {
            #[cfg(target_os = "linux")]
            SourceChoice::Monitor(i) => match self.monitors.get(*i) {
                Some(m @ Source::Monitor { w, h, .. }) if *w > 0 => (
                    m.label().split(" · ").next().unwrap_or_default().into(),
                    format!("{w}×{h}"),
                ),
                _ => (
                    "Monitor".into(),
                    "O sistema pergunta qual tela ao iniciar".into(),
                ),
            },
            #[cfg(target_os = "linux")]
            SourceChoice::Window(_) => (
                "Uma janela".into(),
                "O sistema pergunta qual janela ao iniciar".into(),
            ),
            #[cfg(windows)]
            SourceChoice::Monitor(i) => {
                let sub = match self.monitors.get(*i) {
                    Some(Source::Monitor { w, h, .. }) => {
                        format!("{w}×{h}{}", if *i == 0 { " · principal" } else { "" })
                    }
                    _ => "Não encontrado: escolha outro".into(),
                };
                (format!("Monitor {}", i + 1), sub)
            }
            #[cfg(windows)]
            SourceChoice::Window(t) if t.is_empty() => {
                ("Uma janela".into(), "Escolha a janela na lista".into())
            }
            #[cfg(windows)]
            SourceChoice::Window(t) => ("Uma janela".into(), t.clone()),
            SourceChoice::Webcam(n) if n.is_empty() => {
                ("Webcam".into(), "Nenhuma encontrada".into())
            }
            SourceChoice::Webcam(n) => ("Webcam".into(), n.clone()),
        }
    }

    pub(super) fn webcam_choice(&mut self, ui: &mut egui::Ui) {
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
    pub(super) fn webcam_combo(&mut self, ui: &mut egui::Ui, id: &str) {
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

    /// Monitors, a window, the webcam: one row each, plus the window/camera lists.
    #[cfg(windows)]
    pub(super) fn source_list(&mut self, ui: &mut egui::Ui, id: &str) {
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
        self.sync_audio_for_source();
    }

    /// Linux: monitors (Hyprland connectors), "one window" (system picker) and the webcam.
    #[cfg(target_os = "linux")]
    pub(super) fn source_list(&mut self, ui: &mut egui::Ui, id: &str) {
        ui.spacing_mut().item_spacing.y = 2.0;
        for (i, m) in self.monitors.clone().iter().enumerate() {
            let Source::Monitor { name, w, h, .. } = m else {
                continue;
            };
            let sel = self.cfg.source == SourceChoice::Monitor(i);
            let (title, mut sub) = if *w == 0 {
                (
                    "Monitor (escolher ao iniciar)".to_string(),
                    "O sistema pergunta qual tela ao iniciar".to_string(),
                )
            } else {
                (name.clone(), format!("{w}×{h}"))
            };
            if crate::capture::has_saved_selection(&self.cfg, m) {
                sub.push_str(" · escolha salva");
            }
            let thumb = match self.thumbs.get(i).and_then(|t| t.as_ref()) {
                Some(t) => Thumb::Tex(t),
                None => Thumb::Placeholder(I_MONITOR),
            };
            if source_row(ui, sel, &title, &sub, thumb).clicked() {
                self.cfg.source = SourceChoice::Monitor(i);
            }
        }
        let is_win = matches!(self.cfg.source, SourceChoice::Window(_));
        let win = crate::capture::portal_window_source();
        let sub = if crate::capture::has_saved_selection(&self.cfg, &win) {
            "Só o jogo ou um app · escolha salva"
        } else {
            "Só o jogo ou um app · escolha ao iniciar"
        };
        if source_row(ui, is_win, "Uma janela", sub, Thumb::Placeholder(I_WINDOW)).clicked() {
            self.cfg.source = SourceChoice::Window("portal".into());
        }
        self.webcam_choice(ui);
        self.webcam_combo(ui, id);
        let saved =
            !self.cfg.screencast_tokens.is_empty() || self.cfg.screencast_window_token.is_some();
        if saved {
            ui.add_space(6.0);
            if ghost(ui, "Esquecer escolhas salvas", 28.0)
                .on_hover_text("O sistema volta a perguntar qual tela na próxima vez")
                .clicked()
            {
                crate::capture::forget_selections(&mut self.cfg);
                self.cfg.save();
            }
        }
        self.sync_audio_for_source();
    }

    /// Audio: whole system / specific apps / none, what that means, and the app list.
    pub(super) fn audio_picker(&mut self, ui: &mut egui::Ui) {
        let mut sel = match self.cfg.audio {
            AudioChoice::App(_) | AudioChoice::Apps(_) => 1,
            AudioChoice::Off => 2,
            _ => 0,
        };
        let before = sel;
        segmented(ui, &["Sistema", "Só alguns apps", "Sem áudio"], &mut sel);
        if sel != before {
            self.audio_from_source = None;
            self.audio_hint = super::AudioHint::None;
            self.cfg.audio = match sel {
                0 => AudioChoice::Auto,
                1 => AudioChoice::Apps(
                    self.apps
                        .first()
                        .map(|a| a.id.clone())
                        .into_iter()
                        .collect(),
                ),
                _ => AudioChoice::Off,
            };
        }
        let hint = match sel {
            0 if self.discord => "Todo o som do PC, menos o Discord. A conversa de vocês não vaza.",
            0 => "Tudo o que você ouve no PC.",
            1 => "Só o som dos apps que você escolher, como o jogo e a música.",
            _ => "Só vídeo, sem som.",
        };
        ui.label(muted(hint, 12.5));
        self.audio_source_banner(ui);
        if let AudioChoice::App(a) = &self.cfg.audio {
            self.cfg.audio = AudioChoice::Apps(vec![a.clone()]);
        }
        let apps = self.apps.clone();
        let mut manual = false;
        if let AudioChoice::Apps(list) = &mut self.cfg.audio {
            let shown = match list.len() {
                0 => "Escolha os apps".to_string(),
                _ => list
                    .iter()
                    .map(|id| {
                        apps.iter()
                            .find(|a| crate::media::apps::ids_equal(&a.id, id))
                            .map(|a| a.display().to_string())
                            .unwrap_or_else(|| id.clone())
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            };
            egui::ComboBox::from_id_salt(ui.make_persistent_id("apps"))
                .width(ui.available_width())
                .truncate()
                .selected_text(shown)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show_ui(ui, |ui| {
                    if apps.is_empty() {
                        ui.label(muted("Nenhum app ou jogo aberto com janela ou som.", 12.5));
                    }
                    for a in &apps {
                        let mut on = list
                            .iter()
                            .any(|id| crate::media::apps::ids_equal(id, &a.id));
                        if ui
                            .checkbox(&mut on, a.display())
                            .on_hover_text(&a.id)
                            .changed()
                        {
                            list.retain(|x| !crate::media::apps::ids_equal(x, &a.id));
                            if on {
                                list.push(a.id.clone());
                            }
                            manual = true;
                        }
                    }
                });
        }
        if manual {
            self.audio_from_source = None;
            self.audio_hint = super::AudioHint::None;
        }
    }

    fn audio_source_banner(&mut self, ui: &mut egui::Ui) {
        match self.audio_hint.clone() {
            super::AudioHint::Applied { label } => {
                ui.label(muted(
                    format!("Som combinado com a janela: só {label}."),
                    12.0,
                ));
            }
            super::AudioHint::Offer { id, label } => {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(muted(format!("Capturar o áudio de {label}?"), 12.5))
                            .wrap(),
                    );
                    if ghost(ui, "Usar este som", 28.0).clicked() {
                        self.cfg.audio = AudioChoice::Apps(vec![id.clone()]);
                        self.audio_from_source = Some(id);
                        self.audio_hint = super::AudioHint::Applied { label };
                        self.cfg.save();
                    }
                });
            }
            super::AudioHint::Unavailable if matches!(self.cfg.source, SourceChoice::Window(_)) => {
                ui.label(muted(
                    "Este app não está tocando som agora. Deixe em Sistema ou escolha outro app.",
                    12.0,
                ));
            }
            _ => {}
        }
    }

    /// Preset (resolution + bitrate) or custom bitrate, upload speed + Medir, and friend capacity.
    pub(super) fn quality(&mut self, ui: &mut egui::Ui) {
        let labels: Vec<&str> = Preset::ALL.iter().map(|(n, _)| *n).collect();
        let prev_preset = self.cfg.preset;
        segmented(ui, &labels, &mut self.cfg.preset);
        if self.cfg.preset != prev_preset {
            self.cfg.save();
        }
        let preset_kbps = Preset::ALL[self.cfg.preset].1.kbps;
        ui.horizontal(|ui| {
            let mut custom = self.cfg.custom_kbps > 0;
            if ui
                .checkbox(&mut custom, "Ajustar na mão")
                .on_hover_text(
                    "Quanto maior o número, melhor a imagem e mais internet ela usa. A resolução e os fps não mudam.",
                )
                .changed()
            {
                self.cfg.custom_kbps = if custom { preset_kbps } else { 0 };
                self.cfg.save();
            }
            if custom {
                let r = ui.add(
                    egui::DragValue::new(&mut self.cfg.custom_kbps)
                        .range(500..=50_000)
                        .speed(50.0)
                        .suffix(" kbps"),
                );
                if r.drag_stopped() || r.lost_focus() {
                    self.cfg.save();
                }
            } else {
                ui.label(muted(
                    format!("{:.1} Mbps (automático)", preset_kbps as f32 / 1000.0),
                    12.5,
                ));
            }
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("Sua internet (upload)").size(13.0));
            let r = ui.add(
                egui::DragValue::new(&mut self.cfg.upload_mbps)
                    .range(0.0..=2000.0)
                    .speed(1.0)
                    .suffix(" Mbps"),
            );
            if r.drag_stopped() || r.lost_focus() {
                self.cfg.save();
            }
            if self.measuring.is_some() {
                ui.spinner();
                ui.label(muted("medindo…", 13.0));
            } else if ghost(ui, "Medir", 30.0)
                .on_hover_text(
                    "Testa a velocidade de envio da sua internet, para o app dividir bem entre os amigos.",
                )
                .clicked()
            {
                let (tx, rx) = channel();
                self.measuring = Some(rx);
                let ctx = ui.ctx().clone();
                std::thread::spawn(move || {
                    let _ =
                        tx.send(crate::netcheck::measure_upload_mbps().map_err(|e| e.to_string()));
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
                    format!("Sua internet aguenta {fits} de {max} amigos nesta qualidade"),
                    12.5,
                ));
            });
        } else {
            ui.label(muted(
                "Clique em Medir para saber quantos amigos sua internet aguenta.",
                12.5,
            ));
        }
    }

    /// Capture & Instant Replay options (separated from video bitrate/quality).
    pub(super) fn capture_and_replay(&mut self, ui: &mut egui::Ui) {
        if ui
            .checkbox(&mut self.cfg.cursor, "Mostrar o mouse")
            .on_hover_text("Desligue para esconder a seta do mouse na transmissão")
            .changed()
        {
            self.cfg.save();
            if let Some(s) = self.sessions.get(self.cur) {
                s.set_cursor(self.cfg.cursor);
            }
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new("Replay").size(13.0));
            let mut rsel = match self.cfg.replay_secs {
                0 => 0,
                1..=45 => 1,
                46..=90 => 2,
                _ => 3,
            };
            let prev_r = rsel;
            segmented(ui, &["Desligado", "30 s", "60 s", "120 s"], &mut rsel);
            if rsel != prev_r {
                self.cfg.replay_secs = [0, 30, 60, 120][rsel];
                self.cfg.save();
            }
        })
        .response
        .on_hover_text({
            let buffered = self
                .sessions
                .get(self.cur)
                .map(|s| s.replay.as_ref().map(|r| r.buffered_secs()).unwrap_or(0.0))
                .unwrap_or(0.0);
            if buffered > 0.0 {
                format!(
                    "Guarda os últimos segundos da transmissão. Já dá para salvar {buffered:.0} s com Ctrl+Shift+R."
                )
            } else {
                "Guarda os últimos segundos da transmissão, sem pesar no jogo. Salve o vídeo com Ctrl+Shift+R."
                    .into()
            }
        });
    }

    /// Public (anyone with the link) or private (we accept each one), and who is knocking.
    fn access(&mut self, ui: &mut egui::Ui) {
        let Some(s) = self.sessions.get(self.cur) else {
            return;
        };
        let private = s.hub.private.load(std::sync::atomic::Ordering::Relaxed);
        let mut sel = private as usize;
        segmented(
            ui,
            &["Qualquer um com o link", "Só quem eu aceitar"],
            &mut sel,
        );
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
            ui.label(muted(
                "Quem abrir o link aparece aqui para você aceitar ou recusar.",
                12.5,
            ));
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
                            egui::Button::new(rich("Aceitar", 13.0, ink()))
                                .fill(acc())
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
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }

    fn audio_summary(&self) -> String {
        match &self.cfg.audio {
            AudioChoice::Off => "Sem áudio".into(),
            AudioChoice::App(a) => format!("Só {a}"),
            AudioChoice::Apps(list) if list.len() == 1 => format!("Só {}", list[0]),
            AudioChoice::Apps(list) => format!("{} apps", list.len()),
            AudioChoice::System => "Sistema".into(),
            AudioChoice::Auto if self.discord => "Sistema, sem Discord".into(),
            AudioChoice::Auto => "Sistema".into(),
        }
    }

    fn quality_summary(&self) -> String {
        let name = Preset::ALL
            .get(self.cfg.preset)
            .map(|(n, _)| *n)
            .unwrap_or("1080p · 60");
        format!("{name} · auto")
    }

    fn access_summary(&self) -> &'static str {
        if self.cfg.private_stream {
            "Só quem eu aceitar"
        } else {
            "Qualquer um com o link"
        }
    }

    fn begin_share_ui(&mut self, ctx: &egui::Context) {
        self.start();
        if self
            .defer_post(PostStart::CopyLink {
                toast: Some("Link copiado! Agora é só mandar para os amigos.".into()),
            })
            .is_none()
        {
            return;
        }
        self.copy_live_link(
            ctx,
            Some("Link copiado! Agora é só mandar para os amigos.".into()),
        );
    }

    fn foco_topbar(&mut self, ui: &mut egui::Ui, live: bool) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if live {
                let (dot, _) = ui.allocate_exact_size(vec2(8.0, 16.0), Sense::hover());
                ui.painter()
                    .circle_filled(dot.center(), 3.5, super::theme::live());
                ui.label(
                    RichText::new("AO VIVO")
                        .size(12.0)
                        .strong()
                        .color(live_tx()),
                );
                if let Some(s) = self.sessions.get(self.cur) {
                    ui.label(dt(hms(s.started.elapsed()), 12.0));
                }
            } else {
                chip(
                    ui,
                    &format!("{I_LOCK}  Protegido"),
                    ok(),
                    Color32::from_rgba_unmultiplied(79, 214, 156, 28),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui
                    .add(
                        egui::Button::new(icon(I_GEAR, 14.0, mut_()))
                            .fill(s2())
                            .stroke(Stroke::new(1.0, line()))
                            .min_size(vec2(28.0, 28.0))
                            .corner_radius(8),
                    )
                    .on_hover_text("Configurações")
                    .clicked()
                {
                    self.open_settings();
                }
                if !live
                    && ui
                        .add(
                            egui::Button::new(
                                RichText::new(format!("{I_EYE}  Assistir um link"))
                                    .size(11.5)
                                    .color(mut_()),
                            )
                            .frame(false),
                        )
                        .clicked()
                {
                    self.tab = super::Tab::Watch;
                }
                if live {
                    let r = ui
                        .add(
                            egui::Button::new(
                                RichText::new(format!("{I_LOCK}  Protegido"))
                                    .size(11.0)
                                    .color(ok())
                                    .strong(),
                            )
                            .fill(Color32::from_rgba_unmultiplied(79, 214, 156, 28))
                            .stroke(Stroke::NONE)
                            .corner_radius(24)
                            .min_size(vec2(0.0, 22.0)),
                        )
                        .on_hover_text("Quem vê o quê");
                    if r.clicked() {
                        self.overlay = super::Overlay::Privacy;
                    }
                }
            });
        });
    }

    pub(super) fn source_sheet(&mut self, ctx: &egui::Context) {
        let screen = ctx.content_rect();
        let mut close = false;
        let mut start = false;
        egui::Area::new(egui::Id::unique("foco-source"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                ui.set_min_size(screen.size());
                ui.painter()
                    .rect_filled(screen, 0, Color32::from_black_alpha(140));
                if ui
                    .interact(screen, ui.scope_id().with("src-dim"), Sense::click())
                    .clicked()
                {
                    close = true;
                }
                let sheet = egui::Rect::from_min_max(
                    egui::pos2(screen.left() + 8.0, screen.top() + 56.0),
                    egui::pos2(screen.right() - 8.0, screen.bottom() - 8.0),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(sheet)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        egui::Frame::new()
                            .fill(s1())
                            .stroke(Stroke::new(1.0, line_hi()))
                            .corner_radius(18)
                            .inner_margin(Margin::symmetric(14, 12))
                            .show(ui, |ui| {
                                ui.set_min_height(sheet.height() - 8.0);
                                ui.vertical_centered(|ui| {
                                    let (r, _) =
                                        ui.allocate_exact_size(vec2(36.0, 4.0), Sense::hover());
                                    ui.painter().rect_filled(r, 4, s3());
                                });
                                ui.add_space(8.0);
                                ui.label(dt("O que você quer mostrar?", 15.0));
                                ui.add_space(6.0);
                                let mut tab = match &self.cfg.source {
                                    SourceChoice::Window(_) => 1,
                                    SourceChoice::Webcam(_) => 2,
                                    _ => 0,
                                };
                                segmented(ui, &["Telas", "Janelas", "Câmera"], &mut tab);
                                match tab {
                                    1 if !matches!(self.cfg.source, SourceChoice::Window(_)) => {
                                        self.cfg.source = SourceChoice::Window(
                                            self.windows
                                                .first()
                                                .map(|w| w.label())
                                                .unwrap_or_default(),
                                        );
                                    }
                                    2 if !matches!(self.cfg.source, SourceChoice::Webcam(_)) => {
                                        self.cfg.source = SourceChoice::Webcam(
                                            self.webcams
                                                .first()
                                                .map(|w| w.label())
                                                .unwrap_or_default(),
                                        );
                                    }
                                    0 if !matches!(self.cfg.source, SourceChoice::Monitor(_)) => {
                                        self.cfg.source = SourceChoice::Monitor(0);
                                    }
                                    _ => {}
                                }
                                ui.add_space(8.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("foco-src")
                                    .max_height(sheet.height() - 220.0)
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        self.source_list(ui, "sheet");
                                    });
                                ui.add_space(8.0);
                                egui::Frame::new()
                                    .fill(s2())
                                    .stroke(Stroke::new(1.0, line()))
                                    .corner_radius(10)
                                    .inner_margin(Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        self.audio_picker(ui);
                                        ui.separator();
                                        if ui
                                            .checkbox(&mut self.cfg.cursor, "Mostrar o mouse")
                                            .changed()
                                        {
                                            self.cfg.save();
                                        }
                                    });
                                ui.add_space(10.0);
                                let (title, _) = self.source_caption();
                                ui.horizontal(|ui| {
                                    if ghost(ui, "Cancelar", 40.0).clicked() {
                                        close = true;
                                    }
                                    let label = if self.starting.pending() {
                                        "Iniciando…".into()
                                    } else if self.share_pending() {
                                        "Escolha a tela na janela do sistema…".into()
                                    } else {
                                        format!("{I_BROADCAST}  Compartilhar {title}")
                                    };
                                    if primary(ui, &label).clicked() {
                                        start = true;
                                    }
                                });
                            });
                    },
                );
            });
        if close {
            self.overlay = super::Overlay::None;
            self.adding_share = false;
            self.cancel_start();
        } else if start {
            self.begin_share_ui(ctx);
        }
    }

    pub(super) fn privacy_popover(&mut self, ctx: &egui::Context) {
        let screen = ctx.content_rect();
        let mut close = false;
        let mut new_link = false;
        egui::Area::new(egui::Id::unique("foco-privacy"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                ui.set_min_size(screen.size());
                ui.painter()
                    .rect_filled(screen, 0, Color32::from_black_alpha(110));
                if ui
                    .interact(screen, ui.scope_id().with("priv-dim"), Sense::click())
                    .clicked()
                {
                    close = true;
                }
                let w = (screen.width() * 0.84).clamp(280.0, 380.0);
                let panel = egui::Rect::from_min_size(
                    egui::pos2(screen.right() - w - 12.0, screen.top() + 34.0),
                    vec2(w, 320.0),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(panel)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        egui::Frame::new()
                            .fill(s1())
                            .stroke(Stroke::new(1.0, line_hi()))
                            .corner_radius(16)
                            .inner_margin(Margin::symmetric(16, 16))
                            .show(ui, |ui| {
                                ui.set_width(w - 8.0);
                                ui.horizontal(|ui| {
                                    ui.label(icon(I_LOCK, 16.0, ok()));
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 0.0;
                                        ui.label(dt("Quem vê o quê", 13.0));
                                        let n = self
                                            .sessions
                                            .get(self.cur)
                                            .map(|s| s.hub.peers().len())
                                            .unwrap_or(0);
                                        let relay_n = self
                                            .sessions
                                            .get(self.cur)
                                            .map(|s| {
                                                s.hub
                                                    .peers()
                                                    .iter()
                                                    .filter(|p| p.connected && p.delivery == "relay")
                                                    .count()
                                            })
                                            .unwrap_or(0);
                                        ui.label(muted(live_privacy_head(n, relay_n), 10.5));
                                    });
                                });
                                ui.add_space(10.0);
                                for (title, body) in [
                                    (
                                        "O link é a chave",
                                        "Só quem tem o link consegue abrir. A parte secreta dele nunca é enviada para servidor nenhum.",
                                    ),
                                    (
                                        "Ninguém no caminho vê sua tela",
                                        "Pela internet, o vídeo sai do seu PC já criptografado e passa por um servidor nosso, que só repassa: não consegue ver a imagem nem ouvir o som. Se ele estiver fora do ar ou na rede local, vai direto para o seu amigo, também criptografado.",
                                    ),
                                    (
                                        "O que os servidores sabem",
                                        "O endereço de internet (IP), o horário e a quantidade de dados. Nunca o conteúdo.",
                                    ),
                                ] {
                                    ui.label(sb(title, 11.5));
                                    ui.label(muted(body, 10.5));
                                    ui.add_space(6.0);
                                }
                                ui.separator();
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::Label::new(muted(
                                            "Quem tem o link consegue assistir. Cuide dele como uma senha.",
                                            10.5,
                                        ))
                                        .wrap(),
                                    );
                                    if ghost(ui, "Novo link", 28.0)
                                        .on_hover_text(
                                            "Cria um link novo. Quem está com o antigo perde o acesso.",
                                        )
                                        .clicked()
                                    {
                                        new_link = true;
                                    }
                                });
                            });
                    },
                );
            });
        if close {
            self.overlay = super::Overlay::None;
        }
        if new_link {
            self.overlay = super::Overlay::None;
            self.restart_current();
        }
    }

    pub(super) fn ready(&mut self, ui: &mut egui::Ui) {
        let pending = self.share_pending();
        egui::Frame::new()
            .inner_margin(Margin::symmetric(18, 14))
            .show(ui, |ui| {
                ui.set_min_height(ui.available_height());
                self.foco_topbar(ui, false);
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                    ui.add_space((ui.available_height() * 0.12).min(48.0));
                    let starting = self.starting.pending();
                    let btn = share_button(ui, starting)
                        .on_hover_text("Ctrl + Shift + L inicia, copia o link e para");
                    if btn.clicked() {
                        self.begin_share_ui(ui.ctx());
                    }
                    ui.add_space(12.0);
                    let (title, sub) = self.source_caption();
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.label(icon(I_MONITOR, 13.0, acc_hi()));
                        ui.label(sb(&title, 12.0));
                        ui.label(muted(&sub, 11.0));
                        let trocar_id = ui.next_auto_id();
                        let trocar_h = ui.ctx().animate_bool_with_time(
                            trocar_id.with("hov"),
                            ui.ctx()
                                .read_response(trocar_id)
                                .is_some_and(|r| r.hovered()),
                            0.12,
                        );
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Trocar").size(10.5).color(mix(
                                    acc_hi(),
                                    ink(),
                                    0.2 * trocar_h,
                                )))
                                .fill(Color32::from_rgba_unmultiplied(
                                    245,
                                    178,
                                    61,
                                    28 + (40.0 * trocar_h) as u8,
                                ))
                                .stroke(Stroke::NONE)
                                .corner_radius(24)
                                .min_size(vec2(0.0, 22.0)),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            let ctx = ui.ctx().clone();
                            self.refresh_sources(&ctx);
                            self.overlay = super::Overlay::Source;
                        }
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        keys_hint(ui, &["Ctrl", "Shift", "L"]);
                        ui.label(muted(
                            if starting {
                                "cancela"
                            } else if pending {
                                "escolha a tela na janela do sistema…"
                            } else {
                                "inicia e copia o link"
                            },
                            10.5,
                        ));
                    });
                    if starting {
                        ui.add_space(6.0);
                        if ghost(ui, "Cancelar", 32.0).clicked() {
                            self.cancel_start();
                        }
                    }
                });
                ui.add_space(16.0);
                let audio = self.audio_summary();
                let quality = self.quality_summary();
                let access = self.access_summary().to_string();
                for (glyph, label, value, settings) in [
                    ("\u{E767}", "Som", audio.as_str(), false),
                    (I_BOLT, "Qualidade", quality.as_str(), true),
                    ("\u{E716}", "Quem entra", access.as_str(), true),
                ] {
                    let card_id = ui.next_auto_id();
                    let card_h = ui.ctx().animate_bool_with_time(
                        card_id.with("hov"),
                        ui.ctx().read_response(card_id).is_some_and(|r| r.hovered()),
                        0.12,
                    );
                    let r = egui::Frame::new()
                        .fill(mix(s1(), s2(), card_h))
                        .stroke(Stroke::new(1.0, mix(line(), line_hi(), card_h)))
                        .corner_radius(12)
                        .inner_margin(Margin::symmetric(12, 9))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(icon(glyph, 15.0, mix(mut_(), acc(), 0.55 * card_h)));
                                ui.label(muted(label, 12.0));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(icon("\u{E70D}", 12.0, dim()));
                                        ui.label(sb(value, 12.0));
                                    },
                                );
                            });
                        })
                        .response
                        .interact(Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if r.clicked() {
                        if settings {
                            self.open_settings();
                            self.settings_tab = if label == "Quem entra" {
                                super::SettingsTab::Privacy
                            } else {
                                super::SettingsTab::Stream
                            };
                        } else {
                            let ctx = ui.ctx().clone();
                            self.refresh_sources(&ctx);
                            self.overlay = super::Overlay::Source;
                        }
                    }
                    ui.add_space(6.0);
                }
            });
    }

    pub(super) fn live(&mut self, ui: &mut egui::Ui) {
        if self.sessions.is_empty() {
            return;
        }
        if self.cur >= self.sessions.len() {
            self.cur = self.sessions.len() - 1;
        }
        let mut do_stop = false;
        let mut do_restart = false;
        let mut add_screen = false;
        let Some(s) = self.sessions.get(self.cur) else {
            return;
        };
        let link = s.internet_link.clone();
        let lan = s.lan_links.first().cloned();
        let peers = s.hub.peers();
        let snap = s.last.lock().unwrap().clone();
        let max = *s.hub.max_peers.lock().unwrap();
        let relay = s.relay_status();
        let connected = peers.iter().filter(|p| p.connected).count();
        let size = s.out_size;
        let preview = s.preview.clone();
        let on = s.preview_on();

        egui::Frame::new()
            .inner_margin(Margin::symmetric(16, 12))
            .show(ui, |ui| {
                // Fill the window so the stop bar pins to the bottom when the
                // live room is shorter than the viewport. Do not place widgets
                // with `Layout::bottom_up` after that: remaining height can be
                // smaller than the bar, so keys_hint / "Parar transmissão"
                // paint on top of the empty-peers line and the action row.
                ui.set_min_height(ui.available_height());
                egui::Panel::bottom("live_stop")
                    .show_separator_line(false)
                    .frame(egui::Frame::new().inner_margin(Margin::symmetric(0, 8)))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.spacing_mut().item_spacing.y = 6.0;
                            if self.starting.pending() {
                                ui.label(muted("Iniciando…", 12.5));
                                if ghost(ui, "Cancelar", 32.0).clicked() {
                                    self.cancel_start();
                                }
                            } else if ghost(ui, "Adicionar tela", 32.0).clicked() {
                                add_screen = true;
                            }
                            if ghost(ui, "Novo link", 32.0)
                                .on_hover_text("Cria um link novo. Quem está com o antigo perde o acesso.")
                                .clicked()
                            {
                                do_restart = true;
                            }
                            let t = if on {
                                "Ocultar prévia"
                            } else {
                                "Mostrar prévia"
                            };
                            if ghost(ui, t, 32.0).clicked()
                                && let Some(s) = self.sessions.get(self.cur)
                            {
                                let c = ui.ctx().clone();
                                s.set_preview_repaint(!on, Arc::new(move || c.request_repaint()));
                            }
                        });
                        ui.add_space(8.0);
                        ui.vertical_centered(|ui| {
                            keys_hint(ui, &["Ctrl", "Shift", "L"]);
                            ui.add_space(6.0);
                            if danger(ui, "Parar transmissão", 44.0)
                                .on_hover_text("Ctrl + Shift + L")
                                .clicked()
                            {
                                do_stop = true;
                            }
                        });
                    });
                egui::ScrollArea::vertical()
                    .id_salt("live_body")
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        self.foco_topbar(ui, true);
                        if self.sessions.len() > 1 {
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let mut pick = None;
                                for (i, sess) in self.sessions.iter().enumerate() {
                                    let n = sess.hub.peers().iter().filter(|p| p.connected).count();
                                    let label = format!("Tela {} · {n}", i + 1);
                                    if toggle(ui, i == self.cur, &label, 26.0).clicked() {
                                        pick = Some(i);
                                    }
                                }
                                if let Some(i) = pick {
                                    self.show_share(i);
                                }
                            });
                        }
                        ui.add_space(8.0);
                        let r = Rect::from_min_size(
                            ui.cursor().min,
                            vec2(
                                ui.available_width(),
                                (ui.available_width() * 9.0 / 16.0).clamp(120.0, 200.0),
                            ),
                        );
                        let _ = ui.allocate_rect(r, Sense::hover());
                        screen(ui, r, Stroke::new(1.0, line_hi()));
                        if on {
                            self.self_view.paint(
                                ui,
                                crate::video::fit(r.shrink(3.0), size.0, size.1),
                                preview,
                            );
                        } else {
                            ui.painter().text(
                                r.center(),
                                Align2::CENTER_CENTER,
                                "Prévia desligada",
                                FontId::proportional(13.0),
                                dim(),
                            );
                        }
                        screen_tag(
                            ui,
                            r,
                            "PRÉVIA",
                            Color32::from_rgba_unmultiplied(10, 10, 12, 210),
                        );
                        let relay_n = peers
                            .iter()
                            .filter(|p| p.connected && p.delivery == "relay")
                            .count();
                        let health = signal_health(relay);
                        let badge_color = match health {
                            SignalHealth::Healthy => ok(),
                            SignalHealth::Degraded { .. } => warn(),
                            SignalHealth::Reconnecting { .. } => live_tx(),
                        };
                        let p2p = live_route_badge(connected, relay_n, relay);
                        ui.painter().text(
                            r.left_bottom() + vec2(12.0, -18.0),
                            Align2::LEFT_BOTTOM,
                            p2p,
                            FontId::proportional(11.0),
                            badge_color,
                        );
                        ui.add_space(10.0);
                        match health {
                            SignalHealth::Reconnecting { .. } => {
                                egui::Frame::new()
                                    .fill(live_bg())
                                    .stroke(Stroke::new(1.0, live_line()))
                                    .corner_radius(10)
                                    .inner_margin(Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new("Reconectando…")
                                                .size(11.5)
                                                .strong()
                                                .color(live_tx()),
                                        );
                                        ui.label(muted(
                                            "Quem já está assistindo continua. Novos amigos só entram quando a conexão voltar.",
                                            10.5,
                                        ));
                                    });
                                ui.add_space(8.0);
                            }
                            SignalHealth::Degraded { .. } => {
                                egui::Frame::new()
                                    .fill(s2())
                                    .stroke(Stroke::new(1.0, warn()))
                                    .corner_radius(10)
                                    .inner_margin(Margin::symmetric(12, 7))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(
                                                "Conexão instável, mas seus amigos ainda conseguem entrar.",
                                            )
                                            .size(11.0)
                                            .color(warn()),
                                        );
                                    });
                                ui.add_space(8.0);
                            }
                            SignalHealth::Healthy => {}
                        }
                        if let Some(link) = &link {
                            let copied = self.was_copied(link);
                            egui::Frame::new()
                                .fill(s2())
                                .stroke(Stroke::new(1.0, line()))
                                .corner_radius(12)
                                .inner_margin(Margin::symmetric(12, 8))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(redact(link))
                                                    .monospace()
                                                    .size(11.5)
                                                    .color(mut_()),
                                            )
                                            .truncate(),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                let t = if copied { "Copiado" } else { "Copiar" };
                                                if ghost(ui, t, 28.0).clicked() {
                                                    self.copy(ui, link);
                                                }
                                                if toggle(ui, self.qr_open, "QR", 28.0)
                                                    .on_hover_text("Mostrar um QR code para abrir no celular")
                                                    .clicked()
                                                {
                                                    self.qr_open = !self.qr_open;
                                                }
                                            },
                                        );
                                    });
                                    if let Some(lan) = &lan {
                                        ui.horizontal(|ui| {
                                            ui.label(muted("Rede local", 11.0));
                                            if ui.link(RichText::new("copiar").size(11.0)).clicked()
                                            {
                                                self.copy(ui, lan);
                                            }
                                        });
                                    }
                                });
                        }
                        if self.qr_open
                            && let Some(link) = &link
                        {
                            let needs_encode = self
                                .qr_cache
                                .as_ref()
                                .is_none_or(|(cached, _, _)| cached != link);
                            if needs_encode {
                                self.qr_cache =
                                    encode_qr_grid(link).map(|(sz, mods)| (link.clone(), sz, mods));
                            }
                            if let Some((_, sz, mods)) = &self.qr_cache {
                                ui.add_space(8.0);
                                ui.vertical_centered(|ui| {
                                    let quiet = 4i32;
                                    let total = *sz + quiet * 2;
                                    let px = 156.0f32;
                                    let cell = px / total as f32;
                                    let (rect, _) =
                                        ui.allocate_exact_size(vec2(px, px), Sense::hover());
                                    ui.painter().rect_filled(rect, 8, Color32::WHITE);
                                    for y in 0..*sz {
                                        for x in 0..*sz {
                                            if mods[(y * *sz + x) as usize] {
                                                let m = Rect::from_min_size(
                                                    rect.min
                                                        + vec2(
                                                            (x + quiet) as f32 * cell,
                                                            (y + quiet) as f32 * cell,
                                                        ),
                                                    vec2(cell.ceil(), cell.ceil()),
                                                );
                                                ui.painter().rect_filled(m, 0, Color32::BLACK);
                                            }
                                        }
                                    }
                                    ui.add_space(4.0);
                                    ui.label(muted(
                                        "Aponte a câmera do celular para abrir a transmissão",
                                        10.5,
                                    ));
                                });
                            }
                        }
                        ui.add_space(8.0);
                        egui::Frame::new()
                            .fill(s1())
                            .stroke(Stroke::new(1.0, line()))
                            .corner_radius(12)
                            .inner_margin(Margin::symmetric(12, 9))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(sb("Vagas", 11.5));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(muted(
                                    format!("{connected} de {max}"),
                                    11.0,
                                ));
                                        },
                                    );
                                });
                                ui.add_space(6.0);
                                let (bar, _) = ui.allocate_exact_size(
                                    vec2(ui.available_width(), 6.0),
                                    Sense::hover(),
                                );
                                let n = max.max(1);
                                let w =
                                    (bar.width() - (n.saturating_sub(1) as f32) * 4.0) / n as f32;
                                for i in 0..n {
                                    let s = Rect::from_min_size(
                                        bar.min + vec2(i as f32 * (w + 4.0), 0.0),
                                        vec2(w, 6.0),
                                    );
                                    ui.painter().rect_filled(
                                        s,
                                        6,
                                        if i < connected { ok() } else { s3() },
                                    );
                                }
                                ui.add_space(4.0);
                                ui.label(muted(
                                    live_entrega_caption(
                                        connected,
                                        relay_n,
                                        max,
                                        snap.fps_encoded as f32,
                                        snap.target_kbps as f32 / 1000.0,
                                    ),
                                    10.0,
                                ));
                            });
                        ui.add_space(6.0);
                        self.access(ui);
                        ui.add_space(4.0);
                        if peers.is_empty() {
                            ui.label(muted("Ninguém ainda. Mande o link para os amigos.", 12.5));
                        } else {
                            ui.horizontal(|ui| {
                                ui.label(sb(format!("Assistindo ({connected})"), 11.5));
                                if relay_n > 0 {
                                    ui.label(muted(
                                        format!(
                                            "· {} direto · {relay_n} via servidor",
                                            connected.saturating_sub(relay_n)
                                        ),
                                        10.5,
                                    ));
                                }
                            });
                            ui.add_space(2.0);
                        }
                        let mut kick: Option<(u64, String, bool)> = None;
                        for p in &peers {
                            let is_relay = p.delivery == "relay";
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                avatar(ui, &p.name, 22.0);
                                ui.label(sb(&p.name, 11.5));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        if ghost(ui, "Remover", 22.0)
                                            .on_hover_text(format!(
                                                "Remover {} desta transmissão",
                                                p.name
                                            ))
                                            .clicked()
                                        {
                                            kick = Some((p.id, p.name.clone(), is_relay));
                                        }
                                        let (dot, _) =
                                            ui.allocate_exact_size(vec2(6.0, 16.0), Sense::hover());
                                        ui.painter().circle_filled(
                                            dot.center(),
                                            3.0,
                                            if p.connected { ok() } else { warn() },
                                        );
                                        let via = if !p.connected {
                                            "conectando…".to_string()
                                        } else if is_relay {
                                            "via servidor".to_string()
                                        } else {
                                            format!(
                                                "{} · {}",
                                                p.rtt_ms
                                                    .map(|r| format!("{r} ms"))
                                                    .unwrap_or("–".into()),
                                                friendly_route(&p.route)
                                            )
                                        };
                                        ui.label(muted(via, 10.0));
                                    },
                                );
                            });
                        }
                        if let Some((id, name, is_relay)) = kick
                            && let Some(cur) = self.sessions.get(self.cur)
                        {
                            cur.hub.kick(id);
                            let msg = if is_relay {
                                format!(
                                    "Você removeu {name} da transmissão. Os outros voltam sozinhos em alguns segundos."
                                )
                            } else {
                                format!("Você removeu {name} da transmissão.")
                            };
                            self.toasts.push((msg, std::time::Instant::now()));
                        }
                    });
            });

        if add_screen {
            let ctx = ui.ctx().clone();
            self.refresh_sources(&ctx);
            self.overlay = super::Overlay::Source;
            self.adding_share = true;
        }
        if do_stop {
            self.stop();
            ui.ctx().request_repaint();
        } else if do_restart {
            self.restart_current();
            ui.ctx().request_repaint();
        }
    }
}

#[cfg(test)]
mod copy_tests {
    use super::*;

    #[test]
    fn live_copy_is_plain_and_never_claims_no_server() {
        let samples = [
            live_route_badge(0, 0, None),
            live_route_badge(1, 0, None),
            live_route_badge(2, 2, Some((2, 3))),
            live_route_badge(2, 2, Some((0, 3))),
            live_entrega_caption(2, 0, 5, 60.0, 6.0),
            live_entrega_caption(4, 1, 5, 60.0, 6.0),
            live_privacy_head(3, 0),
            live_privacy_head(4, 1),
        ];
        for s in &samples {
            let low = s.to_lowercase();
            assert!(!low.contains("nada passa"), "{s}");
            assert!(!low.contains("sem servidor"), "{s}");
            // End users don't know these words.
            for jargon in ["relé", "sfu", "sframe", "p2p", "lan", "sinaliza", "viewer"] {
                assert!(!low.contains(jargon), "{jargon}: {s}");
            }
        }
        assert_eq!(live_route_badge(0, 0, None), "Pronto para receber amigos");
        assert_eq!(live_route_badge(1, 0, None), "Direto · protegido");
        assert_eq!(live_route_badge(1, 1, None), "Via servidor · protegido");
        assert!(live_entrega_caption(2, 0, 5, 60.0, 6.0).contains("5 amigos"));
        assert!(live_entrega_caption(4, 1, 5, 60.0, 6.0).contains("1 via servidor, 3 direto"));
        assert!(live_privacy_head(4, 1).contains("1 via servidor"));
        assert_eq!(live_privacy_head(1, 0), "Esta transmissão · 1 amigo");
    }

    #[test]
    fn signal_health_and_reconnecting_badge() {
        assert_eq!(signal_health(None), SignalHealth::Healthy);
        assert_eq!(signal_health(Some((3, 3))), SignalHealth::Healthy);
        assert_eq!(
            signal_health(Some((1, 3))),
            SignalHealth::Degraded { up: 1, total: 3 }
        );
        assert_eq!(
            signal_health(Some((0, 3))),
            SignalHealth::Reconnecting { total: 3 }
        );
        assert!(live_route_badge(1, 0, Some((0, 3))).contains("reconectando"));
        assert!(live_route_badge(1, 1, Some((1, 3))).contains("instável"));
        assert_eq!(
            live_route_badge(1, 0, Some((3, 3))),
            live_route_badge(1, 0, None)
        );
    }

    #[test]
    fn qr_grid_encodes_share_link_and_rejects_empty() {
        assert!(encode_qr_grid("").is_none());
        let (sz, mods) =
            encode_qr_grid("https://instscreen.com.br/#r=AbCd1234&k=0123456789abcdef").unwrap();
        assert!(sz >= 21);
        assert_eq!(mods.len(), (sz * sz) as usize);
        assert!(mods.iter().any(|&b| b));
        assert!(mods.iter().any(|&b| !b));
    }
}
