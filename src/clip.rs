//! Plays a downloaded video (mp4, mov, wmv...) inside the chat, with pause, seek and volume: Media Foundation's Source Reader decodes it
//! to RGB frames (for an egui texture) and float PCM (to the speakers), paced by the wall clock.

use anyhow::{Context, Result, bail};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{HSTRING, Interface};

use crate::audio::ComGuard;
use crate::encoder::MfGuard;
use crate::playback::{Playback, Tuning};

/// RGBA picture: (width, height, pixels).
pub type Frame = (usize, usize, Vec<u8>);

/// Audio is handed to the speakers this early, so it comes out with its picture.
const LEAD: Duration = Duration::from_millis(120);
const LEAD_100NS: i64 = 120 * 10_000;
const OUT: Tuning = Tuning {
    target_ms: 60,
    max_ms: 600,
    device_ms: 20,
};

/// What the UI and the player thread share.
#[derive(Default)]
struct Shared {
    frame: Mutex<Option<Frame>>,
    error: Mutex<Option<String>>,
    stop: AtomicBool,
    done: AtomicBool,
    paused: AtomicBool,
    /// Jump here (ms) on the next loop turn.
    seek: Mutex<Option<u64>>,
    pos_ms: AtomicU64,
    dur_ms: AtomicU64,
}

pub struct Clip {
    sh: Arc<Shared>,
    /// 0..1 as f32 bits, read by the speakers on every buffer fill.
    pub volume: Arc<AtomicU32>,
}

impl Clip {
    pub fn play(path: std::path::PathBuf, ctx: eframe::egui::Context, volume: f32) -> Self {
        let sh = Arc::new(Shared::default());
        let volume = Arc::new(AtomicU32::new(volume.to_bits()));
        let (s, vol) = (sh.clone(), volume.clone());
        let _ = std::thread::Builder::new()
            .name("instscreen-video".into())
            .spawn(move || {
                if let Err(e) = run(&path, &s, vol, &ctx) {
                    let msg = format!("{e:#}");
                    eprintln!("video {}: {msg}", path.display());
                    if let Ok(mut err) = s.error.lock() {
                        *err = Some(msg);
                    }
                }
                s.done.store(true, Relaxed);
                ctx.request_repaint();
            });
        Self { sh, volume }
    }

    /// The newest picture not drawn yet.
    pub fn take(&self) -> Option<Frame> {
        self.sh.frame.lock().ok()?.take()
    }

    /// Playback/codec error, if opening or decoding failed.
    pub fn error(&self) -> Option<String> {
        self.sh.error.lock().ok()?.clone()
    }

    pub fn finished(&self) -> bool {
        self.sh.done.load(Relaxed)
    }

    pub fn paused(&self) -> bool {
        self.sh.paused.load(Relaxed)
    }

    pub fn set_paused(&self, p: bool) {
        self.sh.paused.store(p, Relaxed);
    }

    /// (position, duration) in seconds; duration 0 while unknown.
    pub fn times(&self) -> (f32, f32) {
        let ms = |a: &AtomicU64| a.load(Relaxed) as f32 / 1000.0;
        (ms(&self.sh.pos_ms), ms(&self.sh.dur_ms))
    }

    pub fn seek(&self, secs: f32) {
        let ms = (secs.max(0.0) * 1000.0) as u64;
        self.sh.pos_ms.store(ms, Relaxed);
        if let Ok(mut s) = self.sh.seek.lock() {
            *s = Some(ms);
        }
    }
}

impl Drop for Clip {
    fn drop(&mut self) {
        self.sh.stop.store(true, Relaxed);
    }
}

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;

enum ReadOut {
    Sample(i64, IMFSample),
    FormatChanged,
    Eof,
}

/// Next sample of one stream.
fn read(r: &IMFSourceReader, stream: u32) -> Result<ReadOut> {
    loop {
        let (mut flags, mut ts, mut s) = (0u32, 0i64, None);
        unsafe {
            r.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut s))
                .context("erro lendo quadro do vídeo")?;
        }
        if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            bail!("erro no decodificador de mídia");
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            return Ok(ReadOut::Eof);
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            return Ok(ReadOut::FormatChanged);
        }
        if let Some(s) = s {
            return Ok(ReadOut::Sample(ts, s));
        }
    }
}

fn query_video_format(r: &IMFSourceReader) -> Result<(usize, usize, i32)> {
    unsafe {
        let mt = r.GetCurrentMediaType(VIDEO)?;
        let size = mt.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (w, h) = ((size >> 32) as usize, (size & 0xffff_ffff) as usize);
        if w == 0 || h == 0 {
            bail!("dimensões de vídeo inválidas ({w}x{h})");
        }
        let stride = mt
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|s| s as i32)
            .unwrap_or((w * 4) as i32);
        Ok((w, h, stride))
    }
}

fn decode_video_sample(s: &IMFSample, w: usize, h: usize, default_stride: i32) -> Result<Vec<u8>> {
    unsafe {
        let buf = s.ConvertToContiguousBuffer()?;
        match buf.cast::<IMF2DBuffer>() {
            Ok(b2) => {
                let (mut p, mut pitch) = (std::ptr::null_mut(), 0i32);
                b2.Lock2D(&mut p, &mut pitch)?;
                let px = if !p.is_null() {
                    copy_bgrx(p, pitch as isize, w, h)
                } else {
                    vec![]
                };
                let _ = b2.Unlock2D();
                Ok(px)
            }
            Err(_) => {
                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                buf.Lock(&mut p, None, Some(&mut len))?;
                let stride = if default_stride != 0 {
                    default_stride as isize
                } else {
                    (w * 4) as isize
                };
                let abs_stride = stride.unsigned_abs();
                let need = abs_stride.saturating_mul(h);
                let px = if !p.is_null() && abs_stride >= w * 4 && (len as usize) >= need {
                    let start = if stride < 0 {
                        p.add((h - 1) * abs_stride)
                    } else {
                        p
                    };
                    copy_bgrx(start, stride, w, h)
                } else {
                    vec![]
                };
                let _ = buf.Unlock();
                Ok(px)
            }
        }
    }
}

fn read_video(
    r: &IMFSourceReader,
    w: &mut usize,
    h: &mut usize,
    stride: &mut i32,
) -> Result<Option<(i64, IMFSample)>> {
    for _ in 0..8 {
        match read(r, VIDEO)? {
            ReadOut::Sample(ts, s) => return Ok(Some((ts, s))),
            ReadOut::Eof => return Ok(None),
            ReadOut::FormatChanged => {
                (*w, *h, *stride) = query_video_format(r)?;
            }
        }
    }
    Ok(None)
}

fn read_audio(
    r: &IMFSourceReader,
    ch: &mut usize,
    rate: &mut u32,
) -> Option<(i64, IMFSample)> {
    for _ in 0..8 {
        match read(r, AUDIO).ok()? {
            ReadOut::Sample(ts, s) => return Some((ts, s)),
            ReadOut::Eof => return None,
            ReadOut::FormatChanged => unsafe {
                if let Ok(t) = r.GetCurrentMediaType(AUDIO) {
                    if let Ok(c) = t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) {
                        *ch = c.max(1) as usize;
                    }
                    if let Ok(sr) = t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) {
                        *rate = sr.max(1);
                    }
                }
            },
        }
    }
    None
}

fn run(
    path: &std::path::Path,
    sh: &Shared,
    volume: Arc<AtomicU32>,
    ctx: &eframe::egui::Context,
) -> Result<()> {
    crate::prio::below_normal("Audio");
    let _com = ComGuard::init();
    let _mf = MfGuard::init()?;
    let (frame, stop) = (&sh.frame, &sh.stop);
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.context("atributos")?;
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        let r = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs)
            .context("vídeo ilegível")?;

        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        r.SetCurrentMediaType(VIDEO, None, &t)
            .context("formato de vídeo não suportado")?;
        let (mut w, mut h, mut stride) = query_video_format(&r)?;

        // A clip without sound (or an unreadable track) still plays, silently.
        let a = MFCreateMediaType()?;
        a.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        a.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
        let mut sound = r.SetCurrentMediaType(AUDIO, None, &a).ok().and_then(|_| {
            let t = r.GetCurrentMediaType(AUDIO).ok()?;
            let ch = t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).ok()?.max(1) as usize;
            let rate = t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).ok()?.max(1);
            let out = Playback::start(volume, OUT).ok()?;
            Some((ch, rate, out, Resampler::default()))
        });

        if let Ok(d) = r.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION) {
            sh.dur_ms.store(u64::try_from(&d).unwrap_or(0) / 10_000, Relaxed);
        }
        // Anchor pair (wall time, media ts in 100ns) avoids Instant subtraction underflow on seek.
        let mut anchor_wall = Instant::now();
        let mut anchor_ts = 0i64;
        let mut v = read_video(&r, &mut w, &mut h, &mut stride)?;
        let mut au = sound
            .as_mut()
            .and_then(|(ch, rate, _, _)| read_audio(&r, ch, rate));
        // After a seek: sound before here is skipped (the reader lands on the keyframe before).
        let mut skip_to = 0i64;
        // Reusable audio scratch buffers (zero heap allocations per audio packet).
        let mut pcm_in: Vec<f32> = Vec::with_capacity(4096);
        let mut pcm_out: Vec<f32> = Vec::with_capacity(4096);
        while !stop.load(Relaxed) {
            let jump = sh.seek.lock().ok().and_then(|mut s| s.take());
            if let Some(ms) = jump {
                let ts = (ms as i64).saturating_mul(10_000);
                if r.SetCurrentPosition(&windows::core::GUID::zeroed(), &PROPVARIANT::from(ts))
                    .is_ok()
                {
                    if let Some((_, _, out, rs)) = &mut sound {
                        out.remove(0);
                        rs.reset();
                    }
                    v = read_video(&r, &mut w, &mut h, &mut stride)?;
                    au = sound
                        .as_mut()
                        .and_then(|(ch, rate, _, _)| read_audio(&r, ch, rate));
                    skip_to = ts;
                    anchor_wall = Instant::now();
                    anchor_ts = ts;
                    // Emit the landed frame right away so scrubbing while paused updates the picture.
                    if let Some((vts, ref vs)) = v {
                        if let Ok(rgba) = decode_video_sample(vs, w, h, stride)
                            && !rgba.is_empty()
                        {
                            sh.pos_ms.store(vts.max(0) as u64 / 10_000, Relaxed);
                            if let Ok(mut f) = frame.lock() {
                                *f = Some((w, h, rgba));
                            }
                            ctx.request_repaint();
                        }
                        v = read_video(&r, &mut w, &mut h, &mut stride)?;
                    }
                }
                continue;
            }
            if sh.paused.load(Relaxed) {
                if let Some((_, _, out, _)) = &sound {
                    out.remove(0);
                }
                let t = Instant::now();
                std::thread::sleep(Duration::from_millis(30));
                anchor_wall += t.elapsed();
                continue;
            }
            // Whichever is due first: the next picture, or the next bit of sound (LEAD early).
            let audio_first = match (&v, &au) {
                (None, None) => break,
                (Some(_), None) => false,
                (None, Some(_)) => true,
                (Some((tv, _)), Some((ta, _))) => ta.saturating_sub(LEAD_100NS) < *tv,
            };
            let ts = if audio_first {
                au.as_ref().unwrap().0
            } else {
                v.as_ref().unwrap().0
            };
            if audio_first && ts < skip_to {
                au = sound
                    .as_mut()
                    .and_then(|(ch, rate, _, _)| read_audio(&r, ch, rate));
                continue;
            }
            let target_100ns = if audio_first {
                ts.saturating_sub(LEAD_100NS)
            } else {
                ts
            };
            let delta_100ns = target_100ns.saturating_sub(anchor_ts);
            if delta_100ns > 0 {
                let due = anchor_wall + Duration::from_nanos((delta_100ns as u64).saturating_mul(100));
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait.min(Duration::from_millis(50)));
                    continue; // re-checks stop, pause, seek
                }
            }
            if audio_first {
                let (_, s) = au.take().unwrap();
                let buf = s.ConvertToContiguousBuffer()?;
                let (ch, rate, out, rs) = sound.as_mut().unwrap();
                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                buf.Lock(&mut p, None, Some(&mut len))?;
                pcm_in.clear();
                if !p.is_null() {
                    let bytes = std::slice::from_raw_parts(p, len as usize);
                    pcm_in.extend(
                        bytes
                            .chunks_exact(4)
                            .map(|b| f32::from_ne_bytes([b[0], b[1], b[2], b[3]])),
                    );
                }
                let _ = buf.Unlock();
                if !pcm_in.is_empty() {
                    rs.resample_48k_stereo_into(&pcm_in, *ch, *rate, &mut pcm_out);
                    out.push(&pcm_out);
                }
                au = read_audio(&r, ch, rate);
            } else {
                let (vts, s) = v.take().unwrap();
                let rgba = decode_video_sample(&s, w, h, stride)?;
                sh.pos_ms.store(vts.max(0) as u64 / 10_000, Relaxed);
                if !rgba.is_empty() {
                    if let Ok(mut f) = frame.lock() {
                        *f = Some((w, h, rgba));
                    }
                    ctx.request_repaint();
                }
                v = read_video(&r, &mut w, &mut h, &mut stride)?;
            }
        }
        if sound.is_some() && !stop.load(Relaxed) {
            std::thread::sleep(LEAD); // let the last bit of sound play out
        }
        Ok(())
    }
}

/// BGRX rows (`pitch` may be negative for bottom-up) -> RGBA (contiguous slice write for auto-SIMD).
unsafe fn copy_bgrx(p: *const u8, pitch: isize, w: usize, h: usize) -> Vec<u8> {
    let row_bytes = w * 4;
    let mut out = vec![0u8; row_bytes * h];
    for (y, dst_row) in out.chunks_exact_mut(row_bytes).enumerate() {
        let src_row = unsafe { std::slice::from_raw_parts(p.offset(y as isize * pitch), row_bytes) };
        for (dst, src) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(4)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 255;
        }
    }
    out
}

/// Downmix one interleaved frame of `ch` channels into stereo (L, R).
#[inline]
fn downmix_frame(pcm: &[f32], f: usize, ch: usize) -> (f32, f32) {
    let base = f * ch;
    match ch {
        0 => (0.0, 0.0),
        1 => {
            let s = pcm[base];
            (s, s)
        }
        2 => (pcm[base], pcm[base + 1]),
        3..=5 => {
            // FL, FR, FC, [LFE, ...]
            let c = pcm[base + 2] * 0.707_106_77;
            ((pcm[base] + c).clamp(-1.0, 1.0), (pcm[base + 1] + c).clamp(-1.0, 1.0))
        }
        _ => {
            // 5.1+ standard WAV/MF order: FL, FR, FC, LFE, BL/SL, BR/SR
            let c = pcm[base + 2] * 0.707_106_77;
            let sl = pcm[base + 4] * 0.5;
            let sr = pcm[base + 5] * 0.5;
            (
                (pcm[base] + c + sl).clamp(-1.0, 1.0),
                (pcm[base + 1] + c + sr).clamp(-1.0, 1.0),
            )
        }
    }
}

/// Stateful linear resampler to 48 kHz stereo using exact rational phase (zero drift).
#[derive(Default)]
struct Resampler {
    /// Next output sample position in units of `1 / 48_000` input frames.
    phase_num: u64,
    last_rate: u32,
}

impl Resampler {
    fn reset(&mut self) {
        self.phase_num = 0;
    }

    fn resample_48k_stereo_into(&mut self, pcm: &[f32], ch: usize, rate: u32, out: &mut Vec<f32>) {
        out.clear();
        let ch = ch.max(1);
        let frames = pcm.len() / ch;
        if frames == 0 {
            return;
        }
        let rate = rate.max(1);
        if self.last_rate != rate {
            self.phase_num = 0;
            self.last_rate = rate;
        }
        const OUT_RATE: u64 = 48_000;
        let step = rate as u64;
        let limit = frames as u64 * OUT_RATE;
        let est = limit.saturating_sub(self.phase_num).div_ceil(step) as usize * 2;
        out.reserve(est);
        let mut pos = self.phase_num;
        while pos < limit {
            let i0 = (pos / OUT_RATE) as usize;
            let i1 = (i0 + 1).min(frames - 1);
            let frac = (pos % OUT_RATE) as f32 / OUT_RATE as f32;
            let (l0, r0) = downmix_frame(pcm, i0, ch);
            let (l1, r1) = downmix_frame(pcm, i1, ch);
            out.push(l0 + (l1 - l0) * frac);
            out.push(r0 + (r1 - r0) * frac);
            pos += step;
        }
        self.phase_num = pos - limit;
    }
}

/// Stateless helper for tests and one-shot conversions.
#[cfg(test)]
fn to_48k_stereo(pcm: &[f32], ch: usize, rate: u32) -> Vec<f32> {
    let mut out = Vec::new();
    Resampler::default().resample_48k_stereo_into(pcm, ch, rate, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample() {
        assert_eq!(to_48k_stereo(&[1.0, 2.0], 1, 48_000), vec![1.0, 1.0, 2.0, 2.0]);
        assert_eq!(to_48k_stereo(&[0.5; 441 * 2], 2, 44_100).len(), 480 * 2);
        assert!(to_48k_stereo(&[], 2, 44_100).is_empty());
    }

    #[test]
    #[ignore = "toca o mp4 em INSTSCREEN_MP4"]
    fn plays_file() {
        let path = std::env::var("INSTSCREEN_MP4").unwrap().into();
        let c = Clip::play(path, eframe::egui::Context::default(), 1.0);
        std::thread::sleep(Duration::from_millis(500));
        let (_, dur) = c.times();
        assert!(dur > 1.0, "duração {dur}");
        // Pause holds the position; a seek near the end jumps there.
        c.set_paused(true);
        std::thread::sleep(Duration::from_millis(100));
        let held = c.times().0;
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(c.times().0, held);
        c.seek(dur - 1.0);
        c.set_paused(false);
        std::thread::sleep(Duration::from_millis(300));
        assert!(c.times().0 >= dur - 3.0, "seek: {:?}", c.times());
        let mut frames = 0;
        while !c.finished() {
            if let Some((w, h, px)) = c.take() {
                assert_eq!(px.len(), w * h * 4);
                frames += 1;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        eprintln!("{frames} quadros");
        assert!(frames > 5);
    }
}
