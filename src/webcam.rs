//! Webcam as a stream source: Media Foundation's Source Reader hands RGB32 frames that we upload
//! into one BGRA texture, so the rest of the pipeline (convert + encode) is the same as for WGC.

use anyhow::{Context, Result, anyhow};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, PWSTR};

use crate::audio::ComGuard;
use crate::capture::{OnFrame, Source};
use crate::encoder::MfGuard;
use crate::gpu::{Gpu, SendCom};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// Caller must hold `ComGuard` and `MfGuard`.
fn devices_in_mf() -> Result<Vec<IMFActivate>> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.context("atributos")?;
        attrs.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        let (mut list, mut n) = (std::ptr::null_mut(), 0u32);
        MFEnumDeviceSources(&attrs, &mut list, &mut n)?;
        if list.is_null() {
            return Ok(vec![]);
        }
        let out = std::slice::from_raw_parts_mut(list, n as usize)
            .iter_mut()
            .filter_map(|a| a.take())
            .collect();
        CoTaskMemFree(Some(list as _));
        Ok(out)
    }
}

fn string(a: &IMFActivate, key: &GUID) -> Option<String> {
    unsafe {
        let (mut p, mut len) = (PWSTR::null(), 0u32);
        a.GetAllocatedString(key, &mut p, &mut len).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

pub fn list() -> Vec<Source> {
    let _com = ComGuard::init();
    let Ok(_mf) = MfGuard::init() else {
        return vec![];
    };
    devices_in_mf()
        .unwrap_or_default()
        .iter()
        .filter_map(|a| {
            Some(Source::Webcam {
                name: string(a, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)?,
                link: string(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)?,
            })
        })
        .collect()
}

/// Some cameras drop off the device list for 1-3 s after being closed, so stop -> start
/// (or the size probe right before streaming) retries instead of failing.
fn open(link: &str) -> Result<(IMFSourceReader, u32, u32, isize)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match open_once(link) {
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(250))
            }
            r => return r,
        }
    }
}

/// Opens the camera at its largest mode up to 1080p (then highest fps), delivering RGB32.
fn open_once(link: &str) -> Result<(IMFSourceReader, u32, u32, isize)> {
    let act = devices_in_mf()?
        .into_iter()
        .find(|a| {
            string(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK).as_deref()
                == Some(link)
        })
        .ok_or_else(|| anyhow!("webcam desconectada"))?;
    unsafe {
        let src: IMFMediaSource = act.ActivateObject().context("webcam em uso ou bloqueada")?;
        let reader_res = (|| -> Result<IMFSourceReader> {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.context("atributos")?;
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            Ok(MFCreateSourceReaderFromMediaSource(&src, &attrs)?)
        })();
        let r = match reader_res {
            Ok(r) => r,
            Err(e) => {
                let _ = src.Shutdown();
                return Err(e);
            }
        };

        let mut best_hd: Option<((u64, u32), IMFMediaType)> = None;
        let mut smallest: Option<((u64, u32), IMFMediaType)> = None;
        for i in 0.. {
            let Ok(t) = r.GetNativeMediaType(VIDEO, i) else {
                break;
            };
            let (Ok(size), Ok(rate)) = (
                t.GetUINT64(&MF_MT_FRAME_SIZE),
                t.GetUINT64(&MF_MT_FRAME_RATE),
            ) else {
                continue;
            };
            let area = (size >> 32) * (size & 0xffff_ffff);
            let fps = ((rate >> 32) / (rate & 0xffff_ffff).max(1)) as u32;
            if area <= 1920 * 1080 {
                if best_hd.as_ref().is_none_or(|(k, _)| (area, fps) > *k) {
                    best_hd = Some(((area, fps), t));
                }
            } else if smallest.as_ref().is_none_or(|(k, _)| area < k.0) {
                smallest = Some(((area, fps), t));
            }
        }
        if let Some((_, native)) = best_hd.or(smallest) {
            r.SetCurrentMediaType(VIDEO, None, &native)?;
        }
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        r.SetCurrentMediaType(VIDEO, None, &t)
            .context("formato da webcam não suportado")?;
        let (w, h, stride) = current_format(&r)?;
        Ok((r, w, h, stride))
    }
}

unsafe fn current_format(r: &IMFSourceReader) -> Result<(u32, u32, isize)> {
    unsafe {
        let cur = r.GetCurrentMediaType(VIDEO)?;
        let size = cur.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (w, h) = ((size >> 32) as u32, (size & 0xffff_ffff) as u32);
        let stride = cur
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|s| s as i32 as isize)
            .unwrap_or((w * 4) as isize);
        Ok((w, h, stride))
    }
}

pub fn size(link: &str) -> Result<(u32, u32)> {
    let _com = ComGuard::init();
    let _mf = MfGuard::init()?;
    open(link).map(|(_, w, h, _)| (w, h))
}

/// Reader thread; stops (and releases the camera) on drop.
pub struct Cam {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Cam {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            // Bounded wait: a hung USB webcam inside ReadSample must not freeze the UI forever.
            let done = std::sync::Arc::new(AtomicBool::new(false));
            let d2 = done.clone();
            let waiter = std::thread::spawn(move || {
                let _ = t.join();
                d2.store(true, Relaxed);
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !done.load(Relaxed) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if done.load(Relaxed) {
                let _ = waiter.join();
            }
        }
    }
}

impl Cam {
    pub fn start(
        gpu: &Gpu,
        link: &str,
        fps: u32,
        mut on_frame: OnFrame,
        closed: Arc<AtomicBool>,
    ) -> Result<Self> {
        let (dev, ctx) = (SendCom(gpu.device.clone()), SendCom(gpu.context.clone()));
        let link = link.to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("instscreen-webcam".into())
            .spawn(move || {
                crate::prio::below_normal("Capture");
                let _com = ComGuard::init();
                let _mf = match MfGuard::init() {
                    Ok(g) => g,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.into()));
                        return;
                    }
                };
                let (dev, ctx) = (&dev, &ctx);
                let (r, mut w, mut h, mut stride) = match open(&link) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let mut tex = match texture(&dev.0, w, h) {
                    Ok(t) => t,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                let interval = 10_000_000 / fps.max(1) as i64;
                let due = AtomicI64::new(0);
                // Scratch flip buffer allocated lazily only for bottom-up webcam buffers.
                let mut px: Vec<u8> = Vec::new();
                while !stop2.load(Relaxed) {
                    let (mut flags, mut s) = (0u32, None);
                    let ok = unsafe {
                        r.ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut s))
                    };
                    if ok.is_err()
                        || flags
                            & (MF_SOURCE_READERF_ERROR.0 as u32
                                | MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)
                            != 0
                    {
                        closed.store(true, Relaxed); // unplugged or taken by another app
                        return;
                    }
                    if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0
                        && let Ok((nw, nh, ns)) = unsafe { current_format(&r) }
                    {
                        if nw >= 2 && nh >= 2 && (nw != w || nh != h) {
                            if let Ok(nt) = texture(&dev.0, nw, nh) {
                                (w, h, stride, tex) = (nw, nh, ns, nt);
                                px.clear();
                            }
                        } else {
                            stride = ns;
                        }
                    }
                    let Some(s) = s else { continue };
                    let t = crate::rtc::qpc_now_100ns();
                    if !crate::capture::limiter_accept(&due, t, interval) {
                        continue;
                    }
                    if unsafe { upload_sample(&ctx.0, &tex, &s, &mut px, w, h, stride) }.is_err() {
                        continue;
                    }
                    on_frame(&tex, t);
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow!("webcam: thread morreu"))??;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

fn texture(dev: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        ..Default::default()
    };
    let mut tex = None;
    unsafe { dev.CreateTexture2D(&desc, None, Some(&mut tex))? };
    tex.context("textura da webcam")
}

/// Uploads an MF RGB32 sample directly to `tex` when top-down (zero intermediate CPU copy),
/// or flips into `scratch` first when the buffer is bottom-up (negative pitch).
unsafe fn upload_sample(
    ctx: &ID3D11DeviceContext,
    tex: &ID3D11Texture2D,
    s: &IMFSample,
    scratch: &mut Vec<u8>,
    w: u32,
    h: u32,
    default_stride: isize,
) -> Result<()> {
    let row = (w * 4) as usize;
    unsafe {
        let buf = s.ConvertToContiguousBuffer()?;
        let (p, pitch, b2) = match windows::core::Interface::cast::<IMF2DBuffer>(&buf) {
            Ok(b2) => {
                let (mut p, mut pitch) = (std::ptr::null_mut(), 0i32);
                b2.Lock2D(&mut p, &mut pitch)?;
                if p.is_null() || pitch.unsigned_abs() < w * 4 {
                    let _ = b2.Unlock2D();
                    return Err(anyhow!("frame inválido"));
                }
                (p, pitch as isize, Some(b2))
            }
            Err(_) => {
                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                buf.Lock(&mut p, None, Some(&mut len))?;
                let abs_stride = default_stride.unsigned_abs().max(row);
                if p.is_null() || (len as usize) < abs_stride * h as usize {
                    buf.Unlock()?;
                    return Err(anyhow!("frame curto"));
                }
                let start = if default_stride < 0 {
                    p.add(abs_stride * (h as usize - 1))
                } else {
                    p
                };
                (
                    start,
                    if default_stride < 0 {
                        -(abs_stride as isize)
                    } else {
                        abs_stride as isize
                    },
                    None,
                )
            }
        };
        if pitch >= row as isize {
            ctx.UpdateSubresource(tex, 0, None, p as _, pitch as u32, 0);
        } else {
            let need = row * h as usize;
            if scratch.len() != need {
                scratch.resize(need, 0);
            }
            for y in 0..h as usize {
                let src = std::slice::from_raw_parts(p.offset(y as isize * pitch), row);
                scratch[y * row..(y + 1) * row].copy_from_slice(src);
            }
            ctx.UpdateSubresource(tex, 0, None, scratch.as_ptr() as _, w * 4, 0);
        }
        match b2 {
            Some(b2) => b2.Unlock2D()?,
            None => buf.Unlock()?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Needs a camera: `cargo test webcam -- --ignored`.
    #[test]
    #[ignore]
    fn webcam_delivers_frames() {
        let cams = super::list();
        let Some(super::Source::Webcam { link, .. }) = cams.first() else {
            panic!("nenhuma webcam");
        };
        let gpu = crate::gpu::Gpu::new().unwrap();
        let n = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let n2 = n.clone();
        let closed = std::sync::Arc::new(super::AtomicBool::new(false));
        let cb = Box::new(move |_: &super::ID3D11Texture2D, _| {
            n2.fetch_add(1, super::Relaxed);
        });
        let cam = super::Cam::start(&gpu, link, 30, cb, closed).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        drop(cam);
        assert!(n.load(super::Relaxed) > 10, "{cams:?}");
    }

    #[test]
    #[ignore]
    fn webcam_encodes() {
        let src = super::list().into_iter().next().expect("nenhuma webcam");
        let gpu = std::sync::Arc::new(crate::gpu::Gpu::new().unwrap());
        let n = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let n2 = n.clone();
        let preset = crate::pipeline::Preset::ALL[0].1;
        let p = crate::pipeline::VideoPipeline::start(gpu, &src, preset, false, move |_| {
            n2.fetch_add(1, super::Relaxed);
        })
        .unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        drop(p);
        assert!(n.load(super::Relaxed) > 10);
    }
}
