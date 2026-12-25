//! Audio out: decoded Opus (48 kHz stereo f32) -> default speakers via WASAPI.
//! One small jitter buffer per source (each voice-chat member, or the one stream), mixed on output:
//! a source starts playing at `target`, and is cut back to `target` when it grows past `max`.

pub(crate) use crate::media::playback::*;

use anyhow::{Context, Result, anyhow};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::audio::{ComGuard, Event, wave_format};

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
}

fn run(
    srcs: &Mutex<Vec<Src>>,
    stop: &AtomicBool,
    volume: &AtomicU32,
    tuning: Tuning,
    ready: &std::sync::mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    crate::prio::streaming("Audio");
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
