//! Audio out: decoded Opus (48 kHz stereo f32) -> default speakers via WASAPI.
//! One small jitter buffer per source (each voice-chat member, or the one stream), mixed on output:
//! a source starts playing at `target`, and is cut back to `target` when it grows past `max`.

use anyhow::{Context, Result, anyhow};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::audio::{ComGuard, Event, RATE, wave_format};

/// Interleaved stereo samples per millisecond.
const PER_MS: usize = RATE as usize * 2 / 1000;

#[derive(Clone, Copy)]
pub struct Tuning {
    pub target_ms: usize,
    pub max_ms: usize,
    /// WASAPI shared-mode buffer.
    pub device_ms: usize,
}

/// Screen share: smooth over the internet.
pub const STREAM: Tuning = Tuning {
    target_ms: 40,
    max_ms: 100,
    device_ms: 10,
};
/// Voice chat: 10 ms Opus frames, two frames of cushion, a tight cap.
pub const VOICE: Tuning = Tuning {
    target_ms: 20,
    max_ms: 80,
    device_ms: 10,
};

#[derive(Default)]
struct Src {
    id: u32,
    q: VecDeque<f32>,
    primed: bool,
}

type Mix = Arc<Mutex<Vec<Src>>>;

pub struct Playback {
    srcs: Mix,
    tuning: Tuning,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Playback {
    /// `volume`: 0..1 as f32 bits, read on every buffer fill.
    pub fn start(volume: Arc<AtomicU32>, tuning: Tuning) -> Result<Self> {
        let srcs: Mix = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (b, s, v) = (srcs.clone(), stop.clone(), volume);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let thread = std::thread::Builder::new()
            .name("instscreen-playback".into())
            .spawn(move || {
                if let Err(e) = run(&b, &s, &v, tuning, &ready_tx) {
                    let _ = ready_tx.try_send(Err(anyhow!("{e:#}")));
                    eprintln!("[playback] parou: {e:#}");
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow!("thread de áudio morreu"))??;
        Ok(Self {
            srcs,
            tuning,
            stop,
            thread: Some(thread),
        })
    }

    /// No sound card: every 20 ms the mix goes to `out` (stereo, 1920 samples). Used to send a
    /// voice room to a browser.
    pub fn start_virtual(
        tuning: Tuning,
        mut out: impl FnMut(&[f32]) + Send + 'static,
    ) -> Result<Self> {
        let srcs: Mix = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (b, s) = (srcs.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("instscreen-mix".into())
            .spawn(move || {
                crate::prio::below_normal("Audio");
                let mut next = std::time::Instant::now();
                let mut buf = vec![0f32; 20 * PER_MS];
                while !s.load(Relaxed) {
                    let now = std::time::Instant::now();
                    // Cap catch-up burst after sleep/stall to at most 3 frames (60 ms).
                    if now.saturating_duration_since(next) > std::time::Duration::from_millis(60) {
                        next = now - std::time::Duration::from_millis(40);
                    }
                    while now >= next {
                        mix(
                            &mut b.lock().unwrap(),
                            &mut buf,
                            tuning.target_ms * PER_MS,
                            1.0,
                        );
                        out(&buf);
                        next += std::time::Duration::from_millis(20);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(3));
                }
            })?;
        Ok(Self {
            srcs,
            tuning,
            stop,
            thread: Some(thread),
        })
    }

    pub fn push(&self, pcm: &[f32]) {
        self.push_from(0, pcm);
    }

    pub fn push_from(&self, id: u32, pcm: &[f32]) {
        let mut srcs = self.srcs.lock().unwrap();
        let i = match srcs.iter().position(|s| s.id == id) {
            Some(i) => i,
            None => {
                srcs.push(Src {
                    id,
                    ..Default::default()
                });
                srcs.len() - 1
            }
        };
        let q = &mut srcs[i].q;
        q.extend(pcm);
        trim(q, self.tuning);
    }

    pub fn remove(&self, id: u32) {
        self.srcs.lock().unwrap().retain(|s| s.id != id);
    }
}

/// Keeps latency bounded: if more than max is queued (clock drift, a burst after a stall), drop to target.
fn trim(b: &mut VecDeque<f32>, t: Tuning) {
    if b.len() > t.max_ms * PER_MS {
        let cut = (b.len() - t.target_ms * PER_MS) & !1; // keep L/R aligned
        b.drain(..cut);
    }
}

/// Sums every primed source into `out` using contiguous `VecDeque` slices (SIMD-friendly).
/// Returns `true` if any active audio was written, or `false` if pure silence (in which case
/// `out` is untouched so WASAPI can pass `AUDCLNT_BUFFERFLAGS_SILENT` with zero memory writes).
fn mix_active(srcs: &mut [Src], out: &mut [f32], target: usize, vol: f32) -> bool {
    let silent = vol <= 0.0;
    let mut wrote = false;
    for s in srcs.iter_mut() {
        if !s.primed && s.q.len() >= target {
            s.primed = true;
        }
        if !s.primed {
            continue;
        }
        let take = s.q.len().min(out.len());
        if !silent && take > 0 {
            if !wrote {
                out.fill(0.0);
                wrote = true;
            }
            let (a, b) = s.q.as_slices();
            let n1 = a.len().min(take);
            for (o, &v) in out[..n1].iter_mut().zip(&a[..n1]) {
                *o += v;
            }
            let n2 = take - n1;
            if n2 > 0 {
                for (o, &v) in out[n1..take].iter_mut().zip(&b[..n2]) {
                    *o += v;
                }
            }
        }
        s.q.drain(..take);
        if s.q.is_empty() {
            s.primed = false;
        }
    }
    if wrote {
        for o in out.iter_mut() {
            *o = (*o * vol).clamp(-1.0, 1.0);
        }
    }
    wrote
}

/// Sums every primed source into `out` (zero-filled on silence).
fn mix(srcs: &mut [Src], out: &mut [f32], target: usize, vol: f32) {
    if !mix_active(srcs, out, target, vol) {
        out.fill(0.0);
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(
    srcs: &Mutex<Vec<Src>>,
    stop: &AtomicBool,
    volume: &AtomicU32,
    tuning: Tuning,
    ready: &std::sync::mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    crate::prio::below_normal("Audio");
    let _com = ComGuard::init();
    let mut signaled_ready = false;
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        // Reopens on the new device when the person picks another output or the endpoint hot-swaps.
        while !stop.load(Relaxed) {
            let generation = crate::audio::OUT_GEN.load(Relaxed);
            let open_res = (|| -> Result<(IAudioClient, Event, IAudioRenderClient, u32)> {
                let dev =
                    crate::audio::open_device(&en, &crate::audio::OUT_DEVICE, eRender, eConsole)
                        .context("sem saída de áudio")?;
                let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
                let event = Event(CreateEventW(None, false, false, None)?);
                client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                        tuning.device_ms as i64 * 10_000,
                        0,
                        &wave_format(),
                        None,
                    )
                    .context("IAudioClient::Initialize (saída)")?;
                client.SetEventHandle(event.0)?;
                let render: IAudioRenderClient = client.GetService()?;
                let size = client.GetBufferSize()?;
                client.Start()?;
                Ok((client, event, render, size))
            })();
            let (client, event, render, size) = match open_res {
                Ok(v) => v,
                Err(e) if !signaled_ready => return Err(e),
                Err(_) => {
                    // Device temporarily absent after unplug: wait and retry until a device returns.
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    continue;
                }
            };
            if !signaled_ready {
                let _ = ready.try_send(Ok(()));
                signaled_ready = true;
            }
            let mut loop_err: Option<windows::core::Error> = None;
            while !stop.load(Relaxed) && crate::audio::OUT_GEN.load(Relaxed) == generation {
                let _ = WaitForSingleObject(event.0, 50);
                let pad = match client.GetCurrentPadding() {
                    Ok(p) => p,
                    Err(e) => {
                        loop_err = Some(e);
                        break;
                    }
                };
                let free = size.saturating_sub(pad);
                if free == 0 {
                    continue;
                }
                let p = match render.GetBuffer(free) {
                    Ok(p) => p as *mut f32,
                    Err(e) => {
                        loop_err = Some(e);
                        break;
                    }
                };
                let out = std::slice::from_raw_parts_mut(p, free as usize * 2);
                let vol = f32::from_bits(volume.load(Relaxed));
                let active = mix_active(
                    &mut srcs.lock().unwrap(),
                    out,
                    tuning.target_ms * PER_MS,
                    vol,
                );
                let flags = if active {
                    0
                } else {
                    AUDCLNT_BUFFERFLAGS_SILENT.0 as u32
                };
                if let Err(e) = render.ReleaseBuffer(free, flags) {
                    loop_err = Some(e);
                    break;
                }
            }
            let _ = client.Stop();
            drop(event);
            if let Some(e) = loop_err {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    continue;
                }
                return Err(e.into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trim_keeps_latency_bounded() {
        let max = STREAM.max_ms * PER_MS;
        let mut b: VecDeque<f32> = (0..max + 101).map(|i| i as f32).collect();
        trim(&mut b, STREAM);
        assert!(b.len() <= STREAM.target_ms * PER_MS + 1);
        assert_eq!(b.len() % 2, (max + 101) % 2); // L/R pairs untouched
        let mut small: VecDeque<f32> = (0..10).map(|i| i as f32).collect();
        trim(&mut small, STREAM);
        assert_eq!(small.len(), 10);
    }
    #[test]
    fn mixes_sources_and_waits_for_cushion() {
        let src = |id, n, v| Src {
            id,
            q: std::iter::repeat_n(v, n).collect(),
            primed: false,
        };
        let mut srcs = vec![src(1, 4, 0.25), src(2, 4, 0.5), src(3, 1, 0.9)];
        let mut out = [0f32; 4];
        mix(&mut srcs, &mut out, 2, 1.0);
        assert_eq!(out, [0.75; 4]); // 3 is below the cushion: silent, not choppy
        assert!(!srcs[0].primed && srcs[2].primed == false && srcs[2].q.len() == 1);
        let mut loud = vec![src(1, 2, 0.9), src(2, 2, 0.9)];
        mix(&mut loud, &mut out[..2], 2, 1.0);
        assert_eq!(out[..2], [1.0, 1.0]); // clipped, never wraps
    }
    #[test]
    fn mix_handles_wrapped_ring_and_zero_volume() {
        // Force VecDeque wrap-around so `as_slices()` returns two non-empty slices.
        let mut q = VecDeque::with_capacity(8);
        for i in 0..6 {
            q.push_back(i as f32);
        }
        q.drain(..4); // head moved forward
        for v in [0.25, 0.5, 0.75, 0.25] {
            q.push_back(v); // wraps around end of ring buffer
        }
        let (a, b) = q.as_slices();
        assert!(!a.is_empty() && !b.is_empty(), "expected wrapped VecDeque");
        let mut srcs = vec![Src {
            id: 1,
            q,
            primed: true,
        }];
        let mut out = [9.0f32; 6];
        mix(&mut srcs, &mut out, 2, 0.5);
        assert_eq!(out, [2.0f32, 2.5, 0.125, 0.25, 0.375, 0.125].map(|v| v.clamp(-1.0, 1.0)));
        assert!(srcs[0].q.is_empty() && !srcs[0].primed);

        // Zero volume still drains primed queue without emitting audio.
        let mut silent = vec![Src {
            id: 2,
            q: VecDeque::from([0.8, 0.8, 0.8, 0.8]),
            primed: true,
        }];
        let mut out2 = [1.0f32; 2];
        mix(&mut silent, &mut out2, 2, 0.0);
        assert_eq!(out2, [0.0, 0.0]);
        assert_eq!(silent[0].q.len(), 2);
    }
}
