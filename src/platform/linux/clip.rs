//! Linux clip player for MP4 files. Leftover from Servidor chat videos; Instant Replay still writes clips.

#![allow(dead_code)]

pub(crate) use crate::media::clip::*;

use crate::decoder::{Decoder, Nv12};
use crate::gst::gst_init;
use crate::playback::{Playback, Tuning};
use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_AAC, Decoder as AudioDecoder, DecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

/// Audio is handed to the speakers this early, so it comes out with its picture.
const LEAD: Duration = Duration::from_millis(120);
const LEAD_100NS: i64 = 120 * 10_000;
const OUT: Tuning = Tuning {
    target_ms: 60,
    max_ms: 600,
    device_ms: 20,
};
/// How long the demuxer may take to expose a video stream before the file is called unreadable.
const OPEN_TIMEOUT: Duration = Duration::from_secs(8);
/// Pull granularity: the thread notices `stop` at least this often.
const PULL_WAIT: gst::ClockTime = gst::ClockTime::from_mseconds(50);
/// Largest picture side we accept (matches the decoder's own bound).
const MAX_SIDE: usize = 1 << 14;

const UNREADABLE: &str = "vídeo ilegível";
const UNSUPPORTED: &str = "formato de vídeo não suportado";

impl Clip {
    pub fn play(path: std::path::PathBuf, ctx: eframe::egui::Context, volume: f32) -> Self {
        let sh = Arc::new(Shared::default());
        let volume = Arc::new(AtomicU32::new(volume.to_bits()));
        let (s, vol) = (sh.clone(), volume.clone());
        let spawned = std::thread::Builder::new()
            .name("instscreen-video".into())
            .spawn(move || {
                // Decoders parse untrusted files: a panic must end the clip, not the app.
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run(&path, &s, vol, &ctx)
                }))
                .unwrap_or_else(|_| Err(anyhow!(UNREADABLE)));
                if let Err(e) = res {
                    let msg = format!("{e:#}");
                    eprintln!("video {}: {msg}", path.display());
                    if let Ok(mut err) = s.error.lock() {
                        *err = Some(msg);
                    }
                }
                s.done.store(true, Relaxed);
                ctx.request_repaint();
            });
        if spawned.is_err() {
            if let Ok(mut err) = sh.error.lock() {
                *err = Some(UNREADABLE.into());
            }
            sh.done.store(true, Relaxed);
        }
        Self { sh, volume }
    }
}

// ---------------------------------------------------------------------------------------------
// Video: qtdemux -> h264parse -> appsink (access units), decoded by `crate::decoder`
// ---------------------------------------------------------------------------------------------

/// One Annex-B access unit with its presentation time in 100 ns units.
struct Au {
    pts: i64,
    data: Vec<u8>,
}

struct VideoSrc {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    unsupported: Arc<AtomicBool>,
    no_more_pads: Arc<AtomicBool>,
    linked: Arc<AtomicBool>,
    opened: Instant,
    last_pts: i64,
}

impl VideoSrc {
    fn open(path: &Path) -> Result<Self> {
        gst_init()?;
        let loc = path.to_str().context(UNREADABLE)?;
        let make = |factory: &str| {
            gst::ElementFactory::make(factory).build().map_err(|_| {
                anyhow!("GStreamer sem o elemento {factory} (instale gst-plugins-good/bad)")
            })
        };
        let src = make("filesrc")?;
        src.set_property("location", loc);
        let demux = make("qtdemux")?;
        let queue = make("queue")?;
        let parse = make("h264parse")?;
        // SPS/PPS before every IDR: the decoder must be able to start at any keyframe (seeks).
        parse.set_property("config-interval", -1i32);
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-h264")
                    .field("stream-format", "byte-stream")
                    .field("alignment", "au")
                    .build(),
            )
            .build()
            .map_err(|_| anyhow!("GStreamer sem capsfilter"))?;
        let sink = gst_app::AppSink::builder()
            .sync(false)
            .max_buffers(4)
            .build();
        let pipeline = gst::Pipeline::new();
        pipeline
            .add_many([&src, &demux, &queue, &parse, &caps, sink.upcast_ref()])
            .map_err(|_| anyhow!(UNREADABLE))?;
        src.link(&demux).map_err(|_| anyhow!(UNREADABLE))?;
        gst::Element::link_many([&queue, &parse, &caps, sink.upcast_ref()])
            .map_err(|_| anyhow!(UNREADABLE))?;

        let unsupported = Arc::new(AtomicBool::new(false));
        let no_more_pads = Arc::new(AtomicBool::new(false));
        let linked = Arc::new(AtomicBool::new(false));
        let (un, lk, qsink) = (
            unsupported.clone(),
            linked.clone(),
            queue.static_pad("sink").context(UNREADABLE)?,
        );
        demux.connect_pad_added(move |_, pad| {
            let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
            let Some(name) = caps.structure(0).map(|s| s.name().to_string()) else {
                return;
            };
            if !name.starts_with("video/") || lk.load(Relaxed) {
                return; // audio is read by symphonia; extra video tracks are ignored
            }
            if name == "video/x-h264" && pad.link(&qsink).is_ok() {
                lk.store(true, Relaxed);
            } else {
                un.store(true, Relaxed);
            }
        });
        let nmp = no_more_pads.clone();
        demux.connect_no_more_pads(move |_| nmp.store(true, Relaxed));

        pipeline
            .set_state(gst::State::Playing)
            .map_err(|_| anyhow!(UNREADABLE))?;
        Ok(Self {
            pipeline,
            sink,
            unsupported,
            no_more_pads,
            linked,
            opened: Instant::now(),
            last_pts: 0,
        })
    }

    /// Error text for whatever went wrong while no picture arrives.
    fn failure(&self) -> Option<anyhow::Error> {
        if self.unsupported.load(Relaxed) && !self.linked.load(Relaxed) {
            return Some(anyhow!(UNSUPPORTED));
        }
        let bus_error = self
            .pipeline
            .bus()
            .and_then(|b| b.pop_filtered(&[gst::MessageType::Error]));
        if let Some(m) = bus_error {
            if let gst::MessageView::Error(e) = m.view() {
                eprintln!("[clip] {} ({:?})", e.error(), e.debug());
            }
            return Some(anyhow!(UNREADABLE));
        }
        if self.no_more_pads.load(Relaxed) && !self.linked.load(Relaxed) {
            return Some(anyhow!(UNREADABLE)); // no video track at all
        }
        (!self.linked.load(Relaxed) && self.opened.elapsed() > OPEN_TIMEOUT)
            .then(|| anyhow!(UNREADABLE))
    }

    /// Next access unit; `Ok(None)` at the end of the stream (or when `stop` is raised).
    fn pull(&mut self, stop: &AtomicBool) -> Result<Option<Au>> {
        loop {
            if stop.load(Relaxed) {
                return Ok(None);
            }
            if let Some(sample) = self.sink.try_pull_sample(PULL_WAIT) {
                let Some(buf) = sample.buffer() else { continue };
                let Ok(map) = buf.map_readable() else {
                    continue;
                };
                let pts = buf
                    .pts()
                    .or_else(|| buf.dts())
                    .map(|t| (t.nseconds() / 100) as i64)
                    .unwrap_or(self.last_pts);
                self.last_pts = pts;
                return Ok(Some(Au {
                    pts,
                    data: map.as_slice().to_vec(),
                }));
            }
            if self.sink.is_eos() {
                return Ok(None);
            }
            if let Some(e) = self.failure() {
                return Err(e);
            }
        }
    }

    /// Flushing seek to the keyframe at or before `ts` (100 ns units).
    fn seek(&mut self, ts: i64) -> bool {
        let ns = u64::try_from(ts).unwrap_or(0).saturating_mul(100);
        let ok = self
            .pipeline
            .seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                gst::ClockTime::from_nseconds(ns),
            )
            .is_ok();
        if ok {
            self.last_pts = ts;
        }
        ok
    }

    fn duration_ms(&self) -> Option<u64> {
        self.pipeline
            .query_duration::<gst::ClockTime>()
            .map(|d| d.mseconds())
            .filter(|d| *d > 0)
    }
}

impl Drop for VideoSrc {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        let _ = self.pipeline.state(gst::ClockTime::from_seconds(2));
    }
}

/// Access units in, display-ordered pictures out, each stamped with its presentation time.
struct VideoDec {
    src: VideoSrc,
    dec: Decoder,
    /// Presentation times of access units whose picture has not come out yet. Pictures leave
    /// the decoder in display order, so each takes the smallest pending time (B-frames).
    pending: BinaryHeap<Reverse<i64>>,
    ready: VecDeque<(i64, Nv12)>,
    failures: u32,
    produced: bool,
    /// The decoder was flushed at the end of the stream.
    drained: bool,
}

/// Removes one occurrence of `pts` from the pending set.
fn remove_one(heap: &mut BinaryHeap<Reverse<i64>>, pts: i64) {
    let mut all = std::mem::take(heap).into_vec();
    if let Some(i) = all.iter().position(|Reverse(t)| *t == pts) {
        all.swap_remove(i);
    }
    *heap = BinaryHeap::from(all);
}

impl VideoDec {
    fn new(src: VideoSrc) -> Result<Self> {
        Ok(Self {
            src,
            dec: Decoder::new()?,
            pending: BinaryHeap::new(),
            ready: VecDeque::new(),
            failures: 0,
            produced: false,
            drained: false,
        })
    }

    /// Next picture, or `None` at the end of the clip.
    fn next(&mut self, stop: &AtomicBool) -> Result<Option<(i64, Nv12)>> {
        while self.ready.is_empty() {
            let Some(au) = self.src.pull(stop)? else {
                // End of stream: pictures still held back for reordering come out now.
                if !self.drained {
                    self.drained = true;
                    let (pending, ready) = (&mut self.pending, &mut self.ready);
                    let _ = self.dec.flush(|pic| {
                        let ts = pending.pop().map_or(0, |Reverse(t)| t);
                        ready.push_back((ts, pic));
                    });
                    continue;
                }
                return Ok(None);
            };
            self.pending.push(Reverse(au.pts));
            let (pending, ready) = (&mut self.pending, &mut self.ready);
            let res = self.dec.decode(&au.data, |pic| {
                let ts = pending.pop().map_or(0, |Reverse(t)| t);
                ready.push_back((ts, pic));
            });
            match res {
                Ok(()) => {
                    self.failures = 0;
                    self.produced |= !self.ready.is_empty();
                }
                Err(e) => {
                    // Damaged unit or a start before the first keyframe: skip it.
                    remove_one(&mut self.pending, au.pts);
                    self.failures += 1;
                    if !self.produced && self.failures > 120 {
                        eprintln!("[clip] decodificador: {e:#}");
                        bail!(UNSUPPORTED);
                    }
                }
            }
        }
        Ok(self.ready.pop_front())
    }

    /// After a seek: forget everything in flight and start the decoder afresh.
    fn reset(&mut self) {
        self.pending.clear();
        self.ready.clear();
        self.failures = 0;
        self.drained = false;
        if let Ok(d) = Decoder::new() {
            self.dec = d;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Audio: symphonia (AAC in MP4)
// ---------------------------------------------------------------------------------------------

struct AudioSrc {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: TimeBase,
    buf: Option<SampleBuffer<f32>>,
    ch: usize,
    rate: u32,
}

/// One decoded packet's metadata; the samples live in the caller's buffer.
#[derive(Clone, Copy)]
struct AudioPkt {
    ts: i64,
    ch: usize,
    rate: u32,
}

fn time_to_100ns(t: Time) -> i64 {
    (t.seconds as i64)
        .saturating_mul(10_000_000)
        .saturating_add((t.frac * 10_000_000.0) as i64)
}

fn ts_100ns_to_time(ts: i64) -> Time {
    let ts = ts.max(0) as u64;
    Time::new(ts / 10_000_000, (ts % 10_000_000) as f64 / 10_000_000.0)
}

impl AudioSrc {
    /// The first AAC track of the file; any other layout (no audio, other codecs) is `None`.
    fn open(path: &Path) -> Option<Self> {
        let file = std::fs::File::open(path).ok()?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let probed = symphonia::default::get_probe()
            .format(
                &Hint::new(),
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .ok()?;
        let format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec == CODEC_TYPE_AAC)?;
        let decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .ok()?;
        Some(Self {
            track_id: track.id,
            time_base: track.codec_params.time_base?,
            ch: track.codec_params.channels.map_or(2, |c| c.count().max(1)),
            rate: track.codec_params.sample_rate.unwrap_or(48_000).max(1),
            format,
            decoder,
            buf: None,
        })
    }

    fn duration_ms(&self) -> Option<u64> {
        let tr = self
            .format
            .tracks()
            .iter()
            .find(|t| t.id == self.track_id)?;
        let frames = tr.codec_params.n_frames?;
        Some(time_to_100ns(self.time_base.calc_time(frames)).max(0) as u64 / 10_000)
    }

    /// Decodes the next packet into `pcm` (interleaved f32). `None` at the end or on an
    /// unrecoverable error: the clip then continues silently.
    fn next(&mut self, pcm: &mut Vec<f32>) -> Option<AudioPkt> {
        pcm.clear();
        let mut bad = 0;
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(_) => return None,
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let ts = time_to_100ns(self.time_base.calc_time(packet.ts()));
            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = *decoded.spec();
                    let cap = decoded.capacity() as u64;
                    if self
                        .buf
                        .as_ref()
                        .is_none_or(|b| (b.capacity() as u64) < cap * 2)
                    {
                        self.buf = Some(SampleBuffer::<f32>::new(cap, spec));
                    }
                    let buf = self.buf.as_mut()?;
                    buf.copy_interleaved_ref(decoded);
                    self.ch = spec.channels.count().max(1);
                    self.rate = spec.rate.max(1);
                    pcm.extend_from_slice(buf.samples());
                    if pcm.is_empty() {
                        continue;
                    }
                    return Some(AudioPkt {
                        ts,
                        ch: self.ch,
                        rate: self.rate,
                    });
                }
                // A corrupt packet is skipped; a run of them ends the sound.
                Err(SymError::DecodeError(_)) | Err(SymError::IoError(_)) => {
                    bad += 1;
                    if bad > 50 {
                        return None;
                    }
                }
                Err(_) => return None,
            }
        }
    }

    fn seek(&mut self, ts: i64) -> bool {
        let to = SeekTo::Time {
            time: ts_100ns_to_time(ts),
            track_id: Some(self.track_id),
        };
        let ok = self.format.seek(SeekMode::Coarse, to).is_ok();
        self.decoder.reset();
        ok
    }
}

// ---------------------------------------------------------------------------------------------
// Player loop
// ---------------------------------------------------------------------------------------------

/// Converts and publishes one picture. `false` when the geometry is unusable.
fn show(pic: &Nv12, ts: i64, sh: &Shared, ctx: &eframe::egui::Context) -> Result<()> {
    let (w, h) = (pic.w as usize, pic.h as usize);
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE {
        bail!("dimensões de vídeo inválidas ({w}x{h})");
    }
    let rgba = nv12_to_rgba(&pic.data, w, h, pic.stride as usize, pic.rows as usize)
        .ok_or_else(|| anyhow!(UNREADABLE))?;
    sh.pos_ms.store(ts.max(0) as u64 / 10_000, Relaxed);
    if let Ok(mut f) = sh.frame.lock() {
        *f = Some((w, h, rgba));
    }
    ctx.request_repaint();
    Ok(())
}

fn run(
    path: &Path,
    sh: &Shared,
    volume: Arc<AtomicU32>,
    ctx: &eframe::egui::Context,
) -> Result<()> {
    crate::prio::below_normal("Audio");
    if !path.is_file() {
        bail!(UNREADABLE);
    }
    let stop = &sh.stop;
    let mut video = VideoDec::new(VideoSrc::open(path)?)?;

    // A clip without sound (or an unreadable track) still plays, silently.
    let mut sound = AudioSrc::open(path).and_then(|a| {
        let out = Playback::start(volume, OUT).ok()?;
        Some((a, out, Resampler::default()))
    });

    // Anchor pair (wall time, media ts in 100ns) avoids Instant subtraction underflow on seek.
    let mut anchor_wall = Instant::now();
    let mut anchor_ts = 0i64;
    let mut v = video.next(stop)?;
    if v.is_none() && !stop.load(Relaxed) {
        // Not one picture came out: nothing playable, and no point in a silent void.
        bail!(UNREADABLE);
    }
    let dur = video
        .src
        .duration_ms()
        .or_else(|| sound.as_ref().and_then(|(a, ..)| a.duration_ms()))
        .unwrap_or(0);
    sh.dur_ms.store(dur, Relaxed);

    // Reusable audio scratch buffers (zero heap allocations per audio packet).
    let mut pcm_in: Vec<f32> = Vec::with_capacity(4096);
    let mut pcm_out: Vec<f32> = Vec::with_capacity(4096);
    let mut au = sound.as_mut().and_then(|(a, ..)| a.next(&mut pcm_in));
    // After a seek: sound before here is skipped (the demuxer lands on the keyframe before).
    let mut skip_to = 0i64;
    while !stop.load(Relaxed) {
        let jump = sh.seek.lock().ok().and_then(|mut s| s.take());
        if let Some(ms) = jump {
            let ts = seek_target_100ns(ms);
            if video.src.seek(ts) {
                video.reset();
                if let Some((a, out, rs)) = &mut sound {
                    out.remove(0);
                    rs.reset();
                    a.seek(ts);
                }
                v = video.next(stop)?;
                au = sound.as_mut().and_then(|(a, ..)| a.next(&mut pcm_in));
                skip_to = ts;
                anchor_wall = Instant::now();
                anchor_ts = ts;
                // Emit the landed frame right away so scrubbing while paused updates the picture.
                if let Some((vts, pic)) = v.take() {
                    show(&pic, vts, sh, ctx)?;
                    v = video.next(stop)?;
                }
            }
            continue;
        }
        if sh.paused.load(Relaxed) {
            if let Some((_, out, _)) = &sound {
                out.remove(0);
            }
            let t = Instant::now();
            std::thread::sleep(Duration::from_millis(30));
            anchor_wall += t.elapsed();
            continue;
        }
        // Whichever is due first: the next picture, or the next bit of sound (LEAD early).
        let audio_first = match (&v, &au) {
            (None, None) => break,
            (Some(_), None) => false,
            (None, Some(_)) => true,
            (Some((tv, _)), Some(pkt)) => pkt.ts.saturating_sub(LEAD_100NS) < *tv,
        };
        let ts = match (&v, &au) {
            (_, Some(pkt)) if audio_first => pkt.ts,
            (Some((tv, _)), _) => *tv,
            _ => break,
        };
        if audio_first && ts < skip_to {
            au = sound.as_mut().and_then(|(a, ..)| a.next(&mut pcm_in));
            continue;
        }
        let target_100ns = if audio_first {
            ts.saturating_sub(LEAD_100NS)
        } else {
            ts
        };
        if let Some(due) = schedule_due(anchor_wall, anchor_ts, target_100ns)
            && let Some(wait) = due.checked_duration_since(Instant::now())
        {
            std::thread::sleep(wait.min(Duration::from_millis(50)));
            continue; // re-checks stop, pause, seek
        }
        if audio_first {
            if let (Some(pkt), Some((a, out, rs))) = (au.take(), sound.as_mut()) {
                rs.resample_48k_stereo_into(&pcm_in, pkt.ch, pkt.rate, &mut pcm_out);
                out.push(&pcm_out);
                au = a.next(&mut pcm_in);
            }
        } else if let Some((vts, pic)) = v.take() {
            show(&pic, vts, sh, ctx)?;
            v = video.next(stop)?;
        }
    }
    if sound.is_some() && !stop.load(Relaxed) {
        std::thread::sleep(LEAD); // let the last bit of sound play out
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::{Encoder, EncoderConfig};
    use crate::gst::Frame;
    use crate::media::venc::Override;
    use gstreamer_video as gst_video;
    use std::sync::mpsc;

    const W: u32 = 128;
    const H: u32 = 96;
    const FPS: u32 = 15;

    /// Unique scratch directory (tests run in parallel).
    struct Tmp(std::path::PathBuf);
    impl Tmp {
        fn new() -> Self {
            let d = std::env::temp_dir().join(format!(
                "instscreen-clip-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        fn file(&self, name: &str) -> std::path::PathBuf {
            self.0.join(name)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Saturated-red NV12 frame (BT.601 limited: Y=81, U=90, V=240).
    fn red_frame(i: u32) -> Frame {
        let info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Nv12, W, H)
            .fps(gst::Fraction::new(FPS as i32, 1))
            .build()
            .expect("info");
        let mut data = vec![81u8; (W * H) as usize];
        // A moving bar keeps P frames non-trivial.
        let x0 = (i * 5) % (W - 8);
        for y in 0..H {
            for x in x0..x0 + 8 {
                data[(y * W + x) as usize] = 200;
            }
        }
        data.extend([90u8, 240].repeat((W * H / 4) as usize));
        Frame::system(gst::Buffer::from_mut_slice(data), info).expect("frame")
    }

    /// Encodes `n` frames with the software encoder and muxes them into an MP4 (no libav).
    fn make_mp4(path: &Path, n: u32) {
        gst_init().expect("gst");
        let (tx, rx) = mpsc::channel();
        let enc = Encoder::start_with(
            Override::Software,
            EncoderConfig {
                width: W,
                height: H,
                fps: FPS,
                bitrate: 1_000_000,
            },
            move |f| {
                let _ = tx.send(f);
            },
        )
        .expect("encoder");
        let pipeline = gst::parse::launch(&format!(
            "appsrc name=src format=time is-live=false ! h264parse ! mp4mux ! filesink location={}",
            path.display()
        ))
        .expect("mux pipeline")
        .downcast::<gst::Pipeline>()
        .expect("pipeline");
        let src = pipeline
            .by_name("src")
            .expect("appsrc")
            .downcast::<gst_app::AppSrc>()
            .expect("AppSrc");
        src.set_caps(Some(
            &gst::Caps::builder("video/x-h264")
                .field("stream-format", "byte-stream")
                .field("alignment", "au")
                .field("framerate", gst::Fraction::new(FPS as i32, 1))
                .build(),
        ));
        pipeline.set_state(gst::State::Playing).expect("playing");
        let step = 10_000_000i64 / i64::from(FPS);
        for i in 0..n {
            if i % FPS == 0 {
                enc.force_keyframe(); // one keyframe per second, like a real clip
            }
            enc.push(red_frame(i), 1_000_000 + i64::from(i) * step);
            let f = rx.recv_timeout(Duration::from_secs(10)).expect("encoded");
            let mut buf = gst::Buffer::from_slice(f.data.to_vec());
            {
                let b = buf.get_mut().expect("buffer");
                let t =
                    gst::ClockTime::from_nseconds(u64::from(i) * 1_000_000_000 / u64::from(FPS));
                b.set_pts(t);
                b.set_dts(t);
                b.set_duration(gst::ClockTime::from_nseconds(
                    1_000_000_000 / u64::from(FPS),
                ));
            }
            src.push_buffer(buf).expect("push");
        }
        src.end_of_stream().expect("eos");
        let bus = pipeline.bus().expect("bus");
        let msg = bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(10),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        assert!(
            matches!(
                msg.as_ref().map(|m| m.view()),
                Some(gst::MessageView::Eos(_))
            ),
            "mux failed: {msg:?}"
        );
        let _ = pipeline.set_state(gst::State::Null);
    }

    fn have_mux() -> bool {
        gst_init().is_ok()
            && ["appsrc", "h264parse", "mp4mux", "filesink", "qtdemux"]
                .iter()
                .all(|f| gst::ElementFactory::find(f).is_some())
    }

    fn wait_done(c: &Clip, secs: u64) {
        let end = Instant::now() + Duration::from_secs(secs);
        while !c.finished() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn missing_file_reports_error_and_finishes() {
        let t = Tmp::new();
        let c = Clip::play(t.file("nope.mp4"), eframe::egui::Context::default(), 1.0);
        wait_done(&c, 5);
        assert!(c.finished());
        assert_eq!(c.error().as_deref(), Some(UNREADABLE));
        assert!(c.take().is_none());
    }

    #[test]
    fn junk_file_reports_error_and_finishes() {
        if !have_mux() {
            eprintln!("skipped: GStreamer MP4 plugins missing");
            return;
        }
        let t = Tmp::new();
        let p = t.file("junk.mp4");
        std::fs::write(
            &p,
            b"this is definitely not an mp4 file, just text ".repeat(64),
        )
        .unwrap();
        let c = Clip::play(p, eframe::egui::Context::default(), 1.0);
        wait_done(&c, 15);
        assert!(c.finished(), "junk must end the clip");
        assert!(c.error().is_some());
        // An empty file too.
        let e = t.file("empty.mp4");
        std::fs::write(&e, []).unwrap();
        let c = Clip::play(e, eframe::egui::Context::default(), 1.0);
        wait_done(&c, 15);
        assert!(c.finished() && c.error().is_some());
    }

    #[test]
    fn plays_a_generated_mp4_silently() {
        if !have_mux() {
            eprintln!("skipped: GStreamer MP4 plugins missing");
            return;
        }
        let t = Tmp::new();
        let p = t.file("red.mp4");
        make_mp4(&p, 30);
        let c = Clip::play(p, eframe::egui::Context::default(), 1.0);
        let mut frames = 0;
        let mut first = None;
        let end = Instant::now() + Duration::from_secs(20);
        while !c.finished() && Instant::now() < end {
            if let Some((w, h, px)) = c.take() {
                assert_eq!((w, h), (W as usize, H as usize));
                assert_eq!(px.len(), w * h * 4);
                first.get_or_insert(px);
                frames += 1;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(c.finished(), "clip must end");
        assert_eq!(c.error(), None);
        assert!(frames >= 10, "only {frames} frames shown");
        // Saturated red picture (x = 100 is outside the moving bar of frame 0).
        let px = first.expect("a frame")[100 * 4..].to_vec();
        assert!(
            px[0] > 230 && px[1] < 30 && px[2] < 30 && px[3] == 255,
            "{:?}",
            &px[..4]
        );
        let (pos, dur) = c.times();
        assert!(dur > 1.0 && dur < 3.0, "duration {dur}");
        assert!(pos > 1.0, "position {pos}");
    }

    #[test]
    fn pause_holds_and_seek_jumps() {
        if !have_mux() {
            eprintln!("skipped: GStreamer MP4 plugins missing");
            return;
        }
        let t = Tmp::new();
        let p = t.file("seek.mp4");
        make_mp4(&p, 90); // 6 s
        let c = Clip::play(p, eframe::egui::Context::default(), 1.0);
        let end = Instant::now() + Duration::from_secs(10);
        while c.times().1 == 0.0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        let (_, dur) = c.times();
        assert!(dur > 4.0, "duration {dur}");
        c.set_paused(true);
        std::thread::sleep(Duration::from_millis(200));
        let held = c.times().0;
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(c.times().0, held, "pause must hold the position");
        c.seek(dur - 1.0);
        std::thread::sleep(Duration::from_millis(500));
        // Scrubbing while paused already shows the landed picture.
        assert!(c.take().is_some());
        assert!(c.times().0 >= dur - 2.5, "seek: {:?}", c.times());
        c.set_paused(false);
        wait_done(&c, 10);
        assert!(c.finished());
        assert_eq!(c.error(), None);
    }

    #[test]
    fn dropping_a_clip_stops_its_thread_quickly() {
        if !have_mux() {
            return;
        }
        let t = Tmp::new();
        let p = t.file("drop.mp4");
        make_mp4(&p, 150);
        let c = Clip::play(p, eframe::egui::Context::default(), 1.0);
        std::thread::sleep(Duration::from_millis(400));
        let sh = c.sh.clone();
        drop(c);
        let end = Instant::now() + Duration::from_secs(3);
        while !sh.done.load(Relaxed) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(sh.done.load(Relaxed), "thread must exit after drop");
    }

    #[test]
    fn audio_source_ignores_files_without_aac() {
        let t = Tmp::new();
        let p = t.file("none.mp4");
        std::fs::write(&p, b"not media").unwrap();
        assert!(AudioSrc::open(&p).is_none());
        assert!(AudioSrc::open(&t.file("missing.mp4")).is_none());
        if have_mux() {
            let v = t.file("video-only.mp4");
            make_mp4(&v, 10);
            assert!(
                AudioSrc::open(&v).is_none(),
                "no audio track = silent video"
            );
        }
    }

    #[test]
    fn time_conversions_round_trip() {
        for ts in [0i64, 1, 9_999_999, 10_000_000, 123_456_789_012] {
            let back = time_to_100ns(ts_100ns_to_time(ts));
            assert!((back - ts).abs() <= 1, "{ts} -> {back}");
        }
        assert_eq!(ts_100ns_to_time(-5).seconds, 0);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]
        #[test]
        fn random_bytes_never_panic_audio_open(bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..512)) {
            let t = Tmp::new();
            let p = t.file("r.mp4");
            // ftyp-like prefix so the MP4 reader actually parses the garbage.
            let mut data = b"\0\0\0\x18ftypisom\0\0\0\0isomiso2".to_vec();
            data.extend(&bytes);
            std::fs::write(&p, data).unwrap();
            let _ = AudioSrc::open(&p);
        }
    }
}
