//! WebRTC fan-out: one str0m `Rtc` per viewer, all fed from the SAME encoded frames (D6).
//! LAN stays DTLS-SRTP P2P. Internet viewers use Cloudflare Realtime from the first one when
//! the SFU is up; that hop is SFrame-encrypted so the SFU never sees video. P2P is the fallback.

use anyhow::{Context, Result, anyhow, bail};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::ops::Deref;
#[cfg(windows)]
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use str0m::bwe::BweKind;
use str0m::change::{SdpAnswer, SdpOffer};
use str0m::format::Codec;
use str0m::media::{Direction, MediaKind, MediaTime, Mid, Pt};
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
#[cfg(windows)]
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

/// Linux twin of the Windows tuning: enlarges `SO_SNDBUF`/`SO_RCVBUF` (the kernel clamps to
/// `net.core.wmem_max`/`rmem_max`, which is fine). There is no `SIO_UDP_CONNRESET` equivalent to
/// disable: Linux only reports ICMP errors on *connected* UDP sockets, and ours are unconnected,
/// so a peer's Port Unreachable never aborts `recv_from`.
#[cfg(target_os = "linux")]
pub(crate) fn tune_udp_socket(sock: &UdpSocket, buf_bytes: i32) {
    use std::os::fd::AsRawFd;
    for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        // SAFETY: valid fd borrowed from `sock`; the option value is a live i32 of the stated size.
        unsafe {
            let _ = libc::setsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                opt,
                (&buf_bytes as *const i32).cast(),
                std::mem::size_of::<i32>() as libc::socklen_t,
            );
        }
    }
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct PeerInfo {
    pub id: u64,
    pub name: String,
    pub connected: bool,
    /// "IPv6 direto", "IPv4 (hole punch)", "rede local", "relé cifrado"...
    pub route: String,
    /// `"direct"` (P2P) or `"relay"` (SFrame through the SFU).
    #[serde(default)]
    pub delivery: String,
    pub rtt_ms: Option<u32>,
    pub bwe_kbps: Option<u32>,
    pub loss_pct: Option<f32>,
    pub sent_kbps: u32,
}

/// Host viewer-list / native watcher label for the SFrame SFU path (self-hosted VPS, not Cloudflare Realtime).
pub const RELAY_ROUTE: &str = "relé cifrado";

enum Msg {
    Packet {
        data: PacketBuf,
        source: SocketAddr,
        dest: SocketAddr,
    },
    Video(Arc<[u8]>, i64, bool),
    /// Opus packet, RTP time (48 kHz), capture time (QPC 100 ns — same clock as video).
    Audio(Arc<[u8]>, u64, i64),
    Close,
}

struct Peer {
    tx: Sender<Msg>,
    info: Arc<Mutex<PeerInfo>>,
    queued_video: Arc<AtomicUsize>,
    queued_audio: Arc<AtomicUsize>,
    needs_kf: Arc<AtomicBool>,
    /// SFU publisher: frames are SFrame-encrypted before write. Hidden from the viewer list.
    sframe: bool,
}

#[derive(Default)]
struct SfuCtl {
    signal_url: String,
    room: String,
    token: String,
    ready: bool,
    publisher_up: bool,
    starting: bool,
    switch_new: bool,
    /// Unit-test stub so `handle_offer` can return a minted play SDP without a live Worker.
    #[cfg(test)]
    play_session: Option<serde_json::Value>,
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
    sfu: Mutex<SfuCtl>,
    cryptor: Mutex<Option<crate::media::e2ee::FrameCryptor>>,
    sframe_ctr: AtomicU64,
    relay_viewers: Mutex<Vec<PeerInfo>>,
}

pub(crate) fn has_name(list: &[String], name: &str) -> bool {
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
            sfu: Mutex::new(SfuCtl::default()),
            cryptor: Mutex::new(None),
            sframe_ctr: AtomicU64::new(1),
            relay_viewers: Mutex::new(Vec::new()),
        })
    }

    pub fn configure_sfu(&self, signal_url: String, room: String, token: String) {
        {
            let mut g = self.sfu.lock().unwrap();
            g.signal_url = signal_url;
            g.room = room;
            g.token = token.clone();
        }
        *self.cryptor.lock().unwrap() = Some(crate::media::e2ee::FrameCryptor::new(&token));
    }

    pub fn wants_relay(&self) -> bool {
        self.sfu.lock().unwrap().switch_new
    }

    pub fn note_relay_viewer(&self, name: &str) {
        let name = clean_name(name);
        let mut list = self.relay_viewers.lock().unwrap();
        if let Some(existing) = list.iter_mut().find(|p| p.name.eq_ignore_ascii_case(&name)) {
            existing.connected = true;
            existing.route = RELAY_ROUTE.into();
            existing.delivery = "relay".into();
            return;
        }
        let id = self.next_id.fetch_add(1, Relaxed);
        list.push(PeerInfo {
            id,
            name,
            connected: true,
            route: RELAY_ROUTE.into(),
            delivery: "relay".into(),
            ..Default::default()
        });
    }

    /// Mint a subscriber session on the signaling Worker (host-side). The browser viewer
    /// never needs to `POST /r/:room/sfu` — Opera/adblock/CORS often block that fetch
    /// even when encrypted signaling (WebSocket or MQTT) already succeeded.
    pub fn mint_play_session(&self) -> Result<serde_json::Value> {
        #[cfg(test)]
        {
            if let Some(v) = self.sfu.lock().unwrap().play_session.clone() {
                return Ok(v);
            }
        }
        let (signal_url, room, token) = {
            let g = self.sfu.lock().unwrap();
            (g.signal_url.clone(), g.room.clone(), g.token.clone())
        };
        if signal_url.is_empty() || room.is_empty() {
            bail!("relé sem sala");
        }
        crate::sfu::mint_play(&signal_url, &room, &token)
    }

    pub fn mint_answer_session(
        &self,
        session_id: &str,
        answer: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        #[cfg(test)]
        {
            if self.sfu.lock().unwrap().play_session.is_some() {
                return Ok(serde_json::json!({ "ok": true }));
            }
        }
        let (signal_url, room, token) = {
            let g = self.sfu.lock().unwrap();
            (g.signal_url.clone(), g.room.clone(), g.token.clone())
        };
        if signal_url.is_empty() || room.is_empty() {
            bail!("relé sem sala");
        }
        crate::sfu::mint_answer(&signal_url, &room, &token, session_id, answer)
    }

    /// If the plan says so, start publishing to the SFU. Uses the last `/health` probe,
    /// and re-probes when the SFU was not ready yet so the first viewer can still relay.
    pub fn maybe_publish_sfu(self: &Arc<Self>, n_after: usize, fallback: bool) {
        if !self.sfu.lock().unwrap().ready {
            self.refresh_sfu_health();
        }
        let ready = self.sfu.lock().unwrap().ready;
        let p = crate::media::hybrid::plan(n_after, ready);
        if p.switch_new {
            self.sfu.lock().unwrap().switch_new = true;
        }
        if p.publish || (fallback && crate::media::hybrid::ice_fail_relay(ready)) {
            self.start_sfu_publisher();
        }
    }

    /// Wait until the SFU publisher is up, or until setup has clearly failed / timed out.
    /// Used so `{relay:true}` is only returned when the viewer can actually play.
    pub fn wait_sfu_publisher(&self, timeout: Duration) -> bool {
        let start = Instant::now();
        loop {
            {
                let g = self.sfu.lock().unwrap();
                if g.publisher_up {
                    return true;
                }
                if !g.starting {
                    return false;
                }
            }
            if start.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    pub fn refresh_sfu_health(&self) {
        let url = self.sfu.lock().unwrap().signal_url.clone();
        if url.is_empty() {
            return;
        }
        if let Ok((sfu, budget)) = crate::sfu::probe_sfu(&url) {
            self.sfu.lock().unwrap().ready = sfu && budget;
        }
    }

    fn start_sfu_publisher(self: &Arc<Self>) {
        {
            let mut g = self.sfu.lock().unwrap();
            if g.publisher_up || g.starting || !g.ready || g.signal_url.is_empty() {
                return;
            }
            g.starting = true;
        }
        let hub = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("instscreen-sfu".into())
            .spawn(move || {
                if let Err(e) = run_sfu_publisher(&hub) {
                    eprintln!("[sfu] publicação: {e:#}");
                }
                hub.sfu.lock().unwrap().starting = false;
            });
    }

    pub fn peers(&self) -> Vec<PeerInfo> {
        let mut out: Vec<PeerInfo> = self
            .peers
            .lock()
            .unwrap()
            .iter()
            .filter(|p| !p.sframe)
            .map(|p| p.info.lock().unwrap().clone())
            .collect();
        out.extend(self.relay_viewers.lock().unwrap().iter().cloned());
        out
    }

    pub fn len(&self) -> usize {
        let rtc = self
            .peers
            .lock()
            .unwrap()
            .iter()
            .filter(|p| !p.sframe)
            .count();
        rtc + self.relay_viewers.lock().unwrap().len()
    }

    /// Bitrate the encoder should use now (D6, D8).
    pub fn target_kbps(&self) -> u32 {
        let peers = self.peers();
        let fanout = self.sfu.lock().unwrap().publisher_up;
        let bwes: Vec<Option<u32>> = peers
            .iter()
            .filter(|p| p.connected && p.delivery != "relay")
            .map(|p| p.bwe_kbps)
            .collect();
        let n = if fanout { 1 } else { bwes.len() };
        let upload =
            crate::media::hybrid::admission_upload_kbps(*self.upload_kbps.lock().unwrap(), fanout);
        target_kbps(*self.preset_kbps.lock().unwrap(), &bwes, upload, n)
    }

    #[cfg(test)]
    pub(crate) fn is_allowed(&self, name: &str) -> bool {
        has_name(&self.allowed.lock().unwrap(), name)
    }

    #[cfg(test)]
    pub(crate) fn is_banned(&self, name: &str) -> bool {
        has_name(&self.banned.lock().unwrap(), name)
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
        self.relay_viewers.lock().unwrap().retain(|p| {
            if p.id == id {
                kicked.push(p.name.clone());
                false
            } else {
                true
            }
        });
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
        Some("Esperando seu amigo aceitar você…".into())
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
        self.relay_viewers.lock().unwrap().clear();
    }

    /// Same encoded access unit to every peer: one encode, zero extra copies (D6).
    /// SFU peers get a SFrame-protected copy; P2P peers get the clear Annex-B (DTLS-SRTP).
    pub fn send_video(&self, data: Arc<[u8]>, capture_time_100ns: i64, keyframe: bool) {
        if self.peer_count.load(Relaxed) == 0 {
            return;
        }
        let cryptor = self.cryptor.lock().unwrap().clone();
        let mut sfu_payload: Option<Option<Arc<[u8]>>> = None;
        let mut request_kf = false;
        let mut peers = self.peers.lock().unwrap();
        peers.retain(|p| {
            if !keyframe && p.queued_video.load(Relaxed) >= MAX_QUEUED_VIDEO {
                p.needs_kf.store(true, Relaxed);
                return true;
            }
            let payload = if p.sframe {
                let Some(c) = cryptor.as_ref() else {
                    return true;
                };
                let enc = sfu_payload.get_or_insert_with(|| {
                    let n = self.sframe_ctr.fetch_add(1, Relaxed);
                    crate::media::e2ee::protect_annex_b(c, &data, n).map(Arc::from)
                });
                let Some(buf) = enc.as_ref() else {
                    // Fail closed: never transmit unencrypted video; wait for a fresh keyframe.
                    p.needs_kf.store(true, Relaxed);
                    request_kf = true;
                    return true;
                };
                buf.clone()
            } else {
                data.clone()
            };
            p.queued_video.fetch_add(1, Relaxed);
            if p.tx
                .send(Msg::Video(payload, capture_time_100ns, keyframe))
                .is_err()
            {
                p.queued_video.fetch_sub(1, Relaxed);
                false
            } else {
                true
            }
        });
        self.peer_count.store(peers.len(), Relaxed);
        drop(peers);
        if request_kf {
            (self.on_keyframe)();
        }
    }

    /// Opus packet; `rtp_time` in 48 kHz units, `capture_time_100ns` on the same QPC
    /// timeline as video so RTCP SR / abs-capture-time can lip-sync.
    pub fn send_audio(&self, data: &[u8], rtp_time: u64, capture_time_100ns: i64) {
        if self.peer_count.load(Relaxed) == 0 {
            return;
        }
        let mut peers = self.peers.lock().unwrap();
        if peers.is_empty() {
            self.peer_count.store(0, Relaxed);
            return;
        }
        let cryptor = self.cryptor.lock().unwrap().clone();
        let data: Arc<[u8]> = Arc::from(data);
        let mut sfu_payload: Option<Arc<[u8]>> = None;
        peers.retain(|p| {
            if !crate::media::audio::accept_audio_enqueue(p.queued_audio.load(Relaxed)) {
                return true;
            }
            let payload = if p.sframe {
                let Some(c) = cryptor.as_ref() else {
                    return true;
                };
                sfu_payload
                    .get_or_insert_with(|| {
                        let n = self.sframe_ctr.fetch_add(1, Relaxed);
                        Arc::from(crate::media::e2ee::protect_opus(c, &data, n))
                    })
                    .clone()
            } else {
                data.clone()
            };
            p.queued_audio.fetch_add(1, Relaxed);
            if p.tx
                .send(Msg::Audio(payload, rtp_time, capture_time_100ns))
                .is_ok()
            {
                true
            } else {
                p.queued_audio.fetch_sub(1, Relaxed);
                false
            }
        });
        self.peer_count.store(peers.len(), Relaxed);
    }

    /// Takes a browser SDP offer (JSON `{type, sdp}`), returns the answer JSON. Spawns the peer.
    pub fn accept_offer(self: &Arc<Self>, offer_json: &str, name: &str) -> Result<String> {
        let clean = clean_name(name);
        if has_name(&self.banned.lock().unwrap(), &clean) {
            bail!("Quem transmite não liberou sua entrada nesta transmissão.");
        }
        // Atomically reserve a slot before slow STUN gathering so concurrent offers cannot exceed max_peers.
        let mut guard = {
            let viewers = self.len();
            let active = viewers + self.joining.load(Relaxed);
            let fanout = self.sfu.lock().unwrap().publisher_up;
            let upload = crate::media::hybrid::admission_upload_kbps(
                *self.upload_kbps.lock().unwrap(),
                fanout,
            );
            if let Some(reason) = admission(active, *self.max_peers.lock().unwrap(), upload) {
                bail!(reason);
            }
            self.joining.fetch_add(1, Relaxed);
            JoinGuard(&self.joining, true)
        };
        let offer: SdpOffer = serde_json::from_str(offer_json).context("oferta SDP inválida")?;
        // No BWE: its pacer queues up to ~2 s when the encoder overshoots the estimate. We prefer loss to lag.
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .enable_bwe(None)
            .set_stats_interval(Some(Duration::from_secs(1)))
            .build(Instant::now());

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
            delivery: "direct".into(),
            ..Default::default()
        }));
        let queued_video = Arc::new(AtomicUsize::new(0));
        let queued_audio = Arc::new(AtomicUsize::new(0));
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
                queued_audio: queued_audio.clone(),
                needs_kf: needs_kf.clone(),
                sframe: false,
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
                    queued_audio,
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
    // STUN all usable sockets in parallel (returns on first reply; max 1500 ms).
    // IPv4 learns the NAT/CGNAT mapping; IPv6 discovers NAT66/NPTv6 mappings if present.
    let srflx: Vec<Option<SocketAddr>> = std::thread::scope(|sc| {
        let hs: Vec<_> = sockets
            .iter()
            .map(|s| {
                sc.spawn(move || {
                    let local = s.local_addr().ok()?;
                    if local.is_ipv4() && !is_private_or_cgnat(local.ip()).0 {
                        return None;
                    }
                    crate::stun::public_addr(s, Duration::from_millis(1500)).filter(|p| *p != local)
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
        if let Some(public) = public
            && let Ok(c) = Candidate::server_reflexive(public, local, "udp")
        {
            rtc.add_local_candidate(c);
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

/// Guard against `str0m` SendQueue bufferbloat: returns `(should_send, request_kf)` and updates `awaiting_kf`.
pub(crate) fn shed_video_frame(
    congested: bool,
    keyframe: bool,
    awaiting_kf: &mut bool,
) -> (bool, bool) {
    if congested && !keyframe {
        *awaiting_kf = true;
        (false, true)
    } else if *awaiting_kf && !keyframe {
        (false, true)
    } else {
        *awaiting_kf = false;
        (true, false)
    }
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
        return Some(format!(
            "A transmissão está cheia (até {max} pessoas). Tente de novo quando alguém sair."
        ));
    }
    if upload > 0 && (upload as u64 * 7 / 10 / (n as u64 + 1)) < MIN_KBPS as u64 {
        return Some("A internet de quem transmite não aguenta mais uma pessoa agora.".into());
    }
    None
}

/// Local-only connection log for METRICS M2.1 (success rate in real use). No names, no IPs (N9).
fn log_connection(connected: bool, route: &str, dur: Duration) {
    use std::io::Write;
    let dir = crate::platform::paths::data_dir();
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
        let line = format!("{ts},{},{},{}\n", connected as u8, route, dur.as_secs());
        let _ = f.write_all(line.as_bytes());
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
    let ips = if primary.is_empty() {
        fallback
    } else {
        primary
    };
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

/// Monotonic capture/pacing clock in 100 ns units (QPC on Windows, CLOCK_MONOTONIC on Linux).
pub fn qpc_now_100ns() -> i64 {
    crate::platform::clock::now_100ns()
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
            if let Some(pl) = s.format.profile_level_id
                && pl >> 16 == 0x42
            {
                score += 1;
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
    queued_audio: Arc<AtomicUsize>,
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
    // Kick str0m's ICE agent immediately (poll_timeout stays None until the first Timeout input,
    // which otherwise stalls ICE connectivity checks for the full 1 s stats interval).
    rtc.handle_input(Input::Timeout(started))?;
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
        if connected
            && needs_kf.swap(false, Relaxed)
            && last_kf.elapsed() > Duration::from_millis(500)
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
                            let (send_now, req_kf) =
                                shed_video_frame(congested, keyframe, &mut awaiting_kf);
                            if req_kf {
                                needs_kf.store(true, Relaxed);
                            }
                            if send_now && let Some(w) = rtc.writer(mid) {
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
                    Msg::Audio(data, rtp_time, capture_time) => {
                        queued_audio.fetch_sub(1, Relaxed);
                        if let (true, Some((mid, pt))) = (connected, audio)
                            && let Some(w) = rtc.writer(mid)
                        {
                            sent_bytes += data.len() as u64;
                            // Capture wallclock (not send time) + zero playout-delay, matching
                            // video, so the browser can lip-sync via RTCP SR / abs-capture-time
                            // instead of buffering audio on a later timeline.
                            w.playout_delay(MediaTime::ZERO, MediaTime::ZERO).write(
                                pt,
                                qpc.instant(capture_time),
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
            let after = Instant::now();
            if after >= timeout {
                rtc.handle_input(Input::Timeout(after))?;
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

fn run_sfu_publisher(hub: &Arc<Hub>) -> Result<()> {
    let (signal_url, room, token) = {
        let g = hub.sfu.lock().unwrap();
        (g.signal_url.clone(), g.room.clone(), g.token.clone())
    };
    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, false)
        .enable_bwe(None)
        .set_stats_interval(Some(Duration::from_secs(1)))
        .build(Instant::now());
    let sockets = gather_candidates(&mut rtc)?;
    let mut api = rtc.sdp_api();
    let vmid = api.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
    let amid = api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
    let (offer, pending) = api.apply().ok_or_else(|| anyhow!("oferta SFU vazia"))?;
    let offer_json = serde_json::to_value(&offer)?;
    let tracks = [
        serde_json::json!({"location":"local","mid": vmid.to_string(), "trackName": "video"}),
        serde_json::json!({"location":"local","mid": amid.to_string(), "trackName": "audio"}),
    ];
    let minted = crate::sfu::mint_publish(&signal_url, &room, &token, &offer_json, &tracks)?;
    let answer: SdpAnswer = serde_json::from_value(minted["sessionDescription"].clone())
        .context("resposta SFU sem SDP")?;
    rtc.sdp_api()
        .accept_answer(pending, answer)
        .map_err(|e| anyhow!("SDP SFU: {e}"))?;

    let id = hub.next_id.fetch_add(1, Relaxed);
    let info = Arc::new(Mutex::new(PeerInfo {
        id,
        name: "Relé".into(),
        route: RELAY_ROUTE.into(),
        delivery: "relay".into(),
        ..Default::default()
    }));
    let queued_video = Arc::new(AtomicUsize::new(0));
    let queued_audio = Arc::new(AtomicUsize::new(0));
    let needs_kf = Arc::new(AtomicBool::new(false));
    let (tx, rx) = channel::<Msg>();
    let sockets: Vec<Arc<UdpSocket>> = sockets.into_iter().map(Arc::new).collect();
    {
        let tx = tx.clone();
        spawn_udp_readers(&sockets, move |data, source, dest| {
            tx.send(Msg::Packet { data, source, dest }).is_ok()
        })?;
    }
    {
        let mut peers = hub.peers.lock().unwrap();
        peers.push(Peer {
            tx,
            info: info.clone(),
            queued_video: queued_video.clone(),
            queued_audio: queued_audio.clone(),
            needs_kf: needs_kf.clone(),
            sframe: true,
        });
        hub.peer_count.store(peers.len(), Relaxed);
    }
    {
        let mut g = hub.sfu.lock().unwrap();
        g.publisher_up = true;
        g.starting = false;
        g.switch_new = crate::media::hybrid::plan(hub.len(), g.ready).switch_new;
    }
    (hub.on_keyframe)();
    let r = run_peer(
        rtc,
        sockets,
        rx,
        info,
        hub.on_keyframe.clone(),
        hub.qpc,
        queued_video,
        queued_audio,
        needs_kf,
    );
    hub.sfu.lock().unwrap().publisher_up = false;
    let mut peers = hub.peers.lock().unwrap();
    peers.retain(|p| p.info.lock().unwrap().id != id);
    hub.peer_count.store(peers.len(), Relaxed);
    r
}

#[cfg(test)]
impl Hub {
    pub fn test_force_relay(&self, on: bool) {
        let mut g = self.sfu.lock().unwrap();
        g.ready = on;
        g.publisher_up = on;
        g.switch_new = on;
        g.play_session = on.then(|| {
            serde_json::json!({
                "sessionId": "sess-test",
                "sessionDescription": { "type": "offer", "sdp": "v=0\r\n" },
            })
        });
    }

    /// SFU looks available in `/health`, but no publisher is running (setup will fail).
    pub fn test_mark_sfu_ready(&self) {
        self.sfu.lock().unwrap().ready = true;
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

    /// Proves the crypto provider selected for this platform (`wincrypto` on Windows,
    /// `rust-crypto` on Linux) is wired up: building an `Rtc` and an SDP offer needs the DTLS
    /// certificate, which panics at runtime when no provider feature matches the OS.
    #[test]
    fn str0m_rtc_constructs_with_crypto_provider() {
        let mut rtc = RtcConfig::new().build(Instant::now());
        let mut api = rtc.sdp_api();
        api.add_channel("probe".into());
        let (offer, _pending) = api.apply().expect("a data-channel offer");
        let json = serde_json::to_string(&offer).unwrap();
        assert!(json.contains("fingerprint"), "{json}");
    }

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
    fn kick_removes_and_bans_relay_viewer() {
        let hub = Hub::new(6000, 0, 5, Arc::new(|| {}));
        hub.note_relay_viewer("Maria");
        let peers = hub.peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].delivery, "relay");
        hub.kick(peers[0].id);
        assert!(hub.peers().is_empty());
        assert!(hub.is_banned("Maria"));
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
    fn note_relay_viewer_dedupes_reconnects_by_name() {
        let hub = Hub::new(4000, 0, 5, Arc::new(|| {}));
        hub.note_relay_viewer("mito");
        hub.note_relay_viewer("Mito");
        hub.note_relay_viewer("mito");
        let peers = hub.peers();
        assert_eq!(peers.len(), 1, "retry/reconnect must not duplicate the row");
        assert_eq!(peers[0].name, "mito");
        assert_eq!(peers[0].route, RELAY_ROUTE);
        assert_eq!(peers[0].delivery, "relay");
        assert!(peers[0].connected);
        hub.note_relay_viewer("Ana");
        assert_eq!(hub.peers().len(), 2);
    }
    #[test]
    fn udp_tune_and_qpc_monotonic() {
        let s = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        tune_udp_socket(&s, 256 * 1024);
        let t0 = qpc_now_100ns();
        let t1 = qpc_now_100ns();
        assert!(t1 >= t0, "QPC moved backward: {t0} -> {t1}");
    }

    #[test]
    fn qpc_clock_puts_audio_and_video_on_the_same_timeline() {
        let clock = QpcClock::new();
        let t0 = qpc_now_100ns();
        assert_eq!(clock.instant(t0), clock.instant(t0));
        let later = t0 + 200_000; // 20 ms in 100 ns units
        assert!(clock.instant(later) > clock.instant(t0));
    }

    fn test_peer(queued_audio: usize) -> (Peer, Receiver<Msg>) {
        let (tx, rx) = channel();
        (
            Peer {
                tx,
                info: Arc::new(Mutex::new(PeerInfo {
                    id: 1,
                    name: "t".into(),
                    connected: true,
                    route: String::new(),
                    delivery: "direct".into(),
                    rtt_ms: None,
                    bwe_kbps: None,
                    loss_pct: None,
                    sent_kbps: 0,
                })),
                queued_video: Arc::new(AtomicUsize::new(0)),
                queued_audio: Arc::new(AtomicUsize::new(queued_audio)),
                needs_kf: Arc::new(AtomicBool::new(false)),
                sframe: false,
            },
            rx,
        )
    }

    #[test]
    fn send_audio_drops_when_peer_queue_is_full() {
        let hub = Hub::new(4000, 0, 5, Arc::new(|| {}));
        let (peer, rx) = test_peer(crate::media::audio::MAX_QUEUED_AUDIO);
        {
            let mut peers = hub.peers.lock().unwrap();
            peers.push(peer);
            hub.peer_count.store(1, Relaxed);
        }
        hub.send_audio(&[1, 2, 3], 960, 123);
        assert!(
            rx.try_recv().is_err(),
            "a full audio queue must drop rather than grow delay"
        );
    }

    #[test]
    fn send_audio_keeps_capture_time_for_rtcp_sr() {
        let hub = Hub::new(4000, 0, 5, Arc::new(|| {}));
        let (peer, rx) = test_peer(0);
        {
            let mut peers = hub.peers.lock().unwrap();
            peers.push(peer);
            hub.peer_count.store(1, Relaxed);
        }
        hub.send_audio(&[9], 1920, 555_000);
        match rx.try_recv() {
            Ok(Msg::Audio(data, rtp, cap)) => {
                assert_eq!(&*data, &[9]);
                assert_eq!(rtp, 1920);
                assert_eq!(cap, 555_000);
            }
            Ok(_) => panic!("expected Audio with capture time"),
            Err(e) => panic!("expected Audio, channel error {e}"),
        }
        assert_eq!(hub.peers.lock().unwrap()[0].queued_audio.load(Relaxed), 1);
    }
}
