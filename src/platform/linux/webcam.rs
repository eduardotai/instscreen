//! Linux webcam capture: V4L2 devices through GStreamer (`v4l2src`), delivering the same NV12
//! frames as the screen capture. Enumeration uses `gst::DeviceMonitor` (the V4L2 and PipeWire
//! providers both report cameras, deduplicated by device path); the mode picker is the shared
//! `crate::media::webcam::pick_best_mode`.
//!
//! There is deliberately no `/sys/class/video4linux` fallback: its `index == 0` nodes include
//! hardware codec (M2M) devices that are not cameras, which would show up as phantom webcams.

pub(crate) use crate::media::webcam::*;

use crate::capture::{CaptureTarget, OnFrame, Source, limiter_accept};
use crate::gpu::Gpu;
use crate::gst::{Frame, gst_init};
use anyhow::{Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BUSY_MSG: &str = "A webcam está em uso por outro aplicativo.";
/// How long enumeration may take: the PipeWire device provider can be slow to answer.
const LIST_TIMEOUT: Duration = Duration::from_secs(3);
/// A VA error this early means the VA path does not work for this camera: retry in system memory.
const VA_GRACE: Duration = Duration::from_secs(5);
const START_TIMEOUT: gst::ClockTime = gst::ClockTime::from_seconds(4);

// ---------------------------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------------------------

/// One device as reported by the monitor, before filtering.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Candidate {
    pub name: String,
    pub path: Option<String>,
    /// Caps include raw video or `image/jpeg`.
    pub usable: bool,
}

/// A V4L2 path is safe to put in a launch string: absolute under `/dev`, plain characters.
pub(crate) fn valid_path(path: &str) -> bool {
    path.len() > 5
        && path.len() <= 64
        && path.starts_with("/dev/")
        && !path.contains("..")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'))
}

/// "Elgato Facecam (V4L2)" -> "Elgato Facecam".
pub(crate) fn clean_name(name: &str) -> String {
    let n = name.trim();
    n.strip_suffix("(V4L2)").unwrap_or(n).trim().to_string()
}

/// Keeps usable devices with a valid V4L2 path, one per path (first wins), as `(name, path)`.
pub(crate) fn pick_devices(cands: &[Candidate]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for c in cands {
        let Some(path) = c.path.as_deref().filter(|p| valid_path(p)) else {
            continue;
        };
        if !c.usable || out.iter().any(|(_, p)| p == path) {
            continue;
        }
        let name = clean_name(&c.name);
        out.push((
            if name.is_empty() {
                path.to_string()
            } else {
                name
            },
            path.to_string(),
        ));
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Codec {
    Raw,
    Jpeg,
}

/// One capture mode a camera offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mode {
    pub codec: Codec,
    /// GStreamer raw format name (`UYVY`...); empty for JPEG.
    pub format: String,
    pub w: u32,
    pub h: u32,
    pub fps: u32,
}

/// Lower is better. `None`: not a raw format we convert.
fn raw_rank(format: &str) -> Option<u8> {
    const ORDER: [&str; 11] = [
        "NV12", "YUY2", "UYVY", "I420", "YV12", "NV21", "YVYU", "BGRx", "BGR", "RGB", "RGBx",
    ];
    ORDER.iter().position(|f| *f == format).map(|i| i as u8)
}

/// Best picture size: the shared (area, fps) picker over all modes.
pub(crate) fn best_size(modes: &[Mode]) -> Option<(u32, u32)> {
    let keys: Vec<(u64, u32)> = modes
        .iter()
        .map(|m| (u64::from(m.w) * u64::from(m.h), m.fps))
        .collect();
    pick_best_mode(&keys).map(|i| (modes[i].w, modes[i].h))
}

/// The mode to capture with: best size, then a frame rate that reaches `target_fps` (the lowest
/// such rate, else the highest available), preferring raw over JPEG and cheaper raw formats.
pub(crate) fn choose_mode(modes: &[Mode], target_fps: u32) -> Option<Mode> {
    let (w, h) = best_size(modes)?;
    modes
        .iter()
        .filter(|m| m.w == w && m.h == h)
        .max_by_key(|m| {
            (
                // Effective frame rate capped at `target_fps` comes BEFORE codec so a 5 fps raw
                // USB 2.0 mode never beats a 30 fps MJPEG mode on a 60 fps preset.
                m.fps.min(target_fps),
                m.codec == Codec::Raw,
                std::cmp::Reverse(raw_rank(&m.format).unwrap_or(u8::MAX)),
                // Among modes that reach `target_fps`, pick the lowest rate >= target.
                std::cmp::Reverse(m.fps),
            )
        })
        .cloned()
}

/// Launch string for one mode. Pure so it is testable; `va` ends in `memory:VAMemory`.
pub(crate) fn cam_launch(
    path: &str,
    mode: &Mode,
    target: &CaptureTarget,
    va: bool,
) -> Result<String> {
    if !valid_path(path) {
        bail!("caminho de webcam inválido");
    }
    let (w, h) = (target.out_w, target.out_h);
    let input = match mode.codec {
        Codec::Raw => {
            if raw_rank(&mode.format).is_none() {
                bail!("formato de webcam não suportado ({})", mode.format);
            }
            format!(
                "video/x-raw,format={},width={},height={},framerate={}/1",
                mode.format, mode.w, mode.h, mode.fps
            )
        }
        Codec::Jpeg => format!(
            "image/jpeg,width={},height={},framerate={}/1 ! jpegdec",
            mode.w, mode.h, mode.fps
        ),
    };
    let upload = if va {
        format!(" ! vapostproc ! video/x-raw(memory:VAMemory),format=NV12,width={w},height={h}")
    } else {
        String::new()
    };
    Ok(format!(
        "v4l2src device={path} ! {input} ! videoconvertscale add-borders=true ! \
         video/x-raw,format=NV12,width={w},height={h}{upload} ! \
         appsink name=sink sync=false max-buffers=2 drop=true"
    ))
}

/// User-facing message for an open/stream failure reported by `v4l2src`.
pub(crate) fn open_error(detail: &str) -> String {
    let d = detail.to_ascii_lowercase();
    if d.contains("busy") {
        BUSY_MSG.into()
    } else if d.contains("permission denied") {
        "Sem permissão para acessar a webcam.".into()
    } else if d.contains("no such file") || d.contains("no such device") {
        "A webcam foi desconectada.".into()
    } else {
        format!("Falha ao abrir a webcam: {detail}")
    }
}

// ---------------------------------------------------------------------------------------------
// Caps -> modes
// ---------------------------------------------------------------------------------------------

/// Largest sizes we consider when a driver reports stepwise ranges.
const RANGE_CAP: (i32, i32) = (1920, 1080);

fn ints(v: &gst::glib::SendValue, cap: i32) -> Vec<u32> {
    let mut out = Vec::new();
    if let Ok(i) = v.get::<i32>() {
        out.push(i);
    } else if let Ok(r) = v.get::<gst::IntRange<i32>>() {
        out.push(r.max().min(cap));
    } else if let Ok(l) = v.get::<gst::List>() {
        for item in l.iter() {
            if let Ok(i) = item.get::<i32>() {
                out.push(i);
            }
        }
    }
    out.into_iter()
        .filter_map(|i| u32::try_from(i).ok())
        .filter(|i| *i > 0)
        .collect()
}

fn fraction_fps(f: gst::Fraction) -> Option<u32> {
    let (n, d) = (i64::from(f.numer()), i64::from(f.denom()));
    (n > 0 && d > 0).then(|| ((n + d / 2) / d).clamp(1, 240) as u32)
}

fn rates(v: &gst::glib::SendValue) -> Vec<u32> {
    let mut out = Vec::new();
    if let Ok(f) = v.get::<gst::Fraction>() {
        out.extend(fraction_fps(f));
    } else if let Ok(r) = v.get::<gst::FractionRange>() {
        out.extend(fraction_fps(r.max()));
    } else if let Ok(l) = v.get::<gst::List>() {
        for item in l.iter() {
            if let Ok(f) = item.get::<gst::Fraction>() {
                out.extend(fraction_fps(f));
            }
        }
    }
    out
}

fn formats(s: &gst::StructureRef) -> Vec<String> {
    let Ok(v) = s.value("format") else {
        return Vec::new();
    };
    if let Ok(f) = v.get::<&str>() {
        return vec![f.to_string()];
    }
    v.get::<gst::List>()
        .map(|l| {
            l.iter()
                .filter_map(|i| i.get::<&str>().ok().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Every system-memory raw / JPEG mode in `caps`.
pub(crate) fn modes_from_caps(caps: &gst::CapsRef) -> Vec<Mode> {
    let mut out = Vec::new();
    for (s, features) in caps.iter_with_features() {
        // DMA-BUF / GL variants are the same pictures; we want the CPU-mappable ones.
        if features.contains("memory:DMABuf") || features.contains("memory:GLMemory") {
            continue;
        }
        let codec = match s.name().as_str() {
            "video/x-raw" => Codec::Raw,
            "image/jpeg" => Codec::Jpeg,
            _ => continue,
        };
        let fmts = if codec == Codec::Raw {
            formats(s)
                .into_iter()
                .filter(|f| raw_rank(f).is_some())
                .collect()
        } else {
            vec![String::new()]
        };
        let (Ok(w), Ok(h), Ok(fr)) = (s.value("width"), s.value("height"), s.value("framerate"))
        else {
            continue;
        };
        for w in ints(w, RANGE_CAP.0) {
            for h in ints(h, RANGE_CAP.1) {
                for fps in rates(fr) {
                    for format in &fmts {
                        let m = Mode {
                            codec,
                            format: format.clone(),
                            w,
                            h,
                            fps,
                        };
                        if !out.contains(&m) && out.len() < 512 {
                            out.push(m);
                        }
                    }
                }
            }
        }
    }
    out
}

/// Opens the device to READY and reads the modes it offers. Never leaves it open.
pub(crate) fn probe_modes(path: &str) -> Result<Vec<Mode>> {
    if !valid_path(path) {
        bail!("caminho de webcam inválido");
    }
    gst_init()?;
    let src = gst::ElementFactory::make("v4l2src")
        .property("device", path)
        .build()
        .map_err(|_| anyhow!("GStreamer sem v4l2src (instale gst-plugins-good)"))?;
    let result = (|| {
        src.set_state(gst::State::Ready)
            .map_err(|_| anyhow!("A webcam não pôde ser aberta (ocupada ou desconectada)."))?;
        let pad = src
            .static_pad("src")
            .ok_or_else(|| anyhow!("webcam sem saída de vídeo"))?;
        let caps = pad.query_caps(None);
        Ok(modes_from_caps(&caps))
    })();
    let _ = src.set_state(gst::State::Null);
    result
}

// ---------------------------------------------------------------------------------------------
// Enumeration
// ---------------------------------------------------------------------------------------------

fn candidates() -> Vec<Candidate> {
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(Some("Video/Source"), None);
    if monitor.start().is_err() {
        return Vec::new();
    }
    let out = monitor
        .devices()
        .iter()
        .map(|d| {
            let props = d.properties();
            let path = props.as_ref().and_then(|p| {
                ["api.v4l2.path", "device.path"]
                    .iter()
                    .find_map(|&k| p.get::<&str>(k).ok().map(str::to_string))
            });
            let usable = d.caps().is_some_and(|c| {
                c.iter()
                    .any(|s| matches!(s.name().as_str(), "video/x-raw" | "image/jpeg"))
            });
            Candidate {
                name: d.display_name().to_string(),
                path,
                usable,
            }
        })
        .collect();
    monitor.stop();
    out
}

/// Cameras currently plugged in. Never errors: no GStreamer / no camera / slow provider = empty.
pub fn list() -> Vec<Source> {
    if gst_init().is_err() {
        return Vec::new();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("instscreen-webcam-list".into())
        .spawn(move || {
            let _ = tx.send(candidates());
        });
    if spawned.is_err() {
        return Vec::new();
    }
    // A provider that never answers is abandoned (its thread ends when the monitor does).
    let cands = rx.recv_timeout(LIST_TIMEOUT).unwrap_or_default();
    pick_devices(&cands)
        .into_iter()
        .map(|(name, link)| Source::Webcam { name, link })
        .collect()
}

/// Native size of the best mode (largest up to 1080p, then highest fps), as on Windows.
pub fn size(link: &str) -> Result<(u32, u32)> {
    let modes = probe_modes(link)?;
    best_size(&modes).ok_or_else(|| anyhow!("Não foi possível ler os modos da webcam."))
}

// ---------------------------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------------------------

struct Live {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    va: bool,
}

impl Live {
    /// Stops the pipeline with a bounded wait (a wedged driver must not hang the caller).
    fn shutdown(self) {
        self.sink
            .set_callbacks(gst_app::AppSinkCallbacks::builder().build());
        let _ = self.pipeline.set_state(gst::State::Null);
        let _ = self.pipeline.state(gst::ClockTime::from_seconds(2));
    }
}

struct Shared {
    path: String,
    mode: Mode,
    target: CaptureTarget,
    on_frame: Arc<Mutex<OnFrame>>,
    due: Arc<AtomicI64>,
    interval: Arc<AtomicI64>,
    stop: Arc<AtomicBool>,
    live: Mutex<Option<Live>>,
}

impl Shared {
    fn build(&self, va: bool) -> Result<Live> {
        let desc = cam_launch(&self.path, &self.mode, &self.target, va)?;
        let pipeline = gst::parse::launch(&desc)
            .map_err(|e| anyhow!("pipeline da webcam: {e}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("descrição não é um pipeline"))?;
        let sink = pipeline
            .by_name("sink")
            .ok_or_else(|| anyhow!("sink ausente"))?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("sink não é AppSink"))?;
        let (on_frame, due, interval, stop) = (
            self.on_frame.clone(),
            self.due.clone(),
            self.interval.clone(),
            self.stop.clone(),
        );
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if stop.load(Relaxed) {
                        return Ok(gst::FlowSuccess::Ok);
                    }
                    // Arrival time on our own clock; the GStreamer PTS is ignored on purpose.
                    let t = crate::platform::clock::now_100ns();
                    if !limiter_accept(&due, t, interval.load(Relaxed)) {
                        return Ok(gst::FlowSuccess::Ok);
                    }
                    if let Ok(frame) = Frame::from_sample(&sample)
                        && let Ok(mut cb) = on_frame.lock()
                    {
                        (*cb)(&frame, t);
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        Ok(Live { pipeline, sink, va })
    }

    /// Builds and starts a pipeline, waiting (bounded) for the device to open; on failure it is
    /// shut down again and the error carries a user-facing message.
    fn bring_up(&self, va: bool) -> Result<Live> {
        let live = self.build(va)?;
        let started = live.pipeline.set_state(gst::State::Playing).map(|_| ());
        let settled = match started {
            Ok(()) => live.pipeline.state(START_TIMEOUT).0.map(|_| ()),
            Err(e) => Err(e),
        };
        if settled.is_err() {
            let detail = live
                .pipeline
                .bus()
                .and_then(|b| b.pop_filtered(&[gst::MessageType::Error]))
                .map(|m| match m.view() {
                    gst::MessageView::Error(e) => {
                        format!("{} {}", e.error(), e.debug().unwrap_or_default())
                    }
                    _ => String::new(),
                })
                .unwrap_or_default();
            live.shutdown();
            bail!("{}", open_error(&detail));
        }
        Ok(live)
    }

    fn swap_to_system(&self) -> Result<()> {
        let fresh = self.bring_up(false)?;
        let old = self.live.lock().ok().and_then(|mut l| l.replace(fresh));
        if let Some(old) = old {
            old.shutdown();
        }
        Ok(())
    }

    fn bus(&self) -> Option<gst::Bus> {
        self.live
            .lock()
            .ok()
            .and_then(|l| l.as_ref().and_then(|x| x.pipeline.bus()))
    }

    fn is_va(&self) -> bool {
        self.live
            .lock()
            .ok()
            .and_then(|l| l.as_ref().map(|x| x.va))
            .unwrap_or(false)
    }
}

/// Watches the bus: VA -> system downgrade, and `closed` on EOS / fatal errors (unplug).
fn bus_loop(shared: &Shared, closed: &AtomicBool, soft: &AtomicBool) {
    let started = Instant::now();
    while !shared.stop.load(Relaxed) {
        let Some(bus) = shared.bus() else { break };
        let msg = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(100),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        );
        if shared.stop.load(Relaxed) {
            break;
        }
        let va = shared.is_va();
        let mut downgrade = va && soft.load(Relaxed);
        let mut fatal = false;
        if let Some(m) = msg {
            match m.view() {
                gst::MessageView::Error(e) => {
                    eprintln!("[webcam] erro no pipeline: {} ({:?})", e.error(), e.debug());
                    if va && started.elapsed() < VA_GRACE {
                        downgrade = true;
                    } else {
                        fatal = true;
                    }
                }
                gst::MessageView::Eos(_) => fatal = true,
                _ => {}
            }
        }
        if downgrade && va {
            eprintln!("[webcam] caminho VA indisponível; usando memória de sistema");
            match shared.swap_to_system() {
                Ok(()) => continue,
                Err(e) => {
                    eprintln!("[webcam] {e:#}");
                    fatal = true;
                }
            }
        }
        if fatal {
            closed.store(true, Relaxed);
            break;
        }
    }
}

/// A running camera. Dropping it stops the stream and joins its thread.
pub struct Cam {
    shared: Arc<Shared>,
    bus: Option<std::thread::JoinHandle<()>>,
}

impl Cam {
    /// Streams `link` (a `/dev/videoN` path) as NV12 frames of `target` size. `closed` is raised
    /// on EOS / unrecoverable errors (camera unplugged). `soft`: the encoder fell back to
    /// OpenH264, so VA frames are useless.
    pub fn start(
        _gpu: &Gpu,
        link: &str,
        fps: u32,
        target: CaptureTarget,
        soft: Arc<AtomicBool>,
        on_frame: OnFrame,
        closed: Arc<AtomicBool>,
    ) -> Result<Self> {
        gst_init()?;
        let modes = probe_modes(link)?;
        let mode = choose_mode(&modes, fps)
            .ok_or_else(|| anyhow!("Não foi possível ler os modos da webcam."))?;
        eprintln!(
            "[webcam] {link}: {:?} {} {}x{}@{}",
            mode.codec, mode.format, mode.w, mode.h, mode.fps
        );
        let shared = Arc::new(Shared {
            path: link.to_string(),
            mode,
            target,
            on_frame: Arc::new(Mutex::new(on_frame)),
            due: Arc::new(AtomicI64::new(0)),
            interval: Arc::new(AtomicI64::new(crate::capture::interval_100ns(fps))),
            stop: Arc::new(AtomicBool::new(false)),
            live: Mutex::new(None),
        });
        let first = if target.va_memory {
            match shared.bring_up(true) {
                Ok(l) => l,
                Err(e) if e.to_string() == BUSY_MSG => return Err(e),
                Err(e) => {
                    eprintln!("[webcam] caminho VA falhou ({e:#}); usando memória de sistema");
                    shared.bring_up(false)?
                }
            }
        } else {
            shared.bring_up(false)?
        };
        if let Ok(mut l) = shared.live.lock() {
            *l = Some(first);
        }
        let (sh, cl) = (shared.clone(), closed);
        let bus = std::thread::Builder::new()
            .name("instscreen-webcam-bus".into())
            .spawn(move || bus_loop(&sh, &cl, &soft));
        match bus {
            Ok(b) => Ok(Self {
                shared,
                bus: Some(b),
            }),
            Err(e) => {
                shared.stop.store(true, Relaxed);
                if let Some(l) = shared.live.lock().ok().and_then(|mut l| l.take()) {
                    l.shutdown();
                }
                bail!("falha ao iniciar a thread da webcam: {e}");
            }
        }
    }

    pub fn set_fps(&self, fps: u32) {
        self.shared
            .interval
            .store(crate::capture::interval_100ns(fps), Relaxed);
    }
}

impl Drop for Cam {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        if let Some(b) = self.bus.take() {
            let _ = b.join();
        }
        let live = self.shared.live.lock().ok().and_then(|mut l| l.take());
        if let Some(live) = live {
            live.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn cand(name: &str, path: Option<&str>, usable: bool) -> Candidate {
        Candidate {
            name: name.into(),
            path: path.map(Into::into),
            usable,
        }
    }

    fn mode(codec: Codec, format: &str, w: u32, h: u32, fps: u32) -> Mode {
        Mode {
            codec,
            format: format.into(),
            w,
            h,
            fps,
        }
    }

    fn target() -> CaptureTarget {
        CaptureTarget {
            out_w: 1280,
            out_h: 720,
            va_memory: false,
        }
    }

    #[test]
    fn dedups_by_path_and_cleans_names() {
        let c = [
            cand("Elgato Facecam (V4L2)", Some("/dev/video0"), true),
            cand("Elgato Facecam", Some("/dev/video0"), true),
            cand("Mic only", None, true),
            cand("Metadata (V4L2)", Some("/dev/video1"), false),
            cand("Evil", Some("/dev/video2 ! fakesink"), true),
            cand(" (V4L2)", Some("/dev/video3"), true),
        ];
        assert_eq!(
            pick_devices(&c),
            vec![
                ("Elgato Facecam".to_string(), "/dev/video0".to_string()),
                ("/dev/video3".to_string(), "/dev/video3".to_string()),
            ]
        );
        assert!(pick_devices(&[]).is_empty());
    }

    #[test]
    fn path_validation() {
        assert!(valid_path("/dev/video0"));
        assert!(valid_path("/dev/v4l/by-id/usb-Elgato_Facecam-video-index0"));
        for bad in [
            "",
            "video0",
            "/dev/",
            "/dev/video0 ! x",
            "/dev/../etc/passwd",
            "/tmp/x",
            "/dev/a\"b",
            "/dev/a;b",
        ] {
            assert!(!valid_path(bad), "{bad}");
        }
    }

    #[test]
    fn mode_choice_prefers_raw_and_target_fps() {
        let facecam = [
            mode(Codec::Raw, "UYVY", 1920, 1080, 60),
            mode(Codec::Raw, "UYVY", 1920, 1080, 30),
            mode(Codec::Raw, "UYVY", 1280, 720, 60),
            mode(Codec::Jpeg, "", 1920, 1080, 60),
            mode(Codec::Jpeg, "", 1920, 1080, 30),
        ];
        assert_eq!(best_size(&facecam), Some((1920, 1080)));
        assert_eq!(choose_mode(&facecam, 30), Some(facecam[1].clone()));
        assert_eq!(choose_mode(&facecam, 60), Some(facecam[0].clone()));
        assert_eq!(choose_mode(&facecam, 144), Some(facecam[0].clone()));
        // Raw only reaches 5 fps at full size: JPEG that reaches the target wins.
        let slow = [
            mode(Codec::Raw, "YUY2", 1920, 1080, 5),
            mode(Codec::Jpeg, "", 1920, 1080, 30),
        ];
        assert_eq!(choose_mode(&slow, 30), Some(slow[1].clone()));
        // 4K only: the smallest mode over 1080p (shared picker rule).
        let uhd = [
            mode(Codec::Raw, "NV12", 3840, 2160, 30),
            mode(Codec::Raw, "NV12", 7680, 4320, 30),
        ];
        assert_eq!(best_size(&uhd), Some((3840, 2160)));
        assert_eq!(choose_mode(&[], 30), None);
    }

    #[test]
    fn launch_strings_parse() {
        gst_init().expect("gst");
        let raw = mode(Codec::Raw, "UYVY", 1920, 1080, 60);
        let jpeg = mode(Codec::Jpeg, "", 1280, 720, 30);
        for (m, va) in [(&raw, false), (&jpeg, false), (&raw, true), (&jpeg, true)] {
            let d = cam_launch("/dev/video0", m, &target(), va).unwrap();
            assert!(d.starts_with("v4l2src device=/dev/video0 ! "), "{d}");
            assert_eq!(d.contains("vapostproc"), va, "{d}");
            assert_eq!(d.contains("jpegdec"), m.codec == Codec::Jpeg, "{d}");
            // Building (not running) needs only the plugins; v4l2src opens the device lazily.
            if gst::ElementFactory::find("v4l2src").is_some()
                && (!va || gst::ElementFactory::find("vapostproc").is_some())
            {
                gst::parse::launch(&d).unwrap_or_else(|e| panic!("{d}: {e}"));
            }
        }
        assert!(cam_launch("/dev/video0 ! fakesink", &raw, &target(), false).is_err());
        let weird = mode(Codec::Raw, "GRAY8 ! x", 1, 1, 1);
        assert!(cam_launch("/dev/video0", &weird, &target(), false).is_err());
    }

    #[test]
    fn caps_to_modes() {
        gst_init().expect("gst");
        let caps = test_caps();
        let modes = modes_from_caps(&caps);
        assert!(modes.contains(&mode(Codec::Raw, "UYVY", 1920, 1080, 60)));
        assert!(modes.contains(&mode(Codec::Raw, "UYVY", 1920, 1080, 30)));
        assert!(modes.contains(&mode(Codec::Jpeg, "", 1280, 720, 30)));
        // DMA-BUF twins and unknown formats are skipped.
        assert!(modes.iter().all(|m| m.format != "GRAY8"));
        assert_eq!(modes.iter().filter(|m| m.w == 640).count(), 1);
    }

    #[test]
    fn error_messages() {
        assert_eq!(open_error("Device or resource busy"), BUSY_MSG);
        assert!(open_error("Permission denied").contains("permissão"));
        assert!(open_error("No such device").contains("desconectada"));
        assert!(open_error("boom").contains("boom"));
    }

    #[test]
    fn missing_device_errors_cleanly() {
        assert!(probe_modes("/dev/instscreen-no-such-video").is_err());
        assert!(size("not a path").is_err());
    }

    fn test_caps() -> gst::Caps {
        std::str::FromStr::from_str(
            "video/x-raw, format=(string)UYVY, width=(int)1920, height=(int)1080, \
             framerate=(fraction){ 60/1, 30/1 }; \
             video/x-raw(memory:DMABuf), format=(string)DMA_DRM, width=(int)1920, \
             height=(int)1080, framerate=(fraction)60/1; \
             video/x-raw, format=(string)GRAY8, width=(int)320, height=(int)240, \
             framerate=(fraction)30/1; \
             video/x-raw, format=(string)YUY2, width=(int)640, height=(int)[ 16, 4096 ], \
             framerate=(fraction)[ 1/1, 30/1 ]; \
             image/jpeg, width=(int)1280, height=(int)720, framerate=(fraction){ 30/1 }",
        )
        .expect("caps")
    }

    /// Live test: needs a real camera (`/dev/video*`) and runs outside the sandbox.
    #[test]
    #[ignore = "needs a webcam"]
    fn webcam_live_smoke() {
        use crate::media::venc::Override;
        use crate::pipeline::{Preset, VideoPipeline};
        let cams = list();
        eprintln!("webcams: {cams:?}");
        let Some(src) = cams.into_iter().next() else {
            eprintln!("no webcam found; nothing to test");
            return;
        };
        let Source::Webcam { link, .. } = &src else {
            panic!("not a webcam source");
        };
        let modes = probe_modes(link).expect("modes");
        eprintln!(
            "device {link}; {} modes; chosen {:?}",
            modes.len(),
            choose_mode(&modes, 30)
        );
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        let preset = Preset {
            // Small output: the debug-build software encoder must keep up with 30 fps.
            height: 360,
            fps: 30,
            kbps: 1000,
        };
        let pipe = VideoPipeline::start_inner(
            Arc::new(Gpu::new().expect("gpu")),
            &src,
            preset,
            false,
            Some(Override::Software),
            move |f| {
                let _ = tx.send(f.keyframe);
            },
        )
        .expect("pipeline");
        eprintln!("output {}x{}", pipe.out_w, pipe.out_h);
        // Camera start-up takes a moment: count from the first encoded frame.
        let first_key = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("first frame");
        std::thread::sleep(Duration::from_secs(2));
        assert!(!pipe.source_closed());
        let captured = pipe
            .stats
            .captured
            .load(std::sync::atomic::Ordering::Relaxed);
        drop(pipe);
        let frames: Vec<bool> = rx.try_iter().collect();
        eprintln!(
            "captured {captured}, {} encoded frames after the first",
            frames.len()
        );
        assert!(frames.len() >= 30, "only {} frames", frames.len());
        assert!(captured >= 30, "captured only {captured}");
        assert!(first_key, "first frame must be a keyframe");
    }

    #[test]
    fn choose_mode_prefers_30fps_mjpeg_over_5fps_raw_on_60fps_preset() {
        let modes = vec![
            mode(Codec::Raw, "YUY2", 1920, 1080, 5),
            mode(Codec::Jpeg, "", 1920, 1080, 30),
        ];
        // On the default 60 fps preset, 30 fps MJPEG must beat 5 fps raw YUY2.
        let picked = choose_mode(&modes, 60).expect("mode");
        assert_eq!(picked.codec, Codec::Jpeg);
        assert_eq!(picked.fps, 30);

        // When raw also reaches the target fps, raw still beats MJPEG.
        let modes_fast_raw = vec![
            mode(Codec::Raw, "YUY2", 1920, 1080, 30),
            mode(Codec::Jpeg, "", 1920, 1080, 30),
        ];
        let picked = choose_mode(&modes_fast_raw, 30).expect("mode");
        assert_eq!(picked.codec, Codec::Raw);
        assert_eq!(picked.fps, 30);
    }

    proptest! {
        #[test]
        fn pick_devices_never_panics_and_dedups(
            raw in proptest::collection::vec(("[ -~]{0,20}", proptest::option::of("[ -~]{0,30}"), any::<bool>()), 0..12)
        ) {
            let cands: Vec<Candidate> = raw.into_iter().map(|(name, path, usable)| Candidate { name, path, usable }).collect();
            let out = pick_devices(&cands);
            let mut paths: Vec<_> = out.iter().map(|(_, p)| p.clone()).collect();
            prop_assert!(paths.iter().all(|p| valid_path(p)));
            paths.sort();
            paths.dedup();
            prop_assert_eq!(paths.len(), out.len());
        }

        #[test]
        fn choose_mode_returns_best_size(
            raw in proptest::collection::vec((any::<bool>(), 1u32..8000, 1u32..5000, 1u32..240), 0..10),
            fps in 1u32..240,
        ) {
            let modes: Vec<Mode> = raw.into_iter().map(|(j, w, h, f)| mode(if j { Codec::Jpeg } else { Codec::Raw }, if j { "" } else { "NV12" }, w, h, f)).collect();
            match choose_mode(&modes, fps) {
                None => prop_assert!(modes.is_empty()),
                Some(m) => {
                    prop_assert!(modes.contains(&m));
                    prop_assert_eq!(Some((m.w, m.h)), best_size(&modes));
                }
            }
        }

        #[test]
        fn launch_never_panics(path in "[ -~]{0,40}", fmt in "[ -~]{0,10}") {
            let m = mode(Codec::Raw, &fmt, 640, 480, 30);
            let r = cam_launch(&path, &m, &target(), false);
            if r.is_ok() {
                prop_assert!(valid_path(&path));
            }
        }
    }
}
