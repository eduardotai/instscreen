//! Native viewer: H.264 (Annex B) -> NV12 in memory, via the Microsoft Media Foundation decoder.
//! shortcut: software decode (no D3D manager), fine for 1080p60 on any recent CPU; switch to
//! DXVA + D3D11/GL interop if viewers report high CPU.

pub(crate) use crate::media::decoder::*;

use anyhow::{Context, Result, anyhow};
use std::sync::{Arc, Mutex};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::Interface;

use crate::encoder::MfGuard;

pub struct Decoder {
    // Field order = drop order: MFT and buffers release BEFORE `_mf` calls MFShutdown().
    mft: IMFTransform,
    out_sample: Option<(IMFSample, IMFMediaBuffer, u32)>,
    out_size: u32,
    w: u32,
    h: u32,
    stride: u32,
    rows: u32,
    pool: Nv12Pool,
    _mf: MfGuard,
}

impl Decoder {
    /// Call on a thread with COM initialized.
    pub fn new() -> Result<Self> {
        unsafe {
            let mf = MfGuard::init()?;
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .context("decoder H.264 do Windows indisponível")?;
            // CRITICAL for glass-to-glass latency: CLSID_MSH264DecoderMFT buffers 4-16 frames
            // (66-267 ms) unless MF_LOW_LATENCY is set on the MFT's own IMFAttributes BEFORE
            // SetInputType/SetOutputType (ICodecAPI alone is ignored on several Windows builds).
            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Ok(c) = mft.cast::<ICodecAPI>() {
                crate::encoder::set_codec(
                    &c,
                    &CODECAPI_AVLowLatencyMode,
                    crate::encoder::var_bool(true),
                );
            }
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mft.SetInputType(0, &t, 0)?;
            let mut d = Self {
                mft,
                out_sample: None,
                out_size: 0,
                w: 0,
                h: 0,
                stride: 0,
                rows: 0,
                pool: Arc::new(Mutex::new(Vec::with_capacity(4))),
                _mf: mf,
            };
            d.set_output()?;
            d.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            d.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(d)
        }
    }

    fn set_output(&mut self) -> Result<()> {
        unsafe {
            for i in 0.. {
                let t = self
                    .mft
                    .GetOutputAvailableType(0, i)
                    .map_err(|_| anyhow!("decoder sem saída NV12"))?;
                if t.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                    continue;
                }
                self.mft.SetOutputType(0, &t, 0)?;
                let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                let (cw, ch) = ((size >> 32) as u32, size as u32);
                self.stride = t
                    .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                    .map(|s| s as i32)
                    .unwrap_or(0)
                    .unsigned_abs();
                if self.stride == 0 {
                    self.stride = cw;
                }
                self.rows = ch;
                (self.w, self.h) = (cw, ch);
                let mut area = MFVideoArea::default();
                if t.GetBlob(
                    &MF_MT_MINIMUM_DISPLAY_APERTURE,
                    std::slice::from_raw_parts_mut(
                        &mut area as *mut _ as *mut u8,
                        std::mem::size_of::<MFVideoArea>(),
                    ),
                    None,
                )
                .is_ok()
                    && area.Area.cx > 0
                    && area.Area.cy > 0
                {
                    (self.w, self.h) = (area.Area.cx as u32, area.Area.cy as u32);
                }
                self.out_size = self.mft.GetOutputStreamInfo(0)?.cbSize;
                self.out_sample = None;
                return Ok(());
            }
            unreachable!()
        }
    }

    /// Feeds one access unit; calls `on_frame` for every picture that comes out.
    pub fn decode(&mut self, au: &[u8], mut on_frame: impl FnMut(Nv12)) -> Result<()> {
        unsafe {
            // Fresh IMFSample/IMFMediaBuffer per AU: CLSID_MSH264DecoderMFT may retain a COM ref
            // across `ProcessInput` when buffering SPS/PPS or multi-slice AUs, so mutating a
            // cached input buffer in-place violates Media Foundation's ownership contract.
            let need = (au.len() as u32).max(1);
            let buf = MFCreateMemoryBuffer(need)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)?;
            if !ptr.is_null() && !au.is_empty() {
                std::ptr::copy_nonoverlapping(au.as_ptr(), ptr, au.len());
            }
            buf.Unlock()?;
            buf.SetCurrentLength(au.len() as u32)?;
            if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                if e.code() != MF_E_NOTACCEPTING {
                    return Err(e.into());
                }
                self.drain(&mut on_frame)?;
                self.mft.ProcessInput(0, &sample, 0)?;
            }
            self.drain(&mut on_frame)
        }
    }

    fn drain(&mut self, on_frame: &mut impl FnMut(Nv12)) -> Result<()> {
        loop {
            unsafe {
                let want = self.out_size.max(1);
                let (sample, buf) = match &self.out_sample {
                    Some((s, b, cap)) if *cap >= want => (s.clone(), b.clone()),
                    _ => {
                        let b = MFCreateMemoryBuffer(want)?;
                        let s = MFCreateSample()?;
                        s.AddBuffer(&b)?;
                        self.out_sample = Some((s.clone(), b.clone(), want));
                        (s, b)
                    }
                };
                buf.SetCurrentLength(0)?;
                let mut out = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(sample)),
                    ..Default::default()
                }];
                let mut status = 0u32;
                let r = self.mft.ProcessOutput(0, &mut out, &mut status);
                let [o] = out;
                drop(std::mem::ManuallyDrop::into_inner(o.pEvents));
                drop(std::mem::ManuallyDrop::into_inner(o.pSample));
                match r {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.set_output()?; // first IDR (or a resolution change)
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                }
                if self.w == 0 || self.h == 0 || self.stride == 0 || self.rows == 0 {
                    continue;
                }
                let mut p = std::ptr::null_mut();
                let mut len = 0u32;
                buf.Lock(&mut p, None, Some(&mut len))?;
                let need = (self.stride as usize) * (self.rows as usize) * 3 / 2;
                let frame = (!p.is_null() && need > 0 && len as usize >= need).then(|| {
                    let mut data = self
                        .pool
                        .lock()
                        .ok()
                        .and_then(|mut pool| pool.pop())
                        .unwrap_or_default();
                    data.clear();
                    data.extend_from_slice(std::slice::from_raw_parts(p, need));
                    Nv12 {
                        w: self.w,
                        h: self.h,
                        stride: self.stride,
                        rows: self.rows,
                        data,
                        pool: Some(self.pool.clone()),
                    }
                });
                buf.Unlock()?;
                if let Some(f) = frame {
                    on_frame(f);
                }
            }
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
        // `mft` and `out_sample` drop right after this, before `_mf` runs MFShutdown().
    }
}
