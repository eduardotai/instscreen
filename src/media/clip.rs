//! Portable clip-player state and resampling helpers.

#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
#[cfg(any(windows, target_os = "linux", test))]
use std::time::{Duration, Instant};

/// RGBA picture: (width, height, pixels).
pub type Frame = (usize, usize, Vec<u8>);

/// What the UI and the player thread share.
#[derive(Default)]
pub(crate) struct Shared {
    pub(crate) frame: Mutex<Option<Frame>>,
    pub(crate) error: Mutex<Option<String>>,
    pub(crate) stop: AtomicBool,
    pub(crate) done: AtomicBool,
    pub(crate) paused: AtomicBool,
    /// Jump here (ms) on the next loop turn.
    pub(crate) seek: Mutex<Option<u64>>,
    pub(crate) pos_ms: AtomicU64,
    pub(crate) dur_ms: AtomicU64,
}

pub struct Clip {
    pub(crate) sh: Arc<Shared>,
    /// 0..1 as f32 bits, read by the speakers on every buffer fill.
    pub volume: Arc<AtomicU32>,
}

impl Clip {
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

#[cfg(any(windows, target_os = "linux", test))] // Windows + Linux backends (and tests)
/// Converts a seek position in milliseconds to 100-ns Media Foundation ticks without overflow.
pub(crate) fn seek_target_100ns(ms: u64) -> i64 {
    (ms as i64).saturating_mul(10_000)
}

#[cfg(any(windows, target_os = "linux", test))] // Windows + Linux backends (and tests)
/// Computes wall-clock deadline offset from `(anchor_wall, anchor_ts)` without Instant underflow.
pub(crate) fn schedule_due(
    anchor_wall: Instant,
    anchor_ts: i64,
    target_100ns: i64,
) -> Option<Instant> {
    let delta_100ns = target_100ns.saturating_sub(anchor_ts);
    if delta_100ns > 0 {
        Some(anchor_wall + Duration::from_nanos((delta_100ns as u64).saturating_mul(100)))
    } else {
        None
    }
}

#[cfg(any(windows, target_os = "linux", test))] // Windows + Linux backends (and tests)
/// Downmix one interleaved frame of `ch` channels into stereo (L, R).
#[inline]
pub(crate) fn downmix_frame(pcm: &[f32], f: usize, ch: usize) -> (f32, f32) {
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
            (
                (pcm[base] + c).clamp(-1.0, 1.0),
                (pcm[base + 1] + c).clamp(-1.0, 1.0),
            )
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

#[cfg(any(windows, target_os = "linux", test))] // Windows + Linux backends (and tests)
/// Stateful linear resampler to 48 kHz stereo using exact rational phase (zero drift).
#[derive(Default)]
pub(crate) struct Resampler {
    /// Next output sample position in units of `1 / 48_000` input frames.
    phase_num: u64,
    last_rate: u32,
}

#[cfg(any(windows, target_os = "linux", test))] // Windows + Linux backends (and tests)
impl Resampler {
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn reset(&mut self) {
        self.phase_num = 0;
    }

    pub(crate) fn resample_48k_stereo_into(
        &mut self,
        pcm: &[f32],
        ch: usize,
        rate: u32,
        out: &mut Vec<f32>,
    ) {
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

/// NV12 -> RGBA (alpha 255), limited ("TV") range. BT.709 for HD pictures (height >= 720), BT.601
/// below, the usual convention when the stream carries no explicit matrix. Layout as produced by
/// the decoders: Y plane `stride * rows` bytes, then interleaved UV with the same stride; only
/// the visible `w x h` is converted (stride padding and coded-height padding are cropped).
/// `None` when the dimensions or the buffer do not fit.
#[cfg(any(target_os = "linux", test))] // the Windows player gets RGB from Media Foundation
pub(crate) fn nv12_to_rgba(
    data: &[u8],
    w: usize,
    h: usize,
    stride: usize,
    rows: usize,
) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || w > (1 << 15) || h > (1 << 15) || stride < w || rows < h {
        return None;
    }
    let uv_off = stride.checked_mul(rows)?;
    let uv_rows = h.div_ceil(2);
    let need = uv_off.checked_add(stride.checked_mul(uv_rows)?)?;
    // Odd widths read a full UV pair for the last column.
    if data.len() < need || (w.div_ceil(2) * 2) > stride {
        return None;
    }
    // (Cr->R, Cb->G, Cr->G, Cb->B) in 8.8 fixed point.
    let (kr, kgu, kgv, kb) = if h >= 720 {
        (459, 55, 136, 541)
    } else {
        (409, 100, 208, 516)
    };
    let mut out = vec![0u8; w.checked_mul(h)?.checked_mul(4)?];
    for (y, dst_row) in out.chunks_exact_mut(w * 4).enumerate() {
        let yrow = &data[y * stride..y * stride + w];
        let uvrow = &data[uv_off + (y / 2) * stride..uv_off + (y / 2) * stride + w.div_ceil(2) * 2];
        for (x, (dst, &luma)) in dst_row
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(yrow)
            .enumerate()
        {
            let u = i32::from(uvrow[x & !1]) - 128;
            let v = i32::from(uvrow[(x & !1) + 1]) - 128;
            let c = 298 * (i32::from(luma) - 16);
            dst[0] = ((c + kr * v + 128) >> 8).clamp(0, 255) as u8;
            dst[1] = ((c - kgu * u - kgv * v + 128) >> 8).clamp(0, 255) as u8;
            dst[2] = ((c + kb * u + 128) >> 8).clamp(0, 255) as u8;
            dst[3] = 255;
        }
    }
    Some(out)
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
        assert_eq!(
            to_48k_stereo(&[1.0, 2.0], 1, 48_000),
            vec![1.0, 1.0, 2.0, 2.0]
        );
        assert_eq!(to_48k_stereo(&[0.5; 441 * 2], 2, 44_100).len(), 480 * 2);
        assert!(to_48k_stereo(&[], 2, 44_100).is_empty());
    }

    /// 2x2 NV12 picture (even sizes, no padding) of one colour.
    fn solid(y: u8, u: u8, v: u8) -> Vec<u8> {
        vec![y, y, y, y, u, v]
    }

    #[test]
    fn nv12_known_colours_bt601() {
        // h < 720: BT.601 limited range.
        let px = |y, u, v| nv12_to_rgba(&solid(y, u, v), 2, 2, 2, 2).unwrap();
        assert_eq!(&px(16, 128, 128)[..4], &[0, 0, 0, 255]);
        assert_eq!(&px(235, 128, 128)[..4], &[255, 255, 255, 255]);
        assert_eq!(&px(126, 128, 128)[..4], &[128, 128, 128, 255]);
        assert_eq!(&px(81, 90, 240)[..4], &[255, 0, 0, 255]); // red
        assert_eq!(&px(145, 54, 34)[..4], &[0, 255, 1, 255]); // green (rounding)
        assert_eq!(&px(41, 240, 110)[..4], &[0, 0, 255, 255]); // blue
    }

    #[test]
    fn nv12_known_colours_bt709() {
        // 4x720 picture so the HD matrix applies; one colour everywhere (Y=63, U=102, V=240).
        let (w, h) = (4usize, 720usize);
        let mut data = vec![63u8; w * h];
        data.extend([102u8, 240].repeat(w / 2 * h / 2));
        let out = nv12_to_rgba(&data, w, h, w, h).unwrap();
        assert_eq!(out.len(), w * h * 4);
        assert_eq!(&out[..4], &[255, 1, 0, 255]);
        assert_eq!(&out[out.len() - 4..], &[255, 1, 0, 255]);
    }

    #[test]
    fn nv12_honours_stride_and_crops_padding() {
        // 2x2 visible inside a 4-byte stride and 4 coded rows.
        let mut data = vec![0u8; 4 * 4 + 4 * 2];
        for (r, row) in data[..16].chunks_mut(4).enumerate() {
            row.copy_from_slice(&if r < 2 { [235, 16, 99, 99] } else { [99; 4] });
        }
        data[16..20].copy_from_slice(&[128, 128, 7, 7]);
        let out = nv12_to_rgba(&data, 2, 2, 4, 4).unwrap();
        assert_eq!(
            out,
            [
                255, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255
            ]
        );
    }

    #[test]
    fn nv12_rejects_bad_geometry() {
        assert!(nv12_to_rgba(&solid(1, 2, 3), 0, 2, 2, 2).is_none());
        assert!(nv12_to_rgba(&solid(1, 2, 3), 2, 2, 1, 2).is_none()); // stride < w
        assert!(nv12_to_rgba(&solid(1, 2, 3), 2, 2, 2, 1).is_none()); // rows < h
        assert!(nv12_to_rgba(&solid(1, 2, 3)[..5], 2, 2, 2, 2).is_none()); // short buffer
        assert!(nv12_to_rgba(&[], usize::MAX, usize::MAX, usize::MAX, usize::MAX).is_none());
        // Odd size: 3x3 needs 2 UV pairs per row and 2 UV rows.
        assert!(nv12_to_rgba(&[16; 4 * 3 + 4 * 2], 3, 3, 4, 3).is_some());
    }

    proptest::proptest! {
        #[test]
        fn nv12_never_panics_and_sizes_match(
            w in 0usize..40, h in 0usize..40, stride in 0usize..48, rows in 0usize..48,
            data in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..3000),
        ) {
            if let Some(out) = nv12_to_rgba(&data, w, h, stride, rows) {
                proptest::prop_assert_eq!(out.len(), w * h * 4);
                proptest::prop_assert!(out.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
            }
        }

        #[test]
        fn nv12_grey_is_neutral(y in 16u8..=235) {
            let out = nv12_to_rgba(&solid(y, 128, 128), 2, 2, 2, 2).unwrap();
            proptest::prop_assert!(out[0].abs_diff(out[1]) <= 1 && out[1].abs_diff(out[2]) <= 1);
        }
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
