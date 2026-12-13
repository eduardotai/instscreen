//! Image previews leftover from Servidor chat attachments on Linux.

#![allow(dead_code)]

pub(crate) use crate::media::thumb::*;

use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
use std::io::{BufReader, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

const HELPER_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest input file read at all (a chat attachment preview is never worth more).
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Largest accepted picture side in pixels (about 268 Mpx at most is still bounded by `MAX_ALLOC`).
const MAX_DIMENSION: u32 = 16_384;
/// Decoder allocation budget (RGBA output of a 64 Mpx picture is 256 MiB).
const MAX_ALLOC: u64 = 320 * 1024 * 1024;
/// Largest accepted pixel count (64 Mpx).
const MAX_PIXELS: u64 = 64 * 1024 * 1024;

fn limits() -> Limits {
    let mut l = Limits::default();
    l.max_image_width = Some(MAX_DIMENSION);
    l.max_image_height = Some(MAX_DIMENSION);
    l.max_alloc = Some(MAX_ALLOC);
    l
}

/// Output size after fitting `(w, h)` into `MAX_SIDE` (aspect preserved, never upscaled).
pub(crate) fn fit_dims(w: u32, h: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (0, 0);
    }
    let longest = w.max(h);
    if longest <= MAX_SIDE {
        return (w, h);
    }
    let scale = |v: u32| ((v as u64 * MAX_SIDE as u64) / longest as u64).max(1) as u32;
    (scale(w), scale(h))
}

/// Decodes `path` in-process, applies the EXIF orientation and scales to fit `MAX_SIDE`.
pub(crate) fn decode_inproc(path: &Path) -> Option<(usize, usize, Vec<u8>)> {
    let file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_FILE_BYTES {
        return None;
    }
    let mut reader = ImageReader::new(BufReader::new(file.take(MAX_FILE_BYTES)))
        .with_guessed_format()
        .ok()?;
    reader.limits(limits());
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || (w as u64) * (h as u64) > MAX_PIXELS {
        return None;
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).ok()?;
    img.apply_orientation(orientation);
    let (tw, th) = fit_dims(img.width(), img.height());
    if (tw, th) != (img.width(), img.height()) {
        img = img.resize_exact(tw, th, FilterType::Triangle);
    }
    let rgba = img.into_rgba8();
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    Some((w, h, rgba.into_raw()))
}

/// Child-process entrypoint for `instscreen thumb <path>`.
pub fn run_helper(path: &Path) -> anyhow::Result<()> {
    let Some((w, h, px)) = decode_inproc(path) else {
        anyhow::bail!("não é uma imagem suportada");
    };
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&encode_helper_output(w, h, &px))?;
    stdout.flush()?;
    Ok(())
}

/// Spawns `exe thumb <path>` with a bounded stdout and a strict timeout, so a crash or hang in
/// a codec never affects the main app process.
#[cfg_attr(test, allow(dead_code))]
fn decode_isolated(path: &Path) -> Option<(usize, usize, Vec<u8>)> {
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe().ok()?;
    let mut child = Command::new(exe)
        .arg("thumb")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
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
    // Under `cargo test`, `current_exe()` is the test runner rather than `instscreen`.
    #[cfg(test)]
    {
        decode_inproc(path)
    }
    #[cfg(not(test))]
    {
        decode_isolated(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, Rgb, RgbImage};
    use proptest::prelude::*;

    /// Unique scratch file: tests run in parallel.
    struct Tmp(std::path::PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "instscreen-thumb-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir.join(name))
        }
        fn write(&self, bytes: &[u8]) -> &Path {
            std::fs::write(&self.0, bytes).unwrap();
            &self.0
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            if let Some(d) = self.0.parent() {
                let _ = std::fs::remove_dir_all(d);
            }
        }
    }

    fn png(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        let img = RgbImage::from_fn(w, h, |x, y| Rgb(f(x, y)));
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    fn jpeg(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        let img = RgbImage::from_fn(w, h, |x, y| Rgb(f(x, y)));
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
            .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    /// Inserts an APP1/EXIF segment carrying only the orientation tag right after the SOI.
    fn with_exif_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        let mut exif = Vec::new();
        exif.extend(b"Exif\0\0");
        exif.extend(b"MM\0\x2a\0\0\0\x08"); // big endian TIFF header, IFD0 at 8
        exif.extend(1u16.to_be_bytes()); // one entry
        exif.extend(0x0112u16.to_be_bytes()); // Orientation
        exif.extend(3u16.to_be_bytes()); // SHORT
        exif.extend(1u32.to_be_bytes());
        exif.extend(orientation.to_be_bytes());
        exif.extend([0, 0]);
        exif.extend(0u32.to_be_bytes()); // no next IFD
        let mut out = vec![0xff, 0xd8, 0xff, 0xe1];
        out.extend(((exif.len() + 2) as u16).to_be_bytes());
        out.extend(exif);
        out.extend(&jpeg[2..]);
        out
    }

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
        let t = Tmp::new("a.bmp");
        let p = t.write(&bmp);
        let (w, h, px) = decode(p, true).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(&px[..4], &[255, 0, 0, 255]);
        // Helper framing roundtrip & validation.
        let wire = encode_helper_output(w, h, &px);
        assert_eq!(parse_helper_output(&wire), Some((w, h, px)));
        assert!(parse_helper_output(&wire[..wire.len() - 1]).is_none());
        assert!(parse_helper_output(&[0u8; 8]).is_none());
        let mut huge = Vec::new();
        huge.extend_from_slice(&9999u32.to_le_bytes());
        huge.extend_from_slice(&1u32.to_le_bytes());
        assert!(parse_helper_output(&huge).is_none());
        std::fs::write(p, b"nada de imagem").unwrap();
        assert!(decode(p, true).is_none());
        assert!(decode(p, false).is_none());
    }

    #[test]
    fn png_roundtrip_keeps_pixels() {
        let t = Tmp::new("a.png");
        let p = t.write(&png(3, 2, |x, y| [x as u8 * 100, y as u8 * 100, 7]));
        let (w, h, px) = decode(p, true).unwrap();
        assert_eq!((w, h), (3, 2));
        assert_eq!(&px[..4], &[0, 0, 7, 255]);
        assert_eq!(&px[(3 + 2) * 4..(3 + 2) * 4 + 4], &[200, 100, 7, 255]);
    }

    #[test]
    fn jpeg_roundtrip_is_close() {
        let t = Tmp::new("a.jpg");
        let p = t.write(&jpeg(16, 16, |_, _| [200, 30, 30]));
        let (w, h, px) = decode(p, true).unwrap();
        assert_eq!((w, h), (16, 16));
        assert!(px[0] > 180 && px[1] < 60 && px[2] < 60 && px[3] == 255);
    }

    #[test]
    fn exif_orientation_is_applied() {
        // 4x2 picture, left half red, right half blue; orientation 6 = rotate 90 clockwise
        // for display, so the result is 2x4 with red on top.
        let base = jpeg(4, 2, |x, _| if x < 2 { [250, 0, 0] } else { [0, 0, 250] });
        let t = Tmp::new("o.jpg");
        let p = t.write(&with_exif_orientation(&base, 6));
        let (w, h, px) = decode(p, true).unwrap();
        assert_eq!((w, h), (2, 4));
        assert!(px[0] > 200 && px[2] < 60, "top is red: {:?}", &px[..4]);
        let last = (w * h - 1) * 4;
        assert!(px[last] < 60 && px[last + 2] > 200, "bottom is blue");
        // Orientation 1 leaves the picture alone.
        let p = t.write(&with_exif_orientation(&base, 1));
        assert_eq!(decode(p, true).map(|(w, h, _)| (w, h)), Some((4, 2)));
    }

    #[test]
    fn downscale_keeps_aspect_and_never_upscales() {
        assert_eq!(fit_dims(100, 50), (100, 50));
        assert_eq!(fit_dims(1280, 640), (640, 320));
        assert_eq!(fit_dims(640, 1280), (320, 640));
        assert_eq!(fit_dims(10_000, 1), (640, 1));
        assert_eq!(fit_dims(0, 5), (0, 0));
        let t = Tmp::new("big.png");
        let p = t.write(&png(1600, 800, |x, _| [(x % 256) as u8, 0, 0]));
        let (w, h, px) = decode(p, true).unwrap();
        assert_eq!((w, h), (640, 320));
        assert_eq!(px.len(), w * h * 4);
    }

    #[test]
    fn huge_dimensions_are_rejected() {
        // A valid PNG header claiming 100000x100000: refused before any pixel allocation.
        let mut bytes = png(2, 2, |_, _| [0; 3]);
        bytes[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        bytes[20..24].copy_from_slice(&100_000u32.to_be_bytes());
        let t = Tmp::new("huge.png");
        assert!(decode(t.write(&bytes), true).is_none());
    }

    #[test]
    fn junk_and_non_images_are_none() {
        let t = Tmp::new("j.png");
        assert!(decode(t.write(b"\x89PNG\r\n\x1a\ntruncated"), true).is_none());
        assert!(decode(t.write(&[]), true).is_none());
        assert!(decode(t.write(&png(2, 2, |_, _| [1; 3])), false).is_none());
        assert!(decode(Path::new("/nonexistent/instscreen.png"), true).is_none());
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        #[test]
        fn decode_never_panics_on_random_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..2048), seed in 0u8..4) {
            // Prefix real magic numbers so the format decoders (not only the sniffer) run.
            let magic: &[&[u8]] = &[b"", b"\x89PNG\r\n\x1a\n", b"\xff\xd8\xff\xe0", b"BM"];
            let mut data = magic[seed as usize].to_vec();
            data.extend(&bytes);
            let t = Tmp::new("r.bin");
            let _ = decode(t.write(&data), true);
        }

        #[test]
        fn fit_dims_stays_within_bounds(w in 1u32..100_000, h in 1u32..100_000) {
            let (tw, th) = fit_dims(w, h);
            prop_assert!(tw >= 1 && th >= 1);
            if w.max(h) > MAX_SIDE {
                prop_assert_eq!(tw.max(th), MAX_SIDE);
            } else {
                prop_assert_eq!((tw, th), (w, h));
            }
        }
    }
}
