//! Loopback companion bridge: browser pages can start native GPU captures after in-app consent.

use eframe::egui::{self, RichText};
use std::time::Instant;

use super::theme::*;
use super::widgets::*;
use super::{App, PostStart};
use crate::capture::{self, Source};
use crate::config::AudioChoice;
use crate::pipeline::Preset;

impl App {
    fn companion_session_info(&self, idx: usize) -> Option<crate::companion::SessionInfo> {
        let s = self.sessions.get(idx)?;
        let src = self.session_sources.get(idx);
        let (label, kind) = match src {
            Some(s @ Source::Monitor { .. }) => (s.label(), "monitor".to_string()),
            Some(s @ Source::Window { .. }) => (s.label(), "window".to_string()),
            Some(s @ Source::Webcam { .. }) => (s.label(), "webcam".to_string()),
            None => (format!("Tela {}", idx + 1), "monitor".to_string()),
        };
        let snap = s.last.lock().unwrap().clone();
        Some(crate::companion::SessionInfo {
            index: idx,
            id: s.screen.clone(),
            label,
            kind,
            internet_link: s.internet_link(),
            lan_links: s.lan_links(),
            viewers: s.hub.len(),
            out_size: s.out_size,
            encoder: s.encoder_label(),
            fps: snap.fps_encoded as f32,
            kbps: snap.target_kbps,
        })
    }

    /// Answers a companion start request once the share started (or failed).
    pub(super) fn companion_start_reply(
        &mut self,
        before: usize,
        reply: std::sync::mpsc::SyncSender<Result<crate::companion::SessionInfo, String>>,
    ) {
        if self.sessions.len() > before {
            let idx = self.sessions.len() - 1;
            if let Some(info) = self.companion_session_info(idx) {
                self.toasts.push((
                    format!("O navegador começou a transmitir: {}", info.label),
                    Instant::now(),
                ));
                let _ = reply.send(Ok(info));
            } else {
                let _ = reply.send(Err("A transmissão não está mais disponível.".into()));
            }
        } else {
            let err = self
                .error
                .clone()
                .unwrap_or_else(|| "Não foi possível iniciar a transmissão.".into());
            let _ = reply.send(Err(err));
        }
    }

    pub(super) fn handle_companion(&mut self, ctx: &egui::Context, req: crate::companion::Request) {
        use crate::companion::Request;
        match req {
            Request::Pair { origin, reply } => {
                if let Some((_, prev)) = self.companion_pair.replace((origin, reply)) {
                    let _ = prev.send(Err("Um pedido mais novo tomou o lugar deste.".into()));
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
                        Source::Window { id, title } => Some(serde_json::json!({
                            "hwnd": id,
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
                    "apps": self.apps.iter().map(|a| &a.id).collect::<Vec<_>>(),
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
                            .ok_or_else(|| format!("Monitor {} não encontrado.", idx + 1))
                    }
                    "window" => {
                        capture::windows_list()
                            .into_iter()
                            .find(|s| matches!(s, Source::Window { id, .. } if Some(id) == req.hwnd.as_ref()))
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
                    _ => Err("Não reconhecemos o que você quer transmitir.".to_string()),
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
                let reply = match self.defer_post(PostStart::Companion { reply }) {
                    Some(PostStart::Companion { reply }) => reply,
                    _ => return,
                };
                self.companion_start_reply(before, reply);
            }
            Request::Stop { req, reply } => {
                if req.all {
                    self.stop_all();
                    let _ = reply.send(Ok(()));
                    return;
                }
                // The id wins: an index changes when another screen stops, and a link has several.
                let ids: Vec<&String> = self.sessions.iter().map(|s| &s.screen).collect();
                let target = match (&req.id, req.index) {
                    (Some(id), _) => ids.iter().position(|s| *s == id),
                    (None, Some(i)) if i < self.sessions.len() => Some(i),
                    _ => None,
                };
                let whole_link = req.id.is_none()
                    && req.link.is_some()
                    && self.sessions.first().and_then(|s| s.internet_link()) == req.link;
                if let Some(i) = target {
                    self.stop_share(i);
                    let _ = reply.send(Ok(()));
                } else if whole_link {
                    self.stop_all();
                    let _ = reply.send(Ok(()));
                } else {
                    let _ = reply.send(Err("Transmissão não encontrada.".into()));
                }
            }
        }
    }

    pub(super) fn companion_pair_dialog(&mut self, ctx: &egui::Context) {
        let Some((origin, _)) = &self.companion_pair else {
            return;
        };
        let origin = origin.clone();
        let mut decision: Option<bool> = None;
        let mut open = true;
        dialog(ctx, "Conectar o navegador ao app", &mut open, 440.0).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.label(
                RichText::new(format!(
                    "A página {origin} quer usar este app para transmitir sua tela ou câmera."
                ))
                .size(13.5)
                .color(tx()),
            );
            ui.label(muted(
                "Vale só até você fechar o instScreen, e nada começa sem você clicar no navegador. Não reconhece a página? Recuse.",
                12.5,
            ));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if primary(ui, "Permitir").clicked() {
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
                self.toasts
                    .push(("Navegador conectado ao app.".into(), Instant::now()));
            } else {
                let _ = tx.send(Err("Permissão recusada no app.".into()));
            }
        }
    }
}
