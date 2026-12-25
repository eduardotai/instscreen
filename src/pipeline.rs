//! capture (WGC) -> GPU convert (NV12) -> hardware encoder, all on the GPU.

pub(crate) use crate::media::pipeline::*;

use anyhow::Result;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D};

use crate::capture::{Capture, Source};
use crate::encoder::{EncodedFrame, Encoder, EncoderConfig};
use crate::gpu::{Converter, Gpu, SendCom, fit_size};
use crate::stats::Stats;

pub struct VideoPipeline {
    // Field order = drop order: stop capture + heartbeat first, then drain the encoder.
    capture: Capture,
    heartbeat: Option<std::thread::JoinHandle<()>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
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
        let stats = Arc::new(Stats::default());
        let (src_w, src_h) = crate::capture::source_size(src)?;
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
        let encoder = Arc::new(Encoder::start(&gpu.device, cfg, move |f| {
            st.on_encoded(f.data.len(), f.encode_ms, f.keyframe);
            sink(&f);
        })?);

        let conv = Mutex::new(Converter::new(&gpu, src_w, src_h, out_w, out_h, fps)?);
        let enc2 = encoder.clone();
        let st2 = stats.clone();
        // Last converted frame and its push state: Windows only captures when something changes, so
        // it is repeated to keep the frame rate steady (cheap: GPU encoder only, no capture/convert).
        type LastFrame = Arc<Mutex<Option<(Arc<SendCom<ID3D11Texture2D>>, HeartbeatState)>>>;
        let last: LastFrame = Arc::new(Mutex::new(None));
        let last2 = last.clone();
        let g = gpu.clone();
        let mut prio_set = false;
        let on_frame = Box::new(move |tex: &ID3D11Texture2D, t: i64| {
            if !prio_set {
                crate::prio::streaming("Capture");
                prio_set = true;
            }
            st2.captured.fetch_add(1, Relaxed);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut desc) };
            if desc.Width < 2 || desc.Height < 2 {
                return;
            }
            let mut c = conv.lock().unwrap();
            if desc.Width != c.in_w || desc.Height != c.in_h {
                match Converter::new(&g, desc.Width, desc.Height, out_w, out_h, fps) {
                    Ok(n) => *c = n,
                    Err(e) => {
                        eprintln!("[pipeline] resize falhou: {e:#}");
                        return;
                    }
                }
            }
            match c.convert(tex) {
                Ok(Some(nv12)) => {
                    // Pushed under the lock: a repeat must never land after a newer frame, and
                    // consecutive frames must stay at least 1 RTP tick (90 kHz) apart.
                    let mut l = last2.lock().unwrap();
                    let next = HeartbeatState::on_capture(
                        l.as_ref().map(|(_, s)| *s),
                        t,
                        crate::rtc::qpc_now_100ns(),
                    );
                    *l = Some((nv12.clone(), next));
                    enc2.push(nv12, next.media_ts);
                }
                Ok(None) => {
                    // Every ring texture is still in use by the encoder: drop without overwriting.
                    enc2.dropped.fetch_add(1, Relaxed);
                }
                Err(e) => eprintln!("[pipeline] convert: {e:#}"),
            }
        });
        let capture = Capture::start(&gpu, src, fps, cursor, on_frame)?;
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cur_fps = Arc::new(AtomicU32::new(fps));
        let (stop2, enc3, fps2) = (stop.clone(), encoder.clone(), cur_fps.clone());
        let heartbeat = std::thread::Builder::new()
            .name("instscreen-heartbeat".into())
            .spawn(move || {
                crate::prio::streaming("Capture");
                while !stop2.load(Relaxed) {
                    let fps = fps2.load(Relaxed).max(1);
                    std::thread::park_timeout(std::time::Duration::from_secs(1) / (fps * 4));
                    if stop2.load(Relaxed) {
                        break;
                    }
                    let mut g = last.lock().unwrap();
                    if let Some((tex, state)) = g.as_mut()
                        && let Some(ts) = state.poll_repeat(crate::rtc::qpc_now_100ns(), fps)
                    {
                        enc3.push(tex.clone(), ts);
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
