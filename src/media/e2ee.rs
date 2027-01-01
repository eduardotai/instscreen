//! SFrame-style media encryption (RFC 9605-inspired) for the SFU path.
//!
//! H.264: start codes and the 1-byte NAL header stay in the clear so str0m's packetizer (and
//! the SFU) can still split/FU-A. Only VCL/SEI payloads are AES-256-GCM encrypted,
//! then EPB-escaped so ciphertext cannot look like a start code. SPS/PPS/AUD stay plaintext
//! (resolution metadata, not pixels).
//!
//! Opus: the whole packet is encrypted (no NAL structure).
//!
//! Direct P2P stays DTLS-SRTP without this layer so older browsers keep working. The SFU path
//! never sends unencrypted media.
#![allow(dead_code)] // public API is consumed by the SFU peer path in the next PR

use aes_gcm::aead::AeadInOut;
use aes_gcm::{Aes256Gcm, KeyInit};
use sha2::{Digest, Sha256};

/// NAL types whose payload is encrypted (coded slices + SEI). Parameter sets stay clear.
pub fn encrypts_nal_type(nal_type: u8) -> bool {
    matches!(nal_type, 1..=6)
}

/// NALs that may travel in the clear: parameter sets, delimiters, filler and the SVC prefix (or a
/// bare header with no data). Any other type could carry picture data, so the frame is refused.
fn clear_nal(nal: &[u8]) -> bool {
    nal.len() == 1 || matches!(nal[0] & 0x1f, 7..=15)
}

pub fn media_key(token: &str) -> [u8; 32] {
    Sha256::digest(format!("instscreen-sframe-v1:{token}").as_bytes()).into()
}

#[derive(Clone)]
pub struct FrameCryptor(Aes256Gcm);

impl FrameCryptor {
    pub fn new(token: &str) -> Self {
        Self(Aes256Gcm::new_from_slice(&media_key(token)).expect("32-byte key"))
    }

    pub fn from_key(key: &[u8; 32]) -> Self {
        Self(Aes256Gcm::new_from_slice(key).expect("32-byte key"))
    }

    fn seal(&self, nonce: &[u8; 12], aad: &[u8], plain: &[u8]) -> Vec<u8> {
        let n = aes_gcm::Nonce::try_from(&nonce[..]).expect("12-byte nonce");
        let mut out = Vec::with_capacity(plain.len() + 16);
        out.extend_from_slice(plain);
        let tag = self
            .0
            .encrypt_inout_detached(&n, aad, out.as_mut_slice().into())
            .expect("encrypt");
        out.extend_from_slice(tag.as_slice());
        out
    }

    fn open(&self, nonce: &[u8; 12], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < 16 {
            return None;
        }
        let n = aes_gcm::Nonce::try_from(&nonce[..]).ok()?;
        let tag_start = sealed.len() - 16;
        let tag = aes_gcm::Tag::try_from(&sealed[tag_start..]).ok()?;
        let mut out = sealed[..tag_start].to_vec();
        if self
            .0
            .decrypt_inout_detached(&n, aad, out.as_mut_slice().into(), &tag)
            .is_err()
        {
            return None;
        }
        Some(out)
    }
}

/// Insert 0x03 after 0x00 0x00 when the next byte would be 0x00..=0x03 (H.264 EPB).
pub fn epb_encode(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len() + src.len() / 128 + 1);
    epb_encode_into(src, &mut out);
    out
}

fn epb_encode_into(src: &[u8], out: &mut Vec<u8>) {
    out.reserve(src.len() + src.len() / 128 + 1);
    let mut zeros = 0u8;
    for &b in src {
        if zeros >= 2 && b <= 3 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
    }
}

/// Inverse of [`epb_encode`]. Invalid sequences are copied through (never panics).
pub fn epb_decode(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    epb_decode_into(src, &mut out);
    out
}

fn epb_decode_into(src: &[u8], out: &mut Vec<u8>) {
    out.reserve(src.len());
    let mut zeros = 0u8;
    let mut i = 0;
    while i < src.len() {
        let b = src[i];
        if zeros >= 2 && b == 0x03 && i + 1 < src.len() && src[i + 1] <= 3 {
            zeros = 0;
            i += 1;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
        i += 1;
    }
}

fn nonce(counter: u64, nal_idx: u8) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[0..8].copy_from_slice(&counter.to_be_bytes());
    n[8] = nal_idx;
    n
}

const VERSION: u8 = 1;
/// Video SFrame payload version (`0b1110_0001`): the top three bits `111` parse as H.264
/// Exp-Golomb `first_mb_in_slice=0, slice_type=0, pic_parameter_set_id=0`, so Chromium's
/// `VideoRtpDepacketizerH264::ProcessStapAOrSingleNalu` never drops small single-packet or
/// STAP-A frames and marks every frame as `is_first_packet_in_frame = true` automatically.
const VIDEO_VERSION: u8 = 0xe1;
/// Encrypted NALs allowed in one frame. The index is part of the nonce and 0xff belongs to audio,
/// so going past this would reuse a nonce: such a frame is refused instead.
const MAX_NAL_IDX: u8 = 0xfe;

fn next_idx(idx: &mut u8) -> Option<u8> {
    let i = *idx;
    if i >= MAX_NAL_IDX {
        return None;
    }
    *idx += 1;
    Some(i)
}

/// Protect one NAL payload (bytes after the header) directly into `out`, reusing `scratch`
/// to avoid per-NAL temporary allocations and redundant full-frame copies.
fn protect_payload_into(
    c: &FrameCryptor,
    header: u8,
    counter: u64,
    nal_idx: u8,
    plain: &[u8],
    scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    let aad = [VIDEO_VERSION, header];
    let n = nonce(counter, nal_idx);
    let n = aes_gcm::Nonce::try_from(&n[..]).expect("12-byte nonce");
    scratch.clear();
    scratch.reserve(1 + 8 + plain.len() + 16);
    scratch.push(VIDEO_VERSION);
    scratch.extend_from_slice(&counter.to_be_bytes());
    scratch.extend_from_slice(plain);
    let tag =
        c.0.encrypt_inout_detached(&n, &aad, (&mut scratch[9..]).into())
            .expect("encrypt");
    scratch.extend_from_slice(tag.as_slice());
    // RBSP stop bit so Annex-B packetizers that strip trailing zeros cannot eat GCM `0x00`.
    epb_encode_into(scratch, out);
    out.push(0x80);
}

/// Unprotect one NAL payload directly into `out` in-place (zero intermediate allocations).
fn unprotect_payload_into(
    c: &FrameCryptor,
    header: u8,
    nal_idx: u8,
    blob: &[u8],
    out: &mut Vec<u8>,
) -> Option<()> {
    let mut end = blob.len();
    while end > 0 && blob[end - 1] == 0 {
        end -= 1;
    }
    if end == 0 || blob[end - 1] != 0x80 {
        return None;
    }
    let start = out.len();
    epb_decode_into(&blob[..end - 1], out);
    let decoded_len = out.len() - start;
    if decoded_len < 1 + 8 + 16 {
        out.truncate(start);
        return None;
    }
    let ver = out[start];
    if ver != VERSION && ver != VIDEO_VERSION {
        out.truncate(start);
        return None;
    }
    let mut ctr_bytes = [0u8; 8];
    ctr_bytes.copy_from_slice(&out[start + 1..start + 9]);
    let counter = u64::from_be_bytes(ctr_bytes);
    let aad = [ver, header];
    let n = nonce(counter, nal_idx);
    let n = aes_gcm::Nonce::try_from(&n[..]).ok()?;
    let tag_start = out.len() - 16;
    let mut tag_bytes = [0u8; 16];
    tag_bytes.copy_from_slice(&out[tag_start..]);
    let tag = aes_gcm::Tag::try_from(&tag_bytes[..]).ok()?;
    let plain_start = start + 9;
    let plain_len = tag_start - plain_start;
    if c.0
        .decrypt_inout_detached(&n, &aad, (&mut out[plain_start..tag_start]).into(), &tag)
        .is_err()
    {
        out.truncate(start);
        return None;
    }
    out.copy_within(plain_start..tag_start, start);
    out.truncate(start + plain_len);
    Some(())
}

#[cfg(test)]
pub(crate) fn annex_b_payloads(data: &[u8]) -> Vec<Vec<u8>> {
    annex_b_nals(data, true)
        .into_iter()
        .map(|(_, n)| n.to_vec())
        .collect()
}

/// Walk Annex-B. Yields `(start_code, nal_incl_header)`.
///
/// `steal_zero_prefix`: true for clear Annex-B (a `00` before `00 00 01` is a 4-byte start
/// code; trailing zeros before the next start code are padding). False for SFrame output:
/// after the first NAL, a trailing `00` is ciphertext and must not be stolen.
fn annex_b_nals(data: &[u8], steal_zero_prefix: bool) -> Vec<(&[u8], &[u8])> {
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
                i += 1;
            }
        }
        None
    };
    let mut out = Vec::new();
    let mut sc = match find_sc(data, 0) {
        Some(i) => i,
        None => return out,
    };
    loop {
        let four = (steal_zero_prefix || out.is_empty()) && sc >= 1 && data[sc - 1] == 0;
        let sc_len = if four { 4 } else { 3 };
        let sc_start = sc + 3 - sc_len;
        let payload_start = sc + 3;
        let next = find_sc(data, payload_start);
        let mut e = next.unwrap_or(data.len());
        // Trailing zeros before the *next* start code are Annex-B padding. Zeros at EOF
        // are the last NAL's RBSP (a 1-byte `0x00` payload must survive).
        if steal_zero_prefix && next.is_some() {
            while e > payload_start && data[e - 1] == 0 {
                e -= 1;
            }
        }
        if payload_start < e {
            out.push((&data[sc_start..payload_start], &data[payload_start..e]));
        }
        match next {
            Some(i) => sc = i,
            None => break,
        }
    }
    out
}

/// Encrypt VCL/SEI NAL payloads of an Annex-B access unit. Start codes + NAL headers stay clear.
/// Subsequent start codes are always 3-byte so a ciphertext that ends in `0x00` is not parsed
/// as the next `00 00 00 01`.
pub fn protect_annex_b(c: &FrameCryptor, au: &[u8], counter: u64) -> Option<Vec<u8>> {
    let nals = annex_b_nals(au, true);
    if nals.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(au.len() + nals.len() * 48);
    let mut scratch = Vec::new();
    let mut idx = 0u8;
    let mut first = true;
    for (sc, nal) in nals {
        if first {
            out.extend_from_slice(sc);
            first = false;
        } else {
            out.extend_from_slice(&[0, 0, 1]);
        }
        if nal.is_empty() {
            continue;
        }
        let header = nal[0];
        let ty = header & 0x1f;
        if encrypts_nal_type(ty) && nal.len() > 1 {
            out.push(header);
            let i = next_idx(&mut idx)?;
            protect_payload_into(c, header, counter, i, &nal[1..], &mut scratch, &mut out);
        } else if clear_nal(nal) {
            out.extend_from_slice(nal);
        } else {
            return None;
        }
    }
    Some(out)
}

pub fn unprotect_annex_b(c: &FrameCryptor, au: &[u8]) -> Option<Vec<u8>> {
    let nals = annex_b_nals(au, false);
    if nals.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(au.len());
    let mut idx = 0u8;
    for (sc, nal) in nals {
        out.extend_from_slice(sc);
        if nal.is_empty() {
            continue;
        }
        let header = nal[0];
        let ty = header & 0x1f;
        if encrypts_nal_type(ty) && nal.len() > 1 {
            out.push(header);
            unprotect_payload_into(c, header, next_idx(&mut idx)?, &nal[1..], &mut out)?;
        } else if clear_nal(nal) {
            out.extend_from_slice(nal);
        } else {
            return None;
        }
    }
    Some(out)
}

/// Length-prefixed (AVCC) variant used by some browser encoded-transform pipelines.
pub fn protect_avcc(c: &FrameCryptor, data: &[u8], counter: u64) -> Option<Vec<u8>> {
    let nals = avcc_nals(data)?;
    let mut out = Vec::with_capacity(data.len() + nals.len() * 48);
    let mut scratch = Vec::new();
    let mut idx = 0u8;
    for nal in nals {
        let len_pos = out.len();
        out.extend_from_slice(&[0; 4]);
        if nal.is_empty() {
            continue;
        }
        let header = nal[0];
        let ty = header & 0x1f;
        if encrypts_nal_type(ty) && nal.len() > 1 {
            out.push(header);
            let i = next_idx(&mut idx)?;
            protect_payload_into(c, header, counter, i, &nal[1..], &mut scratch, &mut out);
        } else if clear_nal(nal) {
            out.extend_from_slice(nal);
        } else {
            return None;
        }
        let body_len = (out.len() - len_pos - 4) as u32;
        out[len_pos..len_pos + 4].copy_from_slice(&body_len.to_be_bytes());
    }
    Some(out)
}

pub fn unprotect_avcc(c: &FrameCryptor, data: &[u8]) -> Option<Vec<u8>> {
    let nals = avcc_nals(data)?;
    let mut out = Vec::with_capacity(data.len());
    let mut idx = 0u8;
    for nal in nals {
        let len_pos = out.len();
        out.extend_from_slice(&[0; 4]);
        if nal.is_empty() {
            continue;
        }
        let header = nal[0];
        let ty = header & 0x1f;
        if encrypts_nal_type(ty) && nal.len() > 1 {
            out.push(header);
            unprotect_payload_into(c, header, next_idx(&mut idx)?, &nal[1..], &mut out)?;
        } else if clear_nal(nal) {
            out.extend_from_slice(nal);
        } else {
            return None;
        }
        let body_len = (out.len() - len_pos - 4) as u32;
        out[len_pos..len_pos + 4].copy_from_slice(&body_len.to_be_bytes());
    }
    Some(out)
}

fn avcc_nals(data: &[u8]) -> Option<Vec<&[u8]>> {
    let mut i = 0;
    let mut out = Vec::new();
    while i + 4 <= data.len() {
        let n = u32::from_be_bytes(data[i..i + 4].try_into().ok()?) as usize;
        i += 4;
        if i + n > data.len() {
            return None;
        }
        out.push(&data[i..i + n]);
        i += n;
    }
    if i != data.len() {
        return None;
    }
    Some(out)
}

pub fn looks_annex_b(data: &[u8]) -> bool {
    data.len() >= 4
        && ((data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 1)
            || (data[0] == 0 && data[1] == 0 && data[2] == 1))
}

pub fn protect_video(c: &FrameCryptor, data: &[u8], counter: u64) -> Option<Vec<u8>> {
    if looks_annex_b(data) {
        protect_annex_b(c, data, counter)
    } else {
        protect_avcc(c, data, counter)
    }
}

pub fn unprotect_video(c: &FrameCryptor, data: &[u8]) -> Option<Vec<u8>> {
    if looks_annex_b(data) {
        unprotect_annex_b(c, data)
    } else {
        unprotect_avcc(c, data)
    }
}

/// Whole-packet Opus encryption. Layout: version || counter || ciphertext||tag (no EPB).
pub fn protect_opus(c: &FrameCryptor, pkt: &[u8], counter: u64) -> Vec<u8> {
    let aad = [VERSION, 0xff];
    let n = nonce(counter, 0xff);
    let n = aes_gcm::Nonce::try_from(&n[..]).expect("12-byte nonce");
    let mut out = Vec::with_capacity(1 + 8 + pkt.len() + 16);
    out.push(VERSION);
    out.extend_from_slice(&counter.to_be_bytes());
    out.extend_from_slice(pkt);
    let tag =
        c.0.encrypt_inout_detached(&n, &aad, (&mut out[9..]).into())
            .expect("encrypt");
    out.extend_from_slice(tag.as_slice());
    out
}

pub fn unprotect_opus(c: &FrameCryptor, pkt: &[u8]) -> Option<Vec<u8>> {
    if pkt.len() < 1 + 8 + 16 || pkt[0] != VERSION {
        return None;
    }
    let mut ctr = [0u8; 8];
    ctr.copy_from_slice(&pkt[1..9]);
    let counter = u64::from_be_bytes(ctr);
    let aad = [VERSION, 0xff];
    c.open(&nonce(counter, 0xff), &aad, &pkt[9..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_key_is_sha256_of_the_sframe_label() {
        // Must stay in lock-step with web/e2ee.js (`instscreen-sframe-v1:` + token).
        let mut expected = [0u8; 32];
        expected.copy_from_slice(&Sha256::digest(b"instscreen-sframe-v1:tok"));
        assert_eq!(
            media_key("tok"),
            expected,
            "browser and app derive the same AES-256 key from the link fragment"
        );
        let hex: String = media_key("tok")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            hex,
            "325ec67c70eb4d92f0a8f4ceb7ef4aa21babae2a37b2ad380873aa8900e3657c"
        );
        assert_ne!(media_key("tok"), media_key("other"));
        assert_eq!(media_key("tok"), media_key("tok"));
    }

    #[test]
    fn refuses_what_it_cannot_protect() {
        let c = FrameCryptor::new("tok");
        // Auxiliary slice (type 19) would otherwise pass in the clear.
        assert!(protect_annex_b(&c, &[0, 0, 0, 1, 0x73, 1, 2, 3], 1).is_none());
        assert!(unprotect_annex_b(&c, &[0, 0, 0, 1, 0x73, 1, 2, 3]).is_none());
        // More slices than nonce indexes: 254 is the last frame that fits.
        let au = |n: usize| [0, 0, 1, 0x65, 0x88, 0x84].repeat(n);
        let ok = protect_annex_b(&c, &au(254), 1).unwrap();
        assert_eq!(unprotect_annex_b(&c, &ok).unwrap(), au(254));
        assert!(protect_annex_b(&c, &au(255), 1).is_none());
    }

    fn nal_bodies(au: &[u8]) -> Vec<Vec<u8>> {
        annex_b_payloads(au)
    }

    fn sample_au() -> Vec<u8> {
        // SPS + PPS + IDR slice with escaped zeros, as a real encoder writes them.
        let mut v = vec![0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1e];
        v.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x38]);
        v.extend_from_slice(&[
            0, 0, 1, 0x65, 0x88, 0x80, 0x00, 0x00, 0x03, 0x01, 0xff, 0x00, 0x00, 0x03, 0x02,
        ]);
        v
    }

    #[test]
    fn epb_roundtrip_and_start_code_prevention() {
        let raw = [0, 0, 0, 1, 0, 0, 2, 0, 0, 3, 9];
        let enc = epb_encode(&raw);
        assert!(
            !enc.windows(3).any(|w| w == [0, 0, 0] || w == [0, 0, 1]),
            "EPB must break Annex-B start codes: {enc:?}"
        );
        assert_eq!(epb_decode(&enc), raw);
        assert_eq!(epb_decode(&[1, 2, 3]), vec![1, 2, 3]);
    }

    #[test]
    fn annex_b_hides_slice_keeps_sps() {
        let c = FrameCryptor::new("tok");
        let au = sample_au();
        let prot = protect_annex_b(&c, &au, 7).unwrap();
        assert!(
            prot.windows(4)
                .any(|w| w == [0, 0, 0, 1] || w[..3] == [0, 0, 1])
        );
        // SPS payload stays (0x67 ... 0x42).
        let sps = annex_b_nals(&prot, false)
            .into_iter()
            .find(|(_, n)| n.first().copied().unwrap_or(0) & 0x1f == 7)
            .unwrap();
        assert_eq!(sps.1, &[0x67, 0x42, 0xc0, 0x1e]);
        let idr = annex_b_nals(&prot, false)
            .into_iter()
            .find(|(_, n)| n.first().copied().unwrap_or(0) & 0x1f == 5)
            .unwrap();
        assert_ne!(&idr.1[1..], &au[au.len() - 9..]);
        let back = unprotect_annex_b(&c, &prot).unwrap();
        assert_eq!(nal_bodies(&back), nal_bodies(&au));
        assert!(unprotect_annex_b(&FrameCryptor::new("other"), &prot).is_none());
    }

    #[test]
    fn avcc_roundtrip() {
        let c = FrameCryptor::new("avcc");
        let nal = [0x65u8, 1, 2, 3, 4, 5];
        let mut avcc = Vec::new();
        avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        avcc.extend_from_slice(&nal);
        let prot = protect_avcc(&c, &avcc, 99).unwrap();
        let back = unprotect_avcc(&c, &prot).unwrap();
        assert_eq!(back, avcc);
    }

    #[test]
    fn opus_roundtrip_and_tamper() {
        let c = FrameCryptor::new("voice");
        let pkt = vec![0xfc, 1, 2, 3, 4];
        let prot = protect_opus(&c, &pkt, 12);
        assert_eq!(unprotect_opus(&c, &prot).as_deref(), Some(pkt.as_slice()));
        let mut bad = prot.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(unprotect_opus(&c, &bad).is_none());
    }

    #[test]
    fn protect_video_detects_annex_b() {
        let c = FrameCryptor::new("det");
        let au = sample_au();
        let p = protect_video(&c, &au, 1).unwrap();
        let back = unprotect_video(&c, &p).unwrap();
        assert_eq!(nal_bodies(&back), nal_bodies(&au));
    }

    #[test]
    fn last_nal_trailing_zero_payload_roundtrips() {
        let c = FrameCryptor::new("A0aa");
        let au = vec![0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1e, 0, 0, 1, 0x65, 0];
        let prot = protect_annex_b(&c, &au, 0).unwrap();
        let back = unprotect_annex_b(&c, &prot).unwrap();
        assert_eq!(annex_b_payloads(&back), annex_b_payloads(&au));
        assert_eq!(back, au);
    }

    #[test]
    fn annex_b_roundtrip_when_ciphertext_ends_in_zero() {
        let c = FrameCryptor::new("zero-tail");
        // Two VCL NALs so a trailing 0x00 on the first encrypted body sits against the
        // next start code (the case that used to steal a GCM byte).
        for ctr in 0..64u64 {
            let mut au = vec![0, 0, 0, 1, 0x65, 0x88];
            au.extend_from_slice(&[ctr as u8 | 1; 24]);
            au.extend_from_slice(&[0, 0, 1, 0x41, 0x01, 0x02, 0x03]);
            let prot = protect_annex_b(&c, &au, ctr).unwrap();
            let back = unprotect_annex_b(&c, &prot).expect("decrypt with trailing 0x00");
            assert_eq!(back, au, "ctr={ctr}");
        }
    }

    #[test]
    fn packetizer_trailing_zero_strip_still_decrypts() {
        let c = FrameCryptor::new("pkt");
        for ctr in 0..64u64 {
            let mut au = vec![0, 0, 0, 1, 0x65, 0x88];
            au.extend_from_slice(&[ctr as u8 | 1; 24]);
            au.extend_from_slice(&[0, 0, 1, 0x41, 0x01, 0x02, 0x03]);
            let prot = protect_annex_b(&c, &au, ctr).unwrap();
            let mut rebuilt = Vec::new();
            for (_, nal) in crate::media::encoder::nals(&prot) {
                rebuilt.extend_from_slice(&[0, 0, 1]);
                rebuilt.extend_from_slice(nal);
            }
            let back = unprotect_annex_b(&c, &rebuilt).expect("decrypt after nals() strip");
            assert_eq!(nal_bodies(&back), nal_bodies(&au), "ctr={ctr}");
        }
    }

    #[test]
    fn fail_closed_on_malformed_or_non_nal_frames() {
        let c = FrameCryptor::new("strict");
        // Empty and plaintext junk without start codes must fail closed (None), never pass through.
        assert!(protect_annex_b(&c, &[], 1).is_none());
        assert!(protect_annex_b(&c, b"not-annex-b-plaintext", 1).is_none());
        assert!(unprotect_annex_b(&c, &[]).is_none());
        assert!(unprotect_annex_b(&c, b"not-annex-b-plaintext").is_none());
        // Truncated/invalid AVCC length prefix must also fail closed instead of returning plaintext.
        assert!(protect_video(&c, &[0xff, 0xff, 0xff, 0xff, 0x65, 1, 2], 1).is_none());
        assert!(protect_video(&c, b"plain", 1).is_none());
    }

    #[test]
    fn video_payload_has_chrome_parseable_slice_header_and_accepts_v1() {
        let c = FrameCryptor::new("chrome-slice");
        let au = [0, 0, 0, 1, 0x41, 0x9a, 1, 2, 3];
        let prot = protect_annex_b(&c, &au, 1).unwrap();
        let nals = annex_b_nals(&prot, false);
        assert_eq!(nals.len(), 1);
        // Byte after the 1-byte NAL header starts with bits `111` (first_mb=0, slice_type=0, pps=0).
        assert_eq!(nals[0].1[1] & 0xe0, 0xe0);
        assert_eq!(unprotect_annex_b(&c, &prot).unwrap(), au);

        // Legacy v1 (VERSION = 1) ciphertext still decrypts cleanly.
        let header = 0x41u8;
        let aad = [VERSION, header];
        let sealed = c.seal(&nonce(7, 0), &aad, &[0x9a, 1, 2, 3]);
        let mut inner = vec![VERSION];
        inner.extend_from_slice(&7u64.to_be_bytes());
        inner.extend_from_slice(&sealed);
        let mut legacy = vec![0, 0, 0, 1, header];
        legacy.extend_from_slice(&epb_encode(&inner));
        legacy.push(0x80);
        assert_eq!(unprotect_annex_b(&c, &legacy).unwrap(), au);
    }
}
