//! Portable video presets.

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

/// Minimum gap between consecutive pushed frame timestamps (100 ns units).
/// Must exceed 1 tick of the 90 kHz RTP clock (~111.1 in 100 ns units) so two consecutive frames
/// never collapse onto the same RTP timestamp.
pub(crate) const MIN_FRAME_GAP_100NS: i64 = 1_000;

/// When the last frame must be repeated to hold a steady `fps`: returns the timestamp of the
/// repeat, or `None` while a fresh capture frame can still arrive in time. Times are in 100 ns.
pub(crate) fn repeat_at(last: i64, now: i64, fps: u32) -> Option<i64> {
    let period = 10_000_000 / i64::from(fps.max(1));
    // Quarter-frame slack (~4 ms at 60 fps) absorbs normal capture jitter without duplicates while
    // keeping a steady constant frame rate on a static screen.
    let slack = period / 4;
    if now - last < period + slack {
        return None;
    }
    // One frame after the last keeps an even pace; after a long stall, re-anchor near `now` so
    // we don't emit a catch-up burst.
    Some((last + period).max(now - period))
}

#[cfg(test)]
mod tests {
    use super::{MIN_FRAME_GAP_100NS, repeat_at};

    #[test]
    fn still_screen_keeps_the_frame_rate() {
        for fps in [30, 60] {
            let (mut last, mut n) = (0, 0);
            for now in (0..10_000_000).step_by(20_000) {
                if let Some(ts) = repeat_at(last, now, fps) {
                    assert!(ts >= last + MIN_FRAME_GAP_100NS && ts <= now);
                    last = ts;
                    n += 1;
                }
            }
            assert!((fps as i32 - n).abs() <= 1, "{fps}: {n}");
        }
    }

    #[test]
    fn moving_screen_gets_no_repeats() {
        assert_eq!(repeat_at(0, 195_000, 60), None); // ~3 ms late (within 1/4-frame slack)
        assert_eq!(repeat_at(0, 100_000_000, 60), Some(100_000_000 - 166_666)); // after a stall
    }

    #[test]
    fn min_frame_gap_advances_90khz_rtp_clock() {
        assert!((MIN_FRAME_GAP_100NS as u64) * 9 / 1000 >= 1);
    }
}
