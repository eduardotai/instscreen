//! A live share: video pipeline + (optional) audio + WebRTC hub + signaling + stats loop.

use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::capture::Source;
use crate::gpu::Gpu;
use crate::pipeline::{Preset, VideoPipeline};
use crate::room::ShareRoom;
use crate::rtc::{Door, Hub};
use crate::stats::{Sampler, Snapshot};

#[derive(Clone)]
pub struct SessionConfig {
    pub source: Source,
    pub preset: Preset,
    pub audio: crate::audio::AudioMode,
    pub upload_kbps: u32,
    pub max_peers: usize,
    pub http_port: u16,
    pub relay: Option<crate::signal::RelayConfig>,
    pub stats_csv: Option<String>,
    pub cursor: bool,
    /// Instant Replay ring buffer length in seconds (0 = disabled).
    pub replay_secs: u32,
    /// Set while `Session::start` runs: give up before anyone could reach the share.
    pub cancel: Arc<AtomicBool>,
    /// Another share's room: this one becomes one more screen of the same link. None: a new link.
    pub room: Option<Arc<ShareRoom>>,
}

#[derive(Clone)]
pub struct Room {
    pub id: String,
    /// Goes in the link: encrypts signaling and lets a viewer in.
    pub token: String,
    /// Never leaves this process except as a keyed hash: proves to the Worker that we are the
    /// host, so having the link is not enough to publish or take the room over.
    pub secret: String,
}

pub fn random_id(n: usize) -> String {
    const A: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    (0..n)
        .map(|_| A[rand::random_range(0..A.len())] as char)
        .collect()
}

type PreviewTx = Arc<Mutex<Option<SyncSender<Arc<[u8]>>>>>;

/// Returns `Some(bps)` when `target` differs from `current` by >10% (avoids unnecessary encoder
/// rate-control resets and `u32` overflow on `target * 1000`).
pub(crate) fn next_encoder_bitrate(current: u32, target: u32) -> Option<u32> {
    if (target as i64 - current as i64).unsigned_abs() * 10 > current as u64 {
        Some(target.saturating_mul(1000))
    } else {
        None
    }
}

pub struct Session {
    pub hub: Arc<Hub>,
    /// The link this screen is part of.
    pub room: Arc<ShareRoom>,
    /// Which screen of the room this is.
    pub screen: String,
    pub started: Instant,
    pub encoder_name: String,
    #[cfg(target_os = "linux")]
    encoder_backend: crate::encoder::Backend,
    #[cfg(target_os = "linux")]
    encoder_soft: Arc<AtomicBool>,
    pub out_size: (u32, u32),
    pub last: Arc<Mutex<Snapshot>>,
    pub stopped: Arc<AtomicBool>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    /// Why the session ended by itself (window closed...), if it did.
    pub end_reason: Arc<Mutex<Option<String>>>,
    control: Option<JoinHandle<()>>,
    audio: Option<crate::audio::AudioCapture>,
    pipeline: Arc<Mutex<Option<VideoPipeline>>>,
    /// Our own stream decoded back, as friends see it (only while `preview_on`; lazy-started).
    pub preview: Arc<Mutex<Option<crate::decoder::Nv12>>>,
    preview_on: Arc<AtomicBool>,
    /// The preview decoder needs a keyframe (just turned on, or it lost a frame).
    preview_kf: Arc<AtomicBool>,
    preview_tx: PreviewTx,
    /// Zero-cost Instant Replay ring buffer of already-encoded H.264 frames.
    pub replay: Option<crate::replay::ReplayBuffer>,
    _timer: crate::prio::HighResTimer,
}

impl Session {
    pub fn start(gpu: Arc<Gpu>, cfg: SessionConfig) -> Result<Self> {
        let timer = crate::prio::HighResTimer::acquire();
        // Not the encoder itself: its thread holds the hub, so neither would ever be freed.
        let keyframe: Arc<OnceLock<Box<dyn Fn() + Send + Sync>>> = Arc::new(OnceLock::new());
        let kf2 = keyframe.clone();
        let door = match &cfg.room {
            Some(r) => r.door.clone(),
            None => Door::new(cfg.max_peers),
        };
        let hub = Hub::behind(
            door.clone(),
            cfg.preset.kbps,
            cfg.upload_kbps,
            Arc::new(move || {
                if let Some(force) = kf2.get() {
                    force();
                }
            }),
        );
        let h2 = hub.clone();
        let preview = Arc::new(Mutex::new(None));
        let (preview_on, preview_kf) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let preview_tx: PreviewTx = Arc::new(Mutex::new(None));
        let (on, kf, ptx_slot) = (preview_on.clone(), preview_kf.clone(), preview_tx.clone());
        let replay_slot: Arc<OnceLock<crate::replay::ReplayBuffer>> = Arc::new(OnceLock::new());
        let replay_cb = replay_slot.clone();
        let pipeline = VideoPipeline::start(gpu, &cfg.source, cfg.preset, cfg.cursor, move |f| {
            h2.send_video(f.data.clone(), f.capture_time, f.keyframe);
            if let Some(rb) = replay_cb.get() {
                rb.push(f.data.clone(), f.capture_time, f.keyframe);
            }
            if on.load(Relaxed)
                && let Ok(mut guard) = ptx_slot.lock()
                && let Some(ptx) = guard.as_ref()
            {
                match ptx.try_send(f.data.clone()) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => kf.store(true, Relaxed),
                    Err(TrySendError::Disconnected(_)) => {
                        *guard = None;
                        on.store(false, Relaxed);
                    }
                }
            }
        })
        .context("Não deu para começar a transmitir")?;
        if cfg.cancel.load(Relaxed) {
            anyhow::bail!("A transmissão foi cancelada.");
        }
        let _ = keyframe.set(pipeline.encoder.keyframe_handle());
        let encoder_name = pipeline.encoder.name.clone();
        #[cfg(target_os = "linux")]
        let (encoder_backend, encoder_soft) =
            (pipeline.encoder.backend(), pipeline.encoder.soft_flag());
        let out_size = (pipeline.out_w, pipeline.out_h);
        let replay = (cfg.replay_secs > 0).then(|| {
            let rb = crate::replay::ReplayBuffer::new(
                cfg.replay_secs,
                pipeline.out_w,
                pipeline.out_h,
                cfg.preset.fps,
            );
            let _ = replay_slot.set(rb.clone());
            rb
        });

        let audio = match crate::audio::AudioCapture::start(cfg.audio.clone(), hub.clone()) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("[audio] desativado: {e:#}");
                None
            }
        };

        let room = match &cfg.room {
            Some(r) => r.clone(),
            None => ShareRoom::open(door, cfg.http_port, cfg.relay.clone())?,
        };
        let screen = room.add(&cfg.source, &cfg.audio, &hub);

        let pipeline = Arc::new(Mutex::new(Some(pipeline)));
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let end_reason = Arc::new(Mutex::new(None));
        let last = Arc::new(Mutex::new(Snapshot::default()));
        let closed_msg = if matches!(cfg.source, Source::Webcam { .. }) {
            "A câmera foi desconectada."
        } else {
            "A janela transmitida foi fechada."
        };
        let initial_kbps = cfg.preset.kbps;
        let base_fps = cfg.preset.fps.max(1);
        let control = {
            let (hub, pipeline, stopped, stop_signal, end_reason, last, preview_kf) = (
                hub.clone(),
                pipeline.clone(),
                stopped.clone(),
                stop_signal.clone(),
                end_reason.clone(),
                last.clone(),
                preview_kf.clone(),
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
                    let mut current = initial_kbps;
                    let mut cur_fps = base_fps;
                    let mut low_bw_streak = 0u32;
                    let mut high_bw_streak = 0u32;
                    while !stopped.load(Relaxed) {
                        let (lock, cv) = &*stop_signal;
                        let g = lock.lock().unwrap();
                        if !*g {
                            let _ = cv.wait_timeout(g, Duration::from_secs(1));
                        }
                        if stopped.load(Relaxed) {
                            break;
                        }
                        let target = hub.target_kbps();
                        let viewers = hub.len();
                        let (snap, source_closed, encoder_failed) = {
                            let guard = pipeline.lock().unwrap();
                            let Some(p) = guard.as_ref() else { break };
                            if preview_kf.swap(false, Relaxed) {
                                p.encoder.force_keyframe();
                            }
                            // Only touch the encoder on >10% changes: rate-control resets cost quality.
                            if let Some(bps) = next_encoder_bitrate(current, target) {
                                p.encoder.set_bitrate(bps);
                                current = target;
                            }
                            // Adaptive FPS fallback: under sustained heavy congestion (<2 Mbps), drop
                            // 60 -> 30 fps so each frame keeps 2x bits/pixel instead of turning blocky.
                            if base_fps > 30 {
                                if target < 2000 {
                                    low_bw_streak += 1;
                                    high_bw_streak = 0;
                                    if low_bw_streak >= 3 && cur_fps > 30 {
                                        cur_fps = 30;
                                        p.set_fps(30);
                                    }
                                } else if target >= 2800 {
                                    high_bw_streak += 1;
                                    low_bw_streak = 0;
                                    if high_bw_streak >= 4 && cur_fps != base_fps {
                                        cur_fps = base_fps;
                                        p.set_fps(base_fps);
                                    }
                                } else {
                                    low_bw_streak = 0;
                                    high_bw_streak = 0;
                                }
                            }
                            (
                                sampler.sample(&p.stats, p.dropped(), viewers, current),
                                p.source_closed(),
                                p.failed(),
                            )
                        };
                        *last.lock().unwrap() = snap;
                        if source_closed {
                            *end_reason.lock().unwrap() = Some(closed_msg.into());
                            stopped.store(true, Relaxed);
                        } else if encoder_failed {
                            // Driver reset, GPU removed...: say so instead of showing "live" with a
                            // frozen picture on the other side.
                            *end_reason.lock().unwrap() = Some(
                                "A placa de vídeo parou de responder. Inicie a transmissão de novo."
                                    .into(),
                            );
                            stopped.store(true, Relaxed);
                        }
                    }
                })?
        };

        Ok(Self {
            hub,
            room,
            screen,
            started: Instant::now(),
            encoder_name,
            #[cfg(target_os = "linux")]
            encoder_backend,
            #[cfg(target_os = "linux")]
            encoder_soft,
            out_size,
            last,
            stopped,
            stop_signal,
            end_reason,
            control: Some(control),
            audio,
            pipeline,
            preview,
            preview_on,
            preview_kf,
            preview_tx,
            replay,
            _timer: timer,
        })
    }

    /// Label of the encoder in use. On Linux it follows a runtime VA-API -> OpenH264 fallback
    /// lock-free via atomic state (never locking `self.pipeline` on the UI thread).
    pub fn encoder_label(&self) -> String {
        #[cfg(target_os = "linux")]
        {
            crate::media::venc::effective_backend(
                self.encoder_backend,
                self.encoder_soft.load(std::sync::atomic::Ordering::Acquire),
            )
            .display_name()
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.encoder_name.clone()
        }
    }

    pub fn set_cursor(&self, on: bool) {
        if let Some(p) = self.pipeline.lock().unwrap().as_ref() {
            p.set_cursor(on);
        }
    }

    pub fn preview_on(&self) -> bool {
        self.preview_on.load(Relaxed)
    }

    /// Watch our own stream (decodes it locally; lazy-started on demand to spare GPU/RAM).
    pub fn set_preview(&self, on: bool) {
        self.set_preview_repaint(on, Arc::new(|| {}));
    }

    pub fn set_preview_repaint(&self, on: bool, repaint: crate::viewer::Repaint) {
        if on {
            let mut slot = self.preview_tx.lock().unwrap();
            if slot.is_none() {
                let (ptx, prx) = std::sync::mpsc::sync_channel::<Arc<[u8]>>(2);
                let (frame, kf) = (self.preview.clone(), self.preview_kf.clone());
                if std::thread::Builder::new()
                    .name("instscreen-preview".into())
                    .spawn(move || {
                        let (stats, resumed) = Default::default();
                        crate::viewer::decode_loop(prx, frame, stats, repaint, kf, resumed)
                    })
                    .is_ok()
                {
                    *slot = Some(ptx);
                } else {
                    return;
                }
            }
            if !self.preview_on() {
                self.preview_kf.store(true, Relaxed);
            }
            self.preview_on.store(true, Relaxed);
        } else {
            self.preview_on.store(false, Relaxed);
            self.preview_tx.lock().unwrap().take();
            self.preview.lock().unwrap().take();
        }
    }

    /// (brokers connected, brokers configured) for the internet signaling.
    pub fn relay_status(&self) -> Option<(usize, usize)> {
        self.room.relay_status()
    }

    /// What viewers call this screen: "Tela", "Câmera 2"...
    pub fn label(&self) -> String {
        let list = self.room.screens();
        let mine = list.into_iter().find(|s| s.id == self.screen);
        mine.map(|s| s.label).unwrap_or_default()
    }

    pub fn internet_link(&self) -> Option<String> {
        self.room.internet_link()
    }

    pub fn lan_links(&self) -> Vec<String> {
        self.room.lan_links()
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Relaxed)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn test_config() -> (Arc<Gpu>, SessionConfig) {
        let gpu = Arc::new(Gpu::new().expect("linux gpu"));
        let cfg = SessionConfig {
            source: crate::capture::test_source::source(320, 180),
            preset: Preset {
                height: 180,
                fps: 15,
                kbps: 800,
            },
            audio: crate::audio::AudioMode::Off,
            upload_kbps: 5000,
            max_peers: 2,
            http_port: 0,
            relay: None,
            stats_csv: None,
            cursor: false,
            replay_secs: 0,
            cancel: Arc::default(),
            room: None,
        };
        (gpu, cfg)
    }

    fn test_session() -> Session {
        let (gpu, cfg) = test_config();
        Session::start(gpu, cfg).expect("test session")
    }

    #[test]
    fn a_cancelled_start_opens_nothing() {
        let (gpu, mut cfg) = test_config();
        cfg.cancel = Arc::new(AtomicBool::new(true));
        assert!(Session::start(gpu, cfg).is_err());
    }

    /// The encoder's thread holds the hub: if the hub held the encoder back, every stop would leave
    /// one running.
    #[test]
    fn stopping_frees_the_encoder_and_the_hub() {
        let session = test_session();
        let hub = Arc::downgrade(&session.hub);
        drop(session);
        let t = Instant::now();
        while hub.strong_count() > 0 {
            assert!(t.elapsed() < Duration::from_secs(5), "still alive");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Regression for the Linux UI ABBA deadlock: holding `session.pipeline` (like the control
    /// loop) and reading `encoder_label()` (like `App::live`) must never contend on `pipeline`.
    #[test]
    fn encoder_label_is_lock_free_while_pipeline_is_locked() {
        let session = test_session();
        let _pipeline_guard = session.pipeline.lock().unwrap();
        let _last_guard = session.last.lock().unwrap();
        let _upload_guard = session.hub.upload_kbps.lock().unwrap();
        let label = session.encoder_label();
        assert!(!label.is_empty());
    }
}

#[cfg(test)]
impl Session {
    /// A live share with nothing behind it (no capture, no network), for the UI tests.
    pub(crate) fn test_live(room: &Arc<ShareRoom>, source: &Source) -> Self {
        let hub = Hub::behind(room.door.clone(), 6000, 0, Arc::new(|| {}));
        Self {
            screen: room.add(source, &crate::audio::AudioMode::Off, &hub),
            room: room.clone(),
            hub,
            started: Instant::now(),
            encoder_name: "teste".into(),
            #[cfg(target_os = "linux")]
            encoder_backend: crate::encoder::Backend::OpenH264,
            #[cfg(target_os = "linux")]
            encoder_soft: Arc::default(),
            out_size: (1920, 1080),
            last: Arc::default(),
            stopped: Arc::default(),
            stop_signal: Arc::default(),
            end_reason: Arc::default(),
            control: None,
            audio: None,
            pipeline: Arc::default(),
            preview: Arc::default(),
            preview_on: Arc::default(),
            preview_kf: Arc::default(),
            preview_tx: Arc::default(),
            replay: None,
            _timer: crate::prio::HighResTimer::acquire(),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stopped.store(true, Relaxed);
        // The hub goes first: viewers stop receiving the moment the user stops, and an offer still on
        // its way through signaling is refused. Runs on the UI thread, so nothing here may wait for
        // the network. The link itself ends with the last share of the room.
        self.room.remove(&self.screen);
        self.hub.close_all();
        {
            let (lock, cv) = &*self.stop_signal;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        self.set_preview(false);
        self.audio.take();
        if let Some(c) = self.control.take() {
            let _ = c.join();
        }
        self.pipeline.lock().unwrap().take();
    }
}
