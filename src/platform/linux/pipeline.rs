//! Linux video pipeline: capture (NV12 GStreamer frames) -> H.264 encoder, same public API and
//! semantics as the Windows pipeline. The portable `Preset` lives in `crate::media::pipeline`.

pub(crate) use crate::media::pipeline::*;

use crate::capture::{Capture, CaptureTarget, Source};
use crate::encoder::{Backend, EncodedFrame, Encoder, EncoderConfig};
use crate::gpu::{Gpu, fit_size};
use crate::gst::Frame;
use crate::media::venc::Override;
use crate::stats::Stats;
use anyhow::Result;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

pub struct VideoPipeline {
    // Field order = drop order: stop capture + heartbeat first, then drain the encoder.
    capture: Capture,
    heartbeat: Option<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    fps: Arc<AtomicU32>,
    pub encoder: Arc<Encoder>,
    pub stats: Arc<Stats>,
    pub out_w: u32,
    pub out_h: u32,
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(h) = self.heartbeat.take() {
            h.thread().unpark();
            let _ = h.join();
        }
    }
}

impl VideoPipeline {
    pub fn start(
        gpu: Arc<Gpu>,
        src: &Source,
        preset: Preset,
        cursor: bool,
        sink: impl FnMut(&EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        Self::start_inner(gpu, src, preset, cursor, None, sink)
    }

    /// `ov`: explicit encoder backend override (tests); `None` honours `INSTSCREEN_ENCODER`.
    pub(crate) fn start_inner(
        gpu: Arc<Gpu>,
        src: &Source,
        preset: Preset,
        cursor: bool,
        ov: Option<Override>,
        sink: impl FnMut(&EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        let stats = Arc::new(Stats::default());
        // Portal first: the real size of a portal pick is only known once the user chose.
        let stream = crate::capture::acquire_stream(src, cursor)?;
        let (src_w, src_h) = match stream.as_ref().and_then(|s| s.size) {
            Some(wh) => wh,
            None => crate::capture::source_size(src)?,
        };
        if src_w < 2 || src_h < 2 {
            anyhow::bail!("A janela está minimizada ou sem tamanho válido.");
        }
        let fps = preset.fps.max(1);
        let (out_w, out_h) = fit_size(src_w, src_h, preset.height.max(2));
        let cfg = EncoderConfig {
            width: out_w,
            height: out_h,
            fps,
            bitrate: preset.kbps.saturating_mul(1000),
        };
        let st = stats.clone();
        let mut sink = sink;
        let on_output = move |f: EncodedFrame| {
            st.on_encoded(f.data.len(), f.encode_ms, f.keyframe);
            sink(&f);
        };
        let encoder = Arc::new(match ov {
            Some(ov) => Encoder::start_with(ov, cfg, on_output)?,
            None => Encoder::start(&gpu, cfg, on_output)?,
        });
        let target = CaptureTarget {
            out_w,
            out_h,
            va_memory: matches!(encoder.backend(), Backend::VaApi { .. }),
        };

        let enc2 = encoder.clone();
        let st2 = stats.clone();
        // Last frame and its push state: PipeWire only delivers frames when the screen changes, so
        // it is repeated to keep the frame rate steady (cheap: encoder only, no capture/convert).
        type LastFrame = Arc<Mutex<Option<(Frame, HeartbeatState)>>>;
        let last: LastFrame = Arc::new(Mutex::new(None));
        let last2 = last.clone();
        let mut prio_set = false;
        let on_frame = Box::new(move |frame: &Frame, t: i64| {
            if !prio_set {
                crate::prio::below_normal("Capture");
                prio_set = true;
            }
            st2.captured.fetch_add(1, Relaxed);
            if frame.info.width() < 2 || frame.info.height() < 2 {
                return;
            }
            // Pushed under the lock: a repeat must never land after a newer frame, and consecutive
            // frames must stay at least 1 RTP tick (90 kHz) apart.
            if let Ok(mut l) = last2.lock() {
                let next = HeartbeatState::on_capture(
                    l.as_ref().map(|(_, s)| *s),
                    t,
                    crate::rtc::qpc_now_100ns(),
                );
                *l = Some((frame.clone(), next));
                enc2.push(frame.clone(), next.media_ts);
            }
        });
        let capture = Capture::start(
            &gpu,
            src,
            fps,
            target,
            stream,
            encoder.soft_flag(),
            on_frame,
        )?;
        let stop = Arc::new(AtomicBool::new(false));
        let cur_fps = Arc::new(AtomicU32::new(fps));
        let (stop2, enc3, fps2) = (stop.clone(), encoder.clone(), cur_fps.clone());
        let heartbeat = std::thread::Builder::new()
            .name("instscreen-heartbeat".into())
            .spawn(move || {
                crate::prio::below_normal("Capture");
                while !stop2.load(Relaxed) {
                    let fps = fps2.load(Relaxed).max(1);
                    std::thread::park_timeout(std::time::Duration::from_secs(1) / (fps * 4));
                    if stop2.load(Relaxed) {
                        break;
                    }
                    if let Ok(mut g) = last.lock()
                        && let Some((frame, state)) = g.as_mut()
                        && let Some(ts) = state.poll_repeat(crate::rtc::qpc_now_100ns(), fps)
                    {
                        enc3.push(frame.clone(), ts);
                    }
                }
            })?;
        Ok(Self {
            capture,
            heartbeat: Some(heartbeat),
            stop,
            fps: cur_fps,
            encoder,
            stats,
            out_w,
            out_h,
        })
    }

    pub fn set_fps(&self, fps: u32) {
        self.fps.store(fps.max(1), Relaxed);
        self.capture.set_fps(fps);
    }

    pub fn set_cursor(&self, on: bool) {
        self.capture.set_cursor(on);
    }

    pub fn source_closed(&self) -> bool {
        self.capture.closed.load(Relaxed)
    }

    /// The encoder died: no more frames will come out.
    pub fn failed(&self) -> bool {
        self.encoder.failed()
    }

    pub fn dropped(&self) -> u64 {
        self.encoder.dropped.load(Relaxed)
    }
}
