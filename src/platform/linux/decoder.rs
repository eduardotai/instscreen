//! Linux H.264 decoder: Annex B access units -> NV12 in memory. Backend: VA-API through
//! GStreamer (`vah264dec`) when available, else the bundled Cisco openh264 (software). Portable
//! picture types live in `crate::media::decoder`; selection, the plane copy and the failure
//! state machine are pure code in `crate::media::vdec`.
//!
//! Override with `INSTSCREEN_DECODER=openh264|vaapi`. The VA path is latency tolerant: each
//! `decode` call pushes one access unit and delivers every picture that is ready, which may be
//! zero (parser / reorder delay) or several. It blocks briefly for output only while the decoder
//! has been answering pushes, so a live 1:1 stream keeps minimal latency. If the pipeline cannot
//! start, or fails repeatedly before ever producing a picture, the decoder switches to openh264
//! for good.

pub(crate) use crate::media::decoder::*;

use crate::gst::gst_init;
use crate::media::vdec::{
    DecBackend, DecOverride, FailTracker, OutputWatch, VA_DECODE_LAUNCH, copy_nv12_planes, has_idr,
    select_decoder,
};
use anyhow::{Result, anyhow};
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use openh264::OpenH264API;
use openh264::decoder::{Decoder as OhDecoder, DecoderConfig, Flush};
use openh264::formats::YUVSource;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long one `decode` call waits for output after a push while the decoder has been
/// answering pushes (steady state).
const VA_WAIT: Duration = Duration::from_millis(20);
/// First access unit on a fresh pipeline: the VA device may still be warming up. Not an error
/// when nothing comes out (a delaying decoder holds the first picture back).
const VA_FIRST_WAIT: Duration = Duration::from_millis(150);

enum Engine {
    Va(Box<VaDecoder>),
    Soft(OhDecoder),
}

pub struct Decoder {
    engine: Engine,
    pool: Nv12Pool,
}

fn soft_decoder() -> Result<OhDecoder> {
    // `num_threads` is deliberately left unset: openh264 documents it as crashing.
    let cfg = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
    OhDecoder::with_api_config(OpenH264API::from_source(), cfg)
        .map_err(|e| anyhow!("decoder H.264 indisponível: {e}"))
}

fn has_va_decoder() -> bool {
    gst_init().is_ok() && gst::ElementFactory::find("vah264dec").is_some()
}

impl Decoder {
    pub fn new() -> Result<Self> {
        Self::with_override(DecOverride::from_env())
    }

    /// Like [`Decoder::new`] with an explicit backend override (tests, smoke runs).
    pub(crate) fn with_override(ov: DecOverride) -> Result<Self> {
        let pool: Nv12Pool = Arc::new(Mutex::new(Vec::with_capacity(4)));
        let want = select_decoder(ov, ov != DecOverride::OpenH264 && has_va_decoder());
        let engine = match want {
            DecBackend::Vaapi => match VaDecoder::new() {
                Ok(v) => Engine::Va(Box::new(v)),
                Err(e) => {
                    eprintln!("[decoder] vah264dec indisponível: {e:#}; usando OpenH264");
                    Engine::Soft(soft_decoder()?)
                }
            },
            DecBackend::OpenH264 => Engine::Soft(soft_decoder()?),
        };
        eprintln!(
            "[decoder] {}",
            match engine {
                Engine::Va(_) => DecBackend::Vaapi,
                Engine::Soft(_) => DecBackend::OpenH264,
            }
            .display_name()
        );
        Ok(Self { engine, pool })
    }

    #[cfg(test)]
    pub(crate) fn backend(&self) -> DecBackend {
        match self.engine {
            Engine::Va(_) => DecBackend::Vaapi,
            Engine::Soft(_) => DecBackend::OpenH264,
        }
    }

    /// Feeds one access unit; calls `on_frame` for every picture that comes out. An `Err` means
    /// the stream is damaged or has not started at a keyframe: the caller should request one.
    pub fn decode(&mut self, au: &[u8], mut on_frame: impl FnMut(Nv12)) -> Result<()> {
        if let Engine::Va(va) = &mut self.engine {
            match va.decode(au, &self.pool, &mut on_frame) {
                VaOutcome::Done => return Ok(()),
                VaOutcome::Err(e) => return Err(e),
                VaOutcome::GiveUp(e) => {
                    eprintln!("[decoder] vah264dec falhou repetidamente ({e:#}); usando OpenH264");
                    self.engine = Engine::Soft(soft_decoder()?);
                    return Err(e);
                }
            }
        }
        let Engine::Soft(oh) = &mut self.engine else {
            return Ok(());
        };
        let pic = oh
            .decode(au)
            .map_err(|e| anyhow!("falha ao decodificar H.264: {e}"))?;
        let Some(pic) = pic else {
            return Ok(());
        };
        on_frame(soft_to_nv12(&self.pool, &pic)?);
        Ok(())
    }
}

/// openh264 picture -> NV12 in a pooled buffer.
fn soft_to_nv12(pool: &Nv12Pool, pic: &impl YUVSource) -> Result<Nv12> {
    let (w, h) = pic.dimensions();
    let (ys, us, vs) = pic.strides();
    let mut data = take_buf(pool);
    let (stride, rows) = i420_to_nv12(w, h, pic.y(), ys, pic.u(), pic.v(), us.max(vs), &mut data);
    if stride == 0 || rows == 0 {
        return Err(anyhow!("quadro H.264 com dimensões inválidas"));
    }
    Ok(Nv12 {
        w: w as u32,
        h: h as u32,
        stride: stride as u32,
        rows: rows as u32,
        data,
        pool: Some(pool.clone()),
    })
}

fn take_buf(pool: &Nv12Pool) -> Vec<u8> {
    pool.lock()
        .ok()
        .and_then(|mut p| p.pop())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// VA-API (GStreamer) engine
// ---------------------------------------------------------------------------------------------

enum VaOutcome {
    Done,
    Err(anyhow::Error),
    /// Too many failures in a row: the caller replaces this engine with the software decoder.
    GiveUp(anyhow::Error),
}

struct VaDecoder {
    pipe: VaPipe,
    fails: FailTracker,
    /// Waiting for an IDR: nothing can be decoded before one (fresh start, restart, error).
    need_key: bool,
    got_frame: bool,
    pts: u64,
    watch: OutputWatch,
    /// Monotonic reference for the watch.
    epoch: Instant,
}

struct VaPipe {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
}

impl VaPipe {
    fn new() -> Result<Self> {
        gst_init()?;
        let pipeline = gst::parse::launch(VA_DECODE_LAUNCH)
            .map_err(|e| anyhow!("pipeline vah264dec: {e}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("descrição não é um pipeline"))?;
        let by_name = |n: &str| {
            pipeline
                .by_name(n)
                .ok_or_else(|| anyhow!("elemento {n} ausente"))
        };
        let src = by_name("src")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow!("src não é AppSrc"))?;
        let sink = by_name("out")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("out não é AppSink"))?;
        let dec = by_name("dec")?;
        // Emit pictures as soon as they are decoded (no DPB bumping delay) and never drop on QoS.
        if dec.find_property("compliance").is_some() {
            dec.set_property_from_str("compliance", "flexible");
        }
        if dec.find_property("qos").is_some() {
            dec.set_property_from_str("qos", "false");
        }
        let this = Self {
            pipeline,
            src,
            sink,
        };
        // On any error below `this` is dropped, which sets the pipeline to Null.
        this.pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| anyhow!("vah264dec não entrou em PLAYING: {e}"))?;
        let (res, _, _) = this.pipeline.state(gst::ClockTime::from_seconds(3));
        res.map_err(|e| anyhow!("vah264dec falhou ao iniciar: {e}"))?;
        Ok(this)
    }

    fn poll_error(&self) -> Option<String> {
        let bus = self.pipeline.bus()?;
        let msg = bus.pop_filtered(&[gst::MessageType::Error])?;
        match msg.view() {
            gst::MessageView::Error(e) => Some(format!(
                "{} ({})",
                e.error(),
                e.debug().map(|d| d.to_string()).unwrap_or_default()
            )),
            _ => None,
        }
    }
}

impl Drop for VaPipe {
    fn drop(&mut self) {
        let _ = self.src.end_of_stream();
        let _ = self.pipeline.set_state(gst::State::Null);
        // Bounded wait: never hang the caller on a wedged driver.
        let _ = self.pipeline.state(gst::ClockTime::from_seconds(2));
    }
}

impl VaDecoder {
    fn new() -> Result<Self> {
        Ok(Self {
            pipe: VaPipe::new()?,
            fails: FailTracker::default(),
            need_key: true,
            got_frame: false,
            pts: 0,
            watch: OutputWatch::default(),
            epoch: Instant::now(),
        })
    }

    /// Records a failure: restarts the pipeline (flush) and asks the caller for a keyframe, or
    /// gives up when the streak is too long.
    fn failed(&mut self, e: anyhow::Error) -> VaOutcome {
        self.need_key = true;
        self.watch.reset();
        self.pts = 0;
        // Only a decoder that never produced a picture is abandoned: once it has worked, a damaged
        // stream just restarts the pipeline and waits for the next keyframe.
        if !self.got_frame && self.fails.fail() {
            return VaOutcome::GiveUp(e);
        }
        match VaPipe::new() {
            Ok(p) => {
                self.pipe = p;
                VaOutcome::Err(e)
            }
            Err(e2) => VaOutcome::GiveUp(e2.context(e)),
        }
    }

    fn decode(&mut self, au: &[u8], pool: &Nv12Pool, on_frame: &mut impl FnMut(Nv12)) -> VaOutcome {
        let idr = has_idr(au);
        if self.need_key && !idr {
            return VaOutcome::Err(anyhow!("aguardando quadro-chave H.264"));
        }
        if idr {
            self.need_key = false;
        }
        if let Some(err) = self.pipe.poll_error() {
            return self.failed(anyhow!("erro no pipeline vah264dec: {err}"));
        }
        self.watch.begin(self.epoch.elapsed());
        let mut buffer = gst::Buffer::from_slice(au.to_vec());
        if let Some(b) = buffer.get_mut() {
            b.set_pts(gst::ClockTime::from_nseconds(self.pts));
        }
        self.pts += 16_666_667;
        if let Err(e) = self.pipe.src.push_buffer(buffer) {
            return self.failed(anyhow!("push_buffer: {e:?}"));
        }
        let mut wait = if self.watch.is_fresh() {
            VA_FIRST_WAIT
        } else if self.watch.should_wait() {
            VA_WAIT
        } else {
            Duration::ZERO
        };
        let mut emitted = 0u32;
        while let Some(sample) = self
            .pipe
            .sink
            .try_pull_sample(gst::ClockTime::from_nseconds(wait.as_nanos() as u64))
        {
            wait = Duration::ZERO;
            match sample_to_nv12(&sample, pool) {
                Ok(f) => {
                    emitted += 1;
                    on_frame(f);
                }
                Err(e) => return self.failed(e),
            }
        }
        let silent = self.watch.on_push(emitted, self.epoch.elapsed());
        if emitted > 0 {
            self.fails.ok();
            self.got_frame = true;
            return VaOutcome::Done;
        }
        if let Some(err) = self.pipe.poll_error() {
            return self.failed(anyhow!("erro no pipeline vah264dec: {err}"));
        }
        if silent {
            return self.failed(anyhow!(
                "vah264dec não produziu imagens após várias unidades"
            ));
        }
        // No picture yet is not an error: the decoder may be holding frames back.
        VaOutcome::Done
    }
}

fn sample_to_nv12(sample: &gst::Sample, pool: &Nv12Pool) -> Result<Nv12> {
    let buf = sample
        .buffer()
        .ok_or_else(|| anyhow!("amostra sem buffer"))?;
    let caps = sample.caps().ok_or_else(|| anyhow!("amostra sem caps"))?;
    let info = gst_video::VideoInfo::from_caps(caps)?;
    let vf = gst_video::VideoFrameRef::from_buffer_ref_readable(buf, &info)
        .map_err(|e| anyhow!("quadro não legível pela CPU: {e}"))?;
    let strides = vf.plane_stride();
    let (ys, uvs) = (
        usize::try_from(strides[0]).unwrap_or(0),
        usize::try_from(strides[1]).unwrap_or(0),
    );
    let y = vf.plane_data(0).map_err(|e| anyhow!("plano Y: {e}"))?;
    let uv = vf.plane_data(1).map_err(|e| anyhow!("plano UV: {e}"))?;
    let (w, h) = (info.width() as usize, info.height() as usize);
    let mut data = take_buf(pool);
    let (stride, rows) = copy_nv12_planes(y, ys, uv, uvs, w, h, &mut data)?;
    Ok(Nv12 {
        w: w as u32,
        h: h as u32,
        stride: stride as u32,
        rows: rows as u32,
        data,
        pool: Some(pool.clone()),
    })
}

/// Converts planar I420 into the NV12 layout the renderer expects: a Y plane of
/// `stride * rows` bytes followed by an interleaved UV plane of `stride * rows / 2` bytes.
/// `stride` and `rows` are the visible size rounded up to even (so odd sizes stay valid);
/// the padding is zero luma / neutral chroma. Never indexes out of bounds: short or missing
/// source rows are padded too. Returns `(stride, rows)`, or `(0, 0)` for an empty picture.
#[allow(clippy::too_many_arguments)]
pub(crate) fn i420_to_nv12(
    w: usize,
    h: usize,
    y: &[u8],
    y_stride: usize,
    u: &[u8],
    v: &[u8],
    uv_stride: usize,
    out: &mut Vec<u8>,
) -> (usize, usize) {
    out.clear();
    if w == 0 || h == 0 || w > (1 << 15) || h > (1 << 15) {
        return (0, 0);
    }
    let stride = (w + 1) & !1;
    let rows = (h + 1) & !1;
    let (cw, ch) = (stride / 2, rows / 2);
    out.resize(stride * rows * 3 / 2, 0);
    let (yp, uvp) = out.split_at_mut(stride * rows);
    for r in 0..h {
        let src = y.get(r * y_stride..).unwrap_or(&[]);
        let n = w.min(src.len());
        yp[r * stride..r * stride + n].copy_from_slice(&src[..n]);
    }
    for r in 0..ch {
        let (ur, vr) = (
            u.get(r * uv_stride..).unwrap_or(&[]),
            v.get(r * uv_stride..).unwrap_or(&[]),
        );
        let row = &mut uvp[r * stride..(r + 1) * stride];
        for c in 0..cw {
            row[2 * c] = ur.get(c).copied().unwrap_or(128);
            row[2 * c + 1] = vr.get(c).copied().unwrap_or(128);
        }
    }
    (stride, rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn converts_even_picture_exactly() {
        // 4x2 picture: Y stride 6 (2 bytes of padding), chroma 2x1 stride 3.
        let y = [1, 2, 3, 4, 99, 99, 5, 6, 7, 8, 99, 99];
        let (u, v) = ([10, 11, 99], [20, 21, 99]);
        let mut out = Vec::new();
        let (s, r) = i420_to_nv12(4, 2, &y, 6, &u, &v, 3, &mut out);
        assert_eq!((s, r), (4, 2));
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8, 10, 20, 11, 21]);
    }

    #[test]
    fn odd_size_is_padded_to_even() {
        let y = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        let (u, v) = ([50, 51], [60, 61]);
        let mut out = Vec::new();
        let (s, r) = i420_to_nv12(3, 3, &y, 3, &u, &v, 2, &mut out);
        assert_eq!((s, r), (4, 4));
        assert_eq!(out.len(), 4 * 4 * 3 / 2);
        assert_eq!(&out[..4], &[1, 2, 3, 0]);
        assert_eq!(&out[12..16], &[0; 4]);
        assert_eq!(&out[16..20], &[50, 60, 51, 61]);
        // Missing chroma row is neutral.
        assert_eq!(&out[20..24], &[128; 4]);
    }

    #[test]
    fn empty_or_huge_is_rejected_and_short_input_is_safe() {
        let mut out = vec![1, 2, 3];
        assert_eq!(i420_to_nv12(0, 4, &[], 0, &[], &[], 0, &mut out), (0, 0));
        assert!(out.is_empty());
        assert_eq!(
            i420_to_nv12(1 << 20, 2, &[], 0, &[], &[], 0, &mut out),
            (0, 0)
        );
        let (s, r) = i420_to_nv12(8, 8, &[1, 2], 8, &[], &[], 4, &mut out);
        assert_eq!((s, r, out.len()), (8, 8, 96));
    }

    proptest! {
        #[test]
        fn prop_i420_to_nv12_layout(
            w in 1usize..40, h in 1usize..40, pad in 0usize..8, upad in 0usize..4, seed in any::<u8>(),
        ) {
            let ys = w + pad;
            let cw = w.div_ceil(2);
            let uvs = cw + upad;
            let ch = h.div_ceil(2);
            let y: Vec<u8> = (0..ys * h).map(|i| (i as u8).wrapping_add(seed)).collect();
            let u: Vec<u8> = (0..uvs * ch).map(|i| (i as u8).wrapping_mul(3).wrapping_add(seed)).collect();
            let v: Vec<u8> = (0..uvs * ch).map(|i| (i as u8).wrapping_mul(5).wrapping_add(seed)).collect();
            let mut out = Vec::new();
            let (s, r) = i420_to_nv12(w, h, &y, ys, &u, &v, uvs, &mut out);
            prop_assert_eq!(s % 2, 0);
            prop_assert_eq!(r % 2, 0);
            prop_assert!(s >= w && r >= h);
            prop_assert_eq!(out.len(), s * r * 3 / 2);
            for row in 0..h {
                prop_assert_eq!(&out[row * s..row * s + w], &y[row * ys..row * ys + w]);
            }
            for row in 0..ch {
                for c in 0..cw {
                    prop_assert_eq!(out[s * r + row * s + 2 * c], u[row * uvs + c]);
                    prop_assert_eq!(out[s * r + row * s + 2 * c + 1], v[row * uvs + c]);
                }
            }
            // The renderer's layout check accepts every output.
            prop_assert!(crate::video::nv12_upload_layout(w as u32, h as u32, s as u32, r as u32, out.len()).is_some());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn encode_decode_round_trip() {
        use openh264::encoder::{Encoder, EncoderConfig};
        use openh264::formats::YUVBuffer;
        let (w, h) = (64usize, 48usize);
        let mut enc =
            Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new()).unwrap();
        let mut dec = Decoder::with_override(DecOverride::OpenH264).unwrap();
        let mut frames = Vec::new();
        for n in 0..3u8 {
            let mut i420 = vec![128u8; w * h * 3 / 2];
            i420[..w * h].fill(180u8.saturating_add(n));
            let yuv = YUVBuffer::from_vec(i420, w, h);
            let au = enc.encode(&yuv).unwrap().to_vec();
            dec.decode(&au, |f| frames.push(f)).unwrap();
        }
        assert!(!frames.is_empty());
        for f in &frames {
            assert_eq!((f.w, f.h), (64, 48));
            assert_eq!(f.data.len(), (f.stride * f.rows * 3 / 2) as usize);
            let luma = f.data[(f.stride * 10 + 10) as usize];
            assert!((150..=210).contains(&luma), "luma {luma}");
        }
        // Dropped frames return their buffers to the pool for reuse.
        drop(frames);
        assert!(!dec.pool.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn garbage_returns_err_without_panic() {
        let mut dec = Decoder::with_override(DecOverride::OpenH264).unwrap();
        let mut got = 0;
        // A P-slice before any keyframe, then noise: errors or empty, never a panic.
        let _ = dec.decode(&[0, 0, 0, 1, 0x41, 0x9a, 0x00, 0x10, 0x20], |_| got += 1);
        let _ = dec.decode(&[0xff; 64], |_| got += 1);
        assert!(
            dec.decode(&[0, 0, 0, 1, 0x41, 1, 2, 3, 4, 5, 6, 7], |_| got += 1)
                .is_err()
        );
        assert_eq!(got, 0);
    }

    #[test]
    fn forced_software_backend_is_reported() {
        let dec = Decoder::with_override(DecOverride::OpenH264).unwrap();
        assert_eq!(dec.backend(), DecBackend::OpenH264);
    }

    #[test]
    fn forced_software_survives_garbage_streams() {
        let mut dec = Decoder::with_override(DecOverride::OpenH264).unwrap();
        for n in 0..64u8 {
            let junk: Vec<u8> = (0..200u32)
                .map(|i| (i as u8).wrapping_mul(n | 1).wrapping_add(n))
                .collect();
            let _ = dec.decode(&junk, |_| {});
            let _ = dec.decode(&[0, 0, 0, 1, 0x65, n, 1, 2, 3], |_| {});
            let _ = dec.decode(&[], |_| {});
        }
    }

    // -----------------------------------------------------------------------------------------
    // Live GPU tests (`just va-smoke`): need /dev/dri and gst-plugin-va.
    // -----------------------------------------------------------------------------------------

    use crate::encoder::{EncodedFrame, Encoder, EncoderConfig};
    use crate::media::venc::Override;

    fn luma_mean(y: &[u8], stride: usize, w: usize, h: usize) -> f64 {
        let mut sum = 0u64;
        for r in 0..h {
            sum += y[r * stride..r * stride + w]
                .iter()
                .map(|b| u64::from(*b))
                .sum::<u64>();
        }
        sum as f64 / (w * h) as f64
    }

    /// Encodes `n` frames of a live test pattern with the VA encoder. Returns each access unit
    /// with the luma mean of the source frame it came from.
    fn va_encode(w: u32, h: u32, n: usize, key_at: usize) -> Vec<(EncodedFrame, f64)> {
        use crate::capture::test_source::test_pattern;
        use gstreamer_video::prelude::*;
        gst_init().expect("gst init");
        let (tx, rx) = std::sync::mpsc::channel::<EncodedFrame>();
        let enc = Arc::new(
            Encoder::start_with(
                Override::Vaapi,
                EncoderConfig {
                    width: w,
                    height: h,
                    fps: 60,
                    bitrate: 8_000_000,
                },
                move |f| {
                    let _ = tx.send(f);
                },
            )
            .expect("encoder"),
        );
        let means = Arc::new(Mutex::new(Vec::<(i64, f64)>::new()));
        let (enc2, means2) = (enc.clone(), means.clone());
        let cap = test_pattern(
            w,
            h,
            60,
            false,
            "ball",
            Box::new(move |frame, t| {
                let idx = {
                    let mut g = means2.lock().expect("means");
                    if g.len() >= n {
                        return;
                    }
                    let Ok(vf) = gst_video::VideoFrameRef::from_buffer_ref_readable(
                        frame.buffer.as_ref(),
                        &frame.info,
                    ) else {
                        return;
                    };
                    let stride = vf.plane_stride()[0] as usize;
                    let m = luma_mean(
                        vf.plane_data(0).expect("plane"),
                        stride,
                        w as usize,
                        h as usize,
                    );
                    g.push((t, m));
                    g.len() - 1
                };
                if idx == key_at {
                    enc2.force_keyframe();
                }
                enc2.push(frame.clone(), t);
            }),
        )
        .expect("test pattern");
        let deadline = Instant::now() + Duration::from_secs(30);
        while means.lock().expect("means").len() < n && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(700));
        drop(cap);
        drop(enc);
        let means = means.lock().expect("means").clone();
        rx.try_iter()
            .map(|f| {
                let m = means
                    .iter()
                    .find(|(t, _)| *t == f.capture_time)
                    .map(|(_, m)| *m)
                    .expect("capture_time maps to a source frame");
                (f, m)
            })
            .collect()
    }

    struct Run {
        sizes: Vec<(u32, u32, u32, u32)>,
        means: Vec<f64>,
        calls_with_frame: usize,
        max_ms: f64,
        mean_ms: f64,
    }

    fn run_decoder(ov: DecOverride, aus: &[(EncodedFrame, f64)]) -> (Run, DecBackend) {
        let mut dec = Decoder::with_override(ov).expect("decoder");
        let backend = dec.backend();
        let mut run = Run {
            sizes: vec![],
            means: vec![],
            calls_with_frame: 0,
            max_ms: 0.0,
            mean_ms: 0.0,
        };
        let mut total = 0.0;
        for (i, (au, _)) in aus.iter().enumerate() {
            let t = Instant::now();
            let before = run.means.len();
            dec.decode(&au.data, |f| {
                assert_eq!(f.data.len(), (f.stride * f.rows * 3 / 2) as usize);
                run.sizes.push((f.w, f.h, f.stride, f.rows));
                run.means.push(luma_mean(
                    &f.data,
                    f.stride as usize,
                    f.w as usize,
                    f.h as usize,
                ));
            })
            .unwrap_or_else(|e| panic!("decode of AU {i} failed: {e:#}"));
            run.calls_with_frame += usize::from(run.means.len() > before);
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            total += ms;
            run.max_ms = run.max_ms.max(ms);
        }
        run.mean_ms = total / aus.len().max(1) as f64;
        (run, backend)
    }

    fn roundtrip_case(w: u32, h: u32, n: usize) {
        let aus = va_encode(w, h, n, 30);
        assert!(aus.len() >= n * 2 / 3, "only {} AUs", aus.len());
        assert!(aus[0].0.keyframe, "first AU is an IDR");
        assert!(
            aus.iter().filter(|a| a.0.keyframe).count() >= 2,
            "forced keyframe missing"
        );
        let (va, vb) = run_decoder(DecOverride::Vaapi, &aus);
        assert_eq!(vb, DecBackend::Vaapi, "VA decoder was not used");
        let (sw, _) = run_decoder(DecOverride::OpenH264, &aus);
        assert_eq!(va.means.len(), aus.len(), "VA must emit 1 picture per AU");
        assert_eq!(sw.means.len(), aus.len());
        let mut worst_src = 0f64;
        let mut worst_sw = 0f64;
        for (i, (_, src)) in aus.iter().enumerate() {
            assert_eq!(va.sizes[i].0, w);
            assert_eq!(va.sizes[i].1, h);
            assert_eq!(va.sizes[i].2, w, "stride");
            assert!(va.sizes[i].3 >= h, "rows");
            assert!((4.0..250.0).contains(&va.means[i]), "mean {}", va.means[i]);
            worst_src = worst_src.max((va.means[i] - src).abs());
            worst_sw = worst_sw.max((va.means[i] - sw.means[i]).abs());
        }
        println!(
            "{w}x{h} | AUs {:3} | VA out {:3} (calls w/ frame {:3}) | SW out {:3} | max|d src| {worst_src:5.2} | max|d SW| {worst_sw:5.2} | VA {:.2} ms avg {:.2} max | SW {:.2} ms avg",
            aus.len(),
            va.means.len(),
            va.calls_with_frame,
            sw.means.len(),
            va.mean_ms,
            va.max_ms,
            sw.mean_ms
        );
        assert!(
            va.calls_with_frame * 100 >= aus.len() * 95,
            "live latency: only {}/{} calls returned a picture",
            va.calls_with_frame,
            aus.len()
        );
        assert!(worst_src < 8.0, "VA mean vs source: {worst_src}");
        assert!(worst_sw < 3.0, "VA mean vs software: {worst_sw}");
    }

    #[test]
    #[ignore = "needs a VA-API GPU"]
    fn va_smoke_decode_roundtrip() {
        println!("size      | AUs | VA out | SW out | luma deltas | decode ms");
        roundtrip_case(1280, 720, 60);
        roundtrip_case(1920, 1080, 60);
    }

    #[test]
    #[ignore = "needs a VA-API GPU"]
    fn va_smoke_decode_resolution_change() {
        let a = va_encode(1280, 720, 20, 1000);
        let b = va_encode(640, 360, 20, 1000);
        let mut dec = Decoder::with_override(DecOverride::Vaapi).expect("decoder");
        assert_eq!(dec.backend(), DecBackend::Vaapi);
        let mut sizes = Vec::new();
        for (au, _) in a.iter().chain(b.iter()) {
            dec.decode(&au.data, |f| {
                assert_eq!(f.data.len(), (f.stride * f.rows * 3 / 2) as usize);
                sizes.push((f.w, f.h));
            })
            .expect("decode");
        }
        assert_eq!(sizes.len(), a.len() + b.len());
        assert_eq!(sizes[0], (1280, 720));
        assert_eq!(*sizes.last().expect("frames"), (640, 360));
        assert_eq!(dec.backend(), DecBackend::Vaapi, "must not fall back");
        println!(
            "resolution change ok: {} frames at 1280x720 then {} at 640x360",
            sizes.iter().filter(|s| s.0 == 1280).count(),
            sizes.iter().filter(|s| s.0 == 640).count()
        );
    }

    #[test]
    #[ignore = "needs a VA-API GPU"]
    fn va_smoke_decode_garbage_never_panics_and_recovers() {
        let aus = va_encode(640, 360, 15, 1000);
        let mut dec = Decoder::with_override(DecOverride::Vaapi).expect("decoder");
        // P-slice before any keyframe: must be an error (so the caller asks for an IDR).
        assert!(
            dec.decode(&[0, 0, 0, 1, 0x41, 0x9a, 0, 0x10, 0x20], |_| {})
                .is_err()
        );
        for n in 0..8u8 {
            let junk: Vec<u8> = (0..300u32)
                .map(|i| (i as u8).wrapping_mul(n | 1).wrapping_add(n))
                .collect();
            let _ = dec.decode(&junk, |_| {});
            let _ = dec.decode(&[0, 0, 0, 1, 0x65, n, 1, 2, 3, 4, 5, 6], |_| {});
        }
        // A real stream afterwards decodes (on VA, or on the software fallback).
        let mut got = 0;
        for (au, _) in &aus {
            let _ = dec.decode(&au.data, |_| got += 1);
        }
        println!(
            "after garbage: {got}/{} pictures, backend {:?}",
            aus.len(),
            dec.backend()
        );
        assert!(got >= aus.len() - 1, "stream did not recover: {got}");
    }
}
