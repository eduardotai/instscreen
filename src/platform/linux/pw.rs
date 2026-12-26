//! PipeWire plumbing shared by the Linux audio backends (playback, microphone, screen-share
//! capture, device and app enumeration).
//!
//! # Threads and lifecycle
//! Every PipeWire object (`MainLoopRc`, `ContextRc`, `CoreRc`, streams, proxies) is `!Send`, so
//! each backend owns one dedicated thread created by [`spawn_raw`] / [`spawn_loop`]. The thread
//! builds the main loop, context and core itself, attaches a `pipewire::channel` receiver whose
//! `Quit` command stops the loop, and registers a core `error` listener that also stops the loop
//! when the connection dies (so a daemon crash never leaves a thread hanging). Setup success or
//! failure travels back through a `sync_channel(1)` "ready" signal, so `start()` fails
//! synchronously like the WASAPI twin does; the wait is capped at [`READY_TIMEOUT`]. The body
//! closure keeps all PipeWire objects on its own stack, so they drop in reverse creation order
//! (links, listeners, streams, then core, context and loop) when the loop returns.
//! [`LoopHandle`]'s `Drop` sends `Quit` and joins.
//!
//! # Real-time safety
//! No stream uses `RT_PROCESS`: the `process` callbacks run on our own loop thread (lowered
//! priority via `prio::below_normal`), never on PipeWire's real-time data thread, so a slow
//! callback can at worst cause an xrun for our own stream. Even so, the callbacks follow RT
//! rules: no allocation (scratch buffers and frame pools are sized up front and clamped
//! instead of grown), no blocking (the mixer is taken with `try_lock` and silence is written on
//! contention; frames cross threads with `try_send` and are dropped and counted when full), no
//! I/O or logging.
//!
//! # One-shot queries
//! [`snapshot`] connects, does one registry round trip, collects nodes and ports and quits, with
//! a hard timeout; any failure yields an empty snapshot. It runs on the caller's thread and
//! never touches shared state.

use anyhow::{Result, anyhow, bail};
use pipewire as pw;
use pw::context::ContextRc;
use pw::core::CoreRc;
use pw::link::Link;
use pw::main_loop::MainLoopRc;
use pw::node::{Node, NodeListener};
use pw::properties::properties;
use pw::registry::{GlobalObject, RegistryRc};
use pw::spa;
use pw::stream::{Stream, StreamFlags, StreamRc};
use pw::types::ObjectType;
use spa::param::ParamType;
use spa::param::audio::{AudioFormat, AudioInfoRaw, MAX_CHANNELS};
use spa::pod::serialize::PodSerializer;
use spa::pod::{Object, Pod, Value};
use spa::utils::Direction;
use spa::utils::dict::DictRef;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Once};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::media::frames::FrameSlicer;
use crate::media::pwmatch::{Chan, NodeProps, Selector, node_matches, pair_ports, parse_channel};

/// How long `start()` waits for the PipeWire thread to connect before giving up.
const READY_TIMEOUT: Duration = Duration::from_secs(3);
/// Hard cap of a one-shot registry query.
const QUERY_TIMEOUT: Duration = Duration::from_millis(500);
/// Sample rate of every instscreen stream.
pub(crate) const RATE: u32 = 48_000;

pub(crate) fn init() {
    static INIT: Once = Once::new();
    INIT.call_once(pw::init);
}

/// Commands sent to a loop thread from the outside.
pub(crate) enum Cmd {
    Quit,
}

/// Handed to a loop body to signal "setup done" and enter the loop.
pub(crate) struct Runner<'a> {
    mainloop: &'a MainLoopRc,
    ready: SyncSender<Result<()>>,
}

impl Runner<'_> {
    /// Reports successful setup to `start()` and runs the loop until it is told to quit.
    pub(crate) fn run(self) {
        let _ = self.ready.send(Ok(()));
        self.mainloop.run();
    }
}

/// Spawns a thread with its own PipeWire main loop. `body` builds the streams and listeners,
/// then calls `runner.run()`; returning an `Err` before that fails `spawn_raw`. Returns the
/// join handle and the sender of the quit command.
pub(crate) fn spawn_raw<F>(
    name: &str,
    body: F,
) -> Result<(JoinHandle<()>, pw::channel::Sender<Cmd>)>
where
    F: FnOnce(&MainLoopRc, &CoreRc, Runner<'_>) -> Result<()> + Send + 'static,
{
    init();
    let (tx, rx) = pw::channel::channel::<Cmd>();
    let (ready_tx, ready_rx) = sync_channel::<Result<()>>(1);
    let label = name.to_string();
    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            crate::prio::below_normal("Audio");
            if let Err(e) = run_thread(rx, ready_tx.clone(), body) {
                // Before `run()` this is the start failure; after it, a late error worth logging.
                let _ = ready_tx.try_send(Err(anyhow!("{e:#}")));
                eprintln!("[{label}] parou: {e:#}");
            }
        })?;
    match ready_rx.recv_timeout(READY_TIMEOUT) {
        Ok(Ok(())) => Ok((thread, tx)),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(RecvTimeoutError::Timeout) => {
            // Detach: the thread quits as soon as it gets unstuck.
            let _ = tx.send(Cmd::Quit);
            bail!("o PipeWire não respondeu a tempo")
        }
        Err(RecvTimeoutError::Disconnected) => {
            let _ = thread.join();
            bail!("thread de áudio morreu")
        }
    }
}

fn run_thread<F>(
    rx: pw::channel::Receiver<Cmd>,
    ready: SyncSender<Result<()>>,
    body: F,
) -> Result<()>
where
    F: FnOnce(&MainLoopRc, &CoreRc, Runner<'_>) -> Result<()>,
{
    let mainloop = MainLoopRc::new(None).map_err(|e| anyhow!("PipeWire: laço principal: {e}"))?;
    let context =
        ContextRc::new(&mainloop, None).map_err(|e| anyhow!("PipeWire: contexto: {e}"))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| anyhow!("PipeWire indisponível: {e}"))?;
    let ml = mainloop.clone();
    let _quit = rx.attach(mainloop.loop_(), move |cmd| match cmd {
        Cmd::Quit => ml.quit(),
    });
    let ml = mainloop.clone();
    let _core_err = core
        .add_listener_local()
        .error(move |id, _seq, res, msg| {
            eprintln!("[pw] erro do núcleo (id {id}, {res}): {msg}");
            if id == pw::core::PW_ID_CORE {
                ml.quit();
            }
        })
        .register();
    body(
        &mainloop,
        &core,
        Runner {
            mainloop: &mainloop,
            ready,
        },
    )
}

/// A running loop thread; dropping it quits the loop and joins the thread.
pub(crate) struct LoopHandle {
    tx: pw::channel::Sender<Cmd>,
    thread: Option<JoinHandle<()>>,
}

impl LoopHandle {
    pub(crate) fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for LoopHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// [`spawn_raw`] with the quit/join lifecycle wrapped in a [`LoopHandle`].
pub(crate) fn spawn_loop<F>(name: &str, body: F) -> Result<LoopHandle>
where
    F: FnOnce(&MainLoopRc, &CoreRc, Runner<'_>) -> Result<()> + Send + 'static,
{
    let (thread, tx) = spawn_raw(name, body)?;
    Ok(LoopHandle {
        tx,
        thread: Some(thread),
    })
}

// ---------------------------------------------------------------------------------------------
// Registry: nodes, ports, one-shot snapshot
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub(crate) struct NodeInfo {
    pub id: u32,
    pub class: String,
    pub name: String,
    pub description: String,
    pub nick: String,
    pub props: NodeProps,
}

#[derive(Debug, Clone)]
pub(crate) struct PortInfo {
    pub id: u32,
    pub node: u32,
    pub out: bool,
    pub chan: Chan,
    pub monitor: bool,
}

pub(crate) enum Global {
    Node(NodeInfo),
    Port(PortInfo),
}

/// Everything the registry told us in one round trip.
#[derive(Debug, Clone, Default)]
pub(crate) struct Snapshot {
    pub nodes: Vec<NodeInfo>,
    pub ports: Vec<PortInfo>,
}

pub(crate) const CLASS_APP_OUT: &str = "Stream/Output/Audio";

fn get(props: &DictRef, key: &str) -> String {
    props.get(key).unwrap_or_default().to_string()
}

/// Fills missing or updated node identity fields (`binary`, `app_name`, `portal_app_id`, `pid`)
/// from a bound `Node`'s `info` properties (PipeWire's global advertisement omits process keys).
pub(crate) fn merge_node_prop_fields(
    dst: &mut NodeProps,
    binary: &str,
    app_name: &str,
    portal_app_id: &str,
    pid: Option<u32>,
) {
    if !binary.is_empty() {
        dst.binary = binary.to_string();
    }
    if !app_name.is_empty() {
        dst.app_name = app_name.to_string();
    }
    if !portal_app_id.is_empty() {
        dst.portal_app_id = portal_app_id.to_string();
    }
    if pid.is_some() {
        dst.pid = pid;
    }
}

fn merge_node_props(dst: &mut NodeProps, props: &DictRef) {
    merge_node_prop_fields(
        dst,
        props.get("application.process.binary").unwrap_or_default(),
        props.get("application.name").unwrap_or_default(),
        props
            .get("pipewire.access.portal.app_id")
            .unwrap_or_default(),
        props
            .get("application.process.id")
            .and_then(|s| s.parse().ok()),
    );
}

pub(crate) fn parse_global(g: &GlobalObject<&DictRef>) -> Option<Global> {
    let props = g.props?;
    match g.type_ {
        ObjectType::Node => Some(Global::Node(NodeInfo {
            id: g.id,
            class: get(props, "media.class"),
            name: get(props, "node.name"),
            description: get(props, "node.description"),
            nick: get(props, "node.nick"),
            props: NodeProps {
                binary: get(props, "application.process.binary"),
                app_name: get(props, "application.name"),
                portal_app_id: get(props, "pipewire.access.portal.app_id"),
                pid: props
                    .get("application.process.id")
                    .and_then(|s| s.parse().ok()),
            },
        })),
        ObjectType::Port => Some(Global::Port(PortInfo {
            id: g.id,
            node: props.get("node.id")?.parse().ok()?,
            out: props.get("port.direction") == Some("out"),
            chan: parse_channel(props.get("audio.channel").unwrap_or_default()),
            monitor: props.get("port.monitor") == Some("true"),
        })),
        _ => None,
    }
}

/// Connects, reads the registry once and returns nodes and ports; empty on any failure or after
/// [`QUERY_TIMEOUT`]. Safe to call from the UI thread.
pub(crate) fn snapshot() -> Snapshot {
    run_snapshot().unwrap_or_default()
}

fn run_snapshot() -> Result<Snapshot> {
    init();
    let mainloop = MainLoopRc::new(None).map_err(|e| anyhow!("{e}"))?;
    let context = ContextRc::new(&mainloop, None).map_err(|e| anyhow!("{e}"))?;
    let core = context.connect_rc(None).map_err(|e| anyhow!("{e}"))?;
    let registry = core.get_registry_rc().map_err(|e| anyhow!("{e}"))?;
    let snap: Rc<RefCell<Snapshot>> = Rc::default();
    let proxies: Rc<RefCell<Vec<(NodeListener, Node)>>> = Rc::default();
    let (sink, reg_bind, proxies_add) = (snap.clone(), registry.clone(), proxies.clone());
    let _reg = registry
        .add_listener_local()
        .global(move |g| match parse_global(g) {
            Some(Global::Node(n)) => {
                let id = n.id;
                let bind = n.class == CLASS_APP_OUT;
                sink.borrow_mut().nodes.push(n);
                if bind && let Ok(node) = reg_bind.bind::<Node, _>(g) {
                    let sink_info = sink.clone();
                    let listener = node
                        .add_listener_local()
                        .info(move |info| {
                            if let Some(props) = info.props()
                                && let Some(entry) =
                                    sink_info.borrow_mut().nodes.iter_mut().find(|n| n.id == id)
                            {
                                merge_node_props(&mut entry.props, props);
                            }
                        })
                        .register();
                    proxies_add.borrow_mut().push((listener, node));
                }
            }
            Some(Global::Port(p)) => sink.borrow_mut().ports.push(p),
            None => {}
        })
        .register();
    let done = Rc::new(Cell::new(false));
    // Two round-trips: first sync flushes initial globals (and binds each app Node); second sync
    // flushes the `info` events emitted by those bound Nodes so `binary`/`pid`/`portal_app_id`
    // are populated before returning.
    let pending = Rc::new(Cell::new(core.sync(0).map_err(|e| anyhow!("{e}"))?));
    let second_sync = Rc::new(Cell::new(false));
    let (ml, d, p_cell, s_cell, core_cb) = (
        mainloop.clone(),
        done.clone(),
        pending.clone(),
        second_sync.clone(),
        core.clone(),
    );
    let ml_err = mainloop.clone();
    let _core_l = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == p_cell.get() {
                if !s_cell.replace(true)
                    && let Ok(next) = core_cb.sync(0)
                {
                    p_cell.set(next);
                    return;
                }
                d.set(true);
                ml.quit();
            }
        })
        .error(move |id, _, _, _| {
            if id == pw::core::PW_ID_CORE {
                ml_err.quit();
            }
        })
        .register();
    let ml_t = mainloop.clone();
    let timer = mainloop.loop_().add_timer(move |_| ml_t.quit());
    let _ = timer.update_timer(Some(QUERY_TIMEOUT), None);
    mainloop.run();
    // Drop bound node listeners/proxies before returning (and before `core`/`mainloop`).
    proxies.borrow_mut().clear();
    if !done.get() {
        bail!("PipeWire não respondeu");
    }
    let out = snap.borrow().clone();
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Stream helpers
// ---------------------------------------------------------------------------------------------

/// Serialized `EnumFormat` pod: F32LE 48 kHz with the given channel positions.
pub(crate) fn format_pod(positions: &[u32]) -> Result<Vec<u8>> {
    if positions.is_empty() || positions.len() > MAX_CHANNELS {
        bail!("número de canais inválido");
    }
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(positions.len() as u32);
    let mut pos = [0u32; MAX_CHANNELS];
    pos[..positions.len()].copy_from_slice(positions);
    info.set_position(pos);
    let obj = Value::Object(Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    });
    let (cursor, _) = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &obj)
        .map_err(|e| anyhow!("pod de formato: {e:?}"))?;
    Ok(cursor.into_inner())
}

/// Channel positions of an interleaved layout: mono, or front left/right.
pub(crate) fn positions(channels: u32) -> Vec<u32> {
    if channels == 1 {
        vec![spa::sys::SPA_AUDIO_CHANNEL_MONO]
    } else {
        vec![
            spa::sys::SPA_AUDIO_CHANNEL_FL,
            spa::sys::SPA_AUDIO_CHANNEL_FR,
        ]
    }
}

/// Connects `stream` with a fixed F32LE 48 kHz format.
pub(crate) fn connect_stream(
    stream: &Stream,
    direction: Direction,
    flags: StreamFlags,
    channels: u32,
) -> Result<()> {
    let bytes = format_pod(&positions(channels))?;
    let pod = Pod::from_bytes(&bytes).ok_or_else(|| anyhow!("pod de formato inválido"))?;
    stream
        .connect(direction, None, flags, &mut [pod])
        .map_err(|e| anyhow!("conectar o stream: {e}"))
}

/// Decodes little-endian f32 samples in segments of at most `scratch.len()` floats (rounded down
/// to a multiple of `multiple` so a segment never splits a sample frame) and hands each segment
/// to `f`. Allocation-free.
pub(crate) fn for_each_f32(
    bytes: &[u8],
    scratch: &mut [f32],
    multiple: usize,
    mut f: impl FnMut(&[f32]),
) {
    let multiple = multiple.max(1);
    let step = scratch.len() / multiple * multiple;
    if step == 0 {
        return;
    }
    for seg in bytes.chunks(step * 4) {
        let n = seg.len() / 4;
        for (d, s) in scratch[..n].iter_mut().zip(seg.as_chunks::<4>().0) {
            *d = f32::from_le_bytes(*s);
        }
        f(&scratch[..n]);
    }
}

// ---------------------------------------------------------------------------------------------
// Capture tap: capture stream -> exact frames over a bounded, pooled channel
// ---------------------------------------------------------------------------------------------

/// Frames in flight between the PipeWire thread and the consumer (also the pool size).
/// 20 ms frames between the PipeWire thread and the encoder. 3 = 60 ms; extras are
/// dropped (and counted) instead of adding audible delay behind video.
const POOL: usize = 3;
/// Floats decoded per `process` segment: one 8192-frame stereo quantum.
const SCRATCH: usize = 8192 * 2;

/// What a capture stream records and how it is wired.
pub(crate) struct CaptureSpec {
    /// Base of the unique `node.name`.
    pub node_name: &'static str,
    pub role: &'static str,
    /// Channels of the stream (1 = mono, 2 = stereo FL/FR).
    pub channels: u32,
    /// Sample frames per delivered frame (480 = 10 ms, 960 = 20 ms) and channels delivered.
    pub frame_samples: usize,
    pub out_channels: usize,
    /// `target.object` (a `node.name`); `None` = the default source.
    pub target: Option<String>,
    /// Capture what a sink plays (its monitor) instead of a microphone.
    pub capture_sink: bool,
    /// Link only the streams this selector accepts, by hand, instead of auto-connecting.
    pub link: Option<Selector>,
}

struct CapCtx {
    slicer: FrameSlicer,
    scratch: Vec<f32>,
    in_ch: usize,
    free: Receiver<Vec<f32>>,
    out: SyncSender<Vec<f32>>,
    dropped: Arc<AtomicU64>,
}

/// Receives exact frames from a capture stream running on its own PipeWire thread.
pub(crate) struct CaptureTap {
    // Field order matters: the loop thread is joined before the channels go away.
    lp: LoopHandle,
    frames: Receiver<Vec<f32>>,
    pool: SyncSender<Vec<f32>>,
    dropped: Arc<AtomicU64>,
}

impl CaptureTap {
    pub(crate) fn recv_timeout(&self, d: Duration) -> Result<Vec<f32>, RecvTimeoutError> {
        self.frames.recv_timeout(d)
    }

    /// Gives a consumed frame back to the pool (dropped silently if the pool is full).
    pub(crate) fn recycle(&self, frame: Vec<f32>) {
        let _ = self.pool.try_send(frame);
    }

    /// Frames lost because the consumer was too slow.
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Relaxed)
    }

    /// Has the PipeWire thread exited (daemon gone)?
    pub(crate) fn is_dead(&self) -> bool {
        self.lp.is_finished()
    }
}

static TAP_SEQ: AtomicU32 = AtomicU32::new(0);

/// Starts the capture thread; fails synchronously when PipeWire is unavailable.
pub(crate) fn start_capture(spec: CaptureSpec) -> Result<CaptureTap> {
    let frame_len = spec.frame_samples * spec.out_channels;
    let (out_tx, out_rx) = sync_channel::<Vec<f32>>(POOL);
    let (pool_tx, pool_rx) = sync_channel::<Vec<f32>>(POOL);
    for _ in 0..POOL {
        pool_tx
            .try_send(Vec::with_capacity(frame_len))
            .map_err(|_| anyhow!("pool de quadros"))?;
    }
    let dropped = Arc::new(AtomicU64::new(0));
    let ctx = CapCtx {
        slicer: FrameSlicer::new(
            spec.channels as usize,
            spec.out_channels,
            spec.frame_samples,
        ),
        scratch: vec![0.0; SCRATCH],
        in_ch: spec.channels as usize,
        free: pool_rx,
        out: out_tx,
        dropped: dropped.clone(),
    };
    let node_name = format!("{}-{}", spec.node_name, TAP_SEQ.fetch_add(1, Relaxed));
    let thread_name = format!("instscreen-pw-{}", spec.node_name);
    let lp = spawn_loop(&thread_name, move |_mainloop, core, runner| {
        let mut props = properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => spec.role,
            *pw::keys::NODE_LATENCY => format!("{}/{RATE}", spec.frame_samples),
            *pw::keys::NODE_NAME => node_name.as_str(),
            *pw::keys::APP_NAME => "instScreen",
        };
        if spec.capture_sink {
            props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
        }
        if let Some(t) = &spec.target {
            props.insert(*pw::keys::TARGET_OBJECT, t.as_str());
        }
        let manual = spec.link.is_some();
        if manual {
            props.insert(*pw::keys::NODE_AUTOCONNECT, "false");
        }
        // Declared in this order so they drop in reverse: links, listener, stream.
        let stream = StreamRc::new(core.clone(), &node_name, props)
            .map_err(|e| anyhow!("criar o stream de captura: {e}"))?;
        let _listener = stream
            .add_local_listener_with_user_data(ctx)
            .param_changed(|_, ctx: &mut CapCtx, id, pod| {
                if id != ParamType::Format.as_raw() {
                    return;
                }
                let mut info = AudioInfoRaw::new();
                if let Some(pod) = pod
                    && info.parse(pod).is_ok()
                {
                    ctx.in_ch = (info.channels() as usize).max(1);
                    ctx.slicer.set_input_channels(ctx.in_ch);
                }
            })
            .process(capture_process)
            .register()
            .map_err(|e| anyhow!("ouvir o stream de captura: {e}"))?;
        let flags = if manual {
            StreamFlags::MAP_BUFFERS
        } else {
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS
        };
        connect_stream(&stream, Direction::Input, flags, spec.channels)?;
        let _links = match spec.link {
            Some(sel) => Some(LinkManager::attach(core, sel, node_name.clone())?),
            None => None,
        };
        runner.run();
        Ok(())
    })?;
    Ok(CaptureTap {
        lp,
        frames: out_rx,
        pool: pool_tx,
        dropped,
    })
}

/// Runs on the loop thread for every captured buffer: decode, re-slice into frames, hand off.
fn capture_process(stream: &Stream, ctx: &mut CapCtx) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let Some(data) = buffer.datas_mut().first_mut() else {
        return;
    };
    let (off, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
    let Some(bytes) = data.data() else { return };
    let end = off.saturating_add(size).min(bytes.len());
    let bytes = &bytes[off.min(end)..end];
    let CapCtx {
        slicer,
        scratch,
        in_ch,
        free,
        out,
        dropped,
    } = ctx;
    for_each_f32(bytes, scratch, *in_ch, |samples| {
        slicer.push(samples, |frame| match free.try_recv() {
            Ok(mut v) => {
                v.clear();
                v.extend_from_slice(frame); // capacity reserved up front: no allocation
                if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) = out.try_send(v)
                {
                    dropped.fetch_add(1, Relaxed);
                }
            }
            Err(_) => {
                dropped.fetch_add(1, Relaxed);
            }
        });
    });
}

// ---------------------------------------------------------------------------------------------
// Link manager: per-app capture by linking matching app streams into our stream
// ---------------------------------------------------------------------------------------------

struct Linker {
    /// Bound app-node proxies + listeners (dropped BEFORE `core`).
    node_proxies: HashMap<u32, (NodeListener, Node)>,
    /// (output port, input port) -> (app node, link proxy). Only links WE created.
    links: HashMap<(u32, u32), (u32, Link)>,
    core: CoreRc,
    selector: Selector,
    own_pid: u32,
    my_name: String,
    my_node: Option<u32>,
    apps: HashMap<u32, NodeProps>,
    ports: HashMap<u32, PortInfo>,
    failed: HashSet<(u32, u32)>,
}

impl Linker {
    fn on_global(&mut self, g: Global) {
        match g {
            Global::Node(n) => {
                if n.name == self.my_name {
                    self.my_node = Some(n.id);
                } else if n.class == CLASS_APP_OUT {
                    self.apps.insert(n.id, n.props);
                }
            }
            Global::Port(p) => {
                self.ports.insert(p.id, p);
            }
        }
        self.reconcile();
    }

    fn on_node_info(&mut self, id: u32, props: &DictRef) {
        if let Some(entry) = self.apps.get_mut(&id) {
            merge_node_props(entry, props);
            self.reconcile();
        }
    }

    fn on_remove(&mut self, id: u32) {
        self.node_proxies.remove(&id);
        if self.my_node == Some(id) {
            self.my_node = None;
            self.drop_links(|_, _, _| true);
        } else if self.apps.remove(&id).is_some() {
            self.ports.retain(|_, p| p.node != id);
            self.drop_links(|node, _, _| node == id);
        } else if self.ports.remove(&id).is_some() {
            self.drop_links(|_, o, i| o == id || i == id);
        }
    }

    fn drop_links(&mut self, pred: impl Fn(u32, u32, u32) -> bool) {
        let gone: Vec<(u32, u32)> = self
            .links
            .iter()
            .filter(|((o, i), (node, _))| pred(*node, *o, *i))
            .map(|(k, _)| *k)
            .collect();
        for k in gone {
            if let Some((_, link)) = self.links.remove(&k) {
                // The server may already have removed it with its node: errors are fine.
                let _ = self.core.destroy_object(link);
            }
            self.failed.remove(&k);
        }
    }

    /// Links every matching app stream's output ports into our input ports; never touches links
    /// that other clients made.
    fn reconcile(&mut self) {
        let Some(me) = self.my_node else { return };
        let ins: Vec<(u32, Chan)> = self
            .ports
            .values()
            .filter(|p| p.node == me && !p.out)
            .map(|p| (p.id, p.chan))
            .collect();
        if ins.is_empty() {
            return;
        }
        let mut wanted: Vec<(u32, u32, u32)> = Vec::new();
        let mut matched_nodes: HashSet<u32> = HashSet::new();
        for (&node, props) in &self.apps {
            if !node_matches(props, &self.selector, self.own_pid) {
                continue;
            }
            matched_nodes.insert(node);
            let outs: Vec<(u32, Chan)> = self
                .ports
                .values()
                .filter(|p| p.node == node && p.out && !p.monitor)
                .map(|p| (p.id, p.chan))
                .collect();
            wanted.extend(
                pair_ports(&outs, &ins)
                    .into_iter()
                    .map(|(o, i)| (node, o, i)),
            );
        }
        // Drop any link whose app node stopped matching after bound `Node::info` populated
        // `application.process.id` / `binary` (e.g., our own `instscreen-playback` node).
        self.drop_links(|node, _, _| !matched_nodes.contains(&node));
        for (node, out_port, in_port) in wanted {
            let key = (out_port, in_port);
            if self.links.contains_key(&key) || self.failed.contains(&key) {
                continue;
            }
            let created = self.core.create_object::<Link>(
                "link-factory",
                &properties! {
                    *pw::keys::LINK_OUTPUT_NODE => node.to_string(),
                    *pw::keys::LINK_OUTPUT_PORT => out_port.to_string(),
                    *pw::keys::LINK_INPUT_NODE => me.to_string(),
                    *pw::keys::LINK_INPUT_PORT => in_port.to_string(),
                    *pw::keys::OBJECT_LINGER => "false",
                },
            );
            match created {
                Ok(link) => {
                    self.links.insert(key, (node, link));
                }
                Err(e) => {
                    eprintln!("[audio] não consegui ligar {out_port} -> {in_port}: {e}");
                    self.failed.insert(key);
                }
            }
        }
    }
}

/// Keeps the registry listener (and with it the links) alive. Drops listener first, then links.
struct LinkManager {
    _listener: pw::registry::Listener,
    _registry: RegistryRc,
    _state: Rc<RefCell<Linker>>,
}

impl LinkManager {
    fn attach(core: &CoreRc, selector: Selector, my_name: String) -> Result<Self> {
        let registry = core
            .get_registry_rc()
            .map_err(|e| anyhow!("registro do PipeWire: {e}"))?;
        let state = Rc::new(RefCell::new(Linker {
            node_proxies: HashMap::new(),
            links: HashMap::new(),
            core: core.clone(),
            selector,
            own_pid: std::process::id(),
            my_name,
            my_node: None,
            apps: HashMap::new(),
            ports: HashMap::new(),
            failed: HashSet::new(),
        }));
        let (add, rem, reg_bind) = (state.clone(), state.clone(), registry.clone());
        let listener = registry
            .add_listener_local()
            .global(move |g| {
                if let Some(parsed) = parse_global(g) {
                    let bind_id = match &parsed {
                        Global::Node(n) if n.class == CLASS_APP_OUT => Some(n.id),
                        _ => None,
                    };
                    add.borrow_mut().on_global(parsed);
                    if let Some(id) = bind_id
                        && let Ok(node) = reg_bind.bind::<Node, _>(g)
                    {
                        let state_info = add.clone();
                        let nl = node
                            .add_listener_local()
                            .info(move |info| {
                                if let Some(props) = info.props() {
                                    state_info.borrow_mut().on_node_info(id, props);
                                }
                            })
                            .register();
                        add.borrow_mut().node_proxies.insert(id, (nl, node));
                    }
                }
            })
            .global_remove(move |id| rem.borrow_mut().on_remove(id))
            .register();
        Ok(Self {
            _listener: listener,
            _registry: registry,
            _state: state,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    #[test]
    fn decodes_in_segments_that_keep_sample_frames_whole() {
        let data: Vec<f32> = (0..10).map(|i| i as f32).collect();
        let mut scratch = [0f32; 5]; // multiple of 2 -> segments of 4
        let mut segs: Vec<Vec<f32>> = Vec::new();
        for_each_f32(&le(&data), &mut scratch, 2, |s| segs.push(s.to_vec()));
        assert_eq!(segs.len(), 3);
        assert!(segs[..2].iter().all(|s| s.len() == 4));
        assert_eq!(segs.concat(), data);
    }

    #[test]
    fn ignores_a_trailing_partial_sample() {
        let mut bytes = le(&[1.0, 2.0]);
        bytes.extend_from_slice(&[0xAA, 0xBB]);
        let mut scratch = [0f32; 8];
        let mut got = Vec::new();
        for_each_f32(&bytes, &mut scratch, 1, |s| got.extend_from_slice(s));
        assert_eq!(got, [1.0, 2.0]);
    }

    #[test]
    fn tiny_scratch_does_not_loop_forever() {
        let mut scratch = [0f32; 1];
        let mut called = false;
        for_each_f32(&le(&[1.0, 2.0]), &mut scratch, 2, |_| called = true);
        assert!(!called);
    }

    #[test]
    fn format_pod_serializes() {
        assert!(Pod::from_bytes(&format_pod(&positions(1)).unwrap()).is_some());
        assert!(Pod::from_bytes(&format_pod(&positions(2)).unwrap()).is_some());
        assert!(format_pod(&[]).is_err());
    }

    /// Live smoke (needs a PipeWire daemon): `cargo test pw_smoke -- --ignored --nocapture`.
    /// Plays ~1 s of silence, checks the node appears and disappears.
    #[test]
    #[ignore = "needs a running PipeWire daemon"]
    fn pw_smoke_playback_silence() {
        let has = || {
            snapshot()
                .nodes
                .iter()
                .any(|n| n.name == "instscreen-playback")
        };
        assert!(!has());
        let pb = crate::playback::Playback::start(
            Arc::new(AtomicU32::new(1.0f32.to_bits())),
            crate::playback::STREAM,
        )
        .expect("start playback");
        std::thread::sleep(Duration::from_millis(1000));
        assert!(has(), "playback node should be visible");
        drop(pb);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!has(), "playback node should be gone after drop");
    }

    #[test]
    fn merge_node_prop_fields_populates_process_identity_for_matching() {
        let mut p = NodeProps {
            binary: String::new(),
            app_name: "instscreen-playback".into(),
            portal_app_id: String::new(),
            pid: None,
        };
        let sel = Selector::Exclude {
            names: vec!["discord".into()],
            pids: vec![],
            discord: true,
        };
        // Before bound Node::info arrives, pid is None so own-PID exclusion cannot fire.
        assert!(node_matches(&p, &sel, 4242));
        merge_node_prop_fields(&mut p, "instscreen", "", "", Some(4242));
        assert_eq!(p.binary, "instscreen");
        assert_eq!(p.app_name, "instscreen-playback");
        assert_eq!(p.pid, Some(4242));
        // Once Node::info populates pid, own-PID exclusion prevents capturing our own playback.
        assert!(!node_matches(&p, &sel, 4242));
    }

    /// Live smoke: a `pw-cat` child plays silence; a per-app capture must link it and receive
    /// frames; afterwards no instscreen node may remain.
    #[test]
    #[ignore = "needs a running PipeWire daemon and pw-cat"]
    fn pw_smoke_app_capture_links() {
        let mut child = std::process::Command::new("timeout")
            .args([
                "3",
                "pw-cat",
                "-p",
                "--rate",
                "48000",
                "--channels",
                "2",
                "--format",
                "f32",
                "--raw",
                "/dev/zero",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn pw-cat");
        std::thread::sleep(Duration::from_millis(500));
        let tap = start_capture(CaptureSpec {
            node_name: "instscreen-smoke",
            role: "Music",
            channels: 2,
            frame_samples: 960,
            out_channels: 2,
            target: None,
            capture_sink: false,
            link: Some(Selector::Include {
                names: vec!["pw-cat".into()],
                pids: vec![],
            }),
        })
        .expect("start capture");
        let mut got = 0;
        let t0 = std::time::Instant::now();
        while got < 5 && t0.elapsed() < Duration::from_secs(2) {
            if let Ok(f) = tap.recv_timeout(Duration::from_millis(100)) {
                assert_eq!(f.len(), 1920);
                got += 1;
                tap.recycle(f);
            }
        }
        let linked = snapshot()
            .nodes
            .iter()
            .any(|n| n.name.starts_with("instscreen-smoke"));
        drop(tap);
        let _ = child.kill();
        let _ = child.wait();
        std::thread::sleep(Duration::from_millis(300));
        assert!(linked);
        assert!(got >= 5, "frames received: {got}");
        assert!(
            !snapshot()
                .nodes
                .iter()
                .any(|n| n.name.starts_with("instscreen-smoke"))
        );
    }
}
