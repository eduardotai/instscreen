//! Linux (Wayland) clipboard media leftover from Servidor chat paste.

#![allow(dead_code)]
//!
//! Wayland access is a synchronous roundtrip plus a pipe read that blocks for as long as the
//! source app takes, so:
//! - `has_clipboard_media` never touches Wayland on the caller's thread. It returns the last
//!   probe result and, when that is older than 500 ms, refreshes it on a worker thread
//!   (stale-while-revalidate). The chat only calls it while its context menu is open.
//! - `read_clipboard_media` runs the roundtrip and the read on a worker thread and gives up
//!   after one second, returning `None`. It is only called on an explicit paste.

pub(crate) use crate::media::clipboard_img::*;

use eframe::egui::ColorImage;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};
use wl_clipboard_rs::paste::{ClipboardType, MimeType, Seat, get_contents, get_mime_types};

const MAX_CLIPBOARD_BYTES: u64 = 32 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(1);
const PROBE_TTL: Duration = Duration::from_millis(500);
const MAX_COPY_SIDE: u32 = 4096;
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Default)]
struct Probe {
    value: bool,
    at: Option<Instant>,
    inflight: bool,
}

static PROBE: Mutex<Probe> = Mutex::new(Probe {
    value: false,
    at: None,
    inflight: false,
});

fn mime_has_media(mimes: &std::collections::HashSet<String>) -> bool {
    mimes
        .iter()
        .any(|m| m == "text/uri-list" || m.starts_with("image/"))
}

/// Cached, non-blocking check: does the clipboard hold a file list or an image?
pub fn has_clipboard_media() -> bool {
    let Ok(mut p) = PROBE.lock() else {
        return false;
    };
    let stale = p.at.is_none_or(|t| t.elapsed() >= PROBE_TTL);
    if stale && !p.inflight {
        p.inflight = true;
        let spawned = std::thread::Builder::new()
            .name("instscreen-clip-probe".into())
            .spawn(|| {
                let found = get_mime_types(ClipboardType::Regular, Seat::Unspecified)
                    .map(|m| mime_has_media(&m))
                    .unwrap_or(false);
                if let Ok(mut p) = PROBE.lock() {
                    p.value = found;
                    p.at = Some(Instant::now());
                    p.inflight = false;
                }
            });
        if spawned.is_err() {
            p.inflight = false;
        }
    }
    p.value
}

fn read_mime(mime: &str) -> Option<Vec<u8>> {
    let (reader, _) = get_contents(
        ClipboardType::Regular,
        Seat::Unspecified,
        MimeType::Specific(mime),
    )
    .ok()?;
    let mut buf = Vec::new();
    reader
        .take(MAX_CLIPBOARD_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    (buf.len() as u64 <= MAX_CLIPBOARD_BYTES).then_some(buf)
}

fn read_blocking() -> Option<ClipboardPayload> {
    let mimes = get_mime_types(ClipboardType::Regular, Seat::Unspecified).ok()?;
    if mimes.contains("text/uri-list") {
        let bytes = read_mime("text/uri-list")?;
        let files: Vec<PathBuf> = crate::fileuri::parse_uri_list(&String::from_utf8_lossy(&bytes))
            .into_iter()
            .filter(|p| p.is_file())
            .collect();
        if !files.is_empty() {
            return Some(ClipboardPayload::Files(files));
        }
    }
    if mimes.contains("image/png") {
        return read_mime("image/png").map(ClipboardPayload::ImagePng);
    }
    let other = mimes.iter().find(|m| {
        m.starts_with("image/")
            && matches!(
                m.as_str(),
                "image/jpeg" | "image/webp" | "image/bmp" | "image/gif"
            )
    })?;
    let img = image::load_from_memory(&read_mime(other)?).ok()?;
    let mut png = Vec::new();
    img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    Some(ClipboardPayload::ImagePng(png))
}

/// Reads copied files (`text/uri-list`) or an image from the Wayland clipboard. `None` when the
/// clipboard is empty, the compositor lacks the data-control protocol, or the source is slow.
pub fn read_clipboard_media() -> Option<ClipboardPayload> {
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("instscreen-clip-read".into())
        .spawn(move || {
            let _ = tx.send(read_blocking());
        })
        .ok()?;
    rx.recv_timeout(READ_TIMEOUT).ok().flatten()
}

/// Encodes an `egui::ColorImage` to PNG; `None` for empty or inconsistent images.
pub fn encode_color_image_png(img: &ColorImage) -> Option<Vec<u8>> {
    let [w, h] = img.size;
    if w == 0 || h == 0 || img.pixels.len() != w * h {
        return None;
    }
    let raw: Vec<u8> = img
        .pixels
        .iter()
        .flat_map(|p| p.to_srgba_unmultiplied())
        .collect();
    let rgba = image::RgbaImage::from_raw(w as u32, h as u32, raw)?;
    let mut out = Vec::new();
    rgba.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

/// Decodes a local image file (PNG/JPEG/WebP/GIF/BMP) to an `egui::ColorImage`, downscaled so
/// neither side exceeds 4096 px.
pub fn decode_file_to_color_image(path: &Path) -> Option<ColorImage> {
    if std::fs::metadata(path).ok()?.len() > MAX_FILE_BYTES {
        return None;
    }
    let mut img = image::open(path).ok()?;
    if img.width() > MAX_COPY_SIDE || img.height() > MAX_COPY_SIDE {
        img = img.resize(
            MAX_COPY_SIDE,
            MAX_COPY_SIDE,
            image::imageops::FilterType::Triangle,
        );
    }
    let rgba = img.to_rgba8();
    Some(ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Color32;

    #[test]
    fn png_roundtrip_through_file() {
        let img = ColorImage {
            size: [2, 1],
            source_size: eframe::egui::vec2(2.0, 1.0),
            pixels: vec![Color32::from_rgb(255, 0, 0), Color32::from_rgb(0, 0, 255)],
        };
        let png = encode_color_image_png(&img).expect("png");
        let dir = std::env::temp_dir().join(format!("instscreen-clip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.png");
        std::fs::write(&f, png).unwrap();
        let back = decode_file_to_color_image(&f).expect("decode");
        assert_eq!(back.size, [2, 1]);
        assert_eq!(back.pixels, img.pixels);
        assert!(decode_file_to_color_image(&dir.join("missing.png")).is_none());
    }

    #[test]
    fn mime_filter() {
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
        assert!(mime_has_media(&set(&["text/plain", "image/png"])));
        assert!(mime_has_media(&set(&["text/uri-list"])));
        assert!(!mime_has_media(&set(&["text/plain"])));
    }
}
