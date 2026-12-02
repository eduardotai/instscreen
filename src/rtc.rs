//! WebRTC fan-out: one str0m `Rtc` per viewer, all fed from the SAME encoded frames (D6).
//! Media goes P2P (DTLS-SRTP); nothing passes through a server (N7).

use anyhow::{Context, Result, anyhow, bail};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::ops::Deref;
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

/// Minimum per-viewer bitrate; below this a new viewer is refused (CP4, M4.7).
pub const MIN_KBPS: u32 = 1500;
/// Cap queued video frames per peer (2 frames ≈ 33 ms at 60 fps) so latency never piles up.
const MAX_QUEUED_VIDEO: usize = 2;
/// Max unsent bytes / age in str0m's SendQueue before dropping inter-frames to stay low-latency.
const MAX_SEND_QUEUE_BYTES: usize = 180_000;
const MAX_SEND_QUEUE_AGE: Duration = Duration::from_millis(100);
/// UDP send/receive kernel buffer size for WebRTC sockets (prevents Windows 64 KB drops on IDR bursts).
const WEBRTC_UDP_BUF_BYTES: i32 = 512 * 1024;

/// Recycled incoming UDP packet buffer (zero heap allocations per datagram in steady state).
pub struct PacketBuf {
    buf: Vec<u8>,
    pool: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Deref for PacketBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.buf
    }
}

impl Drop for PacketBuf {
    fn drop(&mut self) {
        let mut buf = std::mem::take(&mut self.buf);
        if buf.capacity() >= 2048
            && let Ok(mut p) = self.pool.lock()
            && p.len() < 64
        {
            buf.clear();
            p.push(buf);
        }
    }
}

/// Tunes a Windows UDP socket for low-latency high-throughput media:
/// 1. Expands `SO_SNDBUF`/`SO_RCVBUF` so IDR keyframes and multi-peer bursts never drop in the kernel.
/// 2. Disables `SIO_UDP_CONNRESET` so an ICMP Port Unreachable from one peer never aborts `recv_from`.
pub(crate) fn tune_udp_socket(sock: &UdpSocket, buf_bytes: i32) {
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
        fn WSAIoctl(
            s: usize,
            dw_io_control_code: u32,
            lpv_in_buffer: *const u8,
            cb_in_buffer: u32,
            lpv_out_buffer: *mut u8,
            cb_out_buffer: u32,
            lpcb_bytes_returned: *mut u32,
            lp_overlapped: *mut std::ffi::c_void,
            lp_completion_routine: *const std::ffi::c_void,
        ) -> i32;
    }
    const SOL_SOCKET: i32 = 0xffff;
    const SO_SNDBUF: i32 = 0x1001;
    const SO_RCVBUF: i32 = 0x1002;
    const SIO_UDP_CONNRESET: u32 = 0x9800_000C;

    let raw = sock.as_raw_socket() as usize;
    let disable: u32 = 0; // FALSE
    let mut returned: u32 = 0;
    unsafe {
        let _ = setsockopt(
            raw,
            SOL_SOCKET,
            SO_SNDBUF,
            (&buf_bytes as *const i32).cast(),
            std::mem::size_of::<i32>() as i32,
        );
        let _ = setsockopt(
            raw,
            SOL_SOCKET,
            SO_RCVBUF,
            (&buf_bytes as *const i32).cast(),
            std::mem::size_of::<i32>() as i32,
        );
        let _ = WSAIoctl(
            raw,
            SIO_UDP_CONNRESET,
            (&disable as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
            std::ptr::null(),
        );
    }
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct PeerInfo {
    pub id: u64,
    pub name: String,
    pub connected: bool,
    /// "IPv6 direto", "IPv4 (hole punch)", "rede local"...
    pub route: String,
    pub rtt_ms: Option<u32>,
    pub bwe_kbps: Option<u32>,
    pub loss_pct: Option<f32>,
    pub sent_kbps: u32,
}

enum Msg {
    Packet {
        data: PacketBuf,
        source: SocketAddr,
        dest: SocketAddr,
    },
    Video(Arc<[u8]>, i64, bool),
    Audio(Arc<[u8]>, u64),
    Close,
}

struct Peer {
    tx: Sender<Msg>,
    info: Arc<Mutex<PeerInfo>>,
    queued_video: Arc<AtomicUsize>,
    needs_kf: Arc<AtomicBool>,
}

/// Callbacks from peers back into the session (keyframe requests).
pub type KeyframeFn = Arc<dyn Fn() + Send + Sync>;

pub struct Hub {
    peers: Mutex<Vec<Peer>>,
    /// Lock-free peer count so 60 fps video and 50 Hz audio skip locking/allocating with 0 viewers.
    peer_count: AtomicUsize,
    /// In-flight `accept_offer` calls (closes admission TOCTOU race during STUN gathering).
    joining: AtomicUsize,
    /// Names kicked this session: refused on (auto-)reconnect.
    banned: Mutex<Vec<String>>,
    /// Private: only names the streamer accepted get in; the others wait in `pending`.
    pub private: AtomicBool,
    allowed: Mutex<Vec<String>>,
    /// Names knocking (and when they last asked): their viewer asks again every few seconds.
    pending: Mutex<Vec<(String, Instant)>>,
    next_id: AtomicU64,
    pub max_peers: Mutex<usize>,
    /// Upload budget in kbps (0 = unknown, rely on BWE only).
    pub upload_kbps: Mutex<u32>,
    pub preset_kbps: Mutex<u32>,
    on_keyframe: KeyframeFn,
    qpc: QpcClock,
}

fn has_name(list: &[String], name: &str) -> bool {
    list.iter().any(|n| n.eq_ignore_ascii_case(name))
}

struct JoinGuard<'a>(&'a AtomicUsize, bool);
impl Drop for JoinGuard<'_> {
    fn drop(&mut self) {
        if self.1 {
            self.0.fetch_sub(1, Relaxed);
        }
    }
}

impl Hub {
    pub fn new(
        preset_kbps: u32,
        upload_kbps: u32,
        max_peers: usize,
        on_keyframe: KeyframeFn,
    ) -> Arc<Self> {
        Arc::new(Self {
            peers: Mutex::new(Vec::new()),
            peer_count: AtomicUsize::new(0),
            joining: AtomicUsize::new(0),
            banned: Mutex::new(Vec::new()),
            private: Default::default(),
            allowed: Mutex::new(Vec::new()),
            pending: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            max_peers: Mutex::new(max_peers),
            upload_kbps: Mutex::new(upload_kbps),
            preset_kbps: Mutex::new(preset_kbps),
            on_keyframe,
            qpc: QpcClock::new(),
        })
    }

    pub fn peers(&self) -> Vec<PeerInfo> {
        self.peers
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.info.lock().unwrap().clone())
            .collect()
    }

    pub fn len(&self) -> usize {
        self.peer_count.load(Relaxed)
    }

    /// Number of connected peers without cloning `PeerInfo` structs.
    pub fn connected_count(&self) -> usize {
        if self.peer_count.load(Relaxed) == 0 {
            return 0;
        }
        self.peers
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.info.lock().unwrap().connected)
            .count()
    }

    /// Bitrate the encoder should use now (D6, D8).
    pub fn target_kbps(&self) -> u32 {
        let peers = self.peers();
        let bwes: Vec<Option<u32>> = peers
            .iter()
            .filter(|p| p.connected)
            .map(|p| p.bwe_kbps)
            .collect();
        target_kbps(
            *self.preset_kbps.lock().unwrap(),
            &bwes,
            *self.upload_kbps.lock().unwrap(),
            bwes.len(),
        )
    }

    pub fn kick(&self, id: u64) {
        let mut kicked = Vec::new();
        {
            let mut peers = self.peers.lock().unwrap();
            peers.retain(|p| {
                let info = p.info.lock().unwrap();
                let keep = info.id != id;
                if !keep {
                    kicked.push(info.name.clone());
                    let _ = p.tx.send(Msg::Close);
                }
                keep
            });
            self.peer_count.store(peers.len(), Relaxed);
        }
        if !kicked.is_empty() {
            let mut allowed = self.allowed.lock().unwrap();
            let mut banned = self.banned.lock().unwrap();
            for name in kicked {
                allowed.retain(|n| !n.eq_ignore_ascii_case(&name));
                if !has_name(&banned, &name) {
                    banned.push(name);
                }
            }
        }
    }

    /// Private stream and `name` not accepted yet: keeps them in the waiting list and returns
    /// what their viewer shows while it asks again. None: let them in.
    pub fn knock(&self, name: &str) -> Option<String> {
        let name = clean_name(name);
        // Refused or kicked: accept_offer turns them away with the reason.
        if !self.private.load(Relaxed)
            || has_name(&self.allowed.lock().unwrap(), &name)
            || has_name(&self.banned.lock().unwrap(), &name)
        {
            return None;
        }
        let mut p = self.pending.lock().unwrap();
        p.retain(|(n, t)| !n.eq_ignore_ascii_case(&name) && t.elapsed() < Duration::from_secs(10));
        if p.len() < 20 {
            p.push((name, Instant::now()));
        }
        Some("Aguardando quem transmite aceitar você…".into())
    }

    /// Who is waiting to get in (a viewer that stopped asking for 10 s gave up).
    pub fn pending(&self) -> Vec<String> {
        let mut p = self.pending.lock().unwrap();
        p.retain(|(_, t)| t.elapsed() < Duration::from_secs(10));
        p.iter().map(|(n, _)| n.clone()).collect()
    }

    /// Accept (they get in on their next ask) or refuse (they are told, and stay out).
    pub fn answer(&self, name: &str, accept: bool) {
        self.pending
            .lock()
            .unwrap()
            .retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        let list = if accept { &self.allowed } else { &self.banned };
        let mut g = list.lock().unwrap();
        if !has_name(&g, name) {
            g.push(name.to_string());
        }
    }

    /// Public or private. Going private keeps whoever is already watching.
    pub fn set_private(&self, on: bool) {
        if on {
            let names = self.peers().into_iter().map(|p| p.name);
            let mut g = self.allowed.lock().unwrap();
            for n in names {
                if !has_name(&g, &n) {
                    g.push(n);
                }
            }
        }
        self.private.store(on, Relaxed);
    }

    pub fn close_all(&self) {
        let mut peers = self.peers.lock().unwrap();
        for p in peers.drain(..) {
            let _ = p.tx.send(Msg::Close);
        }
        self.peer_count.store(0, Relaxed);
    }

    /// Same encoded access unit to every peer: one encode, zero extra copies (D6).
    pub fn send_video(&self, data: Arc<[u8]>, capture_time_100ns: i64, keyframe: bool) {
        if self.peer_count.load(Relaxed) == 0 {
            return;
        }
        let mut peers = self.peers.lock().unwrap();
        peers.retain(|p| {
            if !keyframe && p.queued_video.load(Relaxed) >= MAX_QUEUED_VIDEO {
                p.needs_kf.store(true, Relaxed);
                return true;
            }
            p.queued_video.fetch_add(1, Relaxed);
            if p.tx
                .send(Msg::Video(data.clone(), capture_time_100ns, keyframe))
                .is_err()
            {
                p.queued_video.fetch_sub(1, Relaxed);
                false
            } else {
                true
            }
        });
        self.peer_count.store(peers.len(), Relaxed);
    }

    /// Opus packet; `rtp_time` in 48 kHz units.
    pub fn send_audio(&self, data: &[u8], rtp_time: u64) {
        if self.peer_count.load(Relaxed) == 0 {
            return;
        }
        let mut peers = self.peers.lock().unwrap();
        if peers.is_empty() {
            self.peer_count.store(0, Relaxed);
            return;
        }
        let data: Arc<[u8]> = Arc::from(data);
        peers.retain(|p| p.tx.send(Msg::Audio(data.clone(), rtp_time)).is_ok());
        self.peer_count.store(peers.len(), Relaxed);
    }

    /// Takes a browser SDP offer (JSON `{type, sdp}`), returns the answer JSON. Spawns the peer.
    pub fn accept_offer(self: &Arc<Self>, offer_json: &str, name: &str) -> Result<String> {
        let clean = clean_name(name);
        if has_name(&self.banned.lock().unwrap(), &clean) {
            bail!("Quem transmite removeu ou recusou você nesta transmissão.");
        }
        // Atomically reserve a slot before slow STUN gathering so concurrent offers cannot exceed max_peers.
        let mut guard = {
            let peers = self.peers.lock().unwrap();
            let active = peers.len() + self.joining.load(Relaxed);
            if let Some(reason) = admission(
                active,
                *self.max_peers.lock().unwrap(),
                *self.upload_kbps.lock().unwrap(),
            ) {
                bail!(reason);
            }
            self.joining.fetch_add(1, Relaxed);
            JoinGuard(&self.joining, true)
        };
        let offer: SdpOffer = serde_json::from_str(offer_json).context("oferta SDP inválida")?;
        let preset = *self.preset_kbps.lock().unwrap();
        // Give the pacer 2x headroom so IDR keyframes flush in ~15 ms instead of ~200 ms, while
        // keeping minimum at ZERO so static desktop scenes don't spam padding.
        let pacer_kbps = (preset.saturating_mul(2)).max(12_000) as u64;
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .enable_bwe(Some(Bitrate::kbps(pacer_kbps)))
            .set_stats_interval(Some(Duration::from_secs(1)))
            .build(Instant::now());
        rtc.bwe()
            .set_bitrate(Bitrate::ZERO, Bitrate::kbps(pacer_kbps));

        let sockets = gather_candidates(&mut rtc)?;
        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|e| anyhow!("SDP: {e}"))?;
        let answer_json = serde_json::to_string(&answer)?;

        let id = self.next_id.fetch_add(1, Relaxed);
        let info = Arc::new(Mutex::new(PeerInfo {
            id,
            name: clean,
            ..Default::default()
        }));
        let queued_video = Arc::new(AtomicUsize::new(0));
        let needs_kf = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel::<Msg>();
        let sockets: Vec<Arc<UdpSocket>> = sockets.into_iter().map(Arc::new).collect();
        {
            let tx = tx.clone();
            spawn_udp_readers(&sockets, move |data, source, dest| {
                tx.send(Msg::Packet { data, source, dest }).is_ok()
            })?;
        }
        // Register the peer before spawning so fast exit cleanup can never miss it.
        {
            let mut peers = self.peers.lock().unwrap();
            peers.push(Peer {
                tx,
                info: info.clone(),
                queued_video: queued_video.clone(),
                needs_kf: needs_kf.clone(),
            });
            self.peer_count.store(peers.len(), Relaxed);
            guard.1 = false;
            self.joining.fetch_sub(1, Relaxed);
        }
        let hub = Arc::downgrade(self);
        let info2 = info.clone();
        let kf = self.on_keyframe.clone();
        let qpc = self.qpc;
        if let Err(e) = std::thread::Builder::new()
            .name("instscreen-peer".into())
            .spawn(move || {
                crate::prio::below_normal("Network");
                let started = Instant::now();
                if let Err(e) = run_peer(
                    rtc,
                    sockets,
                    rx,
                    info2.clone(),
                    kf,
                    qpc,
                    queued_video,
                    needs_kf,
                ) {
                    eprintln!("[peer {id}] encerrado: {e:#}");
                }
                let i = info2.lock().unwrap().clone();
                log_connection(i.connected, &i.route, started.elapsed());
                if let Some(h) = hub.upgrade() {
                    let mut peers = h.peers.lock().unwrap();
                    peers.retain(|p| p.info.lock().unwrap().id != id);
                    h.peer_count.store(peers.len(), Relaxed);
                }
            })
        {
            let mut peers = self.peers.lock().unwrap();
            peers.retain(|p| p.info.lock().unwrap().id != id);
            self.peer_count.store(peers.len(), Relaxed);
            return Err(e.into());
        }
        Ok(answer_json)
    }
}

/// Binds one socket per usable interface and adds host + server-reflexive candidates to `rtc`.
/// Shared by the host (answerer) and the native viewer (offerer).
pub fn gather_candidates(rtc: &mut Rtc) -> Result<Vec<UdpSocket>> {
    let sockets = bind_sockets()?;
    // STUN all IPv4-behind-NAT sockets in parallel (each waits up to 700 ms).
    let srflx: Vec<Option<SocketAddr>> = std::thread::scope(|sc| {
        let hs: Vec<_> = sockets
            .iter()
            .map(|s| {
                sc.spawn(move || {
                    let local = s.local_addr().ok()?;
                    // IPv4 behind NAT/CGNAT: learn the public mapping (IPv6 global addresses need none).
                    if local.is_ipv4() && is_private_or_cgnat(local.ip()).0 {
                        crate::stun::public_addr(s, Duration::from_millis(700))
                            .filter(|p| *p != local)
                    } else {
                        None
                    }
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().ok().flatten()).collect()
    });
    for (s, public) in sockets.iter().zip(srflx) {
        let local = s.local_addr()?;
        if let Ok(c) = Candidate::host(local, "udp") {
            rtc.add_local_candidate(c);
        }
        if let Some(public) = public {
            if let Ok(c) = Candidate::server_reflexive(public, local, "udp") {
                rtc.add_local_candidate(c);
            }
        }
    }
    Ok(sockets)
}

/// One reader thread per socket; `on_packet(data, source, dest)` returning false stops it.
/// A reader also stops once it holds the last reference to its socket (peer gone).
/// Recycles 2 KB buffers across packets so steady-state UDP reads perform zero heap allocations.
pub fn spawn_udp_readers(
    sockets: &[Arc<UdpSocket>],
    on_packet: impl Fn(PacketBuf, SocketAddr, SocketAddr) -> bool + Clone + Send + 'static,
) -> Result<()> {
    let pool: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::with_capacity(64)));
    for s in sockets {
        let s = s.clone();
        let on_packet = on_packet.clone();
        let pool = pool.clone();
        std::thread::Builder::new()
            .name("instscreen-udp".into())
            .spawn(move || {
                let dest = match s.local_addr() {
                    Ok(a) => a,
                    Err(_) => return,
                };
                let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
                let mut cur = vec![0u8; 2048];
                loop {
                    match s.recv_from(&mut cur) {
                        Ok((n, source)) => {
                            cur.truncate(n);
                            let mut next = pool
                                .lock()
                                .ok()
                                .and_then(|mut p| p.pop())
                                .unwrap_or_else(|| Vec::with_capacity(2048));
                            next.resize(2048, 0);
                            let pkt = PacketBuf {
                                buf: std::mem::replace(&mut cur, next),
                                pool: pool.clone(),
                            };
                            if !on_packet(pkt, source, dest) {
                                return;
                            }
                        }
                        // Timeouts, and on Windows ICMP port-unreachable (WSAECONNRESET): keep going.
                        Err(_) => {
                            if Arc::strong_count(&s) == 1 {
                                return;
                            }
                        }
                    }
                }
            })?;
    }
    Ok(())
}

/// min(preset, worst connected peer's BWE, 70% of upload / N), never below min(MIN_KBPS/2, preset).
pub fn target_kbps(preset: u32, bwes: &[Option<u32>], upload: u32, n: usize) -> u32 {
    let floor = (MIN_KBPS / 2).min(preset);
    let mut t = preset;
    for b in bwes.iter().flatten() {
        t = t.min((*b).max(floor));
    }
    if upload > 0 && n > 0 {
        let cap = (upload as u64 * 7 / 10 / n as u64).min(u32::MAX as u64) as u32;
        t = t.min(cap);
    }
    t.max(floor)
}

pub fn admission(n: usize, max: usize, upload: u32) -> Option<String> {
    if n >= max {
        return Some(format!("A sala está cheia ({max} viewers)."));
    }
    if upload > 0 && (upload as u64 * 7 / 10 / (n as u64 + 1)) < MIN_KBPS as u64 {
        return Some("O upload de quem transmite não comporta mais um viewer.".into());
    }
    None
}

/// Local-only connection log for METRICS M2.1 (success rate in real use). No names, no IPs (N9).
fn log_connection(connected: bool, route: &str, dur: Duration) {
    use std::io::Write;
    let Some(dir) =
        std::env::var_os("APPDATA").map(|a| std::path::PathBuf::from(a).join("instScreen"))
    else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("connections.csv");
    let new = !path.exists();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        if new {
            let _ = writeln!(f, "unix_time,connected,route,seconds");
        }
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "{ts},{},{},{}", connected as u8, route, dur.as_secs());
    }
}

fn clean_name(n: &str) -> String {
    let n: String = n.chars().filter(|c| !c.is_control()).take(24).collect();
    if n.trim().is_empty() {
        "Amigo".into()
    } else {
        n.trim().to_string()
    }
}

/// (is private/link-local/CGNAT, is NOT public)
fn is_private_or_cgnat(ip: IpAddr) -> (bool, bool) {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            let cgnat = o[0] == 100 && (64..128).contains(&o[1]);
            let p = v.is_private() || v.is_link_local() || cgnat || v.is_loopback();
            (p, p)
        }
        IpAddr::V6(v) => {
            let global = (v.segments()[0] & 0xe000) == 0x2000;
            (!global, !global)
        }
    }
}

/// Virtual host-only adapters (WSL, Hyper-V, VirtualBox, VMware, Docker) rarely carry real peer
/// routes and multiply idle UDP reader threads per peer. Skip them when real interfaces exist.
fn is_virtual_iface(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.contains("vethernet")
        || n.contains("wsl")
        || n.contains("hyper-v")
        || n.contains("virtualbox")
        || n.contains("vmware")
        || n.contains("docker")
}

/// One UDP socket per usable local address (so str0m knows the exact local candidate).
fn bind_sockets() -> Result<Vec<UdpSocket>> {
    let mut primary = Vec::new();
    let mut fallback = Vec::new();
    let mut seen_ips = Vec::new();
    for iface in if_addrs::get_if_addrs().unwrap_or_default() {
        let ip = iface.ip();
        if ip.is_loopback() || seen_ips.contains(&ip) {
            continue;
        }
        match ip {
            IpAddr::V4(v) if v.is_link_local() => continue,
            IpAddr::V6(v) if (v.segments()[0] & 0xe000) != 0x2000 => continue, // only global IPv6
            _ => {}
        }
        seen_ips.push(ip);
        if is_virtual_iface(&iface.name) {
            fallback.push(ip);
        } else {
            primary.push(ip);
        }
    }
    let ips = if primary.is_empty() { fallback } else { primary };
    let mut out = Vec::new();
    for ip in ips {
        if let Ok(s) = UdpSocket::bind(SocketAddr::new(ip, 0)) {
            tune_udp_socket(&s, WEBRTC_UDP_BUF_BYTES);
            out.push(s);
        }
    }
    if out.is_empty() {
        bail!("nenhuma interface de rede disponível");
    }
    Ok(out)
}

/// Maps capture timestamps (QPC, 100 ns) to `Instant`.
#[derive(Clone, Copy)]
struct QpcClock {
    base_instant: Instant,
    base_100ns: i64,
}

impl QpcClock {
    fn new() -> Self {
        Self {
            base_instant: Instant::now(),
            base_100ns: qpc_now_100ns(),
        }
    }
    fn instant(&self, t_100ns: i64) -> Instant {
        let d = t_100ns - self.base_100ns;
        if d >= 0 {
            self.base_instant + Duration::from_nanos(d as u64 * 100)
        } else {
            self.base_instant
                .checked_sub(Duration::from_nanos((-d) as u64 * 100))
                .unwrap_or(self.base_instant)
        }
    }
}

pub fn qpc_now_100ns() -> i64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    static FREQ: OnceLock<i64> = OnceLock::new();
    let f = *FREQ.get_or_init(|| {
        let mut freq = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut freq);
        }
        freq.max(1)
    });
    let mut c = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
    }
    (c as i128 * 10_000_000 / f as i128) as i64
}

pub(crate) fn pick_pt(rtc: &mut Rtc, mid: Mid, codec: Codec) -> Option<Pt> {
    let w = rtc.writer(mid)?;
    let mut best: Option<(i32, Pt)> = None;
    for p in w.payload_params() {
        let s = p.spec();
        if s.codec != codec {
            continue;
        }
        let mut score = 0;
        if codec == Codec::H264 {
            if s.format.packetization_mode == Some(1) {
                score += 2;
            }
            // Our stream is Baseline: prefer a constrained-baseline / baseline profile.
            if let Some(pl) = s.format.profile_level_id {
                if pl >> 16 == 0x42 {
                    score += 1;
                }
            }
        }
        if best.map(|(b, _)| score > b).unwrap_or(true) {
            best = Some((score, p.pt()));
        }
    }
    best.map(|(_, pt)| pt)
}

#[allow(clippy::too_many_arguments)]
fn run_peer(
    mut rtc: Rtc,
    sockets: Vec<Arc<UdpSocket>>,
    rx: Receiver<Msg>,
    info: Arc<Mutex<PeerInfo>>,
    on_keyframe: KeyframeFn,
    qpc: QpcClock,
    queued_video: Arc<AtomicUsize>,
    needs_kf: Arc<AtomicBool>,
) -> Result<()> {
    let sock_map: Vec<(SocketAddr, Arc<UdpSocket>)> = sockets
        .into_iter()
        .filter_map(|s| s.local_addr().ok().map(|a| (a, s)))
        .collect();
    let mut video: Option<(Mid, Pt)> = None;
    let mut audio: Option<(Mid, Pt)> = None;
    let mut connected = false;
    let mut awaiting_kf = false;
    let mut disconnected_at: Option<Instant> = None;
    let mut last_kf = Instant::now() - Duration::from_secs(10);
    let mut sent_bytes = 0u64;
    let mut sent_mark = (Instant::now(), 0u64);
    let started = Instant::now();
    loop {
        let timeout = loop {
            match rtc.poll_output()? {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    if let Some((_, s)) = sock_map.iter().find(|(a, _)| *a == t.source) {
                        let _ = s.send_to(&t.contents, t.destination);
                    }
                }
                Output::Event(e) => match e {
                    Event::Connected => {
                        connected = true;
                        disconnected_at = None;
                        info.lock().unwrap().connected = true;
                        on_keyframe();
                    }
                    Event::MediaAdded(m) => {
                        if m.kind == MediaKind::Video {
                            video = pick_pt(&mut rtc, m.mid, Codec::H264).map(|pt| (m.mid, pt));
                        } else {
                            audio = pick_pt(&mut rtc, m.mid, Codec::Opus).map(|pt| (m.mid, pt));
                        }
                    }
                    Event::KeyframeRequest(_) => {
                        if last_kf.elapsed() > Duration::from_millis(500) {
                            last_kf = Instant::now();
                            on_keyframe();
                        }
                    }
                    Event::EgressBitrateEstimate(
                        BweKind::Twcc { estimate, .. } | BweKind::Remb { estimate, .. },
                    ) => {
                        info.lock().unwrap().bwe_kbps = Some((estimate.as_u64() / 1000) as u32);
                    }
                    Event::PeerStats(s) => {
                        let mut i = info.lock().unwrap();
                        if let Some(pair) = &s.selected_candidate_pair {
                            if let Some(rtt) = pair.current_round_trip_time {
                                i.rtt_ms = Some(rtt.as_millis() as u32);
                            }
                            i.route = route_label(pair.local.addr, pair.remote.addr);
                        }
                        if let Some(rtt) = s.rtt {
                            i.rtt_ms = Some(rtt.as_millis() as u32);
                        }
                        i.loss_pct = s.egress_loss_fraction.map(|f| f * 100.0);
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        disconnected_at.get_or_insert_with(Instant::now);
                    }
                    Event::IceConnectionStateChange(
                        IceConnectionState::Connected | IceConnectionState::Completed,
                    ) => {
                        disconnected_at = None;
                    }
                    _ => {}
                },
            }
        };
        if !connected && started.elapsed() > Duration::from_secs(30) {
            bail!("não conectou em 30 s");
        }
        if disconnected_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(4)) {
            bail!("conexão perdida");
        }
        if connected && needs_kf.swap(false, Relaxed) && last_kf.elapsed() > Duration::from_millis(500)
        {
            last_kf = Instant::now();
            on_keyframe();
        }
        let now = Instant::now();
        if now >= timeout {
            rtc.handle_input(Input::Timeout(now))?;
            continue;
        }
        let wait = timeout
            .saturating_duration_since(now)
            .min(Duration::from_millis(250));
        let first = match rx.recv_timeout(wait) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        let now = Instant::now();
        if first.is_none() {
            rtc.handle_input(Input::Timeout(now))?;
        } else {
            let mut next = first;
            let mut batch = 0usize;
            while let Some(msg) = next {
                match msg {
                    Msg::Packet { data, source, dest } => {
                        if let Ok(contents) = (&*data).try_into() {
                            let input = Input::Receive(
                                now,
                                Receive {
                                    proto: Protocol::Udp,
                                    source,
                                    destination: dest,
                                    contents,
                                },
                            );
                            if rtc.accepts(&input) {
                                rtc.handle_input(input)?;
                            }
                        }
                    }
                    Msg::Video(data, t, keyframe) => {
                        queued_video.fetch_sub(1, Relaxed);
                        if let (true, Some((mid, pt))) = (connected, video) {
                            // Guard against SendQueue bufferbloat: str0m's SendQueue is unbounded,
                            // so if unsent packets exceed 100 ms or 180 KB, shed inter-frames and
                            // wait for a fresh keyframe once the queue drains.
                            let congested = rtc
                                .direct_api()
                                .stream_tx_by_mid(mid, None)
                                .and_then(|s| s.queue_info())
                                .is_some_and(|q| {
                                    q.byte_size() > MAX_SEND_QUEUE_BYTES
                                        || q.first_unsent().is_some_and(|t0| {
                                            now.saturating_duration_since(t0) > MAX_SEND_QUEUE_AGE
                                        })
                                });
                            if congested && !keyframe {
                                awaiting_kf = true;
                                needs_kf.store(true, Relaxed);
                            } else if awaiting_kf && !keyframe {
                                needs_kf.store(true, Relaxed);
                            } else if let Some(w) = rtc.writer(mid) {
                                awaiting_kf = false;
                                sent_bytes += data.len() as u64;
                                let rtp = MediaTime::from_90khz((t.max(0) as u64) * 9 / 1000);
                                w.playout_delay(MediaTime::ZERO, MediaTime::ZERO).write(
                                    pt,
                                    qpc.instant(t),
                                    rtp,
                                    data,
                                )?;
                            }
                        }
                    }
                    Msg::Audio(data, rtp_time) => {
                        if let (true, Some((mid, pt))) = (connected, audio)
                            && let Some(w) = rtc.writer(mid)
                        {
                            sent_bytes += data.len() as u64;
                            w.write(
                                pt,
                                now,
                                MediaTime::new(rtp_time, str0m::media::Frequency::FORTY_EIGHT_KHZ),
                                data,
                            )?;
                        }
                    }
                    Msg::Close => {
                        rtc.disconnect();
                        while let Ok(out) = rtc.poll_output() {
                            match out {
                                Output::Transmit(t) => {
                                    if let Some((_, s)) =
                                        sock_map.iter().find(|(a, _)| *a == t.source)
                                    {
                                        let _ = s.send_to(&t.contents, t.destination);
                                    }
                                }
                                Output::Timeout(_) => break,
                                Output::Event(_) => {}
                            }
                        }
                        return Ok(());
                    }
                }
                batch += 1;
                if batch >= 32 {
                    break;
                }
                next = rx.try_recv().ok();
            }
        }
        if sent_mark.0.elapsed() >= Duration::from_secs(1) {
            let dt = sent_mark.0.elapsed().as_secs_f64();
            info.lock().unwrap().sent_kbps =
                ((sent_bytes - sent_mark.1) as f64 * 8.0 / 1000.0 / dt) as u32;
            sent_mark = (Instant::now(), sent_bytes);
        }
    }
}

pub fn route_label(local: SocketAddr, remote: SocketAddr) -> String {
    let (remote_private, _) = is_private_or_cgnat(remote.ip());
    match (local.is_ipv6(), remote_private) {
        (true, _) => "IPv6 direto".into(),
        (false, true) => "rede local".into(),
        (false, false) => "IPv4 (hole punch)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bitrate_rule() {
        assert_eq!(target_kbps(6000, &[], 0, 0), 6000);
        assert_eq!(target_kbps(6000, &[Some(9000), Some(3000)], 0, 2), 3000); // worst peer wins
        assert_eq!(target_kbps(6000, &[None], 20000, 4), 3500); // 70% of 20 Mbps / 4
        assert_eq!(target_kbps(6000, &[Some(100)], 0, 1), MIN_KBPS / 2); // floor
        assert_eq!(target_kbps(400, &[Some(100)], 0, 1), 400); // custom preset below MIN_KBPS/2
        assert_eq!(target_kbps(6000, &[None], 10_000_000, 1), 6000); // no u32 overflow on huge upload
    }
    #[test]
    fn admission_rule() {
        assert!(admission(5, 5, 0).is_some());
        assert!(admission(2, 5, 0).is_none());
        assert!(admission(3, 5, 8000).is_some()); // 5.6 Mbps / 4 = 1.4 < 1.5
        assert!(admission(2, 5, 8000).is_none()); // 5.6 / 3 = 1.87
    }
    #[test]
    fn names() {
        assert_eq!(clean_name("  "), "Amigo");
        assert_eq!(clean_name("a\u{7}b"), "ab");
        assert_eq!(clean_name(&"x".repeat(50)).len(), 24);
    }
    #[test]
    fn udp_tune_and_qpc_monotonic() {
        let s = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        tune_udp_socket(&s, 256 * 1024);
        let t0 = qpc_now_100ns();
        let t1 = qpc_now_100ns();
        assert!(t1 >= t0, "QPC moved backward: {t0} -> {t1}");
    }
}
