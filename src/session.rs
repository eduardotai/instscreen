//! A live share: video pipeline + (optional) audio + WebRTC hub + signaling + stats loop.

use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::capture::Source;
use crate::encoder::Encoder;
use crate::gpu::Gpu;
use crate::pipeline::{Preset, VideoPipeline};
use crate::rtc::Hub;
use crate::stats::{Sampler, Snapshot};

#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub source: Source,
    pub preset: Preset,
    pub audio: crate::audio::AudioMode,
    pub upload_kbps: u32,
    pub max_peers: usize,
    pub http_port: u16,
    pub relay: Option<crate::signal::RelayConfig>,
    pub stats_csv: Option<String>,
}

pub struct Room {
    pub id: String,
    pub token: String,
}

pub fn random_id(n: usize) -> String {
    const A: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    (0..n)
        .map(|_| A[rand::random_range(0..A.len())] as char)
        .collect()
}

pub struct Session {
    pub hub: Arc<Hub>,
    pub lan_links: Vec<String>,
    pub internet_link: Option<String>,
    pub started: Instant,
    pub encoder_name: String,
    pub out_size: (u32, u32),
    pub last: Arc<Mutex<Snapshot>>,
    pub stopped: Arc<AtomicBool>,
    /// Why the session ended by itself (window closed...), if it did.
    pub end_reason: Arc<Mutex<Option<String>>>,
    control: Option<JoinHandle<()>>,
    http: Option<crate::signal::HttpServer>,
    relay: Option<crate::signal::Relay>,
    audio: Option<crate::audio::AudioCapture>,
    pipeline: Arc<Mutex<Option<VideoPipeline>>>,
}

impl Session {
    pub fn start(gpu: Arc<Gpu>, cfg: SessionConfig) -> Result<Self> {
        let encoder: Arc<OnceLock<Arc<Encoder>>> = Arc::new(OnceLock::new());
        let e2 = encoder.clone();
        let hub = Hub::new(
            cfg.preset.kbps,
            cfg.upload_kbps,
            cfg.max_peers,
            Arc::new(move || {
                if let Some(e) = e2.get() {
                    e.force_keyframe();
                }
            }),
        );
        let h2 = hub.clone();
        let pipeline = VideoPipeline::start(gpu, &cfg.source, cfg.preset, move |f| {
            h2.send_video(&f.data, f.capture_time);
        })
        .context("falha ao iniciar captura/encoder")?;
        let _ = encoder.set(pipeline.encoder.clone());
        let encoder_name = pipeline.encoder.name.clone();
        let out_size = (pipeline.out_w, pipeline.out_h);

        let audio = match crate::audio::AudioCapture::start(cfg.audio.clone(), hub.clone()) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("[audio] desativado: {e:#}");
                None
            }
        };

        let room = Room {
            id: random_id(10),
            token: random_id(22),
        };
        let http =
            crate::signal::HttpServer::start(cfg.http_port, hub.clone(), room.token.clone())?;
        let lan_links = http.lan_links(&room.token);
        let (relay, internet_link) = match &cfg.relay {
            Some(rc) => match crate::signal::Relay::start(rc.clone(), &room, {
                let (hub, token) = (hub.clone(), room.token.clone());
                Arc::new(move |body: &str| crate::signal::handle_offer(&hub, &token, body))
            }) {
                Ok(r) => (Some(r), Some(rc.link(&room))),
                Err(e) => {
                    eprintln!("[relay] indisponível: {e:#}");
                    (None, None)
                }
            },
            None => (None, None),
        };

        let pipeline = Arc::new(Mutex::new(Some(pipeline)));
        let stopped = Arc::new(AtomicBool::new(false));
        let end_reason = Arc::new(Mutex::new(None));
        let last = Arc::new(Mutex::new(Snapshot::default()));
        let control = {
            let (hub, pipeline, stopped, end_reason, last) = (
                hub.clone(),
                pipeline.clone(),
                stopped.clone(),
                end_reason.clone(),
                last.clone(),
            );
            let csv = cfg.stats_csv.clone();
            std::thread::Builder::new()
                .name("instscreen-control".into())
                .spawn(move || {
                    crate::prio::below_normal("Control");
                    let mut sampler = match Sampler::new(csv.as_deref()) {
                        Ok(s) => s,
                        Err(e) => {
                            eprintln!("[stats] csv: {e}");
                            Sampler::new(None).unwrap()
                        }
                    };
                    let mut current = 0u32;
                    while !stopped.load(Relaxed) {
                        std::thread::sleep(Duration::from_secs(1));
                        let guard = pipeline.lock().unwrap();
                        let Some(p) = guard.as_ref() else { break };
                        let target = hub.target_kbps();
                        // Only touch the encoder on >10% changes: rate-control resets cost quality.
                        if current == 0
                            || (target as i64 - current as i64).unsigned_abs() * 10 > current as u64
                        {
                            p.encoder.set_bitrate(target * 1000);
                            current = target;
                        }
                        let snap = sampler.sample(&p.stats, p.dropped(), hub.len(), current);
                        *last.lock().unwrap() = snap;
                        if p.source_closed() {
                            *end_reason.lock().unwrap() =
                                Some("A janela transmitida foi fechada.".into());
                            stopped.store(true, Relaxed);
                        }
                    }
                })?
        };

        Ok(Self {
            hub,
            lan_links,
            internet_link,
            started: Instant::now(),
            encoder_name,
            out_size,
            last,
            stopped,
            end_reason,
            control: Some(control),
            http: Some(http),
            relay,
            audio,
            pipeline,
        })
    }

    /// (brokers connected, brokers configured) for the internet signaling.
    pub fn relay_status(&self) -> Option<(usize, usize)> {
        self.relay.as_ref().map(|r| {
            let c = r.connected.lock().unwrap();
            (c.iter().filter(|x| **x).count(), c.len())
        })
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Relaxed)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stopped.store(true, Relaxed);
        self.relay.take();
        self.http.take();
        self.hub.close_all();
        self.audio.take();
        if let Some(c) = self.control.take() {
            let _ = c.join();
        }
        self.pipeline.lock().unwrap().take();
    }
}
