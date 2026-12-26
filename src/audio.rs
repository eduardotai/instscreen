//! Audio: WASAPI loopback (whole system, system minus one app, or one app only) -> Opus -> hub (D2).
//! "Sistema sem o Discord" avoids sending your own Discord voice chat back to your friends.

pub(crate) use crate::media::audio::*;

use anyhow::{Context, Result, anyhow, bail};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Interface, implement};

use crate::rtc::Hub;

/// RAII wrapper for a Win32 event HANDLE: never leaked on early error and never closed while
/// an async COM callback still holds an `Arc<Event>`.
pub(crate) struct Event(pub(crate) HANDLE);
unsafe impl Send for Event {}
unsafe impl Sync for Event {}
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// RAII COM initializer for worker threads.
pub(crate) struct ComGuard(bool);
impl ComGuard {
    pub(crate) fn init() -> Self {
        let ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        Self(ok)
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

const FRAME: usize = crate::media::audio::FRAME_SAMPLES; // 20 ms

pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioCapture {
    pub fn start(mode: AudioMode, hub: Arc<Hub>) -> Result<Option<Self>> {
        if mode == AudioMode::Off {
            return Ok(None);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let thread = std::thread::Builder::new()
            .name("instscreen-audio".into())
            .spawn(move || {
                crate::prio::streaming("Audio");
                let _com = ComGuard::init();
                let open_all = || -> Result<Vec<(IAudioClient, Event)>> {
                    match &mode {
                        AudioMode::Apps(apps) if apps.is_empty() => {
                            bail!("nenhum app selecionado para o áudio")
                        }
                        AudioMode::Apps(apps) => apps
                            .iter()
                            .map(|(pid, name)| {
                                open_client(&AudioMode::App {
                                    pid: *pid,
                                    name: name.clone(),
                                })
                            })
                            .collect(),
                        m => open_client(m).map(|c| vec![c]),
                    }
                };
                let mut client = match open_all() {
                    Ok(c) => {
                        let _ = ready_tx.send(Ok(()));
                        c
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let mut rtp: u64 = 0;
                while !s2.load(Relaxed) {
                    match run(client, &hub, &s2, &mut rtp) {
                        Ok(()) => break,
                        Err(e) => {
                            // Device unplugged or default output switched: try reopening on the new endpoint.
                            let invalidated = e
                                .downcast_ref::<windows::core::Error>()
                                .is_some_and(|we| we.code() == AUDCLNT_E_DEVICE_INVALIDATED);
                            if !invalidated || s2.load(Relaxed) {
                                eprintln!("[audio] parou: {e:#}");
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(250));
                            match open_all() {
                                Ok(c) => client = c,
                                Err(e) => {
                                    eprintln!("[audio] reabrir falhou: {e:#}");
                                    break;
                                }
                            }
                        }
                    }
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow!("thread de áudio morreu"))??;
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

pub(crate) fn wave_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
        nChannels: 2,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(Arc<Event>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _op: windows_core::Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        unsafe { SetEvent(self.0.0) }
    }
}

fn open_client(mode: &AudioMode) -> Result<(IAudioClient, Event)> {
    unsafe {
        let event = Event(CreateEventW(None, false, false, None)?);
        let fmt = wave_format();
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let client: IAudioClient = match mode {
            AudioMode::System => {
                let en: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let dev = en
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .context("sem saída de áudio")?;
                dev.Activate(CLSCTX_ALL, None)?
            }
            AudioMode::SystemExcept { pid, .. } | AudioMode::App { pid, .. } => {
                let loopback_mode = if matches!(mode, AudioMode::App { .. }) {
                    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                } else {
                    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                };
                let params = AUDIOCLIENT_ACTIVATION_PARAMS {
                    ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                    Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                        ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                            TargetProcessId: *pid,
                            ProcessLoopbackMode: loopback_mode,
                        },
                    },
                };
                // ManuallyDrop from the start: `pBlobData` points to `params` on our stack, so
                // `PropVariantClear` must NEVER run on it (even if an early `?` unwinds).
                let mut pv = std::mem::ManuallyDrop::new(PROPVARIANT::default());
                {
                    let inner = &mut *pv.Anonymous.Anonymous;
                    inner.vt = VT_BLOB;
                    inner.Anonymous.blob.cbSize =
                        std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32;
                    inner.Anonymous.blob.pBlobData = &params as *const _ as *mut u8;
                }
                let done = Arc::new(Event(CreateEventW(None, false, false, None)?));
                let handler: IActivateAudioInterfaceCompletionHandler =
                    Activated(done.clone()).into();
                let op = ActivateAudioInterfaceAsync(
                    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                    &IAudioClient::IID,
                    Some(&*pv),
                    &handler,
                )?;
                let w = WaitForSingleObject(done.0, 5000);
                if w != WAIT_OBJECT_0 {
                    bail!("ativação do loopback por processo expirou");
                }
                let mut hr = windows::core::HRESULT(0);
                let mut iface = None;
                op.GetActivateResult(&mut hr, &mut iface)?;
                hr.ok()
                    .context("loopback por processo não suportado (Windows 10 2004+ necessário)")?;
                iface.ok_or_else(|| anyhow!("sem IAudioClient"))?.cast()?
            }
            AudioMode::Off | AudioMode::Apps(_) => unreachable!(),
        };
        // Event-driven shared mode: hnsBufferDuration is ring capacity (not latency — the event
        // still fires every ~10 ms engine period). Asking for 0 gave only a 1-period (10 ms) ring
        // that overflowed with DATA_DISCONTINUITY whenever the below-normal thread slipped >10 ms.
        // 50 ms capacity absorbs scheduler jitter with zero extra steady-state latency.
        let mut init_err = None;
        for hns in [500_000i64, 400_000, 200_000, 0] {
            match client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, hns, 0, &fmt, None) {
                Ok(()) => {
                    init_err = None;
                    break;
                }
                Err(e) => init_err = Some(e),
            }
        }
        if let Some(e) = init_err {
            return Err(e).context("IAudioClient::Initialize");
        }
        client.SetEventHandle(event.0)?;
        Ok((client, event))
    }
}

fn run(
    clients: Vec<(IAudioClient, Event)>,
    hub: &Arc<Hub>,
    stop: &AtomicBool,
    rtp: &mut u64,
) -> Result<()> {
    if clients.is_empty() {
        return Ok(());
    }
    let captures: Vec<IAudioCaptureClient> = clients
        .iter()
        .map(|(c, _)| unsafe { c.GetService() })
        .collect::<windows::core::Result<_>>()?;
    let mut enc = rusty_opus::OpusEncoder::new(RATE as i32, 2, rusty_opus::Application::Audio)
        .map_err(|e| anyhow!("opus: {e:?}"))?;
    enc.bitrate_bps = 128_000;
    for (c, _) in &clients {
        unsafe { c.Start()? };
    }
    struct StopGuard<'a>(&'a [(IAudioClient, Event)]);
    impl Drop for StopGuard<'_> {
        fn drop(&mut self) {
            for (c, _) in self.0 {
                unsafe {
                    let _ = c.Stop();
                }
            }
        }
    }
    let _stop_guard = StopGuard(&clients);

    let handles: Vec<HANDLE> = clients.iter().map(|(_, e)| e.0).collect();
    let need = FRAME * 2;
    // Several apps: keep one extra frame in hand while active, so a slightly late app lands in its frame.
    let cushion = if clients.len() > 1 { need * 2 } else { need };
    let mut qs: Vec<Vec<f32>> = vec![Vec::with_capacity(need * 8); clients.len()];
    // WASAPI QPC of qs[i][0], 100 ns. 0 = unknown (fall back to queue-age vs now).
    let mut heads: Vec<i64> = vec![0; clients.len()];
    let mut frame = vec![0f32; need];
    let mut packet = vec![0u8; 4000];
    let mut last_audio = Instant::now();
    let mut next_silence = last_audio + Duration::from_millis(20);
    while !stop.load(Relaxed) {
        let mut got_wasapi = false;
        unsafe {
            if handles.len() == 1 {
                let _ = WaitForSingleObject(handles[0], 10);
            } else {
                let _ = WaitForMultipleObjects(&handles, false, 10);
            }
            for (i, (capture, pcm)) in captures.iter().zip(qs.iter_mut()).enumerate() {
                loop {
                    let n = capture.GetNextPacketSize()?;
                    if n == 0 {
                        break;
                    }
                    let mut data = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    let mut qpc_pos = 0u64;
                    capture.GetBuffer(
                        &mut data,
                        &mut frames,
                        &mut flags,
                        None,
                        Some(&mut qpc_pos),
                    )?;
                    let samples = frames as usize * 2;
                    if samples > 0 {
                        got_wasapi = true;
                    }
                    let ts_bad = (flags & (AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32)) != 0;
                    if pcm.is_empty() && qpc_pos != 0 && !ts_bad {
                        heads[i] = qpc_pos as i64;
                    }
                    if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                        pcm.extend(std::iter::repeat_n(0.0, samples));
                    } else {
                        pcm.extend_from_slice(std::slice::from_raw_parts(
                            data as *const f32,
                            samples,
                        ));
                    }
                    capture.ReleaseBuffer(frames)?;
                }
            }
        }
        // Drift guard: cap capture queue so latency cannot grow unbounded.
        let mut skip_rtp = 0u64;
        for (i, pcm) in qs.iter_mut().enumerate() {
            let skipped = trim_capture_queue(pcm, need);
            skip_rtp = skip_rtp.max(skipped);
            if skipped > 0 && heads[i] != 0 {
                heads[i] =
                    crate::media::audio::advance_pcm_qpc(heads[i], skipped as usize * 2, 2, RATE);
            }
        }
        *rtp += skip_rtp;
        let mut emitted = false;
        let has_peers = hub.len() > 0;
        while qs.iter().map(|q| q.len()).max().unwrap_or(0) >= cushion {
            let capture_time = audio_capture_time(&qs, &heads);
            for (i, q) in qs.iter().enumerate() {
                let take = q.len().min(need);
                if take == 0 {
                    continue;
                }
                if heads[i] != 0 {
                    heads[i] = crate::media::audio::advance_pcm_qpc(heads[i], take, 2, RATE);
                }
                if q.len() <= need {
                    heads[i] = 0;
                }
            }
            mix_frame(&mut qs, &mut frame);
            if has_peers {
                let len = enc
                    .encode(&frame, FRAME, &mut packet)
                    .map_err(|e| anyhow!("opus: {e:?}"))?;
                hub.send_audio(&packet[..len], *rtp, capture_time);
            }
            *rtp += FRAME as u64;
            emitted = true;
        }
        let now = Instant::now();
        if got_wasapi || emitted {
            last_audio = now;
        }
        if emitted {
            next_silence = now + Duration::from_millis(20);
        } else if crate::media::audio::silence_keepalive_due(now, last_audio, next_silence) {
            // Loopback delivers nothing while nothing plays: after SILENCE_GRACE without OS
            // packets, keep audio RTP advancing at real-time 20 ms (never chopping active audio).
            while now >= next_silence {
                let capture_time = audio_capture_time(&qs, &heads);
                mix_frame(&mut qs, &mut frame);
                for h in heads.iter_mut() {
                    *h = 0;
                }
                if has_peers {
                    let len = enc
                        .encode(&frame, FRAME, &mut packet)
                        .map_err(|e| anyhow!("opus: {e:?}"))?;
                    hub.send_audio(&packet[..len], *rtp, capture_time);
                }
                *rtp += FRAME as u64;
                next_silence += Duration::from_millis(20);
                // If we woke up after a long sleep, don't burst more than 3 frames.
                if now.saturating_duration_since(next_silence) > Duration::from_millis(60) {
                    next_silence = now + Duration::from_millis(20);
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Capture timestamp (QPC, 100 ns) of the oldest sample about to be mixed. Prefers WASAPI's
/// packet QPC when GetBuffer provided one; otherwise `now` minus queue age.
fn audio_capture_time(qs: &[Vec<f32>], heads: &[i64]) -> i64 {
    let now = crate::rtc::qpc_now_100ns();
    qs.iter()
        .zip(heads)
        .filter(|(q, _)| !q.is_empty())
        .map(|(q, &head)| {
            if head != 0 {
                head
            } else {
                crate::media::audio::capture_time_100ns(now, q.len(), 2, RATE)
            }
        })
        .min()
        .unwrap_or(now)
}

/// Active WASAPI render sessions as `(pid, exe basename, display name)` for the audio picker.
pub fn session_processes() -> Vec<(u32, String, String)> {
    session_processes_inner().unwrap_or_default()
}

fn session_processes_inner() -> Result<Vec<(u32, String, String)>> {
    let _com = ComGuard::init();
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
        let mgr: IAudioSessionManager2 = dev.Activate(CLSCTX_ALL, None)?;
        let sessions = mgr.GetSessionEnumerator()?;
        let n = sessions.GetCount()?;
        let mut out = Vec::new();
        for i in 0..n {
            let ctl: IAudioSessionControl = sessions.GetSession(i)?;
            let ctl2: IAudioSessionControl2 = ctl.cast()?;
            let pid = ctl2.GetProcessId().unwrap_or(0);
            if pid == 0 {
                continue;
            }
            let Some(exe) = process_exe(pid) else {
                continue;
            };
            let display = ctl
                .GetDisplayName()
                .ok()
                .and_then(|p| {
                    let s = p.to_string().ok();
                    windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as _));
                    s
                })
                .filter(|s| !s.is_empty() && !s.starts_with('@'))
                .unwrap_or_else(|| exe.clone());
            out.push((pid, exe, display));
        }
        Ok(out)
    }
}

fn process_exe(pid: u32) -> Option<String> {
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut path = [0u16; 512];
        let mut len = path.len() as u32;
        let ok = QueryFullProcessImageNameW(
            h,
            PROCESS_NAME_FORMAT(0),
            windows::core::PWSTR(path.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(h);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&path[..len as usize]);
        full.rsplit(['\\', '/']).next().map(String::from)
    }
}

/// Picker names of user apps (windows ∪ audio sessions), for the CLI list.
pub fn audio_apps() -> Vec<String> {
    crate::media::apps::build_audio_apps(
        &crate::media::apps::candidates_from_pairs(
            crate::capture::window_processes(),
            session_processes(),
        ),
        std::process::id(),
    )
    .into_iter()
    .map(|a| a.id)
    .collect()
}

/// Decodes a Win32 NUL-terminated UTF-16 buffer, stopping at the first NUL so stale bytes left
/// after reusing a `PROCESSENTRY32W` across `Process32NextW` calls are ignored.
pub(crate) fn utf16z_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// All processes: (pid, parent pid, exe name).
pub fn processes() -> Vec<(u32, u32, String)> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let name = utf16z_to_string(&e.szExeFile);
                out.push((e.th32ProcessID, e.th32ParentProcessID, name));
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Processes Windows would wrongly count as `pid`'s children. Process loopback picks "the app
/// and its children" by recorded parent pid, even a dead parent's: when the game reuses the pid
/// of, say, explorer's long-gone parent, "só o jogo" captures the whole system. A real child is
/// always born after its parent; one born before is an orphan of the pid's previous owner.
pub fn adopted(pid: u32) -> Vec<String> {
    adopted_in(&processes(), birth, pid)
}

/// Process creation time (FILETIME ticks), if we may ask.
fn birth(pid: u32) -> Option<u64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let [mut c, mut e, mut k, mut u] = [FILETIME::default(); 4];
        let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).is_ok();
        let _ = CloseHandle(h);
        ok.then_some((c.dwHighDateTime as u64) << 32 | c.dwLowDateTime as u64)
    }
}

/// Active microphones (`render` false) or outputs (true): (endpoint id, friendly name).
pub fn endpoints(render: bool) -> Vec<(String, String)> {
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::System::Com::STGM_READ;
    let list = || -> Result<Vec<(String, String)>> {
        let _com = ComGuard::init();
        unsafe {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let flow = if render { eRender } else { eCapture };
            let all = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
            let mut out = vec![];
            for i in 0..all.GetCount()? {
                let dev = all.Item(i)?;
                let id = dev.GetId()?;
                let id_s = id.to_string()?;
                windows::Win32::System::Com::CoTaskMemFree(Some(id.0 as _));
                let name = dev
                    .OpenPropertyStore(STGM_READ)
                    .and_then(|p| p.GetValue(&PKEY_Device_FriendlyName))
                    .map(|v| v.to_string())
                    .unwrap_or_else(|_| id_s.clone());
                out.push((id_s, name));
            }
            Ok(out)
        }
    };
    list().unwrap_or_default()
}

/// The chosen device if it's still active, else the Windows default for that role.
pub(crate) unsafe fn open_device(
    en: &IMMDeviceEnumerator,
    chosen: &std::sync::Mutex<String>,
    flow: EDataFlow,
    role: ERole,
) -> windows::core::Result<IMMDevice> {
    let id = chosen.lock().unwrap().clone();
    unsafe {
        if !id.is_empty() {
            let w: Vec<u16> = id.encode_utf16().chain([0]).collect();
            if let Ok(d) = en.GetDevice(windows::core::PCWSTR(w.as_ptr()))
                && d.GetState().is_ok_and(|s| s == DEVICE_STATE_ACTIVE)
            {
                return Ok(d);
            }
        }
        en.GetDefaultAudioEndpoint(flow, role)
    }
}

#[cfg(test)]
mod isolation_tests {
    use super::*;

    #[test]
    fn utf16z_stops_at_first_nul_ignoring_stale_tail() {
        // Reused PROCESSENTRY32W.szExeFile buffer: longer name followed by shorter name leaves
        // stale bytes after the NUL terminator.
        let mut buf = [0u16; 260];
        let first: Vec<u16> = "discord_canary.exe\0".encode_utf16().collect();
        buf[..first.len()].copy_from_slice(&first);
        let second: Vec<u16> = "obs.exe\0".encode_utf16().collect();
        buf[..second.len()].copy_from_slice(&second);
        assert_eq!(utf16z_to_string(&buf), "obs.exe");
        assert_eq!(utf16z_to_string(&[0u16; 4]), "");
        let full: Vec<u16> = "no_nul".encode_utf16().collect();
        assert_eq!(utf16z_to_string(&full), "no_nul");
    }

    /// Peak sample captured in ~2 s with `mode`.
    fn peak(mode: AudioMode) -> f32 {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let (client, event) = open_client(&mode).unwrap();
            let cap: IAudioCaptureClient = client.GetService().unwrap();
            client.Start().unwrap();
            let t = Instant::now();
            let mut peak = 0f32;
            while t.elapsed() < Duration::from_secs(2) {
                let _ = WaitForSingleObject(event.0, 20);
                while cap.GetNextPacketSize().unwrap() > 0 {
                    let (mut d, mut f, mut fl) = (std::ptr::null_mut(), 0u32, 0u32);
                    cap.GetBuffer(&mut d, &mut f, &mut fl, None, None).unwrap();
                    if fl & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) == 0 && !d.is_null() {
                        for s in std::slice::from_raw_parts(d as *const f32, f as usize * 2) {
                            peak = peak.max(s.abs());
                        }
                    }
                    cap.ReleaseBuffer(f).unwrap();
                }
            }
            let _ = client.Stop();
            peak
        }
    }

    fn ps(cmd: &str) -> std::process::Child {
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", cmd])
            .spawn()
            .unwrap()
    }

    /// "Só um app" hears that app only, and Windows still counts an orphan as the child of
    /// its dead parent's pid (the reason `adopted` exists).
    #[test]
    #[ignore] // plays sound out loud
    fn app_mode_isolation() {
        let mut player = ps(
            "(New-Object Media.SoundPlayer 'C:/Windows/Media/Alarm01.wav').PlayLooping(); Start-Sleep 12",
        );
        let mut idle = ps("Start-Sleep 12");
        std::thread::sleep(Duration::from_secs(3));
        let other = peak(AudioMode::App {
            pid: idle.id(),
            name: "idle".into(),
        });
        let it = peak(AudioMode::App {
            pid: player.id(),
            name: "ps".into(),
        });
        let _ = (player.kill(), idle.kill());
        let _ = (player.wait(), idle.wait());
        let mut a = ps(
            "Start-Process powershell -WindowStyle Hidden -ArgumentList '-NoProfile','-Command',\"(New-Object Media.SoundPlayer 'C:/Windows/Media/Alarm02.wav').PlayLooping(); Start-Sleep 8\"",
        );
        let dead = a.id();
        let _ = a.wait();
        std::thread::sleep(Duration::from_secs(2));
        let orphan = peak(AudioMode::App {
            pid: dead,
            name: "dead".into(),
        });
        eprintln!("other={other} app={it} orphan-under-dead-pid={orphan}");
        assert!(it > 0.01 && other < 0.001);
        assert!(
            orphan > 0.01,
            "Windows no longer adopts orphans: `adopted` can go"
        );
    }

    #[test]
    fn mixes_apps_into_one_frame() {
        let mut qs = vec![vec![0.25; 6], vec![0.5; 2], vec![]];
        let mut out = vec![9.0; 4];
        mix_frame(&mut qs, &mut out);
        assert_eq!(
            out,
            [0.75, 0.75, 0.25, 0.25],
            "a short or silent app adds what it has"
        );
        assert_eq!(
            (qs[0].len(), qs[1].len()),
            (2, 0),
            "each queue gives one frame at most"
        );
    }

    #[test]
    fn adopted_spots_fake_children_only() {
        let mut child = ps("Start-Sleep 5");
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            adopted(std::process::id()).is_empty(),
            "a real child isn't adopted"
        );
        let _ = child.kill();
        let _ = child.wait();
        // 9 reused the pid of 1's dead parent: 1 and its child 2 are fake, 10 is real.
        let ps = [
            (1, 9, "explorer.exe"),
            (2, 1, "firefox.exe"),
            (10, 9, "launcher.exe"),
        ]
        .map(|(p, pp, n)| (p, pp, n.to_string()));
        let birth = |p| Some([0, 100, 200, 0, 0, 0, 0, 0, 0, 500, 600][p as usize]);
        assert_eq!(adopted_in(&ps, birth, 9), ["explorer.exe"]);
        assert!(adopted_in(&ps, birth, 10).is_empty());
    }
}
