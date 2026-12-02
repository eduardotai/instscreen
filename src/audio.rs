//! Audio: WASAPI loopback (whole system, system minus one app, or one app only) -> Opus -> hub (D2).
//! "Sistema sem o Discord" avoids sending your own Discord voice chat back to your friends.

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
const FRAME: usize = 960; // 20 ms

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
                crate::prio::below_normal("Audio");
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
                            let invalidated = e.downcast_ref::<windows::core::Error>().is_some_and(
                                |we| we.code() == AUDCLNT_E_DEVICE_INVALIDATED,
                            );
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
        // 100 ms buffer: plenty for a 10-20 ms poll, tiny latency cost.
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &fmt, None)
            .context("IAudioClient::Initialize")?;
        client.SetEventHandle(event.0)?;
        Ok((client, event))
    }
}

/// One 20 ms stereo frame summed from every app's queue (a queue short of a frame gives what it
/// has: a silent app delivers nothing at all), clamped so loud apps never clip Opus.
fn mix_frame(qs: &mut [Vec<f32>], out: &mut [f32]) {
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
    let mut frame = vec![0f32; need];
    let mut packet = vec![0u8; 4000];
    let mut next_silence = Instant::now() + Duration::from_millis(20);
    while !stop.load(Relaxed) {
        unsafe {
            if handles.len() == 1 {
                let _ = WaitForSingleObject(handles[0], 10);
            } else {
                let _ = WaitForMultipleObjects(&handles, false, 10);
            }
            for (capture, pcm) in captures.iter().zip(qs.iter_mut()) {
                loop {
                    let n = capture.GetNextPacketSize()?;
                    if n == 0 {
                        break;
                    }
                    let mut data = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    let samples = frames as usize * 2;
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
        // Drift guard: never let more than 100 ms pile up (latency over completeness).
        for pcm in qs.iter_mut().filter(|q| q.len() > need * 5) {
            let excess = pcm.len() - need * 2;
            pcm.drain(..excess - excess % need);
        }
        let mut emitted = false;
        let has_peers = hub.len() > 0;
        while qs.iter().map(|q| q.len()).max().unwrap_or(0) >= cushion {
            mix_frame(&mut qs, &mut frame);
            if has_peers {
                let len = enc
                    .encode(&frame, FRAME, &mut packet)
                    .map_err(|e| anyhow!("opus: {e:?}"))?;
                hub.send_audio(&packet[..len], *rtp);
            }
            *rtp += FRAME as u64;
            emitted = true;
        }
        let now = Instant::now();
        if emitted {
            next_silence = now + Duration::from_millis(20);
        } else if now >= next_silence {
            // Loopback delivers nothing while nothing plays: keep audio RTP advancing at real-time 20 ms
            // (and drain any partial multi-app cushion without stalling).
            while now >= next_silence {
                mix_frame(&mut qs, &mut frame);
                if has_peers {
                    let len = enc
                        .encode(&frame, FRAME, &mut packet)
                        .map_err(|e| anyhow!("opus: {e:?}"))?;
                    hub.send_audio(&packet[..len], *rtp);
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
                let name = String::from_utf16_lossy(&e.szExeFile)
                    .trim_end_matches('\0')
                    .to_string();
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

/// Processes Windows would wrongly count as `pid`'s children. Process loopback picks "the app
/// and its children" by recorded parent pid, even a dead parent's: when the game reuses the pid
/// of, say, explorer's long-gone parent, "só o jogo" captures the whole system. A real child is
/// always born after its parent; one born before is an orphan of the pid's previous owner.
pub fn adopted(pid: u32) -> Vec<String> {
    adopted_in(&processes(), birth, pid)
}

fn adopted_in(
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
        ok.then(|| (c.dwHighDateTime as u64) << 32 | c.dwLowDateTime as u64)
    }
}

pub fn discord_pid() -> Option<u32> {
    ["Discord.exe", "DiscordPTB.exe", "DiscordCanary.exe"]
        .iter()
        .find_map(|e| root_pid(e))
}

/// Chosen voice devices (endpoint ids; empty = Windows default). Read each time a device opens.
pub static MIC_DEVICE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
pub static OUT_DEVICE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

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
mod device_tests {
    #[test]
    fn endpoints_have_ids_and_names() {
        for render in [false, true] {
            let list = super::endpoints(render);
            assert!(
                list.iter()
                    .all(|(id, name)| !id.is_empty() && !name.is_empty())
            );
        }
    }
}

#[cfg(test)]
mod isolation_tests {
    use super::*;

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
