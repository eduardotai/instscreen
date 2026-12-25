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

/// Tracks when the last frame was pushed so the static-screen heartbeat does not race with
/// capture timestamps that arrive several ms behind wallclock (e.g. WGC `SystemRelativeTime`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct HeartbeatState {
    pub media_ts: i64,
    pub pushed_at: i64,
    pub repeating: bool,
}

impl HeartbeatState {
    pub(crate) fn on_capture(prev: Option<Self>, capture_ts: i64, now: i64) -> Self {
        let media_ts = prev.map_or(capture_ts, |p| {
            capture_ts.max(p.media_ts + MIN_FRAME_GAP_100NS)
        });
        Self {
            media_ts,
            pushed_at: now,
            repeating: false,
        }
    }

    /// Returns the media timestamp for a repeat frame when due, updating state in place.
    /// After a real capture frame, waits 1.5 frame periods from `pushed_at` so an active 60 fps
    /// capture never gets interleaved duplicates; once repeating on a static screen, paces evenly
    /// at one frame per period.
    pub(crate) fn poll_repeat(&mut self, now: i64, fps: u32) -> Option<i64> {
        let period = 10_000_000 / i64::from(fps.max(1));
        let wait = if self.repeating {
            period
        } else {
            period + period / 2
        };
        if now - self.pushed_at < wait {
            return None;
        }
        let next_ts = (self.media_ts + period)
            .max(now - period)
            .max(self.media_ts + MIN_FRAME_GAP_100NS);
        self.media_ts = next_ts;
        self.pushed_at = if self.repeating {
            (self.pushed_at + period).max(now - period)
        } else {
            now
        };
        self.repeating = true;
        Some(next_ts)
    }
}

#[cfg(test)]
mod tests {
    use super::{HeartbeatState, MIN_FRAME_GAP_100NS};

    #[test]
    fn still_screen_keeps_the_frame_rate() {
        for fps in [30, 60] {
            let mut st = HeartbeatState::on_capture(None, 0, 0);
            let mut n = 0;
            for now in (0..10_000_000).step_by(20_000) {
                let prev = st.media_ts;
                if let Some(ts) = st.poll_repeat(now, fps) {
                    assert!(ts >= prev + MIN_FRAME_GAP_100NS && ts <= now);
                    n += 1;
                }
            }
            assert!((fps as i32 - n).abs() <= 1, "{fps}: {n}");
        }
    }

    #[test]
    fn active_capture_behind_wallclock_gets_no_duplicate_repeats() {
        // WGC frames arrive ~10 ms after SystemRelativeTime at 60 fps: heartbeat must never fire
        // between real frames and double up timestamps 0.1 ms apart.
        let period = 10_000_000 / 60;
        let lag = 100_000; // 10 ms behind wallclock
        let mut st = HeartbeatState::on_capture(None, 0, lag);
        for i in 1..120 {
            let cap_ts = i * period;
            let arrival = cap_ts + lag;
            // Heartbeat checks 1 ms before the next real capture arrives.
            assert_eq!(st.poll_repeat(arrival - 10_000, 60), None, "frame {i}");
            st = HeartbeatState::on_capture(Some(st), cap_ts, arrival);
            assert_eq!(st.media_ts, cap_ts);
        }
    }

    #[test]
    fn long_stall_reanchors_without_burst() {
        let mut st = HeartbeatState::on_capture(None, 0, 0);
        let ts = st.poll_repeat(100_000_000, 60).unwrap();
        assert_eq!(ts, 100_000_000 - 166_666);
        assert_eq!(st.poll_repeat(100_000_000, 60), None);
    }

    #[test]
    fn min_frame_gap_advances_90khz_rtp_clock() {
        assert!((MIN_FRAME_GAP_100NS as u64) * 9 / 1000 >= 1);
    }
}
