//! Image previews leftover from Servidor chat attachments, decoded by Windows WIC.

#![allow(dead_code)]

pub(crate) use crate::media::thumb::*;

use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{Interface, w};

use crate::audio::ComGuard;

const HELPER_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn exif_orientation_to_transform(orient: u16) -> WICBitmapTransformOptions {
    match orient {
        2 => WICBitmapTransformFlipHorizontal,
        3 => WICBitmapTransformRotate180,
        4 => WICBitmapTransformFlipVertical,
        5 => WICBitmapTransformOptions(
            WICBitmapTransformRotate90.0 | WICBitmapTransformFlipHorizontal.0,
        ),
        6 => WICBitmapTransformRotate90,
        7 => WICBitmapTransformOptions(
            WICBitmapTransformRotate270.0 | WICBitmapTransformFlipHorizontal.0,
        ),
        8 => WICBitmapTransformRotate270,
        _ => WICBitmapTransformRotate0,
    }
}

fn exif_transform(frame: &IWICBitmapFrameDecode) -> WICBitmapTransformOptions {
    let Ok(meta) = (unsafe { frame.GetMetadataQueryReader() }) else {
        return WICBitmapTransformRotate0;
    };
    let mut pv = PROPVARIANT::default();
    let ok = unsafe {
        meta.GetMetadataByName(w!("/app1/ifd/{ushort=274}"), &mut pv)
            .or_else(|_| meta.GetMetadataByName(w!("/ifd/{ushort=274}"), &mut pv))
            .is_ok()
    };
    if !ok {
        return WICBitmapTransformRotate0;
    }
    exif_orientation_to_transform(u16::try_from(&pv).unwrap_or(1))
}

/// Decodes an image in-process via Windows WIC, scaled to fit `MAX_SIDE`.
pub fn decode_inproc(path: &Path) -> Option<(usize, usize, Vec<u8>)> {
    let _com = ComGuard::init();
    unsafe {
        let f: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wide: Vec<u16> = path.as_os_str().encode_wide_z();
        let dec = f
            .CreateDecoderFromFilename(
                windows::core::PCWSTR(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let xform = exif_transform(&frame);
        let source: IWICBitmapSource = if xform != WICBitmapTransformRotate0 {
            let rot = f.CreateBitmapFlipRotator().ok()?;
            rot.Initialize(&frame, xform).ok()?;
            rot.cast().ok()?
        } else {
            frame.cast().ok()?
        };
        let (mut w, mut h) = (0u32, 0u32);
        source.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 {
            return None;
        }
        let k = (MAX_SIDE as f32 / w.max(h) as f32).min(1.0);
        let (tw, th) = (
            ((w as f32 * k) as u32).max(1),
            ((h as f32 * k) as u32).max(1),
        );
        let scaler = f.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&source, tw, th, WICBitmapInterpolationModeFant)
            .ok()?;
        let conv = f.CreateFormatConverter().ok()?;
        conv.Initialize(
            &scaler,
            &GUID_WICPixelFormat32bppRGBA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;
        let mut px = vec![0u8; (tw * th * 4) as usize];
        conv.CopyPixels(std::ptr::null(), tw * 4, &mut px).ok()?;
        Some((tw as usize, th as usize, px))
    }
}

/// Child-process entrypoint for `instscreen.exe thumb <path>`.
pub fn run_helper(path: &Path) -> anyhow::Result<()> {
    let Some((w, h, px)) = decode_inproc(path) else {
        anyhow::bail!("não é uma imagem suportada");
    };
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&encode_helper_output(w, h, &px))?;
    stdout.flush()?;
    Ok(())
}

/// Spawns `exe thumb <path>` with no console window, bounded stdout, and a strict timeout so a
/// crash or hang inside a Windows WIC codec never affects the main app process.
#[cfg_attr(test, allow(dead_code))]
fn decode_isolated(path: &Path) -> Option<(usize, usize, Vec<u8>)> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let exe = std::env::current_exe().ok()?;
    let mut child = Command::new(exe)
        .arg("thumb")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout
            .take((MAX_OUT_BYTES + 1) as u64)
            .read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + HELPER_TIMEOUT;
    let ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let raw = reader.join().ok()?;
    if !ok {
        return None;
    }
    parse_helper_output(&raw)
}

/// RGBA preview (w, h, pixels) of an image file, scaled to fit MAX_SIDE. None if not an image.
pub fn decode(path: &Path, is_image: bool) -> Option<(usize, usize, Vec<u8>)> {
    if !is_image {
        return None;
    }
    // Under `cargo test`, `current_exe()` is the test runner rather than `instscreen.exe`.
    #[cfg(test)]
    {
        decode_inproc(path)
    }
    #[cfg(not(test))]
    {
        decode_isolated(path)
    }
}

trait WideZ {
    fn encode_wide_z(&self) -> Vec<u16>;
}

impl WideZ for std::ffi::OsStr {
    fn encode_wide_z(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain([0]).collect()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn decodes_a_bmp_and_rejects_junk() {
        // 2x1 24-bit BMP: one red, one blue pixel.
        let mut bmp = vec![];
        bmp.extend(b"BM");
        bmp.extend(62u32.to_le_bytes());
        bmp.extend([0; 4]);
        bmp.extend(54u32.to_le_bytes());
        bmp.extend(40u32.to_le_bytes());
        bmp.extend(2i32.to_le_bytes());
        bmp.extend(1i32.to_le_bytes());
        bmp.extend(1u16.to_le_bytes());
        bmp.extend(24u16.to_le_bytes());
        bmp.extend([0; 24]);
        bmp.extend([0, 0, 255, 255, 0, 0, 0, 0]); // BGR red, BGR blue, row padding
        let dir = std::env::temp_dir().join(format!("instscreen-thumb-{}", rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.bmp");
        std::fs::write(&p, &bmp).unwrap();
        let (w, h, px) = super::decode(&p, true).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(&px[..4], &[255, 0, 0, 255]);
        // Helper framing roundtrip & validation.
        let wire = super::encode_helper_output(w, h, &px);
        assert_eq!(super::parse_helper_output(&wire), Some((w, h, px)));
        assert!(super::parse_helper_output(&wire[..wire.len() - 1]).is_none());
        assert!(super::parse_helper_output(&[0u8; 8]).is_none());
        let mut huge = Vec::new();
        huge.extend_from_slice(&9999u32.to_le_bytes());
        huge.extend_from_slice(&1u32.to_le_bytes());
        assert!(super::parse_helper_output(&huge).is_none());
        std::fs::write(&p, b"nada de imagem").unwrap();
        assert!(super::decode(&p, true).is_none());
        assert!(super::decode(&p, false).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
