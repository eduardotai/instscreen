//! capture (WGC) -> GPU convert (NV12) -> hardware encoder, all on the GPU.

use anyhow::Result;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D};

use crate::capture::{Capture, Source};
use crate::encoder::{EncodedFrame, Encoder, EncoderConfig};
use crate::gpu::{Converter, Gpu, SendCom, fit_size};
use crate::stats::Stats;

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Preset {
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
}

impl Preset {
    pub const ALL: [(&'static str, Preset); 4] = [
        (
            "720p · 30",
            Preset {
                height: 720,
                fps: 30,
                kbps: 2500,
            },
        ),
        (
            "720p · 60",
            Preset {
                height: 720,
                fps: 60,
                kbps: 4000,
            },
        ),
        (
            "1080p · 60",
            Preset {
                height: 1080,
                fps: 60,
                kbps: 6000,
            },
        ),
        (
            "1440p · 60",
            Preset {
                height: 1440,
                fps: 60,
                kbps: 10000,
            },
        ),
    ];
}

pub struct VideoPipeline {
    // Field order = drop order: stop capture + heartbeat first, then drain the encoder.
    capture: Capture,
    heartbeat: Option<std::thread::JoinHandle<()>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    pub encoder: Arc<Encoder>,
    pub stats: Arc<Stats>,
    pub out_w: u32,
    pub out_h: u32,
}

/// Static screen: repeat the last frame at 5 fps (cheap: GPU encoder only, no capture/convert).
const HEARTBEAT_100NS: i64 = 2_000_000;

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
        // Last converted frame: re-sent when the screen is static so new viewers still get a keyframe.
        let last: Arc<Mutex<Option<(Arc<SendCom<ID3D11Texture2D>>, i64)>>> =
            Arc::new(Mutex::new(None));
        let last_ts = Arc::new(AtomicI64::new(0));
        let last2 = last.clone();
        let last_ts2 = last_ts.clone();
        let g = gpu.clone();
        let mut prio_set = false;
        let on_frame = Box::new(move |tex: &ID3D11Texture2D, t: i64| {
            if !prio_set {
                crate::prio::below_normal("Capture");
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
                    last_ts2.store(t, Relaxed);
                    *last2.lock().unwrap() = Some((nv12.clone(), t));
                    enc2.push(nv12, t);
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
        let (stop2, enc3) = (stop.clone(), encoder.clone());
        let heartbeat = std::thread::Builder::new()
            .name("instscreen-heartbeat".into())
            .spawn(move || {
                crate::prio::below_normal("Capture");
                while !stop2.load(Relaxed) {
                    std::thread::park_timeout(std::time::Duration::from_millis(100));
                    if stop2.load(Relaxed) {
                        break;
                    }
                    let lt = last_ts.load(Relaxed);
                    if lt == 0 {
                        continue;
                    }
                    let now = crate::rtc::qpc_now_100ns();
                    if now - lt <= HEARTBEAT_100NS {
                        continue;
                    }
                    let mut g = last.lock().unwrap();
                    if let Some((tex, t)) = g.as_mut() {
                        if now - *t > HEARTBEAT_100NS {
                            *t = now;
                            last_ts.store(now, Relaxed);
                            enc3.push(tex.clone(), now);
                        }
                    }
                }
            })?;
        Ok(Self {
            capture,
            heartbeat: Some(heartbeat),
            stop,
            encoder,
            stats,
            out_w,
            out_h,
        })
    }

    pub fn set_fps(&self, fps: u32) {
        self.capture.set_fps(fps);
    }

    pub fn set_cursor(&self, on: bool) {
        self.capture.set_cursor(on);
    }

    pub fn source_closed(&self) -> bool {
        self.capture.closed.load(Relaxed)
    }

    pub fn dropped(&self) -> u64 {
        self.encoder.dropped.load(Relaxed)
    }
}
