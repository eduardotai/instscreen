//! Zero-cost Instant Replay ring buffer + self-contained H.264 MP4 (ISO BMFF) muxer.
//! Keeps the last N seconds of already-encoded H.264 access units in RAM (~20–45 MB at 6–10 Mbps)
//! and writes a standard `.mp4` playable in Windows Media Player, Discord, WhatsApp, VLC and browsers
//! without any extra GPU/CPU encode work or external tools.

use anyhow::{Result, bail};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_BYTES: usize = 64 * 1024 * 1024;
const TIMESCALE: u32 = 90_000;

struct Entry {
    data: Arc<[u8]>,
    ts_100ns: i64,
    keyframe: bool,
}

#[derive(Clone)]
pub struct ReplayBuffer {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    frames: VecDeque<Entry>,
    bytes: usize,
    max_100ns: i64,
    width: u32,
    height: u32,
    fps: u32,
}

impl ReplayBuffer {
    pub fn new(seconds: u32, width: u32, height: u32, fps: u32) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                frames: VecDeque::with_capacity(seconds as usize * fps as usize + 60),
                bytes: 0,
                max_100ns: (seconds.clamp(5, 120) as i64) * 10_000_000,
                width,
                height,
                fps: fps.max(1),
            })),
        }
    }

    pub fn push(&self, data: Arc<[u8]>, ts_100ns: i64, keyframe: bool) {
        let mut g = self.inner.lock().unwrap();
        g.bytes += data.len();
        g.frames.push_back(Entry {
            data,
            ts_100ns,
            keyframe,
        });
        let cutoff = ts_100ns.saturating_sub(g.max_100ns);
        while g.frames.len() > 2
            && (g.bytes > MAX_BYTES || g.frames.front().is_some_and(|f| f.ts_100ns < cutoff))
        {
            if let Some(old) = g.frames.pop_front() {
                g.bytes = g.bytes.saturating_sub(old.data.len());
            }
        }
    }

    /// Approximate buffered duration in seconds.
    pub fn buffered_secs(&self) -> f32 {
        let g = self.inner.lock().unwrap();
        match (g.frames.front(), g.frames.back()) {
            (Some(a), Some(b)) if b.ts_100ns > a.ts_100ns => {
                (b.ts_100ns - a.ts_100ns) as f32 / 10_000_000.0
            }
            _ => 0.0,
        }
    }

    /// Snapshots buffered frames (starting at the oldest keyframe) and writes an `.mp4` clip.
    pub fn save_mp4(&self, path: &Path) -> Result<(PathBuf, f32)> {
        let (frames, w, h, fps) = {
            let g = self.inner.lock().unwrap();
            let Some(start) = g.frames.iter().position(|f| f.keyframe) else {
                bail!("ainda não há nada gravado. Espere alguns segundos e tente de novo.");
            };
            let snap: Vec<(Arc<[u8]>, i64, bool)> = g
                .frames
                .iter()
                .skip(start)
                .map(|e| (e.data.clone(), e.ts_100ns, e.keyframe))
                .collect();
            (snap, g.width, g.height, g.fps)
        };
        if frames.len() < 2 {
            bail!("o trecho gravado ainda é muito curto. Espere alguns segundos.");
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let secs = write_mp4(path, &frames, w, h, fps)?;
        Ok((path.to_path_buf(), secs))
    }
}

/// Default clip output directory: `%USERPROFILE%\Videos\instScreen` (fallback `%APPDATA%\instScreen\clips`).
pub fn clip_output_path() -> PathBuf {
    let base = crate::platform::paths::video_dir();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    base.join(format!("instScreen-clip-{ts}.mp4"))
}

fn write_box(out: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]) {
    let size = (8 + payload.len()) as u32;
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(payload);
}

fn write_full_box(out: &mut Vec<u8>, tag: &[u8; 4], version: u8, flags: u32, payload: &[u8]) {
    let mut body = Vec::with_capacity(4 + payload.len());
    body.push(version);
    body.extend_from_slice(&flags.to_be_bytes()[1..4]);
    body.extend_from_slice(payload);
    write_box(out, tag, &body);
}

fn write_mp4(
    path: &Path,
    frames: &[(Arc<[u8]>, i64, bool)],
    width: u32,
    height: u32,
    fps: u32,
) -> Result<f32> {
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;
    let mut samples: Vec<(Vec<u8>, u32, bool)> = Vec::with_capacity(frames.len());
    let default_delta = (TIMESCALE / fps.max(1)).max(1);

    for (i, (au, ts, kf)) in frames.iter().enumerate() {
        let mut avcc = Vec::with_capacity(au.len());
        let mut is_idr = *kf;
        for (nal_ty, nal) in crate::encoder::nals(au) {
            match nal_ty {
                7 => {
                    if sps.is_none() {
                        sps = Some(nal.to_vec());
                    }
                }
                8 => {
                    if pps.is_none() {
                        pps = Some(nal.to_vec());
                    }
                }
                9 => {} // AUD not needed inside MP4 AVCC sample
                _ => {
                    if nal_ty == 5 {
                        is_idr = true;
                    }
                    avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    avcc.extend_from_slice(nal);
                }
            }
        }
        if avcc.is_empty() {
            continue;
        }
        let delta = frames
            .get(i + 1)
            .map(|(_, next_ts, _)| {
                let d100 = (*next_ts - *ts).clamp(10_000, 10_000_000); // 1 ms .. 1 s
                ((d100 as u64 * TIMESCALE as u64) / 10_000_000).max(1) as u32
            })
            .unwrap_or(default_delta);
        samples.push((avcc, delta, is_idr));
    }

    let (Some(sps), Some(pps)) = (sps, pps) else {
        bail!("SPS/PPS ausentes nos quadros gravados.");
    };
    if samples.is_empty() {
        bail!("Nenhum quadro de vídeo válido no buffer.");
    }

    let total_duration: u32 = samples.iter().map(|s| s.1).fold(0u32, u32::saturating_add);
    let mdat_payload_len: usize = samples.iter().map(|s| s.0.len()).sum();

    // ftyp box
    let mut ftyp = Vec::new();
    let mut ftyp_body = Vec::new();
    ftyp_body.extend_from_slice(b"isom");
    ftyp_body.extend_from_slice(&512u32.to_be_bytes());
    ftyp_body.extend_from_slice(b"isomiso2avc1mp41");
    write_box(&mut ftyp, b"ftyp", &ftyp_body);

    let mdat_header_len = 8usize;
    let first_chunk_offset = (ftyp.len() + mdat_header_len) as u32;

    // Build avcC
    let mut avcc_body = vec![
        1,                            // configurationVersion
        *sps.get(1).unwrap_or(&0x42), // profile
        *sps.get(2).unwrap_or(&0xE0), // compat
        *sps.get(3).unwrap_or(&0x28), // level
        0xFF,                         // 4-byte NAL length size
        0xE1,                         // 1 SPS
    ];
    avcc_body.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc_body.extend_from_slice(&sps);
    avcc_body.push(1); // 1 PPS
    avcc_body.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc_body.extend_from_slice(&pps);
    let mut avcc_box = Vec::new();
    write_box(&mut avcc_box, b"avcC", &avcc_body);

    // avc1 visual sample entry
    let mut avc1_body = Vec::new();
    avc1_body.extend_from_slice(&[0u8; 6]); // reserved
    avc1_body.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    avc1_body.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    avc1_body.extend_from_slice(&(width as u16).to_be_bytes());
    avc1_body.extend_from_slice(&(height as u16).to_be_bytes());
    avc1_body.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72 dpi
    avc1_body.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72 dpi
    avc1_body.extend_from_slice(&0u32.to_be_bytes()); // reserved
    avc1_body.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    avc1_body.extend_from_slice(&[0u8; 32]); // compressorname
    avc1_body.extend_from_slice(&0x0018u16.to_be_bytes()); // depth
    avc1_body.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined
    avc1_body.extend_from_slice(&avcc_box);
    let mut avc1_box = Vec::new();
    write_box(&mut avc1_box, b"avc1", &avc1_body);

    // stsd
    let mut stsd_body = Vec::new();
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&avc1_box);
    let mut stsd = Vec::new();
    write_full_box(&mut stsd, b"stsd", 0, 0, &stsd_body);

    // stts (run-length compressed deltas)
    let mut stts_runs: Vec<(u32, u32)> = Vec::new();
    for (_, delta, _) in &samples {
        if let Some(last) = stts_runs.last_mut()
            && last.1 == *delta
        {
            last.0 += 1;
        } else {
            stts_runs.push((1, *delta));
        }
    }
    let mut stts_body = Vec::with_capacity(4 + stts_runs.len() * 8);
    stts_body.extend_from_slice(&(stts_runs.len() as u32).to_be_bytes());
    for (count, delta) in stts_runs {
        stts_body.extend_from_slice(&count.to_be_bytes());
        stts_body.extend_from_slice(&delta.to_be_bytes());
    }
    let mut stts = Vec::new();
    write_full_box(&mut stts, b"stts", 0, 0, &stts_body);

    // stss (sync/keyframe indices, 1-based)
    let syncs: Vec<u32> = samples
        .iter()
        .enumerate()
        .filter_map(|(i, (_, _, kf))| kf.then_some(i as u32 + 1))
        .collect();
    let mut stss_body = Vec::with_capacity(4 + syncs.len() * 4);
    stss_body.extend_from_slice(&(syncs.len() as u32).to_be_bytes());
    for s in syncs {
        stss_body.extend_from_slice(&s.to_be_bytes());
    }
    let mut stss = Vec::new();
    write_full_box(&mut stss, b"stss", 0, 0, &stss_body);

    // stsc (all samples in 1 chunk)
    let mut stsc_body = Vec::new();
    stsc_body.extend_from_slice(&1u32.to_be_bytes());
    stsc_body.extend_from_slice(&1u32.to_be_bytes()); // first_chunk
    stsc_body.extend_from_slice(&(samples.len() as u32).to_be_bytes()); // samples_per_chunk
    stsc_body.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    let mut stsc = Vec::new();
    write_full_box(&mut stsc, b"stsc", 0, 0, &stsc_body);

    // stsz
    let mut stsz_body = Vec::with_capacity(8 + samples.len() * 4);
    stsz_body.extend_from_slice(&0u32.to_be_bytes()); // sample_size = variable
    stsz_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for (data, _, _) in &samples {
        stsz_body.extend_from_slice(&(data.len() as u32).to_be_bytes());
    }
    let mut stsz = Vec::new();
    write_full_box(&mut stsz, b"stsz", 0, 0, &stsz_body);

    // stco (single chunk pointing right after ftyp + mdat header)
    let mut stco_body = Vec::new();
    stco_body.extend_from_slice(&1u32.to_be_bytes());
    stco_body.extend_from_slice(&first_chunk_offset.to_be_bytes());
    let mut stco = Vec::new();
    write_full_box(&mut stco, b"stco", 0, 0, &stco_body);

    // stbl
    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&stsd);
    stbl_body.extend_from_slice(&stts);
    stbl_body.extend_from_slice(&stss);
    stbl_body.extend_from_slice(&stsc);
    stbl_body.extend_from_slice(&stsz);
    stbl_body.extend_from_slice(&stco);
    let mut stbl = Vec::new();
    write_box(&mut stbl, b"stbl", &stbl_body);

    // vmhd
    let mut vmhd = Vec::new();
    write_full_box(&mut vmhd, b"vmhd", 0, 1, &[0u8; 8]);

    // dinf -> dref -> url
    let mut url_box = Vec::new();
    write_full_box(&mut url_box, b"url ", 0, 1, &[]);
    let mut dref_body = Vec::new();
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url_box);
    let mut dref = Vec::new();
    write_full_box(&mut dref, b"dref", 0, 0, &dref_body);
    let mut dinf = Vec::new();
    write_box(&mut dinf, b"dinf", &dref);

    // minf
    let mut minf_body = Vec::new();
    minf_body.extend_from_slice(&vmhd);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let mut minf = Vec::new();
    write_box(&mut minf, b"minf", &minf_body);

    // mdhd
    let mut mdhd_body = Vec::new();
    mdhd_body.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    mdhd_body.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    mdhd_body.extend_from_slice(&TIMESCALE.to_be_bytes());
    mdhd_body.extend_from_slice(&total_duration.to_be_bytes());
    mdhd_body.extend_from_slice(&0x55C4u16.to_be_bytes()); // und language
    mdhd_body.extend_from_slice(&0u16.to_be_bytes());
    let mut mdhd = Vec::new();
    write_full_box(&mut mdhd, b"mdhd", 0, 0, &mdhd_body);

    // hdlr
    let mut hdlr_body = Vec::new();
    hdlr_body.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    hdlr_body.extend_from_slice(b"vide");
    hdlr_body.extend_from_slice(&[0u8; 12]);
    hdlr_body.extend_from_slice(b"instScreen Video\0");
    let mut hdlr = Vec::new();
    write_full_box(&mut hdlr, b"hdlr", 0, 0, &hdlr_body);

    // mdia
    let mut mdia_body = Vec::new();
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mut mdia = Vec::new();
    write_box(&mut mdia, b"mdia", &mdia_body);

    // identity matrix (36 bytes)
    let matrix: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
    let mut mat_bytes = Vec::with_capacity(36);
    for m in matrix {
        mat_bytes.extend_from_slice(&m.to_be_bytes());
    }

    // tkhd
    let mut tkhd_body = Vec::new();
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // creation
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // mod
    tkhd_body.extend_from_slice(&1u32.to_be_bytes()); // track_id
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // reserved
    tkhd_body.extend_from_slice(&total_duration.to_be_bytes());
    tkhd_body.extend_from_slice(&[0u8; 8]); // reserved
    tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // layer
    tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // alt_group
    tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // volume (video = 0)
    tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // reserved
    tkhd_body.extend_from_slice(&mat_bytes);
    tkhd_body.extend_from_slice(&(width << 16).to_be_bytes());
    tkhd_body.extend_from_slice(&(height << 16).to_be_bytes());
    let mut tkhd = Vec::new();
    write_full_box(&mut tkhd, b"tkhd", 0, 3, &tkhd_body);

    // trak
    let mut trak_body = Vec::new();
    trak_body.extend_from_slice(&tkhd);
    trak_body.extend_from_slice(&mdia);
    let mut trak = Vec::new();
    write_box(&mut trak, b"trak", &trak_body);

    // mvhd
    let mut mvhd_body = Vec::new();
    mvhd_body.extend_from_slice(&0u32.to_be_bytes()); // creation
    mvhd_body.extend_from_slice(&0u32.to_be_bytes()); // mod
    mvhd_body.extend_from_slice(&TIMESCALE.to_be_bytes());
    mvhd_body.extend_from_slice(&total_duration.to_be_bytes());
    mvhd_body.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd_body.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd_body.extend_from_slice(&[0u8; 10]); // reserved
    mvhd_body.extend_from_slice(&mat_bytes);
    mvhd_body.extend_from_slice(&[0u8; 24]); // pre_defined
    mvhd_body.extend_from_slice(&2u32.to_be_bytes()); // next_track_id
    let mut mvhd = Vec::new();
    write_full_box(&mut mvhd, b"mvhd", 0, 0, &mvhd_body);

    // moov
    let mut moov_body = Vec::new();
    moov_body.extend_from_slice(&mvhd);
    moov_body.extend_from_slice(&trak);
    let mut moov = Vec::new();
    write_box(&mut moov, b"moov", &moov_body);

    let mut w = BufWriter::new(File::create(path)?);
    w.write_all(&ftyp)?;
    let mdat_size = (mdat_header_len + mdat_payload_len) as u32;
    w.write_all(&mdat_size.to_be_bytes())?;
    w.write_all(b"mdat")?;
    for (data, _, _) in &samples {
        w.write_all(data)?;
    }
    w.write_all(&moov)?;
    w.flush()?;
    Ok(total_duration as f32 / TIMESCALE as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mp4_muxer_produces_valid_boxes() {
        let buf = ReplayBuffer::new(10, 1920, 1080, 60);
        // Synthetic keyframe with SPS (7), PPS (8), IDR (5)
        let kf: Arc<[u8]> = Arc::from(
            [
                0, 0, 0, 1, 0x67, 0x42, 0xE0, 0x28, 0x99, 0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, 0, 0,
                0, 1, 0x65, 0x88, 0x84, 0x21,
            ]
            .as_slice(),
        );
        let p: Arc<[u8]> = Arc::from([0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x11].as_slice());
        buf.push(kf, 0, true);
        buf.push(p.clone(), 166_667, false);
        buf.push(p, 333_333, false);

        let path = std::env::temp_dir().join(format!(
            "instscreen-replay-test-{}.mp4",
            rand::random::<u32>()
        ));
        let (saved, secs) = buf.save_mp4(&path).unwrap();
        let bytes = std::fs::read(&saved).unwrap();
        let _ = std::fs::remove_file(&saved);

        assert!(secs > 0.03 && secs < 0.1, "secs={secs}");
        assert_eq!(&bytes[4..8], b"ftyp");
        assert!(bytes.windows(4).any(|w| w == b"mdat"));
        assert!(bytes.windows(4).any(|w| w == b"moov"));
        assert!(bytes.windows(4).any(|w| w == b"avcC"));
        assert!(bytes.windows(4).any(|w| w == b"stss"));
        assert!(bytes.windows(4).any(|w| w == b"stco"));
    }
}
