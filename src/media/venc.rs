//! Pure pieces of the Linux video encoder: backend selection, the radeonsi bitrate gate, the
//! GStreamer launch string, NV12 -> I420 conversion and the PTS -> capture-time map.

use openh264::formats::YUVSource;
use std::collections::VecDeque;

// ---------------------------------------------------------------------------------------------
// Backend selection
// ---------------------------------------------------------------------------------------------

/// Which H.264 encoder produces the bitstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// GStreamer `va` plugin element (`vah264lpenc` or `vah264enc`).
    VaApi { element: &'static str },
    /// The bundled Cisco OpenH264 (software).
    OpenH264,
}

impl Backend {
    /// Human-readable name shown in the stats / UI.
    pub fn display_name(&self) -> String {
        match self {
            Backend::VaApi { element } => format!("VA-API H.264 ({element})"),
            Backend::OpenH264 => "OpenH264 (software)".to_string(),
        }
    }
}

/// The engine actually producing frames: a VA-API encoder that gave up at runtime has been
/// replaced by OpenH264 (`fell_back`), so labels must say so.
pub fn effective_backend(started: Backend, fell_back: bool) -> Backend {
    if fell_back {
        Backend::OpenH264
    } else {
        started
    }
}

/// `INSTSCREEN_ENCODER` override.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Override {
    Auto,
    Software,
    Vaapi,
}

impl Override {
    pub fn parse(v: Option<&str>) -> Self {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("software" | "sw" | "openh264") => Override::Software,
            Some("vaapi" | "va") => Override::Vaapi,
            _ => Override::Auto,
        }
    }

    pub fn from_env() -> Self {
        Self::parse(std::env::var("INSTSCREEN_ENCODER").ok().as_deref())
    }
}

/// Which VA encoder elements exist in the GStreamer registry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Availability {
    pub vah264lpenc: bool,
    pub vah264enc: bool,
}

/// Backends to try, best first. Auto: `vah264lpenc` -> `vah264enc` -> OpenH264. `Vaapi`: VA
/// elements only (OpenH264 only when none exists). `Software`: OpenH264 only.
pub fn backend_chain(ov: Override, av: Availability) -> Vec<Backend> {
    let mut v = Vec::new();
    if ov != Override::Software {
        if av.vah264lpenc {
            v.push(Backend::VaApi {
                element: "vah264lpenc",
            });
        }
        if av.vah264enc {
            v.push(Backend::VaApi {
                element: "vah264enc",
            });
        }
    }
    if ov != Override::Vaapi || v.is_empty() {
        v.push(Backend::OpenH264);
    }
    v
}

/// The preferred backend: first element of [`backend_chain`].
pub fn select_backend(ov: Override, av: Availability) -> Backend {
    backend_chain(ov, av)
        .first()
        .copied()
        .unwrap_or(Backend::OpenH264)
}

// ---------------------------------------------------------------------------------------------
// Bitrate gate
// ---------------------------------------------------------------------------------------------

/// Minimum spacing between bitrate changes on the VA path: on radeonsi every runtime bitrate
/// change makes the encoder emit an extra IDR.
pub const BITRATE_GATE_MS: u64 = 2000;

/// Coalesces bitrate requests: keeps only the latest value and releases it at most once per
/// interval. A pending keyframe lets it through immediately because the change's own IDR is the
/// requested keyframe (one IDR for both).
#[derive(Debug)]
pub struct BitrateGate {
    interval_ms: u64,
    last_apply_ms: Option<u64>,
    pending: Option<u32>,
}

impl BitrateGate {
    pub fn new(interval_ms: u64) -> Self {
        Self {
            interval_ms,
            last_apply_ms: None,
            pending: None,
        }
    }

    pub fn set_interval(&mut self, interval_ms: u64) {
        self.interval_ms = interval_ms;
    }

    /// Records the newest requested bitrate (older pending values are discarded).
    pub fn request(&mut self, bps: u32) {
        self.pending = Some(bps);
    }

    #[cfg(test)]
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Returns the bitrate to apply now, if any. `now_ms` is any monotonic millisecond clock.
    pub fn poll(&mut self, now_ms: u64, keyframe_pending: bool) -> Option<u32> {
        let bps = self.pending?;
        let due = match self.last_apply_ms {
            None => true,
            Some(t) => now_ms.saturating_sub(t) >= self.interval_ms,
        };
        if due || keyframe_pending {
            self.pending = None;
            self.last_apply_ms = Some(now_ms);
            Some(bps)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------------------------
// GStreamer launch string
// ---------------------------------------------------------------------------------------------

/// Key-frame distance for the VA encoder. `0` means "auto" (a periodic GOP); the property maximum
/// 1024 makes IDRs effectively on-demand only (Windows MF behaves the same), about 17 s at 60 fps.
pub const VA_KEY_INT_MAX: u32 = 1024;

/// Encode pipeline description for a VA element. Properties that are not mutable in PLAYING
/// (`b-frames`, `ref-frames`, `cabac`, `key-int-max`, `aud`) are fixed here. The low-power
/// encoder has no B-frames, so `b-frames` is only set for `vah264enc`.
pub fn va_launch_string(element: &str, kbps: u32) -> String {
    let bframes = if element == "vah264enc" {
        " b-frames=0"
    } else {
        ""
    };
    format!(
        "appsrc name=src is-live=true format=time block=false max-buffers=2 leaky-type=downstream ! \
         {element} name=enc rate-control=cbr bitrate={kbps}{bframes} ref-frames=1 cabac=false \
         aud=false key-int-max={VA_KEY_INT_MAX} ! \
         video/x-h264,profile=constrained-baseline,stream-format=byte-stream,alignment=au ! \
         h264parse config-interval=-1 ! \
         appsink name=out sync=false max-buffers=4 drop=false"
    )
}

/// Drops a VA frame before pushing to `appsrc` once 2 buffers are already queued inside GStreamer,
/// bounding latency and VRAM when the GPU encoder falls behind the capture rate.
pub fn va_should_drop(queued_buffers: u64) -> bool {
    queued_buffers >= 2
}

// ---------------------------------------------------------------------------------------------
// NV12 -> I420
// ---------------------------------------------------------------------------------------------

/// Tightly packed I420 picture (strides = width, width/2, width/2) for OpenH264.
#[derive(Default)]
pub struct I420 {
    w: usize,
    h: usize,
    data: Vec<u8>,
}

impl I420 {
    #[cfg(test)]
    pub fn dims(&self) -> (usize, usize) {
        (self.w, self.h)
    }
    fn y_len(&self) -> usize {
        self.w * self.h
    }
    fn c_len(&self) -> usize {
        (self.w / 2) * (self.h / 2)
    }
}

impl YUVSource for I420 {
    fn dimensions(&self) -> (usize, usize) {
        (self.w, self.h)
    }
    fn strides(&self) -> (usize, usize, usize) {
        (self.w, self.w / 2, self.w / 2)
    }
    fn y(&self) -> &[u8] {
        &self.data[..self.y_len()]
    }
    fn u(&self) -> &[u8] {
        &self.data[self.y_len()..self.y_len() + self.c_len()]
    }
    fn v(&self) -> &[u8] {
        let s = self.y_len() + self.c_len();
        &self.data[s..s + self.c_len()]
    }
}

/// Converts an NV12 picture with arbitrary row strides into tightly packed I420, reusing `out`.
/// Returns false (leaving `out` empty) for zero/odd dimensions or planes too short for the
/// given strides. Never panics.
pub fn nv12_to_i420(
    w: usize,
    h: usize,
    y: &[u8],
    y_stride: usize,
    uv: &[u8],
    uv_stride: usize,
    out: &mut I420,
) -> bool {
    out.w = 0;
    out.h = 0;
    out.data.clear();
    if w == 0
        || h == 0
        || !w.is_multiple_of(2)
        || !h.is_multiple_of(2)
        || y_stride < w
        || uv_stride < w
    {
        return false;
    }
    let (cw, ch) = (w / 2, h / 2);
    let y_need = (h - 1) * y_stride + w;
    let uv_need = (ch - 1) * uv_stride + w;
    if y.len() < y_need || uv.len() < uv_need {
        return false;
    }
    out.data.reserve(w * h + 2 * cw * ch);
    for row in 0..h {
        out.data
            .extend_from_slice(&y[row * y_stride..row * y_stride + w]);
    }
    for row in 0..ch {
        let line = &uv[row * uv_stride..row * uv_stride + w];
        out.data.extend(line.iter().step_by(2));
    }
    for row in 0..ch {
        let line = &uv[row * uv_stride..row * uv_stride + w];
        out.data.extend(line.iter().skip(1).step_by(2));
    }
    out.w = w;
    out.h = h;
    true
}

// ---------------------------------------------------------------------------------------------
// PTS -> capture time map
// ---------------------------------------------------------------------------------------------

/// FIFO of in-flight frames: GStreamer PTS (internal) -> our capture time + submit instant.
#[derive(Debug)]
pub struct PtsMap<T> {
    q: VecDeque<(u64, i64, T)>,
    cap: usize,
}

impl<T> PtsMap<T> {
    pub fn new(cap: usize) -> Self {
        Self {
            q: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    pub fn push(&mut self, pts: u64, capture_time: i64, extra: T) {
        if self.q.len() >= self.cap {
            self.q.pop_front();
        }
        self.q.push_back((pts, capture_time, extra));
    }

    /// Matches an output access unit to its input. An exact PTS match also discards older
    /// entries (frames the encoder dropped); without a PTS (or no match) the oldest entry is used.
    pub fn take(&mut self, pts: Option<u64>) -> Option<(i64, T)> {
        if let Some(p) = pts
            && let Some(i) = self.q.iter().position(|e| e.0 == p)
        {
            self.q.drain(..i);
        }
        self.q.pop_front().map(|(_, t, x)| (t, x))
    }

    pub fn clear(&mut self) {
        self.q.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const BOTH: Availability = Availability {
        vah264lpenc: true,
        vah264enc: true,
    };
    const ONLY_ENC: Availability = Availability {
        vah264lpenc: false,
        vah264enc: true,
    };
    const NONE: Availability = Availability {
        vah264lpenc: false,
        vah264enc: false,
    };

    #[test]
    fn backend_order() {
        assert_eq!(
            select_backend(Override::Auto, BOTH),
            Backend::VaApi {
                element: "vah264lpenc"
            }
        );
        assert_eq!(
            select_backend(Override::Auto, ONLY_ENC),
            Backend::VaApi {
                element: "vah264enc"
            }
        );
        assert_eq!(select_backend(Override::Auto, NONE), Backend::OpenH264);
        assert_eq!(select_backend(Override::Software, BOTH), Backend::OpenH264);
        assert_eq!(
            select_backend(Override::Vaapi, ONLY_ENC),
            Backend::VaApi {
                element: "vah264enc"
            }
        );
        assert_eq!(select_backend(Override::Vaapi, NONE), Backend::OpenH264);
        assert_eq!(
            backend_chain(Override::Auto, BOTH),
            vec![
                Backend::VaApi {
                    element: "vah264lpenc"
                },
                Backend::VaApi {
                    element: "vah264enc"
                },
                Backend::OpenH264
            ]
        );
        assert_eq!(backend_chain(Override::Vaapi, BOTH).len(), 2);
    }

    #[test]
    fn override_parsing() {
        assert_eq!(Override::parse(Some("Software")), Override::Software);
        assert_eq!(Override::parse(Some(" vaapi ")), Override::Vaapi);
        assert_eq!(Override::parse(Some("x")), Override::Auto);
        assert_eq!(Override::parse(None), Override::Auto);
    }

    #[test]
    fn backend_names() {
        assert_eq!(
            Backend::VaApi {
                element: "vah264enc"
            }
            .display_name(),
            "VA-API H.264 (vah264enc)"
        );
        assert_eq!(Backend::OpenH264.display_name(), "OpenH264 (software)");
    }

    #[test]
    fn gate_first_applies_then_coalesces() {
        let mut g = BitrateGate::new(2000);
        g.request(1_000_000);
        assert_eq!(g.poll(10, false), Some(1_000_000));
        g.request(2_000_000);
        g.request(3_000_000);
        assert_eq!(g.poll(500, false), None);
        assert_eq!(g.poll(1_999, false), None);
        assert_eq!(g.poll(2_010, false), Some(3_000_000));
        assert_eq!(g.poll(9_000, false), None);
    }

    #[test]
    fn gate_keyframe_pending_lets_change_through() {
        let mut g = BitrateGate::new(2000);
        g.request(1);
        assert_eq!(g.poll(0, false), Some(1));
        g.request(2);
        assert_eq!(g.poll(100, true), Some(2));
    }

    proptest! {
        #[test]
        fn gate_spacing_last_wins_never_lost(
            steps in proptest::collection::vec((0u64..1500, proptest::option::of(1u32..10_000_000)), 1..200)
        ) {
            let mut g = BitrateGate::new(BITRATE_GATE_MS);
            let mut now = 0u64;
            let mut applies: Vec<(u64, u32)> = Vec::new();
            let mut last_requested = None;
            for (dt, req) in steps {
                now += dt;
                if let Some(b) = req { g.request(b); last_requested = Some(b); }
                if let Some(b) = g.poll(now, false) { applies.push((now, b)); }
            }
            for w in applies.windows(2) {
                prop_assert!(w[1].0 - w[0].0 >= BITRATE_GATE_MS);
            }
            // Time advancing far enough releases whatever is still pending: the last request wins.
            now += BITRATE_GATE_MS;
            if let Some(b) = g.poll(now, false) { applies.push((now, b)); }
            prop_assert!(!g.has_pending());
            if let Some(l) = last_requested {
                prop_assert_eq!(applies.last().map(|a| a.1), Some(l));
            }
        }
    }

    #[test]
    fn launch_string_vah264enc() {
        let s = va_launch_string("vah264enc", 4000);
        assert!(s.contains("vah264enc name=enc rate-control=cbr bitrate=4000 b-frames=0"));
        assert!(s.contains("cabac=false aud=false key-int-max=1024"));
        assert!(s.contains("profile=constrained-baseline,stream-format=byte-stream,alignment=au"));
        assert!(
            s.contains("is-live=true format=time block=false max-buffers=2 leaky-type=downstream")
        );
        assert!(s.contains("appsink name=out sync=false max-buffers=4 drop=false"));
        assert!(!va_should_drop(0));
        assert!(!va_should_drop(1));
        assert!(va_should_drop(2));
        assert!(va_should_drop(5));
    }

    #[test]
    fn effective_backend_follows_runtime_fallback() {
        let va = Backend::VaApi {
            element: "vah264enc",
        };
        assert_eq!(effective_backend(va, false), va);
        assert_eq!(effective_backend(va, true), Backend::OpenH264);
        assert_eq!(
            effective_backend(Backend::OpenH264, true),
            Backend::OpenH264
        );
        assert_eq!(
            effective_backend(va, true).display_name(),
            "OpenH264 (software)"
        );
    }

    #[test]
    fn launch_string_lp_has_no_bframes() {
        let s = va_launch_string("vah264lpenc", 1000);
        assert!(!s.contains("b-frames"));
        assert!(s.contains("vah264lpenc name=enc"));
    }

    #[test]
    fn nv12_known_values() {
        // 4x2 picture, y stride 6, uv stride 8 (padding 0xEE).
        let y = [1, 2, 3, 4, 0xEE, 0xEE, 5, 6, 7, 8, 0xEE, 0xEE];
        let uv = [10, 20, 11, 21, 0xEE, 0xEE, 0xEE, 0xEE];
        let mut out = I420::default();
        assert!(nv12_to_i420(4, 2, &y, 6, &uv, 8, &mut out));
        assert_eq!(out.y(), &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(out.u(), &[10, 11]);
        assert_eq!(out.v(), &[20, 21]);
        assert_eq!(out.strides(), (4, 2, 2));
    }

    #[test]
    fn nv12_rejects_bad_input() {
        let mut out = I420::default();
        assert!(!nv12_to_i420(3, 2, &[0; 64], 4, &[0; 64], 4, &mut out));
        assert!(!nv12_to_i420(4, 2, &[0; 3], 4, &[0; 64], 4, &mut out));
        assert!(!nv12_to_i420(4, 2, &[0; 64], 3, &[0; 64], 4, &mut out));
        assert!(!nv12_to_i420(0, 0, &[], 0, &[], 0, &mut out));
        assert_eq!(out.dims(), (0, 0));
    }

    proptest! {
        #[test]
        fn nv12_roundtrip_copies_exactly(
            cw in 1usize..16, ch in 1usize..16, ypad in 0usize..9, uvpad in 0usize..9, seed in any::<u8>()
        ) {
            let (w, h) = (cw * 2, ch * 2);
            let (ys, uvs) = (w + ypad, w + uvpad);
            let y: Vec<u8> = (0..h * ys).map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed)).collect();
            let uv: Vec<u8> = (0..ch * uvs).map(|i| (i as u8).wrapping_mul(13).wrapping_add(seed)).collect();
            let mut out = I420::default();
            prop_assert!(nv12_to_i420(w, h, &y, ys, &uv, uvs, &mut out));
            prop_assert_eq!(out.y().len(), w * h);
            prop_assert_eq!(out.u().len(), cw * ch);
            prop_assert_eq!(out.v().len(), cw * ch);
            prop_assert_eq!(out.strides(), (w, cw, cw));
            for r in 0..h { prop_assert_eq!(&out.y()[r * w..(r + 1) * w], &y[r * ys..r * ys + w]); }
            for r in 0..ch {
                for c in 0..cw {
                    prop_assert_eq!(out.u()[r * cw + c], uv[r * uvs + 2 * c]);
                    prop_assert_eq!(out.v()[r * cw + c], uv[r * uvs + 2 * c + 1]);
                }
            }
        }

        #[test]
        fn nv12_never_panics(w in 0usize..40, h in 0usize..40, ys in 0usize..60, uvs in 0usize..60, yl in 0usize..2000, ul in 0usize..2000) {
            let mut out = I420::default();
            let _ = nv12_to_i420(w, h, &vec![0; yl], ys, &vec![0; ul], uvs, &mut out);
        }
    }

    #[test]
    fn pts_map_matches_and_skips_dropped() {
        let mut m = PtsMap::new(8);
        m.push(0, 100, ());
        m.push(10, 200, ());
        m.push(20, 300, ());
        assert_eq!(m.take(Some(10)).map(|x| x.0), Some(200));
        assert_eq!(m.take(Some(20)).map(|x| x.0), Some(300));
        assert!(m.take(Some(30)).is_none());
        m.push(1, 5, ());
        assert_eq!(m.take(None).map(|x| x.0), Some(5));
    }

    #[test]
    fn pts_map_is_bounded() {
        let mut m = PtsMap::new(2);
        for i in 0..5u64 {
            m.push(i, i as i64, ());
        }
        assert_eq!(m.take(None).map(|x| x.0), Some(3));
    }
}
