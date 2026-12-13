//! Portable framing of the thumbnail helper protocol.

#![cfg_attr(not(test), allow(dead_code))]

#[cfg(any(windows, target_os = "linux", test))] // Windows + Linux backends (and tests)
/// Longest side of a preview.
pub(crate) const MAX_SIDE: u32 = 640;

#[cfg(any(windows, target_os = "linux", test))] // Windows + Linux backends (and tests)
/// Maximum serialized helper response: `[w: u32 LE][h: u32 LE][RGBA pixels]`.
pub(crate) const MAX_OUT_BYTES: usize = 8 + (MAX_SIDE as usize * MAX_SIDE as usize * 4);

#[cfg(any(windows, target_os = "linux", test))] // Windows + Linux backends (and tests)
pub(crate) fn encode_helper_output(w: usize, h: usize, px: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + px.len());
    out.extend_from_slice(&(w as u32).to_le_bytes());
    out.extend_from_slice(&(h as u32).to_le_bytes());
    out.extend_from_slice(px);
    out
}

#[cfg(any(windows, target_os = "linux", test))] // Windows + Linux backends (and tests)
pub(crate) fn parse_helper_output(raw: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    if raw.len() < 8 || raw.len() > MAX_OUT_BYTES {
        return None;
    }
    let w = u32::from_le_bytes(raw[0..4].try_into().ok()?) as usize;
    let h = u32::from_le_bytes(raw[4..8].try_into().ok()?) as usize;
    if w == 0 || h == 0 || w > MAX_SIDE as usize || h > MAX_SIDE as usize {
        return None;
    }
    let expected = w.checked_mul(h)?.checked_mul(4)?;
    let px = raw.get(8..)?;
    (px.len() == expected).then(|| (w, h, px.to_vec()))
}
