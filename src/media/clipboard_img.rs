//! Portable clipboard payload types.

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Largest clipboard image we will decode (same 25 MB cap the old chat attach used).
pub const MAX_PASTE: u64 = 25 * 1024 * 1024;

#[cfg_attr(target_os = "linux", allow(dead_code))] // constructed by the Windows backend; Linux backend comes later
/// Content read directly from the Windows clipboard.
pub enum ClipboardPayload {
    /// Existing files copied from Windows Explorer (`CF_HDROP`).
    Files(Vec<PathBuf>),
    /// PNG bytes (either directly from the `"PNG"` clipboard format or converted from DIB/DIBV5).
    ImagePng(Vec<u8>),
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Generates a unique filename for a pasted clipboard image.
pub fn paste_image_name() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let ts = unix_secs();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    if n == 0 {
        format!("imagem-{ts}.png")
    } else {
        format!("imagem-{ts}-{n}.png")
    }
}
