//! Linux screen capture: XDG ScreenCast portal -> PipeWire -> GStreamer (`pipewiresrc` -> scale ->
//! NV12 `appsink`), plus Hyprland source discovery through `hyprctl`. Portable types and helpers
//! live in `crate::media::capture`.
//!
//! # Frame contract (what the encoder side relies on)
//!
//! * `Capture::start` delivers NV12 [`Frame`]s already scaled to `target.out_w x target.out_h`
//!   (black borders keep the aspect ratio). With `target.va_memory` (VA-API encoder) the frames
//!   use `memory:VAMemory` caps (`vapostproc`); otherwise plain system memory, which OpenH264
//!   maps. If the VA capture path fails (no DMA-BUF import, no VA device) the capture silently
//!   rebuilds itself with system memory; the VA encoder accepts those too (its appsrc caps follow
//!   `Frame::caps`). The same switch happens when the encoder itself fell back to OpenH264
//!   (`Encoder::soft_flag`).
//! * `on_frame(&frame, t)` runs on a GStreamer streaming thread with `t` in
//!   `platform::clock::now_100ns()` units, stamped on arrival (GStreamer PTS is ignored: it is on
//!   another clock). The frame is only borrowed: clone it (a refcount bump) to keep it.
//! * The fps limiter lives here, as on Windows: `limiter_accept(&due, t, 10_000_000 / fps)`;
//!   `set_fps` updates the interval atomically.
//! * `closed` becomes true when the portal session closes (the user stopped sharing from the
//!   compositor) or the pipeline hits EOS / an unrecoverable error.
//! * Dropping `Capture` stops the stream and joins its threads before returning.

pub(crate) use crate::media::capture::*;

use crate::config::AppConfig;
use crate::gpu::Gpu;
pub(crate) use crate::gst::Frame;
use crate::gst::gst_init;
use crate::portal::{PortalKind, PortalStream, ScreencastRequest};
use anyhow::{Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::io::Read;
use std::os::fd::{AsRawFd, RawFd};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Called for every captured frame: the frame plus its capture time in 100 ns units.
pub type OnFrame = Box<dyn FnMut(&Frame, i64) + Send>;

/// What the pipeline needs from the capture backend (Linux-only; Windows has its own signature).
#[derive(Clone, Copy, Debug)]
pub struct CaptureTarget {
    pub out_w: u32,
    pub out_h: u32,
    /// Deliver `memory:VAMemory` frames (VA-API encoder) instead of system memory.
    pub va_memory: bool,
}

// ---------------------------------------------------------------------------------------------
// Hyprland discovery (hyprctl -j)
// ---------------------------------------------------------------------------------------------

/// Name of the placeholder monitor used when Hyprland cannot be queried: the portal picker
/// chooses the screen.
const PORTAL_MONITOR: &str = "Portal";
/// Config key for monitor picks we could not attribute to a connector.
const PORTAL_KEY: &str = "portal";
/// `WindowId` of the single "pick a window in the portal" source.
const PORTAL_WINDOW_ID: &str = "portal";
const HYPRCTL_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq)]
pub struct HyprMonitor {
    pub id: i64,
    /// Connector name, e.g. "DP-3".
    pub name: String,
    pub description: String,
    /// Physical size in pixels.
    pub width: u32,
    pub height: u32,
    /// Position in the logical layout.
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub focused: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HyprWindow {
    pub address: String,
    pub title: String,
    pub class: String,
    pub pid: u32,
    pub monitor_id: i64,
    pub at: (i32, i32),
    pub size: (i32, i32),
    /// 0 = not fullscreen (newer Hyprland: 1 = maximized, 2 = fullscreen).
    pub fullscreen: i64,
}

fn text(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

fn int(v: &serde_json::Value, key: &str) -> i64 {
    v.get(key)
        .and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
}

fn pair(v: &serde_json::Value, key: &str) -> (i32, i32) {
    let get = |i: usize| {
        v.get(key)
            .and_then(|a| a.get(i))
            .and_then(|n| n.as_i64())
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0)
    };
    (get(0), get(1))
}

/// Parses `hyprctl -j monitors`. Disabled / zero-sized outputs are skipped; never panics.
pub fn parse_hypr_monitors(json: &str) -> Vec<HyprMonitor> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(list) = v.as_array() else {
        return Vec::new();
    };
    let mut out: Vec<HyprMonitor> = list
        .iter()
        .filter_map(|m| {
            let name = text(m, "name");
            let width = u32::try_from(int(m, "width")).unwrap_or(0);
            let height = u32::try_from(int(m, "height")).unwrap_or(0);
            let disabled = m.get("disabled").and_then(|d| d.as_bool()).unwrap_or(false);
            if name.is_empty() || width == 0 || height == 0 || disabled {
                return None;
            }
            let scale = m
                .get("scale")
                .and_then(|s| s.as_f64())
                .filter(|s| s.is_finite() && *s > 0.0)
                .unwrap_or(1.0);
            let (x, y) = (
                i32::try_from(int(m, "x")).unwrap_or(0),
                i32::try_from(int(m, "y")).unwrap_or(0),
            );
            Some(HyprMonitor {
                id: int(m, "id"),
                name,
                description: text(m, "description"),
                width,
                height,
                x,
                y,
                scale,
                focused: m.get("focused").and_then(|f| f.as_bool()).unwrap_or(false),
            })
        })
        .collect();
    out.sort_by_key(|m| m.id);
    out
}

fn hypr_window_from_value(v: &serde_json::Value) -> Option<HyprWindow> {
    let address = text(v, "address");
    if address.is_empty() {
        return None;
    }
    if v.get("mapped").and_then(|m| m.as_bool()) == Some(false) {
        return None;
    }
    if v.get("hidden").and_then(|m| m.as_bool()) == Some(true) {
        return None;
    }
    let fullscreen = v
        .get("fullscreen")
        .and_then(|f| f.as_i64().or_else(|| f.as_bool().map(i64::from)))
        .unwrap_or(0);
    Some(HyprWindow {
        address,
        title: text(v, "title"),
        class: text(v, "class"),
        pid: u32::try_from(int(v, "pid")).unwrap_or(0),
        monitor_id: v.get("monitor").and_then(|m| m.as_i64()).unwrap_or(-1),
        at: pair(v, "at"),
        size: pair(v, "size"),
        fullscreen,
    })
}

/// Parses `hyprctl -j activewindow` (`{}` or garbage -> `None`); never panics.
pub fn parse_hypr_activewindow(json: &str) -> Option<HyprWindow> {
    hypr_window_from_value(&serde_json::from_str(json).ok()?)
}

/// Parses `hyprctl -j clients`. Garbage / non-arrays yield an empty list; never panics.
pub fn parse_hypr_clients(json: &str) -> Vec<HyprWindow> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(list) = v.as_array() else {
        return Vec::new();
    };
    list.iter().filter_map(hypr_window_from_value).collect()
}

/// Which Hyprland monitor does a portal stream show? Compares the stream's position and size with
/// the monitors, tolerating scale (the portal may report logical or physical pixels) and a
/// rotated output. Preference: position and size agree; else the only monitor of that size; else
/// the monitor at that position.
pub(crate) fn match_monitor(
    position: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
    monitors: &[HyprMonitor],
) -> Option<&HyprMonitor> {
    let size_ok = |m: &HyprMonitor, (w, h): (u32, u32)| {
        let (pw, ph) = (i64::from(m.width), i64::from(m.height));
        let scale = if m.scale > 0.0 { m.scale } else { 1.0 };
        let (lw, lh) = (
            (pw as f64 / scale).round() as i64,
            (ph as f64 / scale).round() as i64,
        );
        let near = |a: i64, b: i64| (a - b).abs() <= 1;
        let (w, h) = (i64::from(w), i64::from(h));
        [(pw, ph), (lw, lh), (ph, pw), (lh, lw)]
            .iter()
            .any(|&(a, b)| near(a, w) && near(b, h))
    };
    let at = |m: &HyprMonitor| position == Some((m.x, m.y));
    if let Some(sz) = size {
        let same_size_count = monitors.iter().filter(|m| size_ok(m, sz)).count();
        // `xdg-desktop-portal-hyprland` reports position `(0, 0)` for every monitor, so `(0, 0)`
        // cannot disambiguate multiple same-size monitors. Trust position + size only when the
        // position is non-zero or only one monitor has that size.
        if (position != Some((0, 0)) || same_size_count == 1)
            && let Some(m) = monitors.iter().find(|m| at(m) && size_ok(m, sz))
        {
            return Some(m);
        }
        if same_size_count == 1 {
            return monitors.iter().find(|m| size_ok(m, sz));
        }
        return None;
    }
    let mut by_pos = monitors.iter().filter(|m| at(m));
    match (by_pos.next(), by_pos.next()) {
        (Some(m), None) => Some(m),
        _ => None,
    }
}

fn hypr_available() -> bool {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty())
}

/// Runs `hyprctl <args>` and returns stdout; `None` on spawn failure, timeout or empty output.
fn run_hyprctl(args: &[&str]) -> Option<String> {
    let mut child = Command::new("hyprctl")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = channel();
    let reader = std::thread::Builder::new()
        .name("instscreen-hyprctl".into())
        .spawn(move || {
            let mut s = String::new();
            let _ = tx.send(stdout.read_to_string(&mut s).ok().map(|_| s));
        });
    if reader.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let out: Option<String> = rx.recv_timeout(HYPRCTL_TIMEOUT).unwrap_or_default();
    if out.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    out.filter(|s| !s.trim().is_empty())
}

static MONITOR_CACHE: Mutex<Vec<HyprMonitor>> = Mutex::new(Vec::new());

/// Live `hyprctl` monitors (refreshes the cache); empty outside Hyprland or on failure.
fn hypr_monitors() -> Vec<HyprMonitor> {
    if !hypr_available() {
        return Vec::new();
    }
    let list = run_hyprctl(&["-j", "monitors"])
        .map(|j| parse_hypr_monitors(&j))
        .unwrap_or_default();
    if let Ok(mut c) = MONITOR_CACHE.lock() {
        c.clone_from(&list);
    }
    list
}

/// Monitors of the last `monitors()` call (no process spawn: safe on the UI thread).
fn cached_monitors() -> Vec<HyprMonitor> {
    MONITOR_CACHE.lock().map(|c| c.clone()).unwrap_or_default()
}

fn monitor_source(index: usize, m: &HyprMonitor) -> Source {
    Source::Monitor {
        index,
        name: m.name.clone(),
        w: m.width,
        h: m.height,
    }
}

/// The monitors Hyprland reports (connector name kept in `name`, physical pixel size), or a
/// single placeholder whose screen is chosen in the portal picker.
pub fn monitors() -> Vec<Source> {
    let list = hypr_monitors();
    if list.is_empty() {
        return vec![Source::Monitor {
            index: 0,
            name: PORTAL_MONITOR.into(),
            w: 0,
            h: 0,
        }];
    }
    list.iter()
        .enumerate()
        .map(|(i, m)| monitor_source(i, m))
        .collect()
}

/// Small RGBA snapshot of a monitor for the source picker. Not available on Linux yet.
pub fn monitor_thumbnail(_device: &str, _w: u32, _h: u32, _tw: u32) -> Option<(Vec<u8>, u32, u32)> {
    None
}

/// Windows are picked in the portal picker, never listed by us.
pub fn windows_list() -> Vec<Source> {
    Vec::new()
}

/// Mapped Hyprland clients as `(pid, exe/class, title)` for the audio picker. Empty outside Hyprland.
pub fn window_processes() -> Vec<(u32, String, String)> {
    hypr_clients()
        .into_iter()
        .filter(|w| !w.title.is_empty() && w.title != "instScreen")
        .filter_map(|w| {
            let exe = app_name_for(&w)?;
            Some((w.pid, exe, w.title))
        })
        .collect()
}

fn hypr_clients() -> Vec<HyprWindow> {
    if !hypr_available() {
        return Vec::new();
    }
    run_hyprctl(&["-j", "clients"])
        .map(|j| parse_hypr_clients(&j))
        .unwrap_or_default()
}

/// The single "one window, chosen in the system picker" source.
pub fn portal_window_source() -> Source {
    Source::Window {
        id: WindowId(PORTAL_WINDOW_ID.into()),
        title: "Uma janela (escolher no seletor)".into(),
    }
}

pub fn source_size(src: &Source) -> Result<(u32, u32)> {
    #[cfg(test)]
    if let Some(wh) = test_source::size(src) {
        return Ok(wh);
    }
    match src {
        Source::Webcam { link, .. } => crate::webcam::size(link),
        Source::Monitor { w, h, .. } if *w > 0 && *h > 0 => Ok((*w, *h)),
        _ => bail!("o tamanho da tela só é conhecido depois que o portal liberar a captura"),
    }
}

/// Executable name best matching the app's PipeWire audio streams (`application.process.binary`
/// is the exe basename). Wrapper binaries fall back to the window class.
pub(crate) fn pick_app_name(exe: Option<&str>, class: &str) -> Option<String> {
    let base = exe
        .map(|e| e.trim_end_matches(" (deleted)"))
        .and_then(|e| e.rsplit('/').next())
        .map(str::trim)
        .filter(|e| !e.is_empty());
    let generic = |e: &str| {
        let l = e.to_lowercase();
        l.starts_with("wine") || l.starts_with("python") || l == "java" || l == "proton"
    };
    match base {
        Some(b) if !generic(b) => Some(b.to_string()),
        _ => Some(class.trim().to_string()).filter(|c| !c.is_empty()),
    }
}

fn app_name_for(w: &HyprWindow) -> Option<String> {
    let exe = (w.pid != 0)
        .then(|| std::fs::read_link(format!("/proc/{}/exe", w.pid)).ok())
        .flatten()
        .map(|p| p.to_string_lossy().into_owned());
    pick_app_name(exe.as_deref(), &w.class)
}

/// Smart Game Share: the monitor showing the focused window plus the focused app's name (to
/// capture only its audio). `None` outside Hyprland or when nothing is focused.
pub fn foreground_window() -> Option<(Source, Option<String>)> {
    if !hypr_available() {
        return None;
    }
    let win = parse_hypr_activewindow(&run_hyprctl(&["-j", "activewindow"])?)?;
    let list = hypr_monitors();
    let (index, mon) = list
        .iter()
        .enumerate()
        .find(|(_, m)| m.id == win.monitor_id)?;
    Some((monitor_source(index, mon), app_name_for(&win)))
}

// ---------------------------------------------------------------------------------------------
// Portal requests, restore tokens, hand-off to the pipeline
// ---------------------------------------------------------------------------------------------

/// Config key of a monitor source (its connector, or "portal" for the placeholder).
pub(crate) fn monitor_key(name: &str) -> String {
    if name.is_empty() || name == PORTAL_MONITOR {
        PORTAL_KEY.into()
    } else {
        name.to_string()
    }
}

/// Is a restore token saved for this source? (UI badge.)
pub(crate) fn has_saved_selection(cfg: &AppConfig, src: &Source) -> bool {
    match src {
        Source::Monitor { name, .. } => cfg.screencast_tokens.contains_key(&monitor_key(name)),
        Source::Window { .. } => cfg.screencast_window_token.is_some(),
        Source::Webcam { .. } => false,
    }
}

/// Drops every saved portal selection.
pub(crate) fn forget_selections(cfg: &mut AppConfig) {
    cfg.screencast_tokens.clear();
    cfg.screencast_window_token = None;
}

/// The portal request for a source, with its saved restore token. `None` for webcams.
pub(crate) fn screencast_request(
    cfg: &AppConfig,
    src: &Source,
    cursor: bool,
) -> Option<ScreencastRequest> {
    let (kind, restore_token) = match src {
        Source::Monitor { name, .. } => (
            PortalKind::Monitor,
            cfg.screencast_tokens.get(&monitor_key(name)).cloned(),
        ),
        Source::Window { .. } => (PortalKind::Window, cfg.screencast_window_token.clone()),
        Source::Webcam { .. } => return None,
    };
    Some(ScreencastRequest {
        kind,
        cursor,
        restore_token,
    })
}

/// Stores the token the portal rotated after a start: replaced when present, removed when the
/// portal returned none (the old token is spent). Empty tokens count as none.
pub(crate) fn update_tokens(cfg: &mut AppConfig, kind: PortalKind, key: &str, token: Option<&str>) {
    let token = token.filter(|t| !t.is_empty());
    match (kind, token) {
        (PortalKind::Window, t) => cfg.screencast_window_token = t.map(str::to_string),
        (PortalKind::Monitor, Some(t)) => {
            cfg.screencast_tokens.insert(key.to_string(), t.to_string());
        }
        (PortalKind::Monitor, None) => {
            cfg.screencast_tokens.remove(key);
        }
    }
}

/// Persists the rotated restore token of a fresh stream (the caller saves the config). Monitor
/// picks are filed under the connector the stream actually shows, which may differ from the one
/// requested when the picker was used; the spent token of the requested monitor is dropped then.
pub(crate) fn absorb_stream(cfg: &mut AppConfig, requested: &Source, stream: &PortalStream) {
    let kind = stream.kind.unwrap_or(match requested {
        Source::Window { .. } => PortalKind::Window,
        _ => PortalKind::Monitor,
    });
    let token = stream.restore_token.as_deref();
    if kind == PortalKind::Window {
        update_tokens(cfg, kind, "", token);
        return;
    }
    let mons = cached_monitors();
    let matched = match_monitor(stream.position, stream.size, &mons).map(|m| m.name.clone());
    match (matched, requested) {
        (Some(actual), Source::Monitor { name, .. }) => {
            let asked = monitor_key(name);
            if asked != actual {
                update_tokens(cfg, kind, &asked, None);
            }
            update_tokens(cfg, kind, &actual, token);
        }
        (Some(actual), _) => {
            update_tokens(cfg, kind, &actual, token);
        }
        (None, Source::Monitor { name, .. }) if monitor_key(name) != PORTAL_KEY => {
            // Ambiguous monitor identity (e.g., two identical-size monitors on Hyprland with
            // position=(0,0)): clear any spent token on the requested monitor without clobbering
            // another monitor's token.
            let asked = monitor_key(name);
            update_tokens(cfg, kind, &asked, None);
        }
        (None, _) => {
            update_tokens(cfg, kind, PORTAL_KEY, token);
        }
    }
}

/// One-shot slot: the UI thread parks the stream it got from the portal here, and
/// `VideoPipeline::start` (same thread, right after) takes it.
static STASH: Mutex<Option<PortalStream>> = Mutex::new(None);

pub(crate) fn stash_portal_stream(stream: PortalStream) {
    if let Ok(mut s) = STASH.lock() {
        *s = Some(stream);
    }
}

pub(crate) fn take_portal_stream() -> Option<PortalStream> {
    STASH.lock().ok().and_then(|mut s| s.take())
}

/// Drops an unconsumed stream (closes its portal session).
pub(crate) fn clear_portal_stream() {
    drop(take_portal_stream());
}

/// The stream for a new capture: the stashed one (App path) or, for CLI paths (`bench`, `serve`)
/// that are not on the UI thread, a blocking portal request using the saved restore tokens.
/// `None` only for the synthetic test source.
pub(crate) fn acquire_stream(src: &Source, cursor: bool) -> Result<Option<PortalStream>> {
    #[cfg(test)]
    if test_source::size(src).is_some() {
        return Ok(None);
    }
    // A webcam needs no portal: V4L2 is opened directly.
    if matches!(src, Source::Webcam { .. }) {
        return Ok(None);
    }
    if let Some(s) = take_portal_stream() {
        return Ok(Some(s));
    }
    let mut cfg = AppConfig::load();
    let Some(req) = screencast_request(&cfg, src, cursor) else {
        bail!("esta fonte não pode ser capturada pelo portal");
    };
    eprintln!("[capture] aguardando o seletor de tela do portal...");
    let stream = crate::portal::start_screencast(req, || {})
        .recv()
        .map_err(|_| anyhow!("o portal de captura não respondeu"))?
        .map_err(|e| anyhow!("{e}"))?;
    absorb_stream(&mut cfg, src, &stream);
    cfg.save();
    Ok(Some(stream))
}

// ---------------------------------------------------------------------------------------------
// GStreamer capture
// ---------------------------------------------------------------------------------------------

/// `pipewiresrc` -> scale to the encoder size -> NV12 appsink. Pure so the string is testable.
pub(crate) fn capture_launch(fd: RawFd, node_id: u32, target: &CaptureTarget) -> String {
    let (w, h) = (target.out_w, target.out_h);
    let convert = if target.va_memory {
        format!(
            "vapostproc add-borders=true ! \
             video/x-raw(memory:VAMemory),format=NV12,width={w},height={h}"
        )
    } else {
        format!("videoconvertscale add-borders=true ! video/x-raw,format=NV12,width={w},height={h}")
    };
    format!(
        "pipewiresrc fd={fd} target-object={node_id} do-timestamp=true keepalive-time=500 ! \
         {convert} ! appsink name=sink sync=false max-buffers=2 drop=true"
    )
}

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
    fd: RawFd,
    node_id: u32,
    target: CaptureTarget,
    on_frame: Arc<Mutex<OnFrame>>,
    due: Arc<AtomicI64>,
    interval: Arc<AtomicI64>,
    stop: Arc<AtomicBool>,
    live: Mutex<Option<Live>>,
}

impl Shared {
    fn build(&self, va: bool) -> Result<Live> {
        let target = CaptureTarget {
            va_memory: va,
            ..self.target
        };
        let desc = capture_launch(self.fd, self.node_id, &target);
        let pipeline = gst::parse::launch(&desc)
            .map_err(|e| anyhow!("pipeline de captura: {e}"))?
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

    /// Builds and starts a pipeline; on failure it is shut down again.
    fn bring_up(&self, va: bool) -> Result<Live> {
        let live = self.build(va)?;
        if let Err(e) = live.pipeline.set_state(gst::State::Playing) {
            live.shutdown();
            bail!("a captura não entrou em PLAYING: {e}");
        }
        Ok(live)
    }

    /// Replaces the running pipeline by a system-memory one (same portal stream).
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

/// A VA capture error this early means the VA / DMA-BUF path does not work here: retry in
/// system memory instead of ending the share.
const VA_GRACE: Duration = Duration::from_secs(5);

/// Watches the bus: VA -> system-memory downgrade, and `closed` on EOS / fatal errors.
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
                    eprintln!(
                        "[capture] erro no pipeline: {} ({:?})",
                        e.error(),
                        e.debug()
                    );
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
            eprintln!("[capture] caminho VA indisponível; capturando em memória de sistema");
            match shared.swap_to_system() {
                Ok(()) => continue,
                Err(e) => {
                    eprintln!("[capture] {e:#}");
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

pub struct Capture {
    pub closed: Arc<AtomicBool>,
    inner: Option<Inner>,
    /// Webcam source: V4L2 stream (no portal session).
    cam: Option<crate::webcam::Cam>,
    #[cfg(test)]
    _test: Option<test_source::TestCapture>,
}

struct Inner {
    shared: Arc<Shared>,
    bus: Option<std::thread::JoinHandle<()>>,
    /// Dropped last: the PipeWire fd must outlive the pipeline, and dropping the stream closes
    /// the portal session.
    stream: Option<PortalStream>,
}

impl Capture {
    /// `stream`: the portal stream from [`acquire_stream`] (`None` only for the test source).
    /// `soft`: raised by the encoder when it fell back to OpenH264 (VA frames are then useless).
    pub fn start(
        gpu: &Gpu,
        src: &Source,
        fps: u32,
        target: CaptureTarget,
        stream: Option<PortalStream>,
        soft: Arc<AtomicBool>,
        on_frame: OnFrame,
    ) -> Result<Self> {
        #[cfg(test)]
        if test_source::size(src).is_some() {
            let t = test_source::test_pattern(
                target.out_w,
                target.out_h,
                fps,
                target.va_memory,
                "ball",
                on_frame,
            )?;
            return Ok(Self {
                closed: Arc::new(AtomicBool::new(false)),
                inner: None,
                cam: None,
                _test: Some(t),
            });
        }
        if let Source::Webcam { link, .. } = src {
            let closed = Arc::new(AtomicBool::new(false));
            let cam =
                crate::webcam::Cam::start(gpu, link, fps, target, soft, on_frame, closed.clone())?;
            return Ok(Self {
                closed,
                inner: None,
                cam: Some(cam),
                #[cfg(test)]
                _test: None,
            });
        }
        let stream = stream.ok_or_else(|| anyhow!("sem fluxo do portal para capturar"))?;
        gst_init()?;
        let shared = Arc::new(Shared {
            fd: stream.fd.as_raw_fd(),
            node_id: stream.node_id,
            target,
            on_frame: Arc::new(Mutex::new(on_frame)),
            due: Arc::new(AtomicI64::new(0)),
            interval: Arc::new(AtomicI64::new(interval_100ns(fps))),
            stop: Arc::new(AtomicBool::new(false)),
            live: Mutex::new(None),
        });
        let first = if target.va_memory {
            shared.bring_up(true).or_else(|e| {
                eprintln!("[capture] caminho VA falhou ({e:#}); usando memória de sistema");
                shared.bring_up(false)
            })?
        } else {
            shared.bring_up(false)?
        };
        if let Ok(mut l) = shared.live.lock() {
            *l = Some(first);
        }
        let closed = stream.closed.clone();
        let (sh, cl) = (shared.clone(), closed.clone());
        let bus = std::thread::Builder::new()
            .name("instscreen-capture-bus".into())
            .spawn(move || bus_loop(&sh, &cl, &soft));
        let bus = match bus {
            Ok(b) => b,
            Err(e) => {
                shared.stop.store(true, Relaxed);
                if let Some(l) = shared.live.lock().ok().and_then(|mut l| l.take()) {
                    l.shutdown();
                }
                bail!("falha ao iniciar a thread da captura: {e}");
            }
        };
        Ok(Self {
            closed,
            inner: Some(Inner {
                shared,
                bus: Some(bus),
                stream: Some(stream),
            }),
            cam: None,
            #[cfg(test)]
            _test: None,
        })
    }

    pub fn set_fps(&self, fps: u32) {
        if let Some(c) = &self.cam {
            c.set_fps(fps);
        }
        if let Some(i) = &self.inner {
            i.shared.interval.store(interval_100ns(fps), Relaxed);
        }
    }

    /// The cursor mode is fixed when the portal session is created (`Embedded` or `Hidden`, from
    /// the initial `cursor` flag), so toggling it while live has no effect on Linux.
    #[allow(dead_code)]
    pub fn set_cursor(&self, _on: bool) {}
}

pub(crate) fn interval_100ns(fps: u32) -> i64 {
    10_000_000 / i64::from(fps.max(1))
}

impl Drop for Capture {
    fn drop(&mut self) {
        let Some(mut inner) = self.inner.take() else {
            return;
        };
        inner.shared.stop.store(true, Relaxed);
        if let Some(b) = inner.bus.take() {
            let _ = b.join();
        }
        // Callbacks are cleared, the pipeline reaches Null (bounded wait), and only then do the
        // fd and the portal session go away.
        let live = inner.shared.live.lock().ok().and_then(|mut l| l.take());
        if let Some(live) = live {
            live.shutdown();
        }
        drop(inner.stream.take());
    }
}

/// Test-only synthetic source (never compiled into the app): a monitor named `TEST_SOURCE_NAME`
/// is served by `videotestsrc`, so pipeline tests need neither a portal nor a GPU. Selecting it
/// through the source name (not an environment variable) keeps parallel tests independent.
#[cfg(test)]
pub(crate) mod test_source {
    use super::{Frame, OnFrame, Source};
    use crate::gst::gst_init;
    use anyhow::{Result, anyhow};
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;

    pub(crate) const TEST_SOURCE_NAME: &str = "__instscreen_test_pattern__";

    pub(crate) fn source(w: u32, h: u32) -> Source {
        Source::Monitor {
            index: 0,
            name: TEST_SOURCE_NAME.into(),
            w,
            h,
        }
    }

    pub(super) fn size(src: &Source) -> Option<(u32, u32)> {
        match src {
            Source::Monitor { name, w, h, .. } if name == TEST_SOURCE_NAME => Some((*w, *h)),
            _ => None,
        }
    }

    pub(crate) struct TestCapture {
        pipeline: gst::Pipeline,
    }

    impl Drop for TestCapture {
        fn drop(&mut self) {
            let _ = self.pipeline.set_state(gst::State::Null);
            let _ = self.pipeline.state(gst::ClockTime::from_seconds(2));
        }
    }

    /// Live `videotestsrc` -> NV12 `out_w x out_h` (-> `vapostproc` VA memory) -> `on_frame`.
    pub(crate) fn test_pattern(
        out_w: u32,
        out_h: u32,
        fps: u32,
        va_memory: bool,
        pattern: &str,
        mut on_frame: OnFrame,
    ) -> Result<TestCapture> {
        gst_init()?;
        let va = if va_memory {
            "vapostproc ! video/x-raw(memory:VAMemory),format=NV12 ! "
        } else {
            ""
        };
        let desc = format!(
            "videotestsrc is-live=true pattern={pattern} ! \
             video/x-raw,format=NV12,width={out_w},height={out_h},framerate={fps}/1 ! \
             {va}appsink name=sink sync=false max-buffers=2 drop=true"
        );
        let pipeline = gst::parse::launch(&desc)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("descrição não é um pipeline"))?;
        let sink = pipeline
            .by_name("sink")
            .ok_or_else(|| anyhow!("sink ausente"))?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("sink não é AppSink"))?;
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Ok(frame) = Frame::from_sample(&sample) {
                        on_frame(&frame, crate::platform::clock::now_100ns());
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let cap = TestCapture { pipeline };
        cap.pipeline.set_state(gst::State::Playing)?;
        Ok(cap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Trimmed from `hyprctl -j monitors` on the dev machine (two outputs, scale 1).
    const MONITORS: &str = r#"[{
        "id": 0, "name": "DP-3", "description": "Samsung Electric Company Odyssey G40B HNMX200231",
        "make": "Samsung Electric Company", "width": 1920, "height": 1080,
        "refreshRate": 239.75999, "x": 0, "y": 0, "scale": 1, "transform": 0,
        "focused": true, "disabled": false, "availableModes": ["1920x1080@239.76Hz"]
    },{
        "id": 1, "name": "HDMI-A-1", "description": "Samsung Electric Company SAMSUNG 0x01000E00",
        "width": 3840, "height": 2160, "x": 1920, "y": 0, "scale": 1.5,
        "focused": false, "disabled": false
    }]"#;

    const ACTIVE: &str = r#"{
        "address": "0x561bec1547b0", "mapped": true, "at": [12, 42], "size": [1896, 1026],
        "workspace": {"id": 1, "name": "1"}, "monitor": 0, "class": "google-chrome",
        "title": "Grok on X - Google Chrome", "pid": 98746, "fullscreen": 0
    }"#;

    const CLIENTS: &str = r#"[{
        "address": "0x1", "mapped": true, "hidden": false, "class": "cs2",
        "title": "Counter-Strike 2", "pid": 100, "monitor": 0, "at": [0, 0], "size": [1920, 1080]
    },{
        "address": "0x2", "mapped": false, "class": "ghost", "title": "gone", "pid": 101
    },{
        "address": "0x3", "mapped": true, "hidden": true, "class": "hidden", "title": "x", "pid": 102
    },{
        "address": "0x4", "mapped": true, "class": "firefox", "title": "Mozilla Firefox",
        "pid": 103, "monitor": 1
    }]"#;

    fn mons() -> Vec<HyprMonitor> {
        parse_hypr_monitors(MONITORS)
    }

    #[test]
    fn parses_monitors() {
        let m = mons();
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].name, "DP-3");
        assert_eq!(
            (m[0].width, m[0].height, m[0].x, m[0].y),
            (1920, 1080, 0, 0)
        );
        assert!(m[0].focused && !m[1].focused);
        assert_eq!(m[1].scale, 1.5);
        assert_eq!(m[1].x, 1920);
        assert!(m[0].description.contains("Odyssey"));
    }

    #[test]
    fn monitors_tolerate_missing_fields_and_garbage() {
        assert!(parse_hypr_monitors("").is_empty());
        assert!(parse_hypr_monitors("not json").is_empty());
        assert!(parse_hypr_monitors("{}").is_empty());
        assert!(parse_hypr_monitors("[1,\"x\",null,{}]").is_empty());
        // No name, zero size, disabled: all skipped. Missing scale defaults to 1.
        let m = parse_hypr_monitors(
            r#"[{"width":10,"height":10},{"name":"A","width":0,"height":5},
                {"name":"B","width":5,"height":5,"disabled":true},
                {"name":"C","width":640,"height":480,"scale":0}]"#,
        );
        assert_eq!(m.len(), 1);
        assert_eq!((m[0].name.as_str(), m[0].scale), ("C", 1.0));
    }

    #[test]
    fn parses_activewindow() {
        let w = parse_hypr_activewindow(ACTIVE).expect("window");
        assert_eq!(w.address, "0x561bec1547b0");
        assert_eq!(
            (w.class.as_str(), w.pid, w.monitor_id),
            ("google-chrome", 98746, 0)
        );
        assert_eq!((w.at, w.size, w.fullscreen), ((12, 42), (1896, 1026), 0));
    }

    #[test]
    fn activewindow_none_for_empty_or_garbage() {
        for raw in ["{}", "", "[]", "null", "{\"address\":\"\"}", "garbage"] {
            assert!(parse_hypr_activewindow(raw).is_none(), "{raw}");
        }
        // Booleans / missing numbers do not break it.
        let w = parse_hypr_activewindow(r#"{"address":"0x1","fullscreen":true}"#).unwrap();
        assert_eq!((w.fullscreen, w.pid, w.monitor_id), (1, 0, -1));
    }

    #[test]
    fn parses_clients_skips_unmapped_and_hidden() {
        let c = parse_hypr_clients(CLIENTS);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].class, "cs2");
        assert_eq!(c[1].title, "Mozilla Firefox");
        assert!(parse_hypr_clients("").is_empty());
        assert!(parse_hypr_clients("not json").is_empty());
        assert!(parse_hypr_clients("{}").is_empty());
        assert!(parse_hypr_clients("null").is_empty());
    }

    #[test]
    fn matches_stream_to_monitor() {
        let m = mons();
        let name = |p, s| match_monitor(p, s, &m).map(|x| x.name.as_str());
        // Exact (physical) size and position.
        assert_eq!(name(Some((0, 0)), Some((1920, 1080))), Some("DP-3"));
        assert_eq!(name(Some((1920, 0)), Some((3840, 2160))), Some("HDMI-A-1"));
        // Logical size of the 1.5-scaled output (3840/1.5 x 2160/1.5).
        assert_eq!(name(Some((1920, 0)), Some((2560, 1440))), Some("HDMI-A-1"));
        // Portal that always reports position (0,0): the size still tells them apart.
        assert_eq!(name(Some((0, 0)), Some((3840, 2160))), Some("HDMI-A-1"));
        // Size missing: position decides. Position missing: unique size decides.
        assert_eq!(name(Some((1920, 0)), None), Some("HDMI-A-1"));
        assert_eq!(name(None, Some((1920, 1080))), Some("DP-3"));
        // Off-by-one rounding.
        assert_eq!(name(None, Some((2561, 1439))), Some("HDMI-A-1"));
        // Unknown everything.
        assert_eq!(name(None, None), None);
        assert_eq!(name(Some((9, 9)), Some((10, 10))), None);
        assert_eq!(match_monitor(Some((0, 0)), None, &[]), None);
    }

    #[test]
    fn matches_scale_2_and_rotation() {
        let list = parse_hypr_monitors(
            r#"[{"id":0,"name":"eDP-1","width":2880,"height":1800,"x":0,"y":0,"scale":2},
                {"id":1,"name":"DP-1","width":1080,"height":1920,"x":1440,"y":0,"scale":1}]"#,
        );
        let n = |p, s| match_monitor(p, s, &list).map(|m| m.name.as_str());
        assert_eq!(n(Some((0, 0)), Some((1440, 900))), Some("eDP-1"));
        assert_eq!(n(Some((0, 0)), Some((2880, 1800))), Some("eDP-1"));
        assert_eq!(n(None, Some((1920, 1080))), Some("DP-1")); // rotated output
    }

    #[test]
    fn dual_same_size_monitors_on_hyprland_never_misassign_token() {
        let same_size = parse_hypr_monitors(
            r#"[{"id":0,"name":"DP-3","width":1920,"height":1080,"x":0,"y":0,"scale":1},
                {"id":1,"name":"DP-1","width":1920,"height":1080,"x":1920,"y":0,"scale":1}]"#,
        );
        // Hyprland reports (0, 0) for both monitors: must return None instead of mis-identifying DP-3.
        assert_eq!(
            match_monitor(Some((0, 0)), Some((1920, 1080)), &same_size),
            None
        );
        // A compositor that reports the real non-zero position still uniquely identifies DP-1.
        assert_eq!(
            match_monitor(Some((1920, 0)), Some((1920, 1080)), &same_size).map(|m| m.name.as_str()),
            Some("DP-1")
        );
    }

    #[test]
    fn token_update_semantics() {
        let mut cfg = AppConfig::default();
        update_tokens(&mut cfg, PortalKind::Monitor, "DP-3", Some("a"));
        update_tokens(&mut cfg, PortalKind::Monitor, "HDMI-A-1", Some("b"));
        update_tokens(&mut cfg, PortalKind::Monitor, "DP-3", Some("a2"));
        assert_eq!(cfg.screencast_tokens["DP-3"], "a2");
        assert_eq!(cfg.screencast_tokens.len(), 2);
        // No token back (or an empty one): the spent token is removed.
        update_tokens(&mut cfg, PortalKind::Monitor, "DP-3", None);
        update_tokens(&mut cfg, PortalKind::Monitor, "HDMI-A-1", Some(""));
        assert!(cfg.screencast_tokens.is_empty());
        update_tokens(&mut cfg, PortalKind::Window, "ignored", Some("w"));
        assert_eq!(cfg.screencast_window_token.as_deref(), Some("w"));
        update_tokens(&mut cfg, PortalKind::Window, "", None);
        assert!(cfg.screencast_window_token.is_none());
    }

    #[test]
    fn requests_carry_saved_tokens() {
        let mut cfg = AppConfig::default();
        cfg.screencast_tokens.insert("DP-3".into(), "t3".into());
        cfg.screencast_tokens.insert(PORTAL_KEY.into(), "tp".into());
        cfg.screencast_window_token = Some("tw".into());
        let mon = |name: &str| Source::Monitor {
            index: 0,
            name: name.into(),
            w: 1,
            h: 1,
        };
        let req = screencast_request(&cfg, &mon("DP-3"), true).unwrap();
        assert_eq!((req.kind, req.cursor), (PortalKind::Monitor, true));
        assert_eq!(req.restore_token.as_deref(), Some("t3"));
        let req = screencast_request(&cfg, &mon(PORTAL_MONITOR), false).unwrap();
        assert_eq!(req.restore_token.as_deref(), Some("tp"));
        assert!(!req.cursor);
        let req = screencast_request(&cfg, &mon("HDMI-A-1"), true).unwrap();
        assert_eq!(req.restore_token, None);
        let req = screencast_request(&cfg, &portal_window_source(), true).unwrap();
        assert_eq!(
            (req.kind, req.restore_token.as_deref()),
            (PortalKind::Window, Some("tw"))
        );
        let cam = Source::Webcam {
            name: "c".into(),
            link: "l".into(),
        };
        assert!(screencast_request(&cfg, &cam, true).is_none());
        assert!(has_saved_selection(&cfg, &mon("DP-3")));
        assert!(!has_saved_selection(&cfg, &mon("HDMI-A-1")));
        forget_selections(&mut cfg);
        assert!(!has_saved_selection(&cfg, &mon("DP-3")));
        assert!(!has_saved_selection(&cfg, &portal_window_source()));
    }

    #[test]
    fn app_name_prefers_exe_and_skips_wrappers() {
        assert_eq!(
            pick_app_name(Some("/opt/google/chrome/chrome"), "google-chrome").as_deref(),
            Some("chrome")
        );
        assert_eq!(
            pick_app_name(Some("/usr/bin/steam (deleted)"), "steam").as_deref(),
            Some("steam")
        );
        assert_eq!(
            pick_app_name(Some("/usr/bin/wine64-preloader"), "game.exe").as_deref(),
            Some("game.exe")
        );
        assert_eq!(pick_app_name(None, "foot").as_deref(), Some("foot"));
        assert_eq!(pick_app_name(None, "  "), None);
        assert_eq!(pick_app_name(Some(""), ""), None);
    }

    #[test]
    fn launch_strings() {
        let t = CaptureTarget {
            out_w: 1920,
            out_h: 1080,
            va_memory: true,
        };
        let va = capture_launch(17, 42, &t);
        assert!(
            va.starts_with("pipewiresrc fd=17 target-object=42 do-timestamp=true"),
            "{va}"
        );
        assert!(va.contains("vapostproc add-borders=true"), "{va}");
        assert!(
            va.contains("video/x-raw(memory:VAMemory),format=NV12,width=1920,height=1080"),
            "{va}"
        );
        assert!(
            va.ends_with("appsink name=sink sync=false max-buffers=2 drop=true"),
            "{va}"
        );
        let sys = capture_launch(
            5,
            7,
            &CaptureTarget {
                va_memory: false,
                ..t
            },
        );
        assert!(sys.contains("videoconvertscale add-borders=true"), "{sys}");
        assert!(
            sys.contains("video/x-raw,format=NV12,width=1920,height=1080"),
            "{sys}"
        );
        assert!(
            !sys.contains("VAMemory") && !sys.contains("vapostproc"),
            "{sys}"
        );
    }

    #[test]
    fn launch_strings_parse() {
        // Element existence depends on the machine; the syntax must always be valid.
        if gst_init().is_err() {
            return;
        }
        for va in [true, false] {
            let s = capture_launch(
                3,
                9,
                &CaptureTarget {
                    out_w: 640,
                    out_h: 360,
                    va_memory: va,
                },
            );
            if let Err(e) = gst::parse::launch(&s) {
                let msg = e.to_string();
                assert!(msg.contains("no element"), "{msg}");
            }
        }
    }

    #[test]
    fn labels_and_sizes() {
        let m = Source::Monitor {
            index: 1,
            name: "DP-3".into(),
            w: 1920,
            h: 1080,
        };
        assert_eq!(m.label(), "DP-3 · 1920×1080");
        assert_eq!(source_size(&m).unwrap(), (1920, 1080));
        let p = Source::Monitor {
            index: 0,
            name: PORTAL_MONITOR.into(),
            w: 0,
            h: 0,
        };
        assert_eq!(p.label(), "Monitor (escolher no portal)");
        assert!(source_size(&p).is_err());
        assert!(source_size(&portal_window_source()).is_err());
        assert_eq!(monitor_key(PORTAL_MONITOR), PORTAL_KEY);
        assert_eq!(monitor_key(""), PORTAL_KEY);
        assert_eq!(monitor_key("DP-3"), "DP-3");
    }

    /// Live check against the running Hyprland (`cargo test hypr_live -- --ignored --nocapture`).
    #[test]
    #[ignore = "needs a running Hyprland session"]
    fn hypr_live() {
        let mons = hypr_monitors();
        println!("monitors: {mons:#?}");
        println!("sources: {:?}", monitors());
        let raw = run_hyprctl(&["-j", "activewindow"]);
        println!(
            "activewindow: {:#?}",
            raw.as_deref().and_then(parse_hypr_activewindow)
        );
        println!("foreground_window: {:?}", foreground_window());
        assert!(!mons.is_empty());
    }

    proptest! {
        #[test]
        fn parsers_never_panic_on_text(s in ".{0,300}") {
            let _ = parse_hypr_monitors(&s);
            let _ = parse_hypr_activewindow(&s);
        }

        #[test]
        fn parsers_never_panic_on_json_shapes(
            name in ".{0,12}", w in any::<i64>(), h in any::<i64>(), x in any::<i64>(),
            scale in any::<f64>(), pid in any::<i64>(), fs in any::<i64>(),
        ) {
            let mon = serde_json::json!([{"id": x, "name": name, "width": w, "height": h,
                "x": x, "y": w, "scale": scale, "focused": true}]);
            let list = parse_hypr_monitors(&mon.to_string());
            let win = serde_json::json!({"address": "0x1", "at": [x, w], "size": [h, h],
                "pid": pid, "monitor": x, "fullscreen": fs, "class": name});
            let _ = parse_hypr_activewindow(&win.to_string());
            let _ = match_monitor(Some((x as i32, w as i32)), Some((h as u32, w as u32)), &list);
        }

        #[test]
        fn matching_never_panics(
            px in any::<i32>(), py in any::<i32>(), sw in any::<u32>(), sh in any::<u32>(),
            mw in 1u32..20000, mh in 1u32..20000, scale in 0.0f64..8.0,
        ) {
            let m = HyprMonitor { id: 0, name: "X".into(), description: String::new(),
                width: mw, height: mh, x: px, y: py, scale, focused: false };
            let _ = match_monitor(Some((px, py)), Some((sw, sh)), std::slice::from_ref(&m));
            let _ = match_monitor(None, Some((sw, sh)), std::slice::from_ref(&m));
        }

        #[test]
        fn token_updates_never_panic(
            key in ".{0,10}", tok in proptest::option::of(".{0,10}"), win in any::<bool>(),
        ) {
            let mut cfg = AppConfig::default();
            let kind = if win { PortalKind::Window } else { PortalKind::Monitor };
            update_tokens(&mut cfg, kind, &key, tok.as_deref());
            update_tokens(&mut cfg, kind, &key, None);
            prop_assert!(cfg.screencast_tokens.is_empty());
        }
    }
}
