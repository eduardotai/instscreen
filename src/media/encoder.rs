//! Portable (platform-neutral) encoder types and Annex-B helpers.

use std::borrow::Cow;
use std::sync::Arc;

#[cfg_attr(target_os = "linux", allow(dead_code))] // constructed by the Windows backend; Linux backend comes later
#[derive(Clone, Copy, Debug)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

pub struct EncodedFrame {
    /// Annex-B H.264 access unit (start codes), SPS/PPS included on keyframes.
    /// Shared across WebRTC peers, replay buffer, and self-preview with zero extra copies.
    pub data: Arc<[u8]>,
    /// Capture timestamp, 100 ns units (same clock as WGC SystemRelativeTime / QPC).
    pub capture_time: i64,
    pub keyframe: bool,
    /// Time spent inside the encoder for this frame.
    pub encode_ms: f32,
}

/// Zero-allocation iterator over NAL units of an Annex-B buffer: yields (nal_type, payload incl. header).
pub fn nals(data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    // Fast skip-by-3 Annex-B start code (`00 00 01`) finder: if `slice[i + 2] > 1`,
    // neither `i`, `i + 1`, nor `i + 2` can start a `00 00 01` code (~3x faster on compressed H.264).
    let find_sc = |slice: &[u8], from: usize| -> Option<usize> {
        let len = slice.len();
        let mut i = from;
        while i + 3 <= len {
            let b2 = slice[i + 2];
            if b2 > 1 {
                i += 3;
            } else if b2 == 1 {
                if slice[i] == 0 && slice[i + 1] == 0 {
                    return Some(i);
                }
                i += 3;
            } else {
                // b2 == 0: could be the 1st or 2nd zero of a start code at i+1 or i+2.
                i += 1;
            }
        }
        None
    };
    let mut next_start = find_sc(data, 0).map(|i| i + 3);
    std::iter::from_fn(move || {
        loop {
            let s = next_start?;
            let next_sc = find_sc(data, s);
            next_start = next_sc.map(|i| i + 3);
            let mut e = next_sc.unwrap_or(data.len());
            while e > s && data[e - 1] == 0 {
                e -= 1;
            }
            if s < e {
                return Some((data[s] & 0x1f, &data[s..e]));
            }
        }
    })
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
pub(crate) fn has_sps(data: &[u8]) -> bool {
    nals(data).any(|(t, _)| t == 7)
}

/// Drops all filler NAL units (type 12) that constant-bitrate encoders append when the picture
/// needs fewer bits than allowed (such as on a still screen). Zero-copy when no filler is present,
/// and handles multiple fillers, non-final fillers, and trailing zero padding without eating bytes
/// from preceding NAL units.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn strip_filler(frame: &[u8]) -> Cow<'_, [u8]> {
    if !nals(frame).any(|(t, _)| t == 12) {
        return Cow::Borrowed(frame);
    }
    let mut out = Vec::with_capacity(frame.len());
    for (t, nal) in nals(frame) {
        if t == 12 {
            continue;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filler_is_dropped_and_pictures_are_kept() {
        let pic = [0, 0, 0, 1, 0x65, 9, 0xff, 0x80];
        assert_eq!(&*strip_filler(&pic), &pic);
        for start in [&[0, 0, 1][..], &[0, 0, 0, 1]] {
            for n in [0, 1, 500] {
                let f = [&pic[..], start, &[0x0c], &vec![0xff; n], &[0x80]].concat();
                assert_eq!(&*strip_filler(&f), &pic);
                // Trailing zero padding after the filler stop bit is dropped too.
                let mut fz = f.clone();
                fz.extend_from_slice(&[0, 0]);
                assert_eq!(&*strip_filler(&fz), &pic);
            }
        }
        // Multiple fillers and a filler before a slice are all stripped while keeping slices.
        let s2 = [0, 0, 0, 1, 0x41, 0x9a, 0x00, 0x01];
        let multi = [
            &pic[..],
            &[0, 0, 1, 0x0c, 0xff, 0x80],
            &s2[..],
            &[0, 0, 0, 1, 0x0c, 0x80],
        ]
        .concat();
        assert_eq!(&*strip_filler(&multi), &[&pic[..], &s2[..]].concat()[..]);
        assert_eq!(&*strip_filler(&[]), &[] as &[u8]);
        assert_eq!(&*strip_filler(&[0xff, 0x80]), &[0xff, 0x80]);
    }
    #[test]
    fn nal_split() {
        let d = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9,
        ];
        let v: Vec<_> = nals(&d).collect();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0], (7, &[0x67, 1, 2][..]));
        assert_eq!(v[1], (8, &[0x68, 3][..]));
        assert_eq!(v[2], (5, &[0x65, 9, 9][..]));
        assert!(has_sps(&d));
    }
    #[test]
    fn nal_split_edge_cases() {
        // Empty, no start codes, 0x01 inside payload, 0x00 0x01 non-start-code, trailing zeros
        assert_eq!(nals(&[]).count(), 0);
        assert_eq!(nals(&[1, 2, 3, 4, 0, 1, 0, 0]).count(), 0);
        let d = [
            0, 0, 1, 0x67, 0x01, 0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x01, 0x65, 0xff, 0x00, 0x00,
        ];
        let v: Vec<_> = nals(&d).collect();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0], (7, &[0x67, 0x01, 0x00, 0x01, 0x02][..]));
        assert_eq!(v[1], (5, &[0x65, 0xff][..]));
    }
}
