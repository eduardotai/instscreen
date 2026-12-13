//! Windows clipboard image leftover from Servidor chat paste, powered by WIC.

#![allow(dead_code)]

pub(crate) use crate::media::clipboard_img::*;

use std::ffi::{OsString, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use eframe::egui::ColorImage;
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IStream};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::core::Interface;

const CF_DIB: u32 = 8;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;
const MAX_CLIPBOARD_FILES: u32 = 16;
const MAX_COPY_SIDE: u32 = 4096;

#[link(name = "user32")]
unsafe extern "system" {
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    fn OpenClipboard(hwnd: *mut c_void) -> i32;
    fn GetClipboardData(format: u32) -> *mut c_void;
    fn CloseClipboard() -> i32;
    fn RegisterClipboardFormatW(lpszformat: *const u16) -> u32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalSize(hmem: *mut c_void) -> usize;
    fn GlobalLock(hmem: *mut c_void) -> *const u8;
    fn GlobalUnlock(hmem: *mut c_void) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn DragQueryFileW(hdrop: *mut c_void, ifile: u32, lpszfile: *mut u16, cch: u32) -> u32;
}

/// Fast non-locking check: does the Windows clipboard currently hold a file list or image?
pub fn has_clipboard_media() -> bool {
    unsafe {
        IsClipboardFormatAvailable(CF_HDROP) != 0
            || png_clipboard_format().is_some_and(|fmt| IsClipboardFormatAvailable(fmt) != 0)
            || IsClipboardFormatAvailable(CF_DIBV5) != 0
            || IsClipboardFormatAvailable(CF_DIB) != 0
    }
}

/// Reads copied files (`CF_HDROP`) or an image (`"PNG"`, `CF_DIBV5`, `CF_DIB`) from the Windows
/// clipboard. Used both as the Ctrl+V fallback when `egui-winit` does not emit `Paste`/`PasteImage`
/// and for the composer's right-click "Colar imagem / arquivo" action.
pub fn read_clipboard_media() -> Option<ClipboardPayload> {
    let _guard = ClipboardGuard::open()?;
    unsafe {
        if IsClipboardFormatAvailable(CF_HDROP) != 0 {
            let files = read_hdrop_locked();
            if !files.is_empty() {
                return Some(ClipboardPayload::Files(files));
            }
        }
        if let Some(fmt) = png_clipboard_format()
            && IsClipboardFormatAvailable(fmt) != 0
            && let Some(bytes) =
                read_hglobal_locked(fmt, crate::media::clipboard_img::MAX_PASTE as usize)
            && bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        {
            return Some(ClipboardPayload::ImagePng(bytes));
        }
        for fmt in [CF_DIBV5, CF_DIB] {
            if IsClipboardFormatAvailable(fmt) != 0
                && let Some(bmp) = read_dib_as_bmp_locked(fmt)
            {
                let png = bmp_to_png(&bmp)?;
                return Some(ClipboardPayload::ImagePng(png));
            }
        }
    }
    None
}

/// Encodes an `egui::ColorImage` (premultiplied sRGBA) to a straight-alpha PNG in memory via WIC.
pub fn encode_color_image_png(img: &ColorImage) -> Option<Vec<u8>> {
    let w = u32::try_from(img.width()).ok()?;
    let h = u32::try_from(img.height()).ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    let expected = (w as usize).checked_mul(h as usize)?;
    if img.pixels.len() != expected {
        return None;
    }
    let mut bgra = Vec::with_capacity(expected.checked_mul(4)?);
    for px in &img.pixels {
        let [r, g, b, a] = px.to_srgba_unmultiplied();
        bgra.extend_from_slice(&[b, g, r, a]);
    }
    encode_bgra_png(w, h, &bgra)
}

/// Decodes a local image file to `egui::ColorImage` via WIC (for right-click "Copiar imagem").
pub fn decode_file_to_color_image(path: &Path) -> Option<ColorImage> {
    let _com = crate::audio::ComGuard::init();
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let dec = factory
            .CreateDecoderFromFilename(
                windows::core::PCWSTR(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 {
            return None;
        }
        let source: IWICBitmapSource = if w > MAX_COPY_SIDE || h > MAX_COPY_SIDE {
            let k = MAX_COPY_SIDE as f32 / w.max(h) as f32;
            w = ((w as f32 * k) as u32).max(1);
            h = ((h as f32 * k) as u32).max(1);
            let scaler = factory.CreateBitmapScaler().ok()?;
            scaler
                .Initialize(&frame, w, h, WICBitmapInterpolationModeFant)
                .ok()?;
            scaler.cast().ok()?
        } else {
            frame.cast().ok()?
        };
        let conv = factory.CreateFormatConverter().ok()?;
        conv.Initialize(
            &source,
            &GUID_WICPixelFormat32bppRGBA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;
        let stride = w.checked_mul(4)?;
        let len = (stride as usize).checked_mul(h as usize)?;
        let mut px = vec![0u8; len];
        conv.CopyPixels(std::ptr::null(), stride, &mut px).ok()?;
        Some(ColorImage::from_rgba_unmultiplied(
            [w as usize, h as usize],
            &px,
        ))
    }
}

struct ClipboardGuard;

impl ClipboardGuard {
    fn open() -> Option<Self> {
        // Brief retry loop: another app or Windows Clipboard History may transiently hold the lock.
        for attempt in 0..5 {
            if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                return Some(Self);
            }
            if attempt < 4 {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        None
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn png_clipboard_format() -> Option<u32> {
    static FMT: OnceLock<u32> = OnceLock::new();
    let id = *FMT.get_or_init(|| {
        let name: [u16; 4] = [b'P' as u16, b'N' as u16, b'G' as u16, 0];
        unsafe { RegisterClipboardFormatW(name.as_ptr()) }
    });
    (id != 0).then_some(id)
}

unsafe fn read_hdrop_locked() -> Vec<PathBuf> {
    let hdrop = unsafe { GetClipboardData(CF_HDROP) };
    if hdrop.is_null() {
        return Vec::new();
    }
    let count = unsafe { DragQueryFileW(hdrop, 0xFFFF_FFFF, std::ptr::null_mut(), 0) }
        .min(MAX_CLIPBOARD_FILES);
    let mut out = Vec::new();
    for i in 0..count {
        let len = unsafe { DragQueryFileW(hdrop, i, std::ptr::null_mut(), 0) };
        if len == 0 {
            continue;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let written = unsafe { DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32) };
        buf.truncate(written as usize);
        let path = PathBuf::from(OsString::from_wide(&buf));
        if path.is_file() {
            out.push(path);
        }
    }
    out
}

unsafe fn read_hglobal_locked(format: u32, max_size: usize) -> Option<Vec<u8>> {
    let hmem = unsafe { GetClipboardData(format) };
    if hmem.is_null() {
        return None;
    }
    let size = unsafe { GlobalSize(hmem) };
    if size == 0 || size > max_size {
        return None;
    }
    let ptr = unsafe { GlobalLock(hmem) };
    if ptr.is_null() {
        return None;
    }
    let data = unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec();
    let _ = unsafe { GlobalUnlock(hmem) };
    Some(data)
}

unsafe fn read_dib_as_bmp_locked(format: u32) -> Option<Vec<u8>> {
    let dib = unsafe { read_hglobal_locked(format, 48 * 1024 * 1024) }?;
    if dib.len() < 40 {
        return None;
    }
    dib_to_bmp(&dib)
}

pub(crate) fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let hdr_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
    if hdr_size < 40 || hdr_size > dib.len() {
        return None;
    }
    let bpp = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let comp = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().ok()?) as usize;
    let palette = if clr_used > 0 {
        clr_used * 4
    } else if bpp <= 8 {
        (1usize << bpp) * 4
    } else if comp == 3 && hdr_size == 40 {
        12 // BI_BITFIELDS 3 DWORD masks
    } else {
        0
    };
    let off_bits = (14 + hdr_size + palette).min(14 + dib.len()) as u32;
    let file_size = (14 + dib.len()) as u32;
    let mut bmp = Vec::with_capacity(14 + dib.len());
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&off_bits.to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

fn encode_bgra_png(width: u32, height: u32, bgra: &[u8]) -> Option<Vec<u8>> {
    let stride = width.checked_mul(4)?;
    let expected = (stride as usize).checked_mul(height as usize)?;
    if width == 0 || height == 0 || bgra.len() != expected {
        return None;
    }
    let _com = crate::audio::ComGuard::init();
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let out_stream: IStream = SHCreateMemStream(None)?;
        let enc = factory
            .CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())
            .ok()?;
        enc.Initialize(&out_stream, WICBitmapEncoderNoCache).ok()?;
        let mut enc_frame = None;
        enc.CreateNewFrame(&mut enc_frame, std::ptr::null_mut())
            .ok()?;
        let enc_frame = enc_frame?;
        enc_frame.Initialize(None).ok()?;
        enc_frame.SetSize(width, height).ok()?;
        let mut fmt = GUID_WICPixelFormat32bppBGRA;
        enc_frame.SetPixelFormat(&mut fmt).ok()?;
        if fmt != GUID_WICPixelFormat32bppBGRA {
            return None;
        }
        enc_frame.WritePixels(height, stride, bgra).ok()?;
        enc_frame.Commit().ok()?;
        enc.Commit().ok()?;
        read_stream(&out_stream)
    }
}

fn bmp_to_png(bmp: &[u8]) -> Option<Vec<u8>> {
    let _com = crate::audio::ComGuard::init();
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let in_stream: IStream = SHCreateMemStream(Some(bmp))?;
        let dec = factory
            .CreateDecoderFromStream(&in_stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad)
            .ok()?;
        let frame = dec.GetFrame(0).ok()?;

        let out_stream: IStream = SHCreateMemStream(None)?;
        let enc = factory
            .CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())
            .ok()?;
        enc.Initialize(&out_stream, WICBitmapEncoderNoCache).ok()?;
        let mut enc_frame = None;
        enc.CreateNewFrame(&mut enc_frame, std::ptr::null_mut())
            .ok()?;
        let enc_frame = enc_frame?;
        enc_frame.Initialize(None).ok()?;
        enc_frame.WriteSource(&frame, std::ptr::null()).ok()?;
        enc_frame.Commit().ok()?;
        enc.Commit().ok()?;
        read_stream(&out_stream)
    }
}

unsafe fn read_stream(out_stream: &IStream) -> Option<Vec<u8>> {
    let mut stat = windows::Win32::System::Com::STATSTG::default();
    unsafe {
        out_stream
            .Stat(&mut stat, windows::Win32::System::Com::STATFLAG_NONAME)
            .ok()?;
    }
    let len = usize::try_from(stat.cbSize).ok()?;
    if len == 0 || len > crate::media::clipboard_img::MAX_PASTE as usize {
        return None;
    }
    unsafe {
        out_stream
            .Seek(0, windows::Win32::System::Com::STREAM_SEEK_SET, None)
            .ok()?;
    }
    let mut out = vec![0u8; len];
    let mut read = 0u32;
    unsafe {
        out_stream
            .Read(out.as_mut_ptr() as *mut _, len as u32, Some(&mut read))
            .ok()
            .ok()?;
    }
    out.truncate(read as usize);
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Color32;

    #[test]
    fn encodes_color_image_with_alpha_to_png_and_decodes_back() {
        let img = ColorImage::new(
            [2, 2],
            vec![
                Color32::from_rgba_unmultiplied(255, 0, 0, 255),
                Color32::from_rgba_unmultiplied(0, 255, 0, 128),
                Color32::from_rgba_unmultiplied(0, 0, 255, 255),
                Color32::TRANSPARENT,
            ],
        );
        let png = encode_color_image_png(&img).expect("PNG encoding should succeed");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

        let tmp =
            std::env::temp_dir().join(format!("instscreen-clip-test-{}.png", std::process::id()));
        std::fs::write(&tmp, &png).unwrap();
        let decoded = decode_file_to_color_image(&tmp).expect("PNG decode should succeed");
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(decoded.size, [2, 2]);
        assert_eq!(decoded.pixels[0], img.pixels[0]);
        assert_eq!(decoded.pixels[1], img.pixels[1]);
        assert_eq!(decoded.pixels[2], img.pixels[2]);
        assert_eq!(decoded.pixels[3], img.pixels[3]);
    }

    #[test]
    fn converts_dib_to_png() {
        // 2x1 24-bit DIB: red pixel (BGR 0,0,255), blue pixel (BGR 255,0,0), 2 bytes row padding.
        let mut dib = vec![0u8; 40 + 8];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes()); // biSize
        dib[4..8].copy_from_slice(&2i32.to_le_bytes()); // biWidth
        dib[8..12].copy_from_slice(&1i32.to_le_bytes()); // biHeight
        dib[12..14].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
        dib[14..16].copy_from_slice(&24u16.to_le_bytes()); // biBitCount
        dib[40..46].copy_from_slice(&[0, 0, 255, 255, 0, 0]);
        let bmp = dib_to_bmp(&dib).expect("dib_to_bmp");
        let png = bmp_to_png(&bmp).expect("bmp_to_png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn paste_names_are_unique() {
        let a = paste_image_name();
        let b = paste_image_name();
        assert_ne!(a, b);
        assert!(a.ends_with(".png") && b.ends_with(".png"));
    }
}
