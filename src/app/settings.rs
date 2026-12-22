//! Configurações: a Foco drawer with five sections (transmissão, privacidade, atalhos, rede, sobre).

use eframe::egui::{self, Color32, Margin, RichText, Sense, Stroke};
use std::time::Instant;

use super::theme::*;
use super::widgets::*;
use super::{App, Overlay, SettingsTab};

impl App {
    pub(super) fn settings_overlay(&mut self, ctx: &egui::Context) {
        let rect = ctx.content_rect();
        let mut close = false;
        egui::Area::new(egui::Id::unique("foco-settings"))
            .order(egui::Order::Foreground)
            .fixed_pos(rect.min)
            .show(ctx, |ui| {
                ui.set_min_size(rect.size());
                ui.painter()
                    .rect_filled(rect, 0, Color32::from_black_alpha(140));
                if ui
                    .interact(rect, ui.scope_id().with("settings-dim"), Sense::click())
                    .clicked()
                {
                    close = true;
                }

                let w = (rect.width() * 0.88).clamp(300.0, 420.0);
                let panel = egui::Rect::from_min_max(
                    egui::pos2(rect.right() - w, rect.top()),
                    rect.right_bottom(),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(panel)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        egui::Frame::new()
                            .fill(s1())
                            .stroke(Stroke::new(1.0, line_hi()))
                            .corner_radius(egui::CornerRadius {
                                nw: 16,
                                sw: 16,
                                ne: 0,
                                se: 0,
                            })
                            .inner_margin(Margin::symmetric(16, 14))
                            .show(ui, |ui| {
                                ui.set_min_height(panel.height() - 8.0);
                                ui.horizontal(|ui| {
                                    ui.label(dt("Configurações", 16.0));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new(icon(
                                                        "\u{E711}",
                                                        14.0,
                                                        mut_(),
                                                    ))
                                                    .frame(false),
                                                )
                                                .clicked()
                                            {
                                                self.overlay = Overlay::None;
                                            }
                                        },
                                    );
                                });
                                ui.add_space(8.0);
                                let tabs = [
                                    (SettingsTab::Stream, "Transmissão"),
                                    (SettingsTab::Privacy, "Privacidade"),
                                    (SettingsTab::Shortcuts, "Atalhos"),
                                    (SettingsTab::Network, "Rede"),
                                    (SettingsTab::About, "Sobre"),
                                ];
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    for (tab, label) in tabs {
                                        let on = self.settings_tab == tab;
                                        if toggle(ui, on, label, 26.0).clicked() {
                                            self.settings_tab = tab;
                                            if tab == SettingsTab::Stream && self.devices.is_none()
                                            {
                                                self.refresh_audio_devices();
                                            }
                                        }
                                    }
                                });
                                ui.add_space(8.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("foco-settings")
                                    .auto_shrink(false)
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.spacing_mut().item_spacing.y = 10.0;
                                        match self.settings_tab {
                                            SettingsTab::Stream => self.settings_stream(ui),
                                            SettingsTab::Privacy => self.settings_privacy(ui),
                                            SettingsTab::Shortcuts => self.settings_shortcuts(ui),
                                            SettingsTab::Network => self.settings_network(ui),
                                            SettingsTab::About => self.settings_about(ui),
                                        }
                                    });
                            });
                    },
                );
            });
        if close {
            self.overlay = Overlay::None;
        }
    }

    fn settings_stream(&mut self, ui: &mut egui::Ui) {
        ui.label(sb("TRANSMISSÃO", 11.0).color(dim()));
        self.quality(ui);
        ui.horizontal(|ui| {
            ui.label(muted("Máximo de amigos", 12.5));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let r =
                    ui.add(egui::Slider::new(&mut self.cfg.max_viewers, 1..=10).show_value(true));
                if r.changed() {
                    self.cfg.save();
                }
            });
        });
        ui.label(muted(
            "Costuma ir bem com até 5 amigos. O limite é 10 e depende da sua internet.",
            11.5,
        ));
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
                ui.label(muted("medindo…", 12.5));
            } else if ghost(ui, "Medir", 28.0).clicked() {
                let (tx, rx) = std::sync::mpsc::channel();
                self.measuring = Some(rx);
                let ctx = ui.ctx().clone();
                std::thread::spawn(move || {
                    let _ =
                        tx.send(crate::netcheck::measure_upload_mbps().map_err(|e| e.to_string()));
                    ctx.request_repaint();
                });
            }
        });
        ui.separator();
        self.capture_and_replay(ui);
        ui.separator();
        ui.label(muted("Onde sai o som quando você assiste", 12.5));
        self.output_picker(ui);
        #[cfg(target_os = "linux")]
        {
            if ui
                .checkbox(&mut self.cfg.follow_omarchy_theme, "Seguir tema do Omarchy")
                .changed()
            {
                self.cfg.save();
            }
        }
    }

    fn settings_privacy(&mut self, ui: &mut egui::Ui) {
        ui.label(sb("PRIVACIDADE", 11.0).color(dim()));
        ui.horizontal(|ui| {
            ui.label(RichText::new("Pedir para entrar").size(13.0));
            ui.label(muted("Você aceita cada pessoa", 11.5).color(dim()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if switch(ui, self.cfg.private_stream).clicked() {
                    self.cfg.private_stream = !self.cfg.private_stream;
                    self.cfg.save();
                    if let Some(s) = self.sessions.get(self.cur) {
                        s.hub.set_private(self.cfg.private_stream);
                    }
                }
            });
        });
        ui.label(muted(
            "Quem tem o link consegue assistir. Cuide dele como uma senha.",
            11.5,
        ));
        ui.add_space(6.0);
        ui.label(muted(
            "Pela internet, o vídeo sai do seu PC já criptografado e passa por um servidor nosso, que só repassa: não consegue ver a imagem nem ouvir o som. Se o servidor estiver indisponível ou na rede local, o vídeo vai direto para o seu amigo, também criptografado.\n\nOs servidores que conectam vocês sabem apenas o endereço de internet (IP), o horário e a quantidade de dados. Nunca o conteúdo.",
            11.5,
        ));
    }

    fn settings_shortcuts(&mut self, ui: &mut egui::Ui) {
        ui.label(sb("ATALHOS", 11.0).color(dim()));
        let shortcuts = [
            (
                "Ctrl + Shift + L",
                "Iniciar ou parar",
                self.hotkey_status[0],
            ),
            (
                "Ctrl + Shift + G",
                "Transmitir o jogo aberto, com o som dele",
                self.hotkey_status[1],
            ),
            ("Ctrl + Shift + R", "Salvar replay", self.hotkey_status[4]),
        ];
        for (combo, desc, active) in shortcuts {
            ui.horizontal(|ui| {
                ui.label(RichText::new(combo).monospace().size(12.0).color(acc_hi()));
                ui.label(muted(desc, 12.5));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(if active { "Ativo" } else { "—" })
                            .size(11.0)
                            .color(if active { ok() } else { dim() }),
                    );
                });
            });
        }
        #[cfg(target_os = "linux")]
        self.hyprland_binds(ui);
    }

    fn settings_network(&mut self, ui: &mut egui::Ui) {
        ui.label(sb("REDE", 11.0).color(dim()));
        ui.label(muted(
            "Opções avançadas. Se está tudo funcionando, não precisa mexer aqui.",
            11.5,
        ));
        ui.horizontal(|ui| {
            ui.label(RichText::new("Porta na rede local").size(13.0));
            let r = ui.add(egui::DragValue::new(&mut self.cfg.http_port).range(1024..=65520));
            if r.drag_stopped() || r.lost_focus() {
                self.cfg.save();
            }
        });
        ui.label(muted("Página que seus amigos abrem", 12.5));
        let url_r = ui.add(
            egui::TextEdit::singleline(&mut self.cfg.viewer_url)
                .font(egui::TextStyle::Monospace)
                .desired_width(f32::INFINITY),
        );
        if url_r.changed() {
            self.net_dirty = true;
        }
        ui.label(muted(
            "Servidor que conecta vocês (wss://…, vazio = padrão)",
            12.5,
        ));
        if ui
            .add(
                egui::TextEdit::singleline(&mut self.net_signal_draft)
                    .font(egui::TextStyle::Monospace)
                    .desired_width(f32::INFINITY),
            )
            .changed()
        {
            self.net_dirty = true;
        }
        ui.label(muted(
            "Servidores reserva MQTT (um por linha, wss://…)",
            12.5,
        ));
        if ui
            .add(
                egui::TextEdit::multiline(&mut self.net_brokers_draft)
                    .font(egui::TextStyle::Monospace)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY),
            )
            .changed()
        {
            self.net_dirty = true;
        }
        ui.label(muted(
            "Servidores STUN, para a conexão direta (opcional, host:porta)",
            12.5,
        ));
        if ui
            .add(
                egui::TextEdit::multiline(&mut self.net_stun_draft)
                    .font(egui::TextStyle::Monospace)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY),
            )
            .changed()
        {
            self.net_dirty = true;
        }
        ui.horizontal(|ui| {
            if primary(ui, "Salvar").clicked() {
                let brokers: Vec<String> = self
                    .net_brokers_draft
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect();
                self.cfg.brokers = if brokers.is_empty() {
                    crate::relay::DEFAULT_BROKERS
                        .iter()
                        .map(|s| s.to_string())
                        .collect()
                } else {
                    brokers
                };
                self.cfg.stun_servers = self
                    .net_stun_draft
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect();
                self.cfg.viewer_url = self.cfg.viewer_url.trim().to_string();
                if self.cfg.viewer_url.is_empty() {
                    self.cfg.viewer_url = crate::relay::DEFAULT_VIEWER_URL.into();
                }
                let signal = self.net_signal_draft.trim().to_string();
                self.cfg.signal_url = if signal.is_empty() {
                    crate::relay::DEFAULT_SIGNAL_URL.into()
                } else {
                    signal
                };
                self.net_brokers_draft = self.cfg.brokers.join("\n");
                self.net_stun_draft = self.cfg.stun_servers.join("\n");
                self.net_signal_draft = self.cfg.signal_url.clone();
                self.net_dirty = false;
                crate::stun::set_servers(self.cfg.stun_servers.clone());
                self.cfg.save();
                self.toasts
                    .push(("Configurações de rede salvas.".into(), Instant::now()));
            }
            if ghost(ui, "Voltar ao padrão", 44.0).clicked() {
                self.cfg.http_port = 8787;
                self.cfg.viewer_url = crate::relay::DEFAULT_VIEWER_URL.into();
                self.cfg.brokers = crate::relay::DEFAULT_BROKERS
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                self.cfg.signal_url = crate::relay::DEFAULT_SIGNAL_URL.into();
                self.cfg.stun_servers.clear();
                self.net_brokers_draft = self.cfg.brokers.join("\n");
                self.net_stun_draft.clear();
                self.net_signal_draft = self.cfg.signal_url.clone();
                self.net_dirty = false;
                crate::stun::set_servers(vec![]);
                self.cfg.save();
            }
        });
    }

    fn settings_about(&mut self, ui: &mut egui::Ui) {
        ui.label(sb("SOBRE", 11.0).color(dim()));
        ui.label(dt(
            format!("instScreen v{}", env!("CARGO_PKG_VERSION")),
            16.0,
        ));
        ui.label(muted(
            "Compartilhe sua tela com os amigos. Grátis e de código aberto (MIT).",
            12.5,
        ));
        self.update_button(ui);
        if let Some(e) = &self.update_err {
            ui.label(RichText::new(e).size(12.0).color(warn()));
        }
    }

    fn output_picker(&mut self, ui: &mut egui::Ui) {
        if self.devices.is_none() {
            self.refresh_audio_devices();
        }
        let Some((_, outs)) = self.devices.clone() else {
            return;
        };
        let name = outs
            .iter()
            .find(|(i, _)| i == &self.cfg.out_device)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| "Padrão do sistema".into());
        egui::ComboBox::from_id_salt("out-dev")
            .width(ui.available_width())
            .truncate()
            .selected_text(name)
            .show_ui(ui, |ui| {
                let mut changed = false;
                changed |= ui
                    .selectable_value(&mut self.cfg.out_device, String::new(), "Padrão do sistema")
                    .changed();
                for (i, n) in &outs {
                    changed |= ui
                        .selectable_value(&mut self.cfg.out_device, i.clone(), n)
                        .changed();
                }
                if changed {
                    crate::audio::set_devices("", &self.cfg.out_device);
                    self.cfg.save();
                }
            });
    }

    fn update_button(&mut self, ui: &mut egui::Ui) {
        if let Some(rx) = &self.updating {
            match rx.try_recv() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    self.update_err = Some(e);
                    self.updating = None;
                }
                Err(_) => {
                    ui.label(muted("Baixando a nova versão…", 12.5));
                    ui.spinner();
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(200));
                    return;
                }
            }
        }
        let Some(r) = self.update.lock().unwrap().clone() else {
            ui.label(muted("Você já está na versão mais nova.", 12.5));
            return;
        };
        let mut tip = "Baixa a versão nova, confere o arquivo e reabre o app. Se você estiver transmitindo, a transmissão para."
            .to_string();
        if let Some(e) = &self.update_err {
            tip = format!("A última tentativa falhou: {e}\n\n{tip}");
        }
        let (text, c) = if self.update_err.is_some() {
            (format!("{I_WARN}  Tentar atualizar de novo"), warn())
        } else {
            (format!("\u{E896}  Atualizar para v{}", r.version), acc())
        };
        if ui
            .add(egui::Button::new(rich(&text, 13.0, c)).frame(false))
            .on_hover_text(tip)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            let (tx, rx) = std::sync::mpsc::channel();
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                let _ = tx.send(crate::update::install(&r).map_err(|e| format!("{e:#}")));
                ctx.request_repaint();
            });
            self.update_err = None;
            self.updating = Some(rx);
        }
    }

    #[cfg(target_os = "linux")]
    fn hyprland_binds(&mut self, ui: &mut egui::Ui) {
        const LUA_BINDS: &str = "o.bind(\"CTRL + SHIFT + L\", \"instScreen: transmissão\", \"instscreen ctl toggle-live\")\n\
o.bind(\"CTRL + SHIFT + G\", \"instScreen: jogo em foco\", \"instscreen ctl game-share\")\n\
o.bind(\"CTRL + SHIFT + R\", \"instScreen: Instant Replay\", \"instscreen ctl replay\")";
        const CONF_BINDS: &str = "bind = CTRL SHIFT, L, exec, instscreen ctl toggle-live\n\
bind = CTRL SHIFT, G, exec, instscreen ctl game-share\n\
bind = CTRL SHIFT, R, exec, instscreen ctl replay";
        static IS_LUA_HYPR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let is_lua = *IS_LUA_HYPR.get_or_init(|| {
            dirs::config_dir().is_some_and(|c| {
                c.join("hypr/bindings.lua").exists() || c.join("hypr/hyprland.lua").exists()
            })
        });
        let binds = if is_lua { LUA_BINDS } else { CONF_BINDS };
        ui.separator();
        ui.label(sb("Atalhos no Hyprland", 13.0));
        egui::Frame::new()
            .fill(input())
            .stroke(Stroke::new(1.0, line()))
            .corner_radius(8)
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(binds).monospace().size(11.5).color(tx()));
            });
        if ui.button("Copiar").clicked() {
            ui.ctx().copy_text(binds.to_string());
        }
    }
}
