//! Hardware H.264 via Media Foundation (NVENC/AMF/QuickSync behind one API), fed D3D11 NV12
//! textures directly (regra 2 do PRD). Runs its own thread; frames are dropped, never queued (N10).

use anyhow::{Context, Result, anyhow, bail};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use crate::audio::ComGuard;
use crate::gpu::SendCom;

/// RAII wrapper for `MFStartup`/`MFShutdown`.
pub(crate) struct MfGuard;
impl MfGuard {
    pub(crate) fn init() -> windows::core::Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)? };
        Ok(Self)
    }
}
impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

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

#[derive(Default)]
struct Pending {
    bitrate: Option<u32>,
    keyframe: bool,
}

enum EncMsg {
    Frame(Arc<SendCom<ID3D11Texture2D>>, i64),
    Event(u32),
    EventErr(windows::core::Error),
    Stop,
}

pub struct Encoder {
    tx: Option<Sender<EncMsg>>,
    queued: Arc<AtomicUsize>,
    pending: Arc<Mutex<Pending>>,
    has_pending: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub name: String,
    pub dropped: Arc<std::sync::atomic::AtomicU64>,
}

impl Encoder {
    pub fn start(
        device: &ID3D11Device,
        cfg: EncoderConfig,
        mut on_output: impl FnMut(EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        let (tx, rx) = channel::<EncMsg>();
        let queued = Arc::new(AtomicUsize::new(0));
        let pending = Arc::new(Mutex::new(Pending::default()));
        let has_pending = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let device = SendCom(device.clone());
        let (ready_tx, ready_rx) = sync_channel::<Result<String>>(1);
        let (p2, hp2, stop2, q2, ev_tx) = (
            pending.clone(),
            has_pending.clone(),
            stop.clone(),
            queued.clone(),
            tx.clone(),
        );
        let thread = std::thread::Builder::new()
            .name("instscreen-encoder".into())
            .spawn(move || {
                let device = device;
                crate::prio::below_normal("Capture");
                let _com = ComGuard::init();
                let _mf = match MfGuard::init() {
                    Ok(g) => g,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.into()));
                        return;
                    }
                };
                let mft = match Mft::new(&device.0, cfg) {
                    Ok(m) => {
                        let _ = ready_tx.send(Ok(m.name.clone()));
                        m
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                // Dedicated blocking event pump: wakes the encoder immediately via GetEvent(0)
                // instead of 1 ms (really 15.6 ms on Windows) polling sleeps.
                let ev_gen = SendCom(mft.events.clone());
                let ev_stop = stop2.clone();
                let _pump = std::thread::Builder::new()
                    .name("instscreen-mf-ev".into())
                    .spawn(move || {
                        crate::prio::below_normal("Capture");
                        let _com = ComGuard::init();
                        let ev_gen = ev_gen;
                        loop {
                            match unsafe {
                                ev_gen
                                    .0
                                    .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                            } {
                                Ok(ev) => match unsafe { ev.GetType() } {
                                    Ok(ty) => {
                                        if ev_tx.send(EncMsg::Event(ty)).is_err() {
                                            break;
                                        }
                                        if ty == METransformDrainComplete.0 as u32 {
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        if !ev_stop.load(Relaxed) {
                                            let _ = ev_tx.send(EncMsg::EventErr(e));
                                        }
                                        break;
                                    }
                                },
                                Err(e) => {
                                    if !ev_stop.load(Relaxed) {
                                        let _ = ev_tx.send(EncMsg::EventErr(e));
                                    }
                                    break;
                                }
                            }
                        }
                    });
                if let Err(e) = mft.run(cfg, rx, &q2, p2, &hp2, &stop2, &mut on_output) {
                    eprintln!("[encoder] parou: {e:#}");
                }
                // `mft` drops BEFORE `_mf` (IMFTransform::Shutdown unblocks any pending GetEvent(0)).
                drop(mft);
            })?;
        let name = ready_rx
            .recv()
            .map_err(|_| anyhow!("encoder thread died"))??;
        Ok(Self {
            tx: Some(tx),
            queued,
            pending,
            has_pending,
            stop,
            thread: Some(thread),
            name,
            dropped: Default::default(),
        })
    }

    /// Non-blocking: at most 2 frames ever wait for the encoder (PRD: "fila de 1 a 2").
    pub(crate) fn push(&self, tex: Arc<SendCom<ID3D11Texture2D>>, capture_time: i64) {
        if let Some(tx) = &self.tx {
            if self.queued.load(Relaxed) >= 2 {
                self.dropped.fetch_add(1, Relaxed);
                return;
            }
            self.queued.fetch_add(1, Relaxed);
            if tx.send(EncMsg::Frame(tex, capture_time)).is_err() {
                self.queued.fetch_sub(1, Relaxed);
            }
        }
    }

    pub fn set_bitrate(&self, bps: u32) {
        self.pending.lock().unwrap().bitrate = Some(bps);
        self.has_pending.store(true, Release);
    }

    pub fn force_keyframe(&self) {
        self.pending.lock().unwrap().keyframe = true;
        self.has_pending.store(true, Release);
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(EncMsg::Stop);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Mft {
    mft: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Option<ICodecAPI>,
    _manager: IMFDXGIDeviceManager,
    name: String,
    in_id: u32,
    out_id: u32,
}

fn var_u32(v: u32) -> VARIANT {
    use windows::Win32::System::Variant::*;
    let mut var = VARIANT::default();
    unsafe {
        let inner = &mut *var.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = v;
    }
    var
}

pub(crate) fn var_bool(v: bool) -> VARIANT {
    use windows::Win32::System::Variant::*;
    let mut var = VARIANT::default();
    unsafe {
        let inner = &mut *var.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = windows::Win32::Foundation::VARIANT_BOOL(if v { -1 } else { 0 });
    }
    var
}

pub(crate) fn set_codec(codec: &ICodecAPI, key: &GUID, v: VARIANT) {
    unsafe {
        let _ = codec.SetValue(key, &v);
    }
}

impl Mft {
    fn new(device: &ID3D11Device, cfg: EncoderConfig) -> Result<Self> {
        unsafe {
            let input = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let output = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };
            let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut acts,
                &mut count,
            )?;
            if count == 0 || acts.is_null() {
                // shortcut: no software fallback yet (N4 says it must be explicit + warned).
                bail!("nenhum encoder H.264 de hardware encontrado nesta GPU");
            }
            let list = std::slice::from_raw_parts_mut(acts, count as usize);
            let candidates: Vec<IMFActivate> = list.iter_mut().filter_map(|a| a.take()).collect();
            CoTaskMemFree(Some(acts as _));

            // Dual-GPU laptops expose one HW MFT per adapter: try each until one accepts our D3D11 device.
            let mut last_err = anyhow!("nenhum encoder H.264 de hardware aceitou a GPU");
            for act in candidates {
                match Self::init_one(&act, device, cfg) {
                    Ok(m) => return Ok(m),
                    Err(e) => last_err = e,
                }
            }
            Err(last_err)
        }
    }

    unsafe fn init_one(act: &IMFActivate, device: &ID3D11Device, cfg: EncoderConfig) -> Result<Self> {
        unsafe {
            let mut name = String::from("encoder de hardware");
            let mut pw = windows::core::PWSTR::null();
            let mut len = 0;
            if act
                .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pw, &mut len)
                .is_ok()
            {
                name = pw.to_string().unwrap_or(name);
                CoTaskMemFree(Some(pw.0 as _));
            }

            let mft: IMFTransform = act.ActivateObject()?;
            // Ensure async MFT worker threads are shut down cleanly if setup fails halfway.
            struct ShutdownOnErr(Option<IMFTransform>);
            impl Drop for ShutdownOnErr {
                fn drop(&mut self) {
                    if let Some(m) = self.0.take() {
                        unsafe {
                            if let Ok(s) = m.cast::<IMFShutdown>() {
                                let _ = s.Shutdown();
                            }
                        }
                    }
                }
            }
            let mut guard = ShutdownOnErr(Some(mft));
            let mft = guard.0.as_ref().unwrap();

            let attrs = mft.GetAttributes()?;
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            let events: IMFMediaEventGenerator = mft.cast().context("encoder não é assíncrono")?;

            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.unwrap();
            manager.ResetDevice(device, token)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("encoder recusou o device D3D11")?;

            let (mut in_id, mut out_id) = (0u32, 0u32);
            if mft
                .GetStreamIDs(
                    std::slice::from_mut(&mut in_id),
                    std::slice::from_mut(&mut out_id),
                )
                .is_err()
            {
                in_id = 0;
                out_id = 0;
            }

            let fps = cfg.fps.max(1);
            let codec: Option<ICodecAPI> = mft.cast().ok();
            if let Some(c) = &codec {
                set_codec(c, &CODECAPI_AVLowLatencyMode, var_bool(true));
                set_codec(
                    c,
                    &CODECAPI_AVEncCommonRateControlMode,
                    var_u32(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
                set_codec(c, &CODECAPI_AVEncCommonMeanBitRate, var_u32(cfg.bitrate));
                // Cap burst size and VBV buffer (~250 ms) so IDR keyframes don't bloat WebRTC pacing.
                set_codec(
                    c,
                    &CODECAPI_AVEncCommonMaxBitRate,
                    var_u32(cfg.bitrate.saturating_mul(5) / 4),
                );
                set_codec(
                    c,
                    &CODECAPI_AVEncCommonBufferSize,
                    var_u32((cfg.bitrate / 32).max(65_536)),
                );
                set_codec(c, &CODECAPI_AVEncMPVGOPSize, var_u32(fps * 2));
                set_codec(c, &CODECAPI_AVEncMPVDefaultBPictureCount, var_u32(0u32));
                set_codec(
                    c,
                    &CODECAPI_AVEncCommonQualityVsSpeed,
                    var_u32(
                        std::env::var("INSTSCREEN_QVS")
                            .ok()
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(50),
                    ),
                );
            }

            let frame_size = ((cfg.width as u64) << 32) | cfg.height as u64;
            let frame_rate = ((fps as u64) << 32) | 1;

            let out_t = MFCreateMediaType()?;
            out_t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_t.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate)?;
            out_t.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
            out_t.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
            out_t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            // shortcut: Baseline (no CABAC) for max browser compatibility (Firefox/OpenH264). Try High once CP1 works everywhere.
            out_t.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
            out_t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            out_t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            mft.SetOutputType(out_id, &out_t, 0)
                .context("SetOutputType H.264")?;

            let in_t = MFCreateMediaType()?;
            in_t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_t.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
            in_t.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
            in_t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            in_t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            mft.SetInputType(in_id, &in_t, 0)
                .context("SetInputType NV12")?;

            mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                mft: guard.0.take().unwrap(),
                events,
                codec,
                _manager: manager,
                name,
                in_id,
                out_id,
            })
        }
    }

    fn sequence_header(&self) -> Option<Vec<u8>> {
        unsafe {
            let t = self.mft.GetOutputCurrentType(self.out_id).ok()?;
            let size = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
            if size == 0 {
                return None;
            }
            let mut buf = vec![0u8; size as usize];
            t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None)
                .ok()?;
            Some(buf)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        cfg: EncoderConfig,
        rx: Receiver<EncMsg>,
        queued: &AtomicUsize,
        pending: Arc<Mutex<Pending>>,
        has_pending: &AtomicBool,
        stop: &AtomicBool,
        on_output: &mut dyn FnMut(EncodedFrame),
    ) -> Result<()> {
        let duration = 10_000_000 / cfg.fps.max(1) as i64;
        // Keeps the NV12 ring Arc alive until the encoder returns the matching output sample.
        let mut in_flight: VecDeque<(i64, Instant, Arc<SendCom<ID3D11Texture2D>>)> =
            Default::default();
        let mut ready_frames: VecDeque<(Arc<SendCom<ID3D11Texture2D>>, i64)> = Default::default();
        let mut draining = false;
        let mut drain_deadline: Option<Instant> = None;
        let mut submitted_any = false;
        let mut seq_header: Option<Vec<u8>> = None;
        let mut need = 0u32;

        let start_drain = |draining: &mut bool, deadline: &mut Option<Instant>| {
            if !*draining {
                *draining = true;
                *deadline = Some(Instant::now() + Duration::from_secs(1));
                unsafe {
                    let _ = self
                        .mft
                        .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                    let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
                }
            }
        };

        let feed_ready = |need: &mut u32,
                          ready_frames: &mut VecDeque<(Arc<SendCom<ID3D11Texture2D>>, i64)>,
                          in_flight: &mut VecDeque<(i64, Instant, Arc<SendCom<ID3D11Texture2D>>)>,
                          submitted_any: &mut bool|
         -> Result<()> {
            while *need > 0
                && let Some((tex, ts)) = ready_frames.pop_front()
            {
                *need -= 1;
                if has_pending.swap(false, Acquire) {
                    let p = std::mem::take(&mut *pending.lock().unwrap());
                    if let Some(c) = &self.codec {
                        if let Some(b) = p.bitrate {
                            set_codec(c, &CODECAPI_AVEncCommonMeanBitRate, var_u32(b));
                            set_codec(
                                c,
                                &CODECAPI_AVEncCommonMaxBitRate,
                                var_u32(b.saturating_mul(5) / 4),
                            );
                        }
                        if p.keyframe {
                            set_codec(c, &CODECAPI_AVEncVideoForceKeyFrame, var_u32(1u32));
                        }
                    }
                }
                unsafe {
                    let buf = MFCreateDXGISurfaceBuffer(
                        &ID3D11Texture2D::IID,
                        &tex.0,
                        0,
                        false,
                    )?;
                    let sample = MFCreateSample()?;
                    sample.AddBuffer(&buf)?;
                    sample.SetSampleTime(ts)?;
                    sample.SetSampleDuration(duration)?;
                    self.mft.ProcessInput(self.in_id, &sample, 0)?;
                }
                *submitted_any = true;
                in_flight.push_back((ts, Instant::now(), tex));
                if in_flight.len() > 16 {
                    in_flight.pop_front();
                }
            }
            Ok(())
        };

        loop {
            if stop.load(Relaxed) && !draining {
                if !submitted_any {
                    return Ok(()); // never submitted a frame: some HW MFTs never emit DrainComplete
                }
                start_drain(&mut draining, &mut drain_deadline);
            }
            if drain_deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(());
            }

            if !draining {
                feed_ready(&mut need, &mut ready_frames, &mut in_flight, &mut submitted_any)?;
            }

            let wait = match drain_deadline {
                Some(d) => d.saturating_duration_since(Instant::now()),
                None => Duration::from_millis(50),
            };
            let msg = match rx.recv_timeout(wait) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            };

            match msg {
                EncMsg::Stop => {
                    if !submitted_any {
                        return Ok(());
                    }
                    start_drain(&mut draining, &mut drain_deadline);
                }
                EncMsg::Frame(tex, ts) => {
                    queued.fetch_sub(1, Relaxed);
                    if !draining {
                        if ready_frames.len() >= 2 {
                            ready_frames.pop_front();
                        }
                        ready_frames.push_back((tex, ts));
                    }
                }
                EncMsg::EventErr(e) => return Err(e.into()),
                EncMsg::Event(ty) => match ty {
                    t if t == METransformNeedInput.0 as u32 => {
                        if !draining {
                            need += 1;
                        }
                    }
                    t if t == METransformHaveOutput.0 as u32 => {
                        let mut out = [MFT_OUTPUT_DATA_BUFFER {
                            dwStreamID: self.out_id,
                            ..Default::default()
                        }];
                        let mut status = 0u32;
                        let r = unsafe { self.mft.ProcessOutput(0, &mut out, &mut status) };
                        let [o] = out;
                        drop(std::mem::ManuallyDrop::into_inner(o.pEvents));
                        let sample = std::mem::ManuallyDrop::into_inner(o.pSample);
                        if let Err(e) = r {
                            if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                                // Encoder renegotiated; pick an H.264 output type and drop cached SPS/PPS.
                                seq_header = None;
                                unsafe {
                                    for i in 0.. {
                                        let t = self.mft.GetOutputAvailableType(self.out_id, i)?;
                                        if t.GetGUID(&MF_MT_SUBTYPE).ok()
                                            == Some(MFVideoFormat_H264)
                                        {
                                            self.mft.SetOutputType(self.out_id, &t, 0)?;
                                            break;
                                        }
                                    }
                                }
                                continue;
                            }
                            return Err(e.into());
                        }
                        let Some(sample) = sample else { continue };
                        let (data, ts, key) = unsafe {
                            let buf = sample.ConvertToContiguousBuffer()?;
                            let mut ptr = std::ptr::null_mut();
                            let mut len = 0u32;
                            buf.Lock(&mut ptr, None, Some(&mut len))?;
                            let slice = if !ptr.is_null() && len > 0 {
                                std::slice::from_raw_parts(ptr, len as usize)
                            } else {
                                &[]
                            };
                            let ts = sample.GetSampleTime().unwrap_or(0);
                            let key =
                                sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) == 1;
                            let data: Arc<[u8]> = if key && !slice.is_empty() && !has_sps(slice) {
                                if seq_header.is_none() {
                                    seq_header = self.sequence_header();
                                }
                                if let Some(h) = &seq_header {
                                    let mut v = Vec::with_capacity(h.len() + slice.len());
                                    v.extend_from_slice(h);
                                    v.extend_from_slice(slice);
                                    Arc::from(v)
                                } else {
                                    Arc::from(slice)
                                }
                            } else {
                                Arc::from(slice)
                            };
                            buf.Unlock()?;
                            (data, ts, key)
                        };
                        let encode_ms = in_flight
                            .iter()
                            .position(|(t, _, _)| *t == ts)
                            .map(|i| {
                                let (_, start, _) = in_flight.remove(i).unwrap();
                                for _ in 0..i {
                                    in_flight.pop_front();
                                }
                                start.elapsed().as_secs_f32() * 1000.0
                            })
                            .unwrap_or(0.0);
                        if !data.is_empty() {
                            on_output(EncodedFrame {
                                data,
                                capture_time: ts,
                                keyframe: key,
                                encode_ms,
                            });
                        }
                    }
                    t if t == METransformDrainComplete.0 as u32 => return Ok(()),
                    _ => {}
                },
            }
        }
    }
}

impl Drop for Mft {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.mft.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
        }
    }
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

fn has_sps(data: &[u8]) -> bool {
    nals(data).any(|(t, _)| t == 7)
}

#[cfg(test)]
mod tests {
    use super::*;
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
