//! Linux audio: PipeWire capture of the whole system, the system minus one app, or chosen apps,
//! encoded to Opus and sent to the viewers (same output contract as the WASAPI twin), plus device
//! and app enumeration. Portable parts live in `crate::media::audio` / `crate::media::pwmatch`.
//!
//! Architecture: a PipeWire loop thread (`pw::start_capture`) delivers exact 20 ms stereo frames
//! over a bounded pooled channel to the `instscreen-audio` thread, which encodes and sends them.
//! Whole-system capture lets the session manager connect to the default sink's monitor (it
//! follows default-device changes by itself). Per-app and "everything but" capture create their
//! own links from each matching `Stream/Output/Audio` node into our capture stream (see
//! `pw::LinkManager`); links made by other clients are never touched and our own process is never
//! captured.

pub(crate) use crate::media::audio::*;

use super::pw;
use crate::media::pwmatch::{
    DeviceKind, Selector, app_list, classify_device, device_label, sort_devices,
};
use crate::rtc::Hub;
use anyhow::{Result, anyhow, bail};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::RecvTimeoutError;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 20 ms at 48 kHz, per channel.
const FRAME: usize = crate::media::audio::FRAME_SAMPLES;
const FRAME_MS: Duration = Duration::from_millis(20);

/// Per-app/system audio capture handle; dropping it stops capture and joins both threads.
pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioCapture {
    pub fn start(mode: AudioMode, hub: Arc<Hub>) -> Result<Option<Self>> {
        if mode == AudioMode::Off {
            return Ok(None);
        }
        if matches!(&mode, AudioMode::Apps(a) if a.is_empty()) {
            bail!("nenhum app selecionado para o áudio");
        }
        let selector = Selector::from_mode(&mode);
        let tap = pw::start_capture(pw::CaptureSpec {
            node_name: "instscreen-capture",
            role: "Music",
            channels: 2,
            frame_samples: FRAME,
            out_channels: 2,
            target: None,
            capture_sink: selector.is_none(),
            link: selector,
        })?;
        let mut enc = rusty_opus::OpusEncoder::new(RATE as i32, 2, rusty_opus::Application::Audio)
            .map_err(|e| anyhow!("opus: {e:?}"))?;
        enc.bitrate_bps = 128_000;
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name("instscreen-audio".into())
            .spawn(move || {
                crate::prio::below_normal("Audio");
                if let Err(e) = encode_loop(&tap, enc, &hub, &s) {
                    eprintln!("[audio] parou: {e:#}");
                }
                // `tap` drops here: the PipeWire thread is quit and joined.
            })?;
        Ok(Some(Self {
            stop,
            thread: Some(thread),
        }))
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// How many silent frames are due now, and the next deadline (mirrors the Windows keep-alive:
/// real-time 20 ms cadence, never a burst of more than 3 frames after a long sleep).
pub(crate) fn keepalive_step(now: Instant, mut next: Instant) -> (u32, Instant) {
    let mut due = 0;
    while now >= next {
        due += 1;
        next += FRAME_MS;
        if now.saturating_duration_since(next) > Duration::from_millis(60) {
            next = now + FRAME_MS;
            break;
        }
    }
    (due, next)
}

fn encode_loop(
    tap: &pw::CaptureTap,
    mut enc: rusty_opus::OpusEncoder,
    hub: &Hub,
    stop: &AtomicBool,
) -> Result<()> {
    let mut rtp: u64 = 0;
    let mut packet = vec![0u8; 4000];
    let silence = vec![0f32; FRAME * 2];
    let mut send = |frame: &[f32], rtp: &mut u64, capture_100ns: i64| -> Result<()> {
        // Only encode when somebody listens; the RTP clock always advances.
        if hub.len() > 0 {
            let len = enc
                .encode(frame, FRAME, &mut packet)
                .map_err(|e| anyhow!("opus: {e:?}"))?;
            hub.send_audio(&packet[..len], *rtp, capture_100ns);
        }
        *rtp += FRAME as u64;
        Ok(())
    };
    let mut last_audio = Instant::now();
    let mut next_silence = last_audio + FRAME_MS;
    let (mut lost, mut last_log) = (0u64, Instant::now());
    while !stop.load(Relaxed) {
        let now_lost = tap.dropped();
        if now_lost > lost {
            // Dropped frames never became RTP packets: skip the clock so it stays on
            // QPC/wallclock with video instead of falling behind (audio lag).
            rtp += crate::media::audio::rtp_skip_dropped_frames(now_lost - lost, FRAME as u64);
        }
        if now_lost != lost && last_log.elapsed() > Duration::from_secs(5) {
            eprintln!(
                "[audio] {} quadros descartados (codificação lenta)",
                now_lost - lost
            );
            last_log = Instant::now();
        }
        lost = now_lost;
        match tap.recv_timeout(Duration::from_millis(10)) {
            Ok(frame) => {
                send(&frame, &mut rtp, crate::rtc::qpc_now_100ns())?;
                tap.recycle(frame);
                let now = Instant::now();
                last_audio = now;
                next_silence = now + FRAME_MS;
            }
            Err(RecvTimeoutError::Timeout) => {
                // Nothing playing delivers nothing: wait SILENCE_GRACE before emitting silence so
                // normal PipeWire quantum jitter never injects a 20 ms gap into active audio.
                let now = Instant::now();
                if crate::media::audio::silence_keepalive_due(now, last_audio, next_silence) {
                    let (due, next) = keepalive_step(now, next_silence);
                    for _ in 0..due {
                        send(&silence, &mut rtp, crate::rtc::qpc_now_100ns())?;
                    }
                    next_silence = next;
                }
                if tap.is_dead() {
                    bail!("o PipeWire encerrou");
                }
            }
            Err(RecvTimeoutError::Disconnected) => bail!("a captura encerrou"),
        }
    }
    Ok(())
}

/// Parses the parent pid out of `/proc/<pid>/stat` (the name field may contain spaces and
/// parentheses, so the fields are counted after the last `)`).
pub(crate) fn parse_stat_ppid(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Name of a process: the executable's file name, else the (15-char) `comm`.
fn proc_name(dir: &std::path::Path) -> Option<String> {
    let exe = std::fs::read_link(dir.join("exe")).ok().and_then(|p| {
        let n = p.file_name()?.to_string_lossy().into_owned();
        Some(n.strip_suffix(" (deleted)").unwrap_or(&n).to_string())
    });
    exe.or_else(|| {
        std::fs::read_to_string(dir.join("comm"))
            .ok()
            .map(|c| c.trim().to_string())
    })
    .filter(|n| !n.is_empty())
}

/// This user's processes: (pid, parent pid, exe name), from `/proc`.
pub fn processes() -> Vec<(u32, u32, String)> {
    use std::os::unix::fs::MetadataExt;
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let dir = e.path();
        if std::fs::metadata(&dir).is_ok_and(|m| m.uid() != uid) {
            continue;
        }
        let Some(ppid) = std::fs::read_to_string(dir.join("stat"))
            .ok()
            .and_then(|s| parse_stat_ppid(&s))
        else {
            continue;
        };
        if let Some(name) = proc_name(&dir) {
            out.push((pid, ppid, name));
        }
    }
    out
}

/// Processes wrongly counted as `pid`'s children (a Windows process-loopback quirk): none on Linux.
pub fn adopted(_pid: u32) -> Vec<String> {
    Vec::new()
}

/// Active microphones (`render` false) or outputs (true): (`node.name`, description).
pub fn endpoints(render: bool) -> Vec<(String, String)> {
    let want = if render {
        DeviceKind::Sink
    } else {
        DeviceKind::Source
    };
    sort_devices(
        pw::snapshot()
            .nodes
            .iter()
            .filter(|n| classify_device(&n.class) == Some(want))
            .map(|n| {
                (
                    n.name.clone(),
                    device_label(&n.name, &n.description, &n.nick),
                )
            })
            .collect(),
    )
}

/// Apps that currently play audio, as shown in the CLI list.
pub fn audio_apps() -> Vec<String> {
    let snap = pw::snapshot();
    app_list(
        snap.nodes
            .iter()
            .filter(|n| n.class == pw::CLASS_APP_OUT)
            .map(|n| &n.props),
        std::process::id(),
    )
}

/// PipeWire output streams as `(pid, binary/app name, display name)` for the audio picker.
pub fn session_processes() -> Vec<(u32, String, String)> {
    let snap = pw::snapshot();
    snap.nodes
        .iter()
        .filter(|n| n.class == pw::CLASS_APP_OUT)
        .filter_map(|n| {
            let exe = crate::media::pwmatch::display_name(&n.props)?;
            let title = if n.props.app_name.trim().is_empty() {
                exe.clone()
            } else {
                n.props.app_name.clone()
            };
            Some((n.props.pid.unwrap_or(0), exe, title))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_ppid_handles_odd_names() {
        assert_eq!(parse_stat_ppid("42 (bash) S 41 42 42 0 -1"), Some(41));
        assert_eq!(parse_stat_ppid("42 (a b) c) R 7 1 1"), Some(7));
        assert_eq!(parse_stat_ppid("garbage"), None);
        assert_eq!(parse_stat_ppid("1 (x)"), None);
    }

    #[test]
    fn keepalive_paces_in_real_time() {
        let t0 = Instant::now();
        assert_eq!(keepalive_step(t0, t0 + FRAME_MS).0, 0);
        let (n, next) = keepalive_step(t0 + FRAME_MS, t0 + FRAME_MS);
        assert_eq!((n, next), (1, t0 + FRAME_MS * 2));
        // a long stall never bursts more than 3 frames and re-anchors the cadence
        let now = t0 + Duration::from_secs(2);
        let (n, next) = keepalive_step(now, t0);
        assert!(n <= 4, "{n}");
        assert_eq!(next, now + FRAME_MS);
    }

    #[test]
    fn own_process_is_listed() {
        let me = std::process::id();
        assert!(processes().iter().any(|(p, _, _)| *p == me));
    }
}
