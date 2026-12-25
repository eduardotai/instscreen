//! Portable audio types, mixing helpers and process-tree logic.

use std::sync::atomic::Ordering::Relaxed;

use crate::audio::processes;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum AudioMode {
    Off,
    /// Everything you hear.
    System,
    /// Everything except one app's process tree (e.g. Discord voice).
    SystemExcept {
        pid: u32,
        name: String,
    },
    /// Only these apps' process trees (e.g. the game and a music player), mixed.
    Apps(Vec<(u32, String)>),
    /// Only one app's process tree (e.g. the game).
    App {
        pid: u32,
        name: String,
    },
}

impl AudioMode {
    /// Default: whole system minus Discord when it's running (no voice echo), else whole system.
    pub fn default_auto() -> Self {
        match discord_pid() {
            Some(pid) => AudioMode::SystemExcept {
                pid,
                name: "Discord".into(),
            },
            None => AudioMode::System,
        }
    }

    pub fn label(&self) -> String {
        match self {
            AudioMode::Off => "Sem áudio".into(),
            AudioMode::System => "Todo o sistema".into(),
            AudioMode::SystemExcept { name, .. } => format!("Sistema sem o {name}"),
            AudioMode::App { name, .. } => format!("Só {name}"),
            AudioMode::Apps(a) => format!(
                "Só {}",
                a.iter()
                    .map(|x| x.1.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

pub(crate) const RATE: u32 = 48_000;
/// 20 ms at 48 kHz, per channel. Opus RTP timestamps advance by this each packet.
pub(crate) const FRAME_SAMPLES: usize = 960;
/// Max complete PCM frames kept in a WASAPI capture queue (4 × 20 ms = 80 ms). Gives
/// multi-app mixing (`cushion = 2` frames) and 20–30 ms device periods headroom so normal
/// scheduler jitter never drops frames, while keeping worst-case capture delay bounded.
#[cfg(any(windows, test))]
pub(crate) const MAX_CAPTURE_FRAMES: usize = 4;
/// In-flight Opus packets per peer (4 × 20 ms = 80 ms). Absorbs brief peer-thread bursts
/// (e.g. sending an IDR keyframe) without dropping audio, while capping delay.
pub(crate) const MAX_QUEUED_AUDIO: usize = 4;
/// How long capture must go without fresh audio from the OS before emitting comfort silence.
/// Must exceed one 20 ms Opus frame plus typical WASAPI/PipeWire period & scheduler jitter
/// (10.67 ms / 21.33 ms devices) so silence keepalive never chops active audio with zero-filled
/// half-frames.
pub(crate) const SILENCE_GRACE: std::time::Duration = std::time::Duration::from_millis(60);

/// True only when capture has been genuinely silent for [`SILENCE_GRACE`] and the next 20 ms
/// keepalive tick is due.
pub(crate) fn silence_keepalive_due(
    now: std::time::Instant,
    last_audio: std::time::Instant,
    next_silence: std::time::Instant,
) -> bool {
    now >= next_silence && now.saturating_duration_since(last_audio) >= SILENCE_GRACE
}
#[cfg(any(windows, test))]
const HNS_PER_SEC: i64 = 10_000_000;

/// Age of `queued` interleaved samples in 100 ns units (the capture/QPC timebase).
#[cfg(any(windows, test))]
pub(crate) fn queue_age_100ns(queued: usize, channels: usize, rate: u32) -> i64 {
    let Some(per_ch) = (queued as i64).checked_div(channels as i64) else {
        return 0;
    };
    per_ch
        .checked_mul(HNS_PER_SEC)
        .and_then(|n| n.checked_div(i64::from(rate)))
        .unwrap_or(0)
}

/// Capture timestamp for the oldest sample sitting in a queue: `now` minus how long
/// those samples have been waiting. Pair this with the RTP timestamp of the frame so
/// RTCP Sender Reports / abs-capture-time line up with video (also QPC 100 ns).
#[cfg(any(windows, test))]
pub(crate) fn capture_time_100ns(now: i64, queued: usize, channels: usize, rate: u32) -> i64 {
    // Clamp at 0: QPC is non-negative, and i64 saturating_sub only floors at i64::MIN.
    now.saturating_sub(queue_age_100ns(queued, channels, rate))
        .max(0)
}

/// Advance a WASAPI/QPC head timestamp after `interleaved` samples have been consumed.
#[cfg(any(windows, test))]
pub(crate) fn advance_pcm_qpc(
    qpc_100ns: i64,
    interleaved: usize,
    channels: usize,
    rate: u32,
) -> i64 {
    qpc_100ns.saturating_add(queue_age_100ns(interleaved, channels, rate))
}

/// Opus RTP clock is samples per channel, not interleaved frames.
#[cfg(any(windows, test))]
pub(crate) fn rtp_samples_from_interleaved(drained: usize, channels: usize) -> u64 {
    drained.checked_div(channels).unwrap_or(0) as u64
}

/// PipeWire (and similar) drops whole 20 ms frames when the encoder is slow: skip the
/// RTP clock by the same amount so it stays on the wallclock/QPC timeline.
/// Windows uses [`trim_capture_queue`] (sample units) instead; this helper is the Linux twin.
#[cfg(any(not(windows), test))]
pub(crate) fn rtp_skip_dropped_frames(dropped_frames: u64, frame_samples: u64) -> u64 {
    dropped_frames.saturating_mul(frame_samples)
}

/// Whether a peer can take another Opus packet without growing delay.
pub(crate) fn accept_audio_enqueue(queued: usize) -> bool {
    queued < MAX_QUEUED_AUDIO
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
/// One 20 ms stereo frame summed from every app's queue (a queue short of a frame gives what it
/// has: a silent app delivers nothing at all), clamped so loud apps never clip Opus.
pub(crate) fn mix_frame(qs: &mut [Vec<f32>], out: &mut [f32]) {
    out.fill(0.0);
    for q in qs {
        let take = q.len().min(out.len());
        if take > 0 {
            for (o, &s) in out[..take].iter_mut().zip(&q[..take]) {
                *o += s;
            }
            q.drain(..take);
        }
    }
    for o in out.iter_mut() {
        *o = o.clamp(-1.0, 1.0);
    }
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
/// Drift guard: never let more than [`MAX_CAPTURE_FRAMES`] pile up. Returns how many
/// Opus RTP samples (48 kHz, per channel) were discarded so the RTP clock can skip
/// and stay aligned with capture wallclock. Drains whole frames to preserve L/R.
pub(crate) fn trim_capture_queue(pcm: &mut Vec<f32>, need: usize) -> u64 {
    let Some(frames) = pcm.len().checked_div(need) else {
        return 0;
    };
    if frames <= MAX_CAPTURE_FRAMES {
        return 0;
    }
    let drained = (frames - MAX_CAPTURE_FRAMES) * need;
    pcm.drain(..drained);
    rtp_samples_from_interleaved(drained, 2)
}

/// Root process of a multi-process app: the instance of `exe` whose parent isn't also `exe`.
pub fn root_pid(exe: &str) -> Option<u32> {
    let ps = processes();
    let is = |pid: u32| {
        ps.iter()
            .any(|(p, _, n)| *p == pid && n.eq_ignore_ascii_case(exe))
    };
    ps.iter()
        .find(|(_, parent, n)| n.eq_ignore_ascii_case(exe) && !is(*parent))
        .map(|(p, _, _)| *p)
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
pub(crate) fn adopted_in(
    ps: &[(u32, u32, String)],
    birth: impl Fn(u32) -> Option<u64>,
    pid: u32,
) -> Vec<String> {
    let mut visited = std::collections::HashSet::from([pid]);
    let mut tree = vec![pid];
    let mut fake = vec![];
    while let Some(p) = tree.pop() {
        let Some(born) = birth(p) else { continue };
        for (c, _, name) in ps.iter().filter(|(c, parent, _)| *parent == p && *c != p) {
            match birth(*c) {
                Some(b) if b < born => fake.push(name.clone()),
                _ if visited.insert(*c) => tree.push(*c),
                _ => {}
            }
        }
    }
    fake.sort();
    fake.dedup();
    fake
}

/// Process names of Discord and its common clients (matched case-insensitively).
#[cfg(windows)]
const DISCORD_PROCESSES: &[&str] = &["Discord.exe", "DiscordPTB.exe", "DiscordCanary.exe"];
#[cfg(target_os = "linux")]
const DISCORD_PROCESSES: &[&str] = &[
    "discord",
    "DiscordPTB",
    "DiscordCanary",
    "vesktop",
    "equibop",
    "legcord",
    "armcord",
    "dorion",
    "webcord",
];

pub fn discord_pid() -> Option<u32> {
    DISCORD_PROCESSES.iter().find_map(|e| root_pid(e))
}

/// Chosen voice devices (endpoint ids; empty = Windows default). Read each time a device opens.
pub static MIC_DEVICE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

pub static OUT_DEVICE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Bumped when the output device changes: open players move to it.
pub static OUT_GEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Applies the person's device choice (empty = Windows default).
pub fn set_devices(mic: &str, out: &str) {
    *MIC_DEVICE.lock().unwrap() = mic.to_string();
    let mut o = OUT_DEVICE.lock().unwrap();
    if *o != out {
        *o = out.to_string();
        OUT_GEN.fetch_add(1, Relaxed);
    }
}

#[cfg(test)]
mod sync_tests {
    use super::*;

    #[test]
    fn queue_age_of_one_stereo_frame_is_20ms() {
        // 960 samples/ch × 2 ch = 1920 f32s = 20 ms at 48 kHz = 200_000 × 100 ns.
        assert_eq!(queue_age_100ns(1920, 2, RATE), 200_000);
        assert_eq!(queue_age_100ns(0, 2, RATE), 0);
        assert_eq!(queue_age_100ns(1920, 0, RATE), 0);
        assert_eq!(queue_age_100ns(1920, 2, 0), 0);
    }

    #[test]
    fn capture_time_subtracts_queued_audio_so_rtp_matches_video_qpc() {
        let now = 10_000_000i64;
        // 5 queued stereo frames (100 ms) must not be stamped as "now": that is the
        // desync that made browsers play audio behind video (SR NTP = send time).
        let t = capture_time_100ns(now, 1920 * 5, 2, RATE);
        assert_eq!(t, now - 1_000_000);
        assert_eq!(
            capture_time_100ns(100, 1920, 2, RATE),
            0,
            "saturating sub, never negative wrap"
        );
    }

    #[test]
    fn advance_pcm_qpc_walks_the_same_20ms_steps_as_opus_rtp() {
        let t0 = 5_000_000i64;
        let t1 = advance_pcm_qpc(t0, 1920, 2, RATE);
        assert_eq!(t1 - t0, 200_000);
        assert_eq!(rtp_samples_from_interleaved(1920, 2), FRAME_SAMPLES as u64);
        assert_eq!(rtp_samples_from_interleaved(1920, 0), 0);
    }

    #[test]
    fn trim_drops_oldest_frames_skips_rtp_and_caps_latency() {
        let need = 1920;
        let mut q: Vec<f32> = (0..need * (MAX_CAPTURE_FRAMES + 3))
            .map(|i| i as f32)
            .collect();
        let skipped = trim_capture_queue(&mut q, need);
        assert_eq!(skipped, (3 * FRAME_SAMPLES) as u64);
        assert_eq!(q.len(), need * MAX_CAPTURE_FRAMES);
        assert_eq!(q[0], (need * 3) as f32);
        assert_eq!(trim_capture_queue(&mut q, need), 0, "already at the cap");
        let mut empty = vec![];
        assert_eq!(trim_capture_queue(&mut empty, need), 0);
        let mut odd = vec![1.0; 10];
        assert_eq!(trim_capture_queue(&mut odd, 0), 0);
    }

    #[test]
    fn silence_keepalive_waits_past_active_capture_jitter() {
        let t0 = std::time::Instant::now();
        let next = t0 + std::time::Duration::from_millis(20);
        // Active audio arriving 2 ms late (22 ms after last emit) must NOT trigger silence.
        assert!(!silence_keepalive_due(
            t0 + std::time::Duration::from_millis(22),
            t0 + std::time::Duration::from_millis(10),
            next
        ));
        // Even 50 ms after the last OS buffer is still inside the grace window.
        assert!(!silence_keepalive_due(
            t0 + std::time::Duration::from_millis(50),
            t0,
            next
        ));
        // Once truly silent for >= SILENCE_GRACE and past `next`, keepalive fires.
        assert!(silence_keepalive_due(t0 + SILENCE_GRACE, t0, next));
    }

    #[test]
    fn dropped_capture_frames_skip_rtp_by_whole_packets() {
        assert_eq!(rtp_skip_dropped_frames(0, FRAME_SAMPLES as u64), 0);
        assert_eq!(rtp_skip_dropped_frames(3, FRAME_SAMPLES as u64), 2880);
    }

    #[test]
    fn audio_peer_queue_accepts_up_to_cap_then_drops() {
        for q in 0..MAX_QUEUED_AUDIO {
            assert!(accept_audio_enqueue(q), "queued={q}");
        }
        assert!(!accept_audio_enqueue(MAX_QUEUED_AUDIO));
        assert!(!accept_audio_enqueue(MAX_QUEUED_AUDIO + 8));
    }
}
