//! WebRTC fan-out: one str0m `Rtc` per viewer, all fed from the SAME encoded frames (D6).
//! LAN stays DTLS-SRTP P2P. Internet viewers go through our SFU (relay) from the first one when
//! it is up; that hop is SFrame-encrypted so the SFU never sees video. P2P is the fallback.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::ops::Deref;
#[cfg(windows)]
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{
    AtomicBool, AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use str0m::change::{SdpAnswer, SdpOffer};
use str0m::format::Codec;
use str0m::media::{Direction, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

/// Minimum per-viewer bitrate; below this a new viewer is refused (CP4, M4.7).
pub const MIN_KBPS: u32 = 1500;
/// Cap queued video frames per peer (8 frames ≈ 133 ms at 60 fps) so brief OS scheduling hiccups
/// don't drop delta frames and force IDR bursts while staying below Chrome's ~167 ms freeze bar.
const MAX_QUEUED_VIDEO: usize = 8;
/// Max unsent packets / age in `BurstPacer` before shedding inter-frames to stay low-latency.
const MAX_PACER_CONGESTED_PKTS: usize = 192;
const MAX_SEND_QUEUE_AGE: Duration = Duration::from_millis(100);
/// Minimum spacing between keyframe requests to the encoder (matches SFU `pliMinInterval`).
const KEYFRAME_COOLDOWN: Duration = Duration::from_millis(250);
/// How often the host asks the relay which of its viewers are still there.
const RELAY_POLL: Duration = Duration::from_secs(if cfg!(test) { 4 } else { 20 });
/// A relay viewer that has not connected this long after getting its session gave up.
const RELAY_JOIN_GRACE: Duration = Duration::from_secs(45);
/// Without news from the relay for this long, an entry no longer holds a seat (it stays listed).
const RELAY_SEAT_TTL: Duration = Duration::from_secs(120);
/// Stop uploading to the relay after this long without relay viewers.
const RELAY_IDLE: Duration = Duration::from_secs(120);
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

/// Host viewer-list / native watcher label for the SFrame SFU path (self-hosted VPS).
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
    /// Set when a delta frame had to be dropped before str0m: skip orphaned delta frames until a
    /// fresh keyframe arrives so decoders don't freeze on a missing reference with no RTP gap.
    awaiting_kf: Arc<AtomicBool>,
    /// SFU publisher: frames are SFrame-encrypted before write. Hidden from the viewer list.
    sframe: bool,
    /// Random id the viewer keeps across reconnects ("" when it does not send one).
    cid: String,
}

/// Someone watching through the relay. We have no connection to them, so what we know comes from
/// the relay's status.
struct RelayViewer {
    info: PeerInfo,
    cid: String,
    session: String,
    since: Instant,
    /// Last time the viewer or the relay told us this entry is alive.
    confirmed: Instant,
}

/// Same viewer coming back? By id when either side has one (an empty id must never hijack a
/// seated viewer's slot by name); by name only when both sides are legacy clients without ids.
fn same_viewer(cid: &str, name: &str, other_cid: &str, other_name: &str) -> bool {
    if cid.is_empty() && other_cid.is_empty() {
        name.eq_ignore_ascii_case(other_name)
    } else {
        !cid.is_empty() && cid == other_cid
    }
}

/// Our viewers send short random ids; anything else is treated as "no id".
fn clean_cid(cid: &str) -> &str {
    if (8..=64).contains(&cid.len()) && cid.bytes().all(|b| b.is_ascii_alphanumeric()) {
        cid
    } else {
        ""
    }
}

/// A direct reconnect with the same viewer id replaces their previous direct peer so they
/// never occupy two active slots at once. The SFU publisher (`sframe`) is left alone.
fn drop_replaced_direct(peers: &mut Vec<Peer>, cid: &str) {
    if cid.is_empty() {
        return;
    }
    peers.retain(|p| {
        if !p.sframe && p.cid == cid {
            let _ = p.tx.send(Msg::Close);
            false
        } else {
            true
        }
    });
}

#[derive(Default)]
struct SfuCtl {
    signal_url: String,
    room: String,
    /// Host credential (from the host-only secret).
    auth: String,
    /// Hash of the credential derived from the link: only good for finishing a play session.
    answer_hash: String,
    ready: bool,
    /// Connected to the SFU and sending.
    publisher_up: bool,
    /// The supervisor is trying to get the publisher up (first time or after a drop).
    starting: bool,
    /// The supervisor thread is running.
    supervised: bool,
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
    joining: Mutex<Vec<Joining>>,
    /// The share ended: nothing may be added anymore.
    closed: AtomicBool,
    /// Who may come in: shared by every screen of the same link.
    pub door: Arc<Door>,
    /// Upload budget in kbps (0 = unknown, rely on BWE only).
    pub upload_kbps: Mutex<u32>,
    pub preset_kbps: Mutex<u32>,
    on_keyframe: KeyframeFn,
    qpc: QpcClock,
    sfu: Mutex<SfuCtl>,
    cryptor: Mutex<Option<crate::media::e2ee::FrameCryptor>>,
    sframe_ctr: AtomicU64,
    /// Bumped whenever the SFU media key changes so an in-flight publisher discards stale sessions.
    key_gen: AtomicU64,
    /// Media key now in use when it is no longer the one in the link (someone was removed).
    rotated_key: Mutex<Option<String>>,
    relay_viewers: Mutex<Vec<RelayViewer>>,
}

/// Who may come in, for every screen shared with one link: removing someone from one screen keeps
/// them out of all, and a person watching three screens is still one person.
pub struct Door {
    /// Makes "count, then reserve" one step in [`Hub::admit`].
    admit_lock: Mutex<()>,
    /// Names kicked this session: refused on (auto-)reconnect.
    banned: Mutex<Vec<String>>,
    /// Same, by viewer id: changing the name alone does not get them back in.
    banned_ids: Mutex<Vec<String>>,
    /// Private: only names the streamer accepted get in; the others wait in `pending`.
    pub private: AtomicBool,
    allowed: Mutex<Vec<String>>,
    /// Names knocking `(name, cid, at)`: their viewer asks again every few seconds.
    pending: Mutex<Vec<(String, String, Instant)>>,
    /// Ids are unique across the screens, so one names the same person on any of them.
    next_id: AtomicU64,
    pub max_peers: Mutex<usize>,
    hubs: Mutex<Vec<Weak<Hub>>>,
}

impl Door {
    pub fn new(max_peers: usize) -> Arc<Self> {
        Arc::new(Self {
            admit_lock: Mutex::new(()),
            banned: Mutex::new(Vec::new()),
            banned_ids: Mutex::new(Vec::new()),
            private: Default::default(),
            allowed: Mutex::new(Vec::new()),
            pending: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            max_peers: Mutex::new(max_peers),
            hubs: Mutex::new(Vec::new()),
        })
    }

    /// The screens still on air.
    fn hubs(&self) -> Vec<Arc<Hub>> {
        let mut list = self.hubs.lock().unwrap();
        list.retain(|h| h.strong_count() > 0);
        list.iter()
            .filter_map(Weak::upgrade)
            .filter(|h| !h.closed.load(Relaxed))
            .collect()
    }

    /// How many people other than this one have a seat, on whatever screens.
    fn others(&self, name: &str, cid: &str) -> usize {
        let mut seen: Vec<(String, String)> = Vec::new();
        for hub in self.hubs() {
            for (c, n) in hub.seats() {
                if !same_viewer(cid, name, &c, &n)
                    && !seen.iter().any(|(sc, sn)| same_viewer(&c, &n, sc, sn))
                {
                    seen.push((c, n));
                }
            }
        }
        seen.len()
    }

    /// A new link starts with a clean slate.
    pub(crate) fn forget_everyone(&self) {
        self.banned.lock().unwrap().clear();
        self.banned_ids.lock().unwrap().clear();
        self.allowed.lock().unwrap().clear();
        self.pending.lock().unwrap().clear();
    }
}

pub(crate) fn has_name(list: &[String], name: &str) -> bool {
    list.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// A viewer still getting in.
struct Joining {
    id: u64,
    cid: String,
    name: String,
}

/// Their seat, reserved while this lives.
pub(crate) struct JoinGuard<'a>(&'a Mutex<Vec<Joining>>, u64);
impl Drop for JoinGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().retain(|j| j.id != self.1);
    }
}

impl Hub {
    #[cfg(test)]
    pub fn new(
        preset_kbps: u32,
        upload_kbps: u32,
        max_peers: usize,
        on_keyframe: KeyframeFn,
    ) -> Arc<Self> {
        Self::behind(Door::new(max_peers), preset_kbps, upload_kbps, on_keyframe)
    }

    /// One more screen behind the same door.
    pub fn behind(
        door: Arc<Door>,
        preset_kbps: u32,
        upload_kbps: u32,
        on_keyframe: KeyframeFn,
    ) -> Arc<Self> {
        let hub = Arc::new(Self {
            peers: Mutex::new(Vec::new()),
            peer_count: AtomicUsize::new(0),
            joining: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
            door,
            upload_kbps: Mutex::new(upload_kbps),
            preset_kbps: Mutex::new(preset_kbps),
            on_keyframe,
            qpc: QpcClock::new(),
            sfu: Mutex::new(SfuCtl::default()),
            cryptor: Mutex::new(None),
            sframe_ctr: AtomicU64::new(1),
            key_gen: AtomicU64::new(0),
            rotated_key: Mutex::new(None),
            relay_viewers: Mutex::new(Vec::new()),
        });
        hub.door.hubs.lock().unwrap().push(Arc::downgrade(&hub));
        hub
    }

    /// Everyone with a seat on this screen, or on their way to one: `(id, name)`.
    fn seats(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for p in self.peers.lock().unwrap().iter().filter(|p| !p.sframe) {
            out.push((p.cid.clone(), p.info.lock().unwrap().name.clone()));
        }
        for v in self.relay_viewers.lock().unwrap().iter() {
            if v.confirmed.elapsed() < RELAY_SEAT_TTL {
                out.push((v.cid.clone(), v.info.name.clone()));
            }
        }
        for j in self.joining.lock().unwrap().iter() {
            out.push((j.cid.clone(), j.name.clone()));
        }
        out
    }

    /// Where this screen goes through the relay, and the key it is encrypted with.
    /// `own_key`: a random key of its own instead of the link's. Two screens must never share one:
    /// both count their frames from 1, and the same key with the same count breaks the encryption.
    pub fn configure_sfu(
        &self,
        signal_url: String,
        room: String,
        token: String,
        secret: &str,
        own_key: bool,
    ) {
        {
            // Never while holding `relay_viewers`: the supervisor locks them the other way around.
            let mut g = self.sfu.lock().unwrap();
            g.auth = crate::relay::sfu_auth_token(&room, secret);
            g.answer_hash = crate::relay::sha256_hex(&crate::relay::sfu_auth_token(&room, &token));
            g.signal_url = signal_url;
            g.room = room;
        }
        // Whoever was on the list knew the old key.
        let mut relay_viewers = self.relay_viewers.lock().unwrap();
        relay_viewers.clear();
        if own_key {
            self.rotate_media_key_locked();
        } else {
            *self.cryptor.lock().unwrap() = Some(crate::media::e2ee::FrameCryptor::new(&token));
            *self.rotated_key.lock().unwrap() = None;
            self.key_gen.fetch_add(1, Relaxed);
        }
    }

    /// Hangs up on everybody, relay publisher included. The share goes on.
    pub fn empty(&self) {
        self.relay_viewers.lock().unwrap().clear();
        for p in self.peers.lock().unwrap().iter() {
            let _ = p.tx.send(Msg::Close);
        }
    }

    /// Takes this person off the list and hangs up on them, without keeping them out.
    pub fn send_away(&self, name: &str, cid: &str) {
        let (name, cid) = (clean_name(name), clean_cid(cid));
        self.remove(&name, cid);
    }

    /// True if they were on the relay: they know the media key in use.
    fn remove(&self, name: &str, cid: &str) -> bool {
        {
            let mut peers = self.peers.lock().unwrap();
            peers.retain(|p| {
                let theirs =
                    !p.sframe && same_viewer(cid, name, &p.cid, &p.info.lock().unwrap().name);
                if theirs {
                    let _ = p.tx.send(Msg::Close);
                }
                !theirs
            });
            self.peer_count.store(peers.len(), Relaxed);
        }
        let was_relay = {
            // The key changes before the list is free, so nobody on it holds the old one.
            let mut list = self.relay_viewers.lock().unwrap();
            let before = list.len();
            list.retain(|v| !same_viewer(cid, name, &v.cid, &v.info.name));
            let was_relay = list.len() < before;
            if was_relay {
                self.rotate_media_key_locked();
            }
            was_relay
        };
        if was_relay {
            self.drop_publisher();
        }
        was_relay
    }

    pub fn wants_relay(&self) -> bool {
        self.sfu.lock().unwrap().switch_new
    }

    /// Records (or refreshes, when the same viewer reconnects) someone watching through the relay.
    #[cfg(test)]
    pub fn note_relay_viewer(&self, name: &str, cid: &str, session: &str) {
        let name = clean_name(name);
        let cid = clean_cid(cid);
        self.close_pending_direct(&name, cid);
        let mut list = self.relay_viewers.lock().unwrap();
        self.upsert_relay_viewer(&mut list, name, cid, session);
    }

    fn close_pending_direct(&self, name: &str, cid: &str) {
        // Their earlier direct attempt is over: free it now instead of in 30 s.
        for p in self.peers.lock().unwrap().iter().filter(|p| !p.sframe) {
            let i = p.info.lock().unwrap();
            if !i.connected && same_viewer(cid, name, &p.cid, &i.name) {
                let _ = p.tx.send(Msg::Close);
            }
        }
    }

    fn upsert_relay_viewer(
        &self,
        list: &mut Vec<RelayViewer>,
        name: String,
        cid: &str,
        session: &str,
    ) {
        let now = Instant::now();
        if let Some(v) = list
            .iter_mut()
            .find(|v| same_viewer(cid, &name, &v.cid, &v.info.name))
        {
            v.info.name = name;
            v.info.connected = true;
            v.cid = cid.into();
            v.session = session.into();
            v.since = now;
            v.confirmed = now;
            return;
        }
        list.push(RelayViewer {
            info: PeerInfo {
                id: self.door.next_id.fetch_add(1, Relaxed),
                name,
                connected: true,
                route: RELAY_ROUTE.into(),
                delivery: "relay".into(),
                ..Default::default()
            },
            cid: cid.into(),
            session: session.into(),
            since: now,
            confirmed: now,
        });
    }

    fn is_viewer_banned(&self, name: &str, cid: &str) -> bool {
        (!cid.is_empty()
            && self
                .door
                .banned_ids
                .lock()
                .unwrap()
                .iter()
                .any(|b| b == cid))
            || has_name(&self.door.banned.lock().unwrap(), name)
    }

    /// The reason, if this person was removed or refused.
    pub fn turned_away(&self, name: &str, cid: &str) -> Option<String> {
        self.is_viewer_banned(&clean_name(name), clean_cid(cid))
            .then(|| {
                "Quem transmite removeu você ou não liberou sua entrada nesta transmissão.".into()
            })
    }

    /// Checks that the stream is still open and the viewer was not banned while their relay setup
    /// was in flight, then records their relay session and returns any rotated media key — all
    /// atomically under `relay_viewers` so `kick` and `close_all` cannot interleave.
    pub fn try_note_relay_viewer(
        &self,
        name: &str,
        cid: &str,
        session: &str,
    ) -> Result<Option<String>, String> {
        let clean = clean_name(name);
        let clean_id = clean_cid(cid);
        self.close_pending_direct(&clean, clean_id);
        let mut list = self.relay_viewers.lock().unwrap();
        if self.closed.load(Acquire) {
            return Err("A transmissão terminou.".into());
        }
        if self.is_viewer_banned(&clean, clean_id) {
            return Err(
                "Quem transmite removeu você ou não liberou sua entrada nesta transmissão.".into(),
            );
        }
        self.upsert_relay_viewer(&mut list, clean, clean_id, session);
        Ok(self.rotated_key.lock().unwrap().clone())
    }

    /// Is this play session one of our current relay viewers?
    pub fn has_relay_session(&self, session: &str) -> bool {
        self.relay_viewers
            .lock()
            .unwrap()
            .iter()
            .any(|v| v.session == session)
    }

    /// The one door for every viewer, direct or relay: refused/removed people stay out and the
    /// room size holds. The seat is reserved while the returned guard lives.
    ///
    /// `relay`: the SFU fans out, so the per-viewer upload cap does not apply.
    pub(crate) fn admit(
        &self,
        name: &str,
        cid: &str,
        relay: bool,
    ) -> Result<JoinGuard<'_>, String> {
        let name = clean_name(name);
        let cid = clean_cid(cid);
        if self.closed.load(Relaxed) {
            return Err("A transmissão terminou.".into());
        }
        if let Some(why) = self.turned_away(&name, cid) {
            return Err(why);
        }
        let _one_at_a_time = self.door.admit_lock.lock().unwrap();
        let max = *self.door.max_peers.lock().unwrap();
        if let Some(reason) = admission(self.door.others(&name, cid), max, 0) {
            return Err(reason);
        }
        // A viewer coming back does not take a second seat (at most one per list, so repeating an
        // id does not open room for a crowd).
        let mut listed: Vec<(String, String)> = Vec::new();
        let (mut direct, mut own) = (0usize, 0usize);
        for p in self.peers.lock().unwrap().iter().filter(|p| !p.sframe) {
            let i = p.info.lock().unwrap();
            direct += 1;
            listed.push((p.cid.clone(), i.name.clone()));
            let by_id = !cid.is_empty() && p.cid == cid;
            if by_id || (!i.connected && same_viewer(cid, &name, &p.cid, &i.name)) {
                own = 1;
            }
        }
        let (mut relayed, mut own_relay) = (0usize, 0usize);
        for v in self.relay_viewers.lock().unwrap().iter() {
            if v.confirmed.elapsed() >= RELAY_SEAT_TTL {
                continue;
            }
            relayed += 1;
            listed.push((v.cid.clone(), v.info.name.clone()));
            if same_viewer(cid, &name, &v.cid, &v.info.name) {
                own_relay = 1;
            }
        }
        // Read `sfu.publisher_up` BEFORE locking `joining` so lock order stays strictly
        // `sfu -> joining` (matching `supervise_sfu` and preventing an AB-BA deadlock).
        let fanout = relay || self.sfu.lock().unwrap().publisher_up;
        // After a relay drop everybody comes back at once: whoever is on their way back still has
        // their old seat on the list, so they must not count twice. The same viewer asking again
        // does count, so one id cannot bring in a crowd.
        let mut joining = self.joining.lock().unwrap();
        let arriving = joining
            .iter()
            .filter(|j| {
                same_viewer(cid, &name, &j.cid, &j.name)
                    || !listed
                        .iter()
                        .any(|(c, n)| same_viewer(&j.cid, &j.name, c, n))
            })
            .count();
        let active = direct + relayed - own - own_relay + arriving;
        let upload =
            crate::media::hybrid::admission_upload_kbps(*self.upload_kbps.lock().unwrap(), fanout);
        if let Some(reason) = admission(active, max, upload) {
            return Err(reason);
        }
        let id = self.door.next_id.fetch_add(1, Relaxed);
        joining.push(Joining {
            id,
            cid: cid.to_string(),
            name,
        });
        Ok(JoinGuard(&self.joining, id))
    }

    /// Key a relay viewer needs when it is not the one in the link anymore.
    pub fn rotated_media_key(&self) -> Option<String> {
        self.rotated_key.lock().unwrap().clone()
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
        let (signal_url, room, auth) = self.sfu_target()?;
        crate::sfu::mint_play(&signal_url, &room, &auth)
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
        let (signal_url, room, auth) = self.sfu_target()?;
        crate::sfu::mint_answer(&signal_url, &room, &auth, session_id, answer)
    }

    /// (signaling URL, room, host credential)
    fn sfu_target(&self) -> Result<(String, String, String)> {
        let g = self.sfu.lock().unwrap();
        if g.signal_url.is_empty() || g.room.is_empty() {
            bail!("relé sem sala");
        }
        Ok((g.signal_url.clone(), g.room.clone(), g.auth.clone()))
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
            if g.publisher_up
                || g.supervised
                || !g.ready
                || g.signal_url.is_empty()
                || self.closed.load(Relaxed)
            {
                return;
            }
            g.starting = true;
            g.supervised = true;
        }
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("instscreen-sfu".into())
            .spawn(move || supervise_sfu(&hub));
        if spawned.is_err() {
            let mut g = self.sfu.lock().unwrap();
            (g.starting, g.supervised) = (false, false);
        }
    }

    /// Disconnects from the SFU. The supervisor publishes again if someone still needs it.
    fn drop_publisher(&self) {
        for p in self.peers.lock().unwrap().iter().filter(|p| p.sframe) {
            let _ = p.tx.send(Msg::Close);
        }
    }

    fn relay_sessions(&self) -> Vec<String> {
        let list = self.relay_viewers.lock().unwrap();
        list.iter().map(|v| v.session.clone()).collect()
    }

    /// Removes who left, and refreshes who is still there, from the relay's own word.
    fn apply_relay_status(&self, sessions: &[(String, String)]) {
        self.relay_viewers.lock().unwrap().retain_mut(|v| {
            let state = sessions.iter().find(|(id, _)| *id == v.session);
            match state.map(|(_, s)| s.as_str()) {
                Some("connected") => {
                    v.confirmed = Instant::now();
                    true
                }
                Some("gone" | "closed" | "failed") => false,
                Some("new" | "connecting") => v.since.elapsed() < RELAY_JOIN_GRACE,
                _ => true,
            }
        });
    }

    /// Everyone watching any screen of this link, each person once (what is known from this screen
    /// first). Second value: how many screens they are watching.
    pub fn people(self: &Arc<Self>) -> Vec<(PeerInfo, usize)> {
        let mut out: Vec<(String, PeerInfo, usize)> = Vec::new();
        let others = self.door.hubs();
        let all = std::iter::once(self).chain(others.iter().filter(|h| !Arc::ptr_eq(h, self)));
        for hub in all {
            let mut here: Vec<(String, PeerInfo)> = Vec::new();
            for p in hub.peers.lock().unwrap().iter().filter(|p| !p.sframe) {
                here.push((p.cid.clone(), p.info.lock().unwrap().clone()));
            }
            for v in hub.relay_viewers.lock().unwrap().iter() {
                here.push((v.cid.clone(), v.info.clone()));
            }
            // Only against the other screens: two people without an id may share a name here.
            let known = out.len();
            for (cid, info) in here {
                let seen = out[..known]
                    .iter_mut()
                    .find(|(c, i, _)| same_viewer(&cid, &info.name, c, &i.name));
                match seen {
                    Some(s) => {
                        s.2 += 1;
                        if info.connected && !s.1.connected {
                            s.1 = info;
                        }
                    }
                    None => out.push((cid, info, 1)),
                }
            }
        }
        out.into_iter().map(|(_, i, n)| (i, n)).collect()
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
        let relay = self.relay_viewers.lock().unwrap();
        out.extend(relay.iter().map(|v| v.info.clone()));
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

    /// Total video/audio egress kbps across all active transports (direct viewers + SFU publisher).
    pub fn total_sent_kbps(&self) -> u32 {
        self.peers
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.info.lock().unwrap().sent_kbps)
            .sum()
    }

    /// Bitrate the encoder should use now (D6, D8).
    pub fn target_kbps(&self) -> u32 {
        // Every stream we upload: direct viewers plus the one copy that goes to the relay.
        let bwes: Vec<Option<u32>> = self
            .peers
            .lock()
            .unwrap()
            .iter()
            .filter_map(|p| {
                let i = p.info.lock().unwrap();
                i.connected.then_some(i.bwe_kbps)
            })
            .collect();
        // `bwes` already counts actual uploaded streams (not relay viewers), so the configured
        // upload budget still caps direct + SFU uplink cleanly.
        let upload = *self.upload_kbps.lock().unwrap();
        target_kbps(*self.preset_kbps.lock().unwrap(), &bwes, upload, bwes.len())
    }

    #[cfg(test)]
    pub(crate) fn is_allowed(&self, name: &str) -> bool {
        has_name(&self.door.allowed.lock().unwrap(), name)
    }

    #[cfg(test)]
    pub(crate) fn is_banned(&self, name: &str) -> bool {
        has_name(&self.door.banned.lock().unwrap(), name)
    }

    /// Name and viewer id of someone on this screen's list.
    fn who(&self, id: u64) -> Option<(String, String)> {
        for p in self.peers.lock().unwrap().iter().filter(|p| !p.sframe) {
            let i = p.info.lock().unwrap();
            if i.id == id {
                return Some((i.name.clone(), p.cid.clone()));
            }
        }
        let list = self.relay_viewers.lock().unwrap();
        let v = list.iter().find(|v| v.info.id == id)?;
        Some((v.info.name.clone(), v.cid.clone()))
    }

    /// Removes someone from every screen of this link, and keeps them out.
    pub fn kick(&self, id: u64) {
        let hubs = self.door.hubs();
        let who = self.who(id).or_else(|| hubs.iter().find_map(|h| h.who(id)));
        let Some((name, cid)) = who else { return };
        // The ban goes first: whoever gets on a list from now on was checked against it, and
        // whoever is already on one is removed below.
        if !cid.is_empty() {
            let mut ids = self.door.banned_ids.lock().unwrap();
            if !ids.contains(&cid) {
                ids.push(cid.clone());
            }
        }
        // Do not ban the default unnamed label "Amigo" when we have a viewer id to ban,
        // otherwise kicking one unnamed viewer locks out every other unnamed viewer.
        if cid.is_empty() || !name.eq_ignore_ascii_case("Amigo") {
            let mut allowed = self.door.allowed.lock().unwrap();
            allowed.retain(|n| !n.eq_ignore_ascii_case(&name));
            let mut banned = self.door.banned.lock().unwrap();
            if !has_name(&banned, &name) {
                banned.push(name.clone());
            }
        }
        for h in &hubs {
            h.remove(&name, &cid);
        }
    }

    /// Someone left the relay against their will, and they know the current key: install a new
    /// key before `drop_publisher()` tears down the old SFU session.
    fn rotate_media_key_locked(&self) {
        let key = crate::session::random_id(32);
        // Key first: nothing is ever encrypted with the old one for the new publisher.
        *self.cryptor.lock().unwrap() = Some(crate::media::e2ee::FrameCryptor::new(&key));
        *self.rotated_key.lock().unwrap() = Some(key);
        self.key_gen.fetch_add(1, Relaxed);
    }

    /// Private stream and `name` not accepted yet: keeps them in the waiting list and returns
    /// what their viewer shows while it asks again. None: let them in.
    #[cfg(test)]
    pub fn knock(&self, name: &str) -> Option<String> {
        self.knock_with_cid(name, "")
    }

    pub fn knock_with_cid(&self, name: &str, cid: &str) -> Option<String> {
        let name = clean_name(name);
        let cid = clean_cid(cid);
        // Refused or kicked (by name or id): admit/accept_offer turns them away with the reason.
        if !self.door.private.load(Relaxed)
            || has_name(&self.door.allowed.lock().unwrap(), &name)
            || self.is_viewer_banned(&name, cid)
        {
            return None;
        }
        let mut p = self.door.pending.lock().unwrap();
        p.retain(|(n, _, t)| {
            !n.eq_ignore_ascii_case(&name) && t.elapsed() < Duration::from_secs(10)
        });
        if p.len() < 20 {
            p.push((name, cid.to_string(), Instant::now()));
        }
        Some("Esperando seu amigo aceitar você…".into())
    }

    /// Who is waiting to get in (a viewer that stopped asking for 10 s gave up).
    pub fn pending(&self) -> Vec<String> {
        let mut p = self.door.pending.lock().unwrap();
        p.retain(|(_, _, t)| t.elapsed() < Duration::from_secs(10));
        p.iter().map(|(n, _, _)| n.clone()).collect()
    }

    /// Accept (they get in on their next ask) or refuse (they are told, and stay out).
    pub fn answer(&self, name: &str, accept: bool) {
        let mut refused_cids = Vec::new();
        self.door.pending.lock().unwrap().retain(|(n, c, _)| {
            if n.eq_ignore_ascii_case(name) {
                if !accept && !c.is_empty() {
                    refused_cids.push(c.clone());
                }
                false
            } else {
                true
            }
        });
        if !refused_cids.is_empty() {
            let mut bids = self.door.banned_ids.lock().unwrap();
            for c in refused_cids {
                if !bids.contains(&c) {
                    bids.push(c);
                }
            }
        }
        let list = if accept {
            &self.door.allowed
        } else {
            &self.door.banned
        };
        let mut g = list.lock().unwrap();
        if !has_name(&g, name) {
            g.push(name.to_string());
        }
    }

    /// Public or private. Going private keeps whoever is already watching.
    pub fn set_private(&self, on: bool) {
        if on {
            let hubs = self.door.hubs();
            let names = hubs.iter().flat_map(|h| h.peers()).map(|p| p.name);
            let mut g = self.door.allowed.lock().unwrap();
            for n in names {
                if !has_name(&g, &n) {
                    g.push(n);
                }
            }
        }
        self.door.private.store(on, Relaxed);
    }

    pub fn close_all(&self) {
        self.closed.store(true, Release);
        let mut peers = self.peers.lock().unwrap();
        for p in peers.drain(..) {
            let _ = p.tx.send(Msg::Close);
        }
        self.peer_count.store(0, Relaxed);
        let mut relay_viewers = self.relay_viewers.lock().unwrap();
        self.closed.store(true, Release);
        relay_viewers.clear();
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
            if !keyframe {
                if p.awaiting_kf.load(Relaxed) {
                    p.needs_kf.store(true, Relaxed);
                    return true;
                }
                if p.queued_video.load(Relaxed) >= MAX_QUEUED_VIDEO {
                    p.awaiting_kf.store(true, Relaxed);
                    p.needs_kf.store(true, Relaxed);
                    request_kf = true;
                    return true;
                }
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
                    p.awaiting_kf.store(true, Relaxed);
                    p.needs_kf.store(true, Relaxed);
                    request_kf = true;
                    return true;
                };
                buf.clone()
            } else {
                data.clone()
            };
            if keyframe {
                p.awaiting_kf.store(false, Relaxed);
            }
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
    /// `stun`: see [`gather_candidates`].
    pub fn accept_offer(
        self: &Arc<Self>,
        offer_json: &str,
        name: &str,
        cid: &str,
        stun: bool,
    ) -> Result<String> {
        let clean = clean_name(name);
        let cid = clean_cid(cid);
        // Reserve a seat before the slow STUN gathering so concurrent offers cannot exceed max_peers.
        let guard = self.admit(name, cid, false).map_err(|e| anyhow!(e))?;
        let offer: SdpOffer = serde_json::from_str(offer_json).context("oferta SDP inválida")?;
        // No BWE: its pacer queues up to ~2 s when the encoder overshoots the estimate. We prefer loss to lag.
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .enable_bwe(None)
            .set_stats_interval(Some(Duration::from_secs(1)))
            .build(Instant::now());

        let sockets = gather_candidates(&mut rtc, stun)?;
        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|e| anyhow!("SDP: {e}"))?;
        let answer_json = serde_json::to_string(&answer)?;

        let id = self.door.next_id.fetch_add(1, Relaxed);
        let info = Arc::new(Mutex::new(PeerInfo {
            id,
            name: clean.clone(),
            delivery: "direct".into(),
            ..Default::default()
        }));
        let queued_video = Arc::new(AtomicUsize::new(0));
        let queued_audio = Arc::new(AtomicUsize::new(0));
        let needs_kf = Arc::new(AtomicBool::new(false));
        let awaiting_kf = Arc::new(AtomicBool::new(false));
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
            // Checked under the lock `close_all` drains with, so nobody is left behind.
            if self.closed.load(Relaxed) {
                bail!("A transmissão terminou.");
            }
            if self.is_viewer_banned(&clean, cid) {
                bail!("Quem transmite removeu você ou não liberou sua entrada nesta transmissão.");
            }
            drop_replaced_direct(&mut peers, cid);
            peers.push(Peer {
                tx,
                info: info.clone(),
                queued_video: queued_video.clone(),
                queued_audio: queued_audio.clone(),
                needs_kf: needs_kf.clone(),
                awaiting_kf,
                sframe: false,
                cid: cid.into(),
            });
            self.peer_count.store(peers.len(), Relaxed);
            drop(guard); // on the list now
        }
        // They moved from the relay to a direct connection.
        self.relay_viewers
            .lock()
            .unwrap()
            .retain(|v| !same_viewer(cid, &clean, &v.cid, &v.info.name));
        let hub = Arc::downgrade(self);
        let info2 = info.clone();
        let kf = self.on_keyframe.clone();
        let qpc = self.qpc;
        if let Err(e) = std::thread::Builder::new()
            .name("instscreen-peer".into())
            .spawn(move || {
                crate::prio::streaming("Network");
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
                    None,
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
/// `stun`: ask for our public address. Only a peer across the internet needs it, and without an
/// answer it costs 1.5 s.
pub fn gather_candidates(rtc: &mut Rtc, stun: bool) -> Result<Vec<UdpSocket>> {
    let sockets = bind_sockets()?;
    // STUN all usable sockets in parallel (returns on first reply; max 1500 ms).
    // IPv4 learns the NAT/CGNAT mapping; IPv6 discovers NAT66/NPTv6 mappings if present.
    let srflx: Vec<Option<SocketAddr>> = std::thread::scope(|sc| {
        let hs: Vec<_> = sockets
            .iter()
            .map(|s| {
                sc.spawn(move || {
                    if !stun {
                        return None;
                    }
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

/// Finds a bitrate the path can take. str0m's own estimator stays off because its pacer adds up to
/// 2 s of delay; without any reaction, a slow uplink just loses packets until the picture falls
/// apart.
///
/// A full path and a noisy one lose packets alike, but only on the full one does clearly less reach
/// the other side than we send, resends included. There we go straight to what did get through and
/// try more in steps, each taken back as soon as the delay grows or packets drop. Climbing without
/// that memory meets the same wall, and freezes the picture, every few seconds.
#[derive(Default)]
pub(crate) struct LossEstimator {
    limit: Option<u32>,
    /// What we were sending when the trouble began: above this the limit is not needed.
    clear_at: u32,
    bad: u8,
    /// What got through in the last bad second.
    got: f32,
    /// What the path carried lately without trouble, averaged over some 8 s.
    carried: u32,
    /// Times left to go straight back to the full rate: trouble on a path that was fine until now
    /// is often brief.
    hurry: u8,
    /// The most a full path is known to carry; None while no full path was met.
    fits: Option<u32>,
    /// Seconds left below `fits`, so the queue that built up on the path empties.
    drain: u8,
    /// Trying more than `fits`.
    trying: bool,
    /// Round trip before that.
    calm_rtt: u32,
    /// Seconds until the next step, and how long the last failed try made us wait.
    next_step: u8,
    wait: u8,
}

/// One second of one peer's connection.
#[derive(Default, Clone, Copy)]
pub(crate) struct PathSample {
    pub(crate) loss: Option<f32>,
    /// Audio and video, each counted once.
    pub(crate) sent_kbps: u32,
    /// Everything that went out: with headers and resends.
    pub(crate) wire_kbps: u32,
    pub(crate) rtt_ms: Option<u32>,
}

impl LossEstimator {
    const HIGH: f32 = 0.08;
    const LOW: f32 = 0.03;
    /// Part of what got through that we send afterwards. Headers take 5%; the rest is room for key
    /// frames, which otherwise overflow the path and start the next freeze.
    const SAFE: f32 = 0.8;
    /// More than this part of what we sent got through: that was noise, not a full path.
    const NOISE: f32 = 0.95;
    const DRAIN_S: u8 = 2;
    /// Steps of a try in %. The encoder ignores changes of 10% or less, and a little too much only
    /// makes the delay grow; the big step is for when the old limit is clearly behind.
    const SMALL_STEP: u32 = 11;
    const BIG_STEP: u32 = 44;
    /// Seconds a step has to hold.
    const HOLD_S: u8 = 3;
    const FIRST_WAIT_S: u8 = 4;
    const MAX_WAIT_S: u8 = 32;
    /// A round trip this much longer during a try is our own queue on the path.
    const QUEUE_MS: u32 = 60;

    /// Once per second. Returns the current limit in kbps, None when the path is fine.
    pub(crate) fn tick(&mut self, s: PathSample) -> Option<u32> {
        let loss = s.loss.unwrap_or(0.0);
        let floor = MIN_KBPS / 2;
        if self.drain > 0 {
            // The loss reported now is still that of the full queue. If it lasts, stay low.
            self.drain -= 1;
            if self.drain == 0 && loss < Self::HIGH {
                self.limit = self.fits;
            }
            if self.drain > 0 || self.hurry == 0 {
                return self.limit;
            }
        }
        let queued = s
            .rtt_ms
            .is_some_and(|r| r > self.calm_rtt.saturating_add(Self::QUEUE_MS));
        if self.trying && (loss > Self::LOW || queued) {
            self.wait = (self.wait * 4).min(Self::MAX_WAIT_S);
            self.back_to_fits(floor);
        } else if loss > Self::HIGH && s.sent_kbps >= floor {
            // One bad second is often just Wi-Fi; two in a row is a path that cannot keep up.
            self.bad += 1;
            let got = s.wire_kbps as f32 * (1.0 - loss);
            let last_got = std::mem::replace(&mut self.got, got);
            if self.bad >= 2 {
                self.bad = 0;
                self.clear_at = self.clear_at.max(s.sent_kbps);
                let base = self.limit.map_or(s.sent_kbps, |l| l.min(s.sent_kbps));
                let cut = ((base as u64 * 85 / 100) as u32).max(floor);
                // The loss is a round trip older than the rate: the lower of two seconds is safer.
                // Never far down at once: with many viewers on one upload the loss falls unevenly,
                // and the worst off sets the bitrate for all.
                let fits = ((got.min(last_got) * Self::SAFE) as u32)
                    .max(base / 5 * 2)
                    .max(floor);
                if got < base as f32 * Self::NOISE {
                    self.fits = Some(fits);
                    let was_fine = self.carried > base / 2;
                    self.carried = 0;
                    (self.hurry, self.wait) = if was_fine {
                        (2, 1)
                    } else {
                        (0, Self::FIRST_WAIT_S)
                    };
                    self.back_to_fits(floor);
                } else {
                    self.fits = self.fits.map(|f| f.min(fits));
                    self.limit = Some(cut);
                }
            }
        } else {
            self.bad = 0;
            if loss < Self::LOW {
                match self.limit {
                    Some(l) => self.climb(l, s.sent_kbps, s.rtt_ms.unwrap_or(u32::MAX)),
                    None => self.carried = self.carried / 8 * 7 + s.sent_kbps / 8,
                }
            }
        }
        self.limit
    }

    fn back_to_fits(&mut self, floor: u32) {
        self.bad = 0;
        self.trying = false;
        self.next_step = self.wait;
        self.drain = Self::DRAIN_S;
        self.limit = self.fits.map(|f| (f / 5 * 4).max(floor));
    }

    fn climb(&mut self, l: u32, sent_kbps: u32, rtt_ms: u32) {
        let up = |pct: u32| (l as u64 * (100 + pct as u64) / 100).min(u32::MAX as u64) as u32;
        match self.fits {
            None if up(8) >= self.clear_at => *self = Self::default(),
            None => self.limit = Some(up(8)),
            // The first calm second after the trouble.
            Some(_) if self.hurry > 0 && !self.trying => {
                self.hurry -= 1;
                self.trying = true;
                self.calm_rtt = rtt_ms;
                self.next_step = Self::HOLD_S;
                self.limit = Some(self.clear_at);
            }
            Some(fits) if l < fits => self.limit = Some(up(8).min(fits)),
            // The encoder is late or the screen is calm: this step has proved nothing yet.
            Some(_) if self.trying && l < self.clear_at && sent_kbps < l / 10 * 9 => {}
            Some(_) if self.next_step > 1 => self.next_step -= 1,
            // The last step held all the way up: the path has room again.
            Some(_) if self.trying && l >= self.clear_at => *self = Self::default(),
            Some(fits) => {
                let past = l > fits / 5 * 8;
                if past {
                    // Not the path it was. Until then a try that fails goes back to `fits`.
                    self.fits = Some(l / 10 * 9);
                    self.wait = Self::FIRST_WAIT_S;
                }
                if !self.trying {
                    self.trying = true;
                    self.calm_rtt = rtt_ms;
                }
                self.next_step = Self::HOLD_S;
                let pct = if past {
                    Self::BIG_STEP
                } else {
                    Self::SMALL_STEP
                };
                self.limit = Some(up(pct).min(self.clear_at));
            }
        }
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

/// Clearly on our own network: both ends reach each other at their own addresses, without STUN.
/// Stricter than [`is_private_or_cgnat`]: CGNAT can be a stranger at the same provider, loopback can
/// be the end of a tunnel, and `bind_sockets` offers no link-local or IPv6 ULA address.
fn is_lan_ip(ip: IpAddr) -> bool {
    matches!(ip.to_canonical(), IpAddr::V4(v) if v.is_private())
}

/// [`is_lan_ip`] for the `ip:port` of a link, `Host` header or socket. A name is not clear enough.
pub fn is_lan_addr(addr: &str) -> bool {
    addr.parse::<SocketAddr>().is_ok_and(|a| is_lan_ip(a.ip()))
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

/// Pauses before the goodbye is said again, and then once more. Far enough apart to outlive a short
/// burst of loss, and over before the next session is up.
const GOODBYE_AGAIN: [Duration; 2] = [Duration::from_millis(30), Duration::from_millis(90)];

/// Ends the connection. The relay is told (DTLS goodbye), so it lets everyone on this session go at
/// once instead of waiting for silence. Someone connected directly is not: apps up to v0.12.12
/// ignore the goodbye and would keep a frozen picture forever, while silence ends them in seconds.
pub fn hang_up(rtc: &mut Rtc, relay: bool, sock_map: &[(SocketAddr, Arc<UdpSocket>)]) {
    if !relay || rtc.close().is_err() {
        return rtc.disconnect();
    }
    // The goodbye is only queued: it leaves here, before the socket goes away.
    let mut said = Vec::new();
    while let Ok(out) = rtc.poll_output() {
        match out {
            Output::Transmit(t) => {
                if let Some((_, s)) = sock_map.iter().find(|(a, _)| *a == t.source) {
                    let _ = s.send_to(&t.contents, t.destination);
                    said.push((s.clone(), t));
                }
            }
            Output::Timeout(_) => break,
            Output::Event(_) => {}
        }
    }
    // It is one packet that DTLS never repeats, and without it everyone waits for silence. So the
    // same bytes go out again: whoever has them ignores the copies. On a thread, because nobody
    // should wait for this, and holding the socket, so no new session can get its address meanwhile.
    let _ = std::thread::Builder::new()
        .name("instscreen-goodbye".into())
        .spawn(move || {
            for pause in GOODBYE_AGAIN {
                std::thread::sleep(pause);
                for (s, t) in &said {
                    let _ = s.send_to(&t.contents, t.destination);
                }
            }
        });
}

/// Spreads large video UDP bursts (e.g. 60–120 packet IDR keyframes) across a few milliseconds
/// so home routers, Wi-Fi, and VPS NICs don't drop packets from instantaneous 4 Gbps bursts.
/// Non-primary-video packets (STUN, DTLS, RTCP, NACK, Opus audio, and video RTX retransmissions)
/// bypass pacing immediately so loss recovery never waits behind new frames; primary video packets
/// (including small tail fragments) stay strictly in order.
struct BurstPacer {
    queue: VecDeque<(SocketAddr, SocketAddr, Vec<u8>, Instant)>,
    burst_sent: usize,
    next_slot: Instant,
}

impl BurstPacer {
    /// Video packets allowed per 1 ms pacing slot (~38 Mbps steady, ~14 ms for a 60-packet IDR).
    /// Aligned to Windows' 1 ms timer quantum so wakeups don't double-burst 12 packets at once.
    const BURST_PKTS: usize = 4;
    const STEP: Duration = Duration::from_millis(1);
    const MAX_QUEUED: usize = 256;

    fn new(now: Instant) -> Self {
        Self {
            queue: VecDeque::with_capacity(64),
            burst_sent: 0,
            next_slot: now,
        }
    }

    /// SRTP leaves the RTP header readable: version 2 and the negotiated primary video PT.
    /// RTCP types (200–206) land on 72–78 here, and video RTX uses a separate PT, so both bypass.
    fn is_video(data: &[u8], video_pt: Option<u8>) -> bool {
        data.len() > 1 && data[0] >> 6 == 2 && Some(data[1] & 0x7f) == video_pt
    }

    /// True only when real unsent video packets are actively backed up in the pacer queue.
    /// Unlike str0m's `NullPacer` `queue_info()` (which is never cleared after `poll_output()`
    /// drains `SendQueue`), this immediately returns `false` once the queue is empty.
    fn is_congested(&self, now: Instant) -> bool {
        self.queue.len() >= MAX_PACER_CONGESTED_PKTS
            || self.queue.front().is_some_and(|(_, _, _, enqueued)| {
                now.saturating_duration_since(*enqueued) > MAX_SEND_QUEUE_AGE
            })
    }

    fn send_or_queue(
        &mut self,
        now: Instant,
        video_pt: Option<u8>,
        source: SocketAddr,
        dest: SocketAddr,
        data: Vec<u8>,
        send: &mut impl FnMut(SocketAddr, SocketAddr, &[u8]),
    ) {
        if !Self::is_video(&data, video_pt) {
            send(source, dest, &data);
            return;
        }
        if self.queue.is_empty() {
            if now >= self.next_slot {
                self.burst_sent = 0;
                self.next_slot = now + Self::STEP;
            }
            if self.burst_sent < Self::BURST_PKTS {
                self.burst_sent += 1;
                send(source, dest, &data);
                return;
            }
        }
        if self.queue.len() >= Self::MAX_QUEUED {
            // Never let pacing accumulate unbounded latency: drain the front immediately.
            if let Some((s, d, p, _)) = self.queue.pop_front() {
                send(s, d, &p);
            }
        }
        self.queue.push_back((source, dest, data, now));
    }

    fn flush_due(&mut self, now: Instant, send: &mut impl FnMut(SocketAddr, SocketAddr, &[u8])) {
        if self.queue.is_empty() || now < self.next_slot {
            return;
        }
        // Catch up across missed slots without bursting more than 2× BURST_PKTS at once.
        let slots = (now.saturating_duration_since(self.next_slot).as_micros()
            / Self::STEP.as_micros().max(1)
            + 1)
        .min(2) as usize;
        let budget = slots * Self::BURST_PKTS;
        let mut sent = 0;
        while sent < budget
            && let Some((s, d, p, _)) = self.queue.pop_front()
        {
            send(s, d, &p);
            sent += 1;
        }
        self.burst_sent = sent.min(Self::BURST_PKTS);
        self.next_slot = now + Self::STEP;
    }

    fn next_due(&self) -> Option<Instant> {
        (!self.queue.is_empty()).then_some(self.next_slot)
    }
}

/// What `run_peer` needs to know when we made the offer (SFU) instead of answering one.
struct Publisher {
    video: Mid,
    audio: Mid,
    /// Called once connected.
    on_up: Box<dyn FnOnce() + Send>,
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
    publisher: Option<Publisher>,
) -> Result<()> {
    let sock_map: Vec<(SocketAddr, Arc<UdpSocket>)> = sockets
        .into_iter()
        .filter_map(|s| s.local_addr().ok().map(|a| (a, s)))
        .collect();
    let mut video: Option<(Mid, Pt)> = None;
    let mut audio: Option<(Mid, Pt)> = None;
    let mut on_up = None;
    let relay = publisher.is_some();
    if let Some(p) = publisher {
        // str0m only announces media (`MediaAdded`) to the side that receives the offer. Here we
        // made it, so without this nothing would ever be sent.
        video = pick_pt(&mut rtc, p.video, Codec::H264).map(|pt| (p.video, pt));
        audio = pick_pt(&mut rtc, p.audio, Codec::Opus).map(|pt| (p.audio, pt));
        if video.is_none() {
            bail!("o relé não aceitou H.264");
        }
        on_up = Some(p.on_up);
    }
    let mut connected = false;
    let mut awaiting_kf = false;
    let mut goodbye = false;
    let mut rtx_tuned = false;
    let mut disconnected_at: Option<Instant> = None;
    let mut last_kf = Instant::now() - Duration::from_secs(10);
    let mut sent_bytes = 0u64;
    let mut sent_mark = (Instant::now(), 0u64);
    let mut loss = LossEstimator::default();
    let mut wire_mark = (Instant::now(), 0u64);
    let started = Instant::now();
    let mut pacer = BurstPacer::new(started);
    let mut send_udp = |source: SocketAddr, dest: SocketAddr, data: &[u8]| {
        if let Some((_, s)) = sock_map.iter().find(|(a, _)| *a == source) {
            let _ = s.send_to(data, dest);
        }
    };
    let tune_rtx = |rtc: &mut Rtc, video: Option<(Mid, Pt)>, tuned: &mut bool| {
        if !*tuned
            && let Some((mid, _)) = video
            && let Some(s) = rtc.direct_api().stream_tx_by_mid(mid, None)
        {
            // Disable str0m's 15% RTX ratio cap: during IDR loss bursts, dropping the resend
            // queue forces browsers to freeze at 0-1 fps until the next keyframe.
            s.set_rtx_cache(2048, Duration::from_secs(3), None);
            *tuned = true;
        }
    };
    tune_rtx(&mut rtc, video, &mut rtx_tuned);
    // Kick str0m's ICE agent immediately (poll_timeout stays None until the first Timeout input,
    // which otherwise stalls ICE connectivity checks for the full 1 s stats interval).
    rtc.handle_input(Input::Timeout(started))?;
    loop {
        pacer.flush_due(Instant::now(), &mut send_udp);
        let timeout = loop {
            match rtc.poll_output()? {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    pacer.send_or_queue(
                        Instant::now(),
                        video.map(|(_, pt)| *pt),
                        t.source,
                        t.destination,
                        t.contents.into(),
                        &mut send_udp,
                    );
                }
                Output::Event(e) => match e {
                    Event::Connected => {
                        connected = true;
                        disconnected_at = None;
                        info.lock().unwrap().connected = true;
                        tune_rtx(&mut rtc, video, &mut rtx_tuned);
                        if let Some(f) = on_up.take() {
                            f();
                        }
                        on_keyframe();
                    }
                    Event::MediaAdded(m) => {
                        if m.kind == MediaKind::Video {
                            video = pick_pt(&mut rtc, m.mid, Codec::H264).map(|pt| (m.mid, pt));
                            tune_rtx(&mut rtc, video, &mut rtx_tuned);
                        } else {
                            audio = pick_pt(&mut rtc, m.mid, Codec::Opus).map(|pt| (m.mid, pt));
                        }
                    }
                    Event::KeyframeRequest(_) => {
                        // Served below, at most every 500 ms: late is fine, ignored is not (whoever
                        // asked just missed the previous one).
                        needs_kf.store(true, Relaxed);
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
                        let dt = wire_mark.0.elapsed().as_secs_f64().max(0.001);
                        let wire = s.peer_bytes_tx.saturating_sub(wire_mark.1);
                        wire_mark = (Instant::now(), s.peer_bytes_tx);
                        i.bwe_kbps = loss.tick(PathSample {
                            loss: s.egress_loss_fraction,
                            sent_kbps: i.sent_kbps,
                            wire_kbps: (wire as f64 * 8.0 / 1000.0 / dt) as u32,
                            rtt_ms: s.rtt.map(|r| r.as_millis() as u32),
                        });
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        disconnected_at.get_or_insert_with(Instant::now);
                    }
                    Event::IceConnectionStateChange(
                        IceConnectionState::Connected | IceConnectionState::Completed,
                    ) => {
                        disconnected_at = None;
                    }
                    // str0m does nothing more after this, not even notice the silence.
                    Event::Closed => goodbye = true,
                    _ => {}
                },
            }
        };
        if goodbye {
            if relay {
                // An error, so publishing again waits a little if the relay keeps doing this.
                bail!("o relé encerrou a conexão");
            }
            return Ok(());
        }
        if !connected && started.elapsed() > Duration::from_secs(30) {
            bail!("não conectou em 30 s");
        }
        if disconnected_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(4)) {
            bail!("conexão perdida");
        }
        if connected && last_kf.elapsed() >= KEYFRAME_COOLDOWN && needs_kf.swap(false, Relaxed) {
            last_kf = Instant::now();
            on_keyframe();
        }
        let now = Instant::now();
        pacer.flush_due(now, &mut send_udp);
        if now >= timeout {
            rtc.handle_input(Input::Timeout(now))?;
            continue;
        }
        let next_wake = match pacer.next_due() {
            Some(due) => timeout.min(due),
            None => timeout,
        };
        let wait = next_wake
            .saturating_duration_since(now)
            .min(Duration::from_millis(250));
        let first = match rx.recv_timeout(wait) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        let now = Instant::now();
        pacer.flush_due(now, &mut send_udp);
        if first.is_none() {
            if now >= timeout {
                rtc.handle_input(Input::Timeout(now))?;
            }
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
                            // Guard against real wire backlog: check live `BurstPacer` state, NOT
                            // str0m's `NullPacer` `queue_info()` (which stays stale after draining
                            // `SendQueue` and would falsely shed P-frames after any >100 ms gap or
                            // >180 KB IDR).
                            let congested = pacer.is_congested(now);
                            let (send_now, req_kf) =
                                shed_video_frame(congested, keyframe, &mut awaiting_kf);
                            if req_kf {
                                needs_kf.store(true, Relaxed);
                            }
                            if send_now && let Some(w) = rtc.writer(mid) {
                                sent_bytes += data.len() as u64;
                                let rtp = MediaTime::from_90khz((t.max(0) as u64) * 9 / 1000);
                                // min=0 lets receivers render immediately on clean links; max=100ms
                                // gives Chrome room to absorb jitter and NACK/RTX recovery instead
                                // of freezing when max=0 drops slightly late packets.
                                w.playout_delay(MediaTime::ZERO, MediaTime::from_millis(100))
                                    .write(pt, qpc.instant(t), rtp, data)?;
                            }
                        }
                    }
                    Msg::Audio(data, rtp_time, capture_time) => {
                        queued_audio.fetch_sub(1, Relaxed);
                        if let (true, Some((mid, pt))) = (connected, audio)
                            && let Some(w) = rtc.writer(mid)
                        {
                            sent_bytes += data.len() as u64;
                            // Capture wallclock (not send time) for RTCP SR lip-sync, with a small
                            // 20–80 ms playout window so NetEQ absorbs internet jitter without
                            // starving (0 ms stutter) or bloating to 400 ms lag.
                            w.playout_delay(MediaTime::from_millis(20), MediaTime::from_millis(80))
                                .write(
                                    pt,
                                    qpc.instant(capture_time),
                                    MediaTime::new(
                                        rtp_time,
                                        str0m::media::Frequency::FORTY_EIGHT_KHZ,
                                    ),
                                    data,
                                )?;
                        }
                    }
                    Msg::Close => {
                        hang_up(&mut rtc, relay, &sock_map);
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

/// Keeps the relay publisher up while someone needs it: publishes again after a drop (network,
/// SFU restart, session limit, key change) and stops once no relay viewer is left.
fn supervise_sfu(hub: &Arc<Hub>) {
    let done = Arc::new(AtomicBool::new(false));
    {
        let (hub, done) = (Arc::downgrade(hub), done.clone());
        let _ = std::thread::Builder::new()
            .name("instscreen-sfu-watch".into())
            .spawn(move || watch_relay(&hub, &done));
    }
    let mut backoff = Duration::from_secs(1);
    loop {
        hub.sfu.lock().unwrap().starting = true;
        let started = Instant::now();
        let r = run_sfu_publisher(hub);
        let was_up = std::mem::replace(&mut hub.sfu.lock().unwrap().publisher_up, false);
        if let Err(e) = &r {
            eprintln!("[sfu] publicação: {e:#}");
        }
        {
            // Decided under the lock so a viewer arriving now either sees `starting` or starts a
            // new supervisor.
            let mut g = hub.sfu.lock().unwrap();
            let needed = !hub.relay_viewers.lock().unwrap().is_empty()
                || !hub.joining.lock().unwrap().is_empty();
            if hub.closed.load(Relaxed) || !needed {
                (g.starting, g.supervised) = (false, false);
                break;
            }
            // Relay really down: let people in directly instead of making each one wait for it.
            g.starting = backoff <= Duration::from_secs(2);
        }
        if was_up && started.elapsed() > Duration::from_secs(30) {
            backoff = Duration::from_secs(1);
        }
        // A deliberate restart (key change) should not make people wait.
        if r.is_err() || !was_up {
            let until = Instant::now() + backoff;
            while Instant::now() < until && !hub.closed.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
            }
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    }
    done.store(true, Relaxed);
}

/// Follows the relay while the supervisor runs: forgets viewers who left, notices a publisher the
/// SFU no longer has, and ends an upload nobody watches.
fn watch_relay(hub: &std::sync::Weak<Hub>, done: &AtomicBool) {
    let mut polled = Instant::now();
    let mut busy = Instant::now();
    let mut lost = 0u8;
    while !done.load(Relaxed) {
        std::thread::sleep(Duration::from_millis(500));
        let Some(hub) = hub.upgrade() else { return };
        if hub.closed.load(Relaxed) {
            return;
        }
        // Evict stale relay entries even when the Worker's status endpoint is unreachable so an
        // abandoned publisher still winds down after RELAY_IDLE.
        hub.relay_viewers
            .lock()
            .unwrap()
            .retain(|v| v.confirmed.elapsed() < RELAY_SEAT_TTL * 2);
        let sessions = hub.relay_sessions();
        if !sessions.is_empty() || !hub.joining.lock().unwrap().is_empty() {
            busy = Instant::now();
        } else if busy.elapsed() > RELAY_IDLE {
            busy = Instant::now();
            hub.drop_publisher();
            continue;
        }
        if polled.elapsed() < RELAY_POLL || sessions.is_empty() {
            continue;
        }
        polled = Instant::now();
        let Ok((url, room, auth)) = hub.sfu_target() else {
            continue;
        };
        // An older Worker has no `status`: the error only means we know nothing new.
        let Ok(st) = crate::sfu::status(&url, &room, &auth, &sessions) else {
            continue;
        };
        hub.apply_relay_status(&st.sessions);
        let up = hub.sfu.lock().unwrap().publisher_up;
        if up && matches!(st.publisher.as_str(), "gone" | "closed" | "failed") {
            // Twice, so a republish in progress is not mistaken for a loss.
            lost += 1;
            if lost >= 2 {
                lost = 0;
                eprintln!("[sfu] o relé perdeu a publicação; publicando de novo");
                hub.drop_publisher();
            }
        } else {
            lost = 0;
        }
    }
}

fn run_sfu_publisher(hub: &Arc<Hub>) -> Result<()> {
    let key_gen = hub.key_gen.load(Relaxed);
    let (signal_url, room, auth) = hub.sfu_target()?;
    let answer_hash = hub.sfu.lock().unwrap().answer_hash.clone();
    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, false)
        .enable_bwe(None)
        .set_stats_interval(Some(Duration::from_secs(1)))
        .build(Instant::now());
    // The relay has a public address and learns ours from our first packet.
    let sockets = gather_candidates(&mut rtc, false)?;
    let mut api = rtc.sdp_api();
    let vmid = api.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
    let amid = api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
    let (offer, pending) = api.apply().ok_or_else(|| anyhow!("oferta SFU vazia"))?;
    let offer_json = serde_json::to_value(&offer)?;
    let tracks = [
        serde_json::json!({"location":"local","mid": vmid.to_string(), "trackName": "video"}),
        serde_json::json!({"location":"local","mid": amid.to_string(), "trackName": "audio"}),
    ];
    let minted = crate::sfu::mint_publish(
        &signal_url,
        &room,
        &auth,
        &answer_hash,
        &offer_json,
        &tracks,
    )?;
    let answer: SdpAnswer = serde_json::from_value(minted["sessionDescription"].clone())
        .context("resposta SFU sem SDP")?;
    rtc.sdp_api()
        .accept_answer(pending, answer)
        .map_err(|e| anyhow!("SDP SFU: {e}"))?;

    let id = hub.door.next_id.fetch_add(1, Relaxed);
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
    let awaiting_kf = Arc::new(AtomicBool::new(false));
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
        if hub.closed.load(Relaxed) || hub.key_gen.load(Relaxed) != key_gen {
            return Ok(());
        }
        peers.push(Peer {
            tx,
            info: info.clone(),
            queued_video: queued_video.clone(),
            queued_audio: queued_audio.clone(),
            needs_kf: needs_kf.clone(),
            awaiting_kf,
            sframe: true,
            cid: String::new(),
        });
        hub.peer_count.store(peers.len(), Relaxed);
    }
    // Only once media can really flow are viewers sent to the relay.
    let on_up = {
        let hub = Arc::downgrade(hub);
        Box::new(move || {
            if let Some(hub) = hub.upgrade() {
                let mut g = hub.sfu.lock().unwrap();
                g.publisher_up = true;
                g.starting = false;
            }
        })
    };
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
        Some(Publisher {
            video: vmid,
            audio: amid,
            on_up,
        }),
    );
    let mut peers = hub.peers.lock().unwrap();
    peers.retain(|p| p.info.lock().unwrap().id != id);
    hub.peer_count.store(peers.len(), Relaxed);
    r
}

/// The other end of a `test_connection`, on its own thread.
#[cfg(test)]
pub(crate) struct TestEnd {
    pub events: Receiver<&'static str>,
    /// Set it to say goodbye.
    pub leave: Arc<AtomicBool>,
    /// While set, every packet to it gets lost the first time: only an exact copy arrives.
    pub lossy: Arc<AtomicBool>,
}

/// Two real peers over loopback: ours (nobody runs it yet) with its socket, and the other end.
#[cfg(test)]
pub(crate) fn test_connection() -> (Rtc, Arc<UdpSocket>, Mid, Mid, TestEnd) {
    let peer = || {
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .build(Instant::now());
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        rtc.add_local_candidate(Candidate::host(s.local_addr().unwrap(), "udp").unwrap());
        (rtc, s)
    };
    let ((mut rtc, socket), (mut far, far_socket)) = (peer(), peer());
    let mut api = rtc.sdp_api();
    let video = api.add_media(MediaKind::Video, Direction::SendRecv, None, None, None);
    let audio = api.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
    let (offer, pending) = api.apply().unwrap();
    let answer = far.sdp_api().accept_offer(offer).unwrap();
    rtc.sdp_api().accept_answer(pending, answer).unwrap();

    let (tx, events) = channel();
    let leave = Arc::new(AtomicBool::new(false));
    let leaving = leave.clone();
    let lossy = Arc::new(AtomicBool::new(false));
    let losing = lossy.clone();
    std::thread::spawn(move || {
        let local = far_socket.local_addr().unwrap();
        far_socket
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let mut buf = [0u8; 2048];
        let mut lost: Vec<Vec<u8>> = Vec::new();
        let started = Instant::now();
        far.handle_input(Input::Timeout(started)).unwrap();
        while started.elapsed() < Duration::from_secs(30) {
            if leaving.swap(false, Relaxed) {
                far.close().unwrap();
            }
            loop {
                match far.poll_output().unwrap() {
                    Output::Timeout(_) => break,
                    Output::Transmit(t) => {
                        let _ = far_socket.send_to(&t.contents, t.destination);
                    }
                    Output::Event(Event::Connected) => drop(tx.send("connected")),
                    Output::Event(Event::Closed) => drop(tx.send("closed")),
                    Output::Event(_) => {}
                }
            }
            let got = far_socket.recv_from(&mut buf);
            if let Ok((n, _)) = got
                && losing.load(Relaxed)
                && !lost.iter().any(|p| **p == buf[..n])
            {
                lost.push(buf[..n].to_vec());
                continue;
            }
            let now = Instant::now();
            if let Ok((n, source)) = got
                && let Ok(contents) = buf[..n].try_into()
            {
                let proto = Protocol::Udp;
                let input = Input::Receive(
                    now,
                    Receive {
                        proto,
                        source,
                        destination: local,
                        contents,
                    },
                );
                let _ = far.handle_input(input);
            }
            let _ = far.handle_input(Input::Timeout(now));
        }
    });
    (
        rtc,
        Arc::new(socket),
        video,
        audio,
        TestEnd {
            events,
            leave,
            lossy,
        },
    )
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

    /// Someone watching through the relay, for the UI tests.
    pub fn test_viewer(&self, name: &str) {
        self.relay_viewers.lock().unwrap().push(RelayViewer {
            info: PeerInfo {
                id: self.door.next_id.fetch_add(1, Relaxed),
                name: name.into(),
                connected: true,
                route: RELAY_ROUTE.into(),
                delivery: "relay".into(),
                rtt_ms: None,
                bwe_kbps: None,
                loss_pct: None,
                sent_kbps: 0,
            },
            cid: name.into(),
            session: String::new(),
            since: Instant::now(),
            confirmed: Instant::now(),
        });
    }

    /// Someone waiting to be let in, for the UI tests.
    pub fn test_knock(&self, name: &str) {
        self.door
            .pending
            .lock()
            .unwrap()
            .push((name.into(), name.into(), Instant::now()));
    }

    pub fn test_drop_publisher(&self) {
        self.drop_publisher();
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

    /// `run_peer` on a real connection. Returns how it ended (when it does), our end and the other.
    fn running_peer(relay: bool) -> (Receiver<Result<()>>, Sender<Msg>, TestEnd) {
        let (rtc, socket, video, audio, far) = test_connection();
        let (tx, rx) = channel::<Msg>();
        let to_peer = tx.clone();
        spawn_udp_readers(std::slice::from_ref(&socket), move |data, source, dest| {
            to_peer.send(Msg::Packet { data, source, dest }).is_ok()
        })
        .unwrap();
        let (ended, end) = channel();
        let (up, connected) = channel();
        std::thread::spawn(move || {
            let count = || Arc::new(AtomicUsize::new(0));
            let publisher = relay.then(|| Publisher {
                video,
                audio,
                on_up: Box::new(|| {}),
            });
            let _ = ended.send(run_peer(
                rtc,
                vec![socket],
                rx,
                Arc::default(),
                // Asked for a keyframe: our side is connected.
                Arc::new(move || up.send(()).unwrap_or(())),
                QpcClock::new(),
                count(),
                count(),
                Arc::default(),
                publisher,
            ));
        });
        assert_eq!(far.events.recv_timeout(SOON), Ok("connected"));
        connected.recv_timeout(SOON).unwrap();
        (end, tx, far)
    }

    const SOON: Duration = Duration::from_secs(10);

    #[test]
    fn dropping_the_publisher_tells_the_relay_at_once() {
        let (end, tx, far) = running_peer(true);
        let t = Instant::now();
        tx.send(Msg::Close).unwrap();
        assert!(end.recv_timeout(SOON).unwrap().is_ok());
        assert_eq!(far.events.recv_timeout(SOON), Ok("closed"));
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    }

    #[test]
    fn a_lost_goodbye_is_said_again() {
        let (end, tx, far) = running_peer(true);
        far.lossy.store(true, Relaxed);
        let t = Instant::now();
        tx.send(Msg::Close).unwrap();
        assert!(end.recv_timeout(SOON).unwrap().is_ok());
        let heard = far.events.recv_timeout(Duration::from_secs(2));
        assert_eq!(heard, Ok("closed"), "after {:?}", t.elapsed());
    }

    /// Apps up to v0.12.12 do not survive a goodbye on a direct connection: silence only.
    #[test]
    fn a_direct_viewer_gets_silence_not_a_goodbye() {
        let (end, tx, far) = running_peer(false);
        tx.send(Msg::Close).unwrap();
        assert!(end.recv_timeout(SOON).unwrap().is_ok());
        assert!(far.events.recv_timeout(Duration::from_secs(1)).is_err());
    }

    #[test]
    fn a_goodbye_ends_our_side_too() {
        for relay in [true, false] {
            let (end, _tx, far) = running_peer(relay);
            far.leave.store(true, Relaxed);
            let r = end.recv_timeout(Duration::from_secs(2)).expect("ended");
            assert_eq!(r.is_err(), relay, "only a relay that hangs up is an error");
        }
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
        hub.note_relay_viewer("Maria", "cidmaria1", "s1");
        let peers = hub.peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].delivery, "relay");
        hub.kick(peers[0].id);
        assert!(hub.peers().is_empty());
        assert!(hub.is_banned("Maria"));
        assert!(!hub.has_relay_session("s1"), "a late answer is refused");
        assert!(
            hub.admit("Outra", "cidmaria1", true).is_err(),
            "same viewer under another name stays out"
        );
        assert!(hub.admit("Ana", "cidana001", true).is_ok());
    }

    #[test]
    fn kicking_a_relay_viewer_changes_the_key_and_republishes() {
        use crate::media::e2ee::{FrameCryptor, protect_opus, unprotect_opus};
        let hub = Hub::new(6000, 0, 5, Arc::new(|| {}));
        hub.configure_sfu(
            String::new(),
            "sala".into(),
            "link".into(),
            "segredo",
            false,
        );
        let (mut peer, rx) = test_peer(0);
        peer.sframe = true;
        hub.peers.lock().unwrap().push(peer);
        hub.peer_count.store(1, Relaxed);
        hub.note_relay_viewer("Maria", "cidmaria1", "s1");
        assert!(hub.rotated_media_key().is_none(), "the link key until then");
        let id = hub.peers()[0].id;
        hub.kick(id);
        let key = hub.rotated_media_key().expect("new key");
        assert!(
            matches!(rx.try_recv(), Ok(Msg::Close)),
            "publisher restarts"
        );
        let c = hub.cryptor.lock().unwrap().clone().unwrap();
        let sealed = protect_opus(&c, b"som", 9);
        assert!(unprotect_opus(&FrameCryptor::new("link"), &sealed).is_none());
        assert_eq!(
            unprotect_opus(&FrameCryptor::new(&key), &sealed).as_deref(),
            Some(&b"som"[..])
        );
    }

    #[test]
    fn full_room_applies_to_the_relay_and_reconnects_keep_their_seat() {
        let hub = Hub::new(6000, 0, 2, Arc::new(|| {}));
        hub.note_relay_viewer("Ana", "cidana001", "s1");
        hub.note_relay_viewer("Bia", "cidbia001", "s2");
        assert!(hub.admit("Rui", "cidrui001", true).is_err());
        assert!(hub.admit("Rui", "cidrui001", false).is_err());
        assert!(hub.admit("Ana", "cidana001", true).is_ok());
        // Someone else using Ana's name is not Ana.
        assert!(hub.admit("Ana", "cidoutra1", true).is_err());
        // A reservation in progress counts too.
        hub.apply_relay_status(&[("s2".into(), "closed".into())]);
        let seat = hub.admit("Rui", "cidrui001", true);
        assert!(seat.is_ok());
        assert!(hub.admit("Leo", "cidleo001", true).is_err());
        drop(seat);
        assert!(hub.admit("Leo", "cidleo001", true).is_ok());
    }

    #[test]
    fn relay_frames_have_chrome_parseable_slice_header() {
        let hub = Hub::new(6000, 0, 5, Arc::new(|| {}));
        hub.configure_sfu(
            String::new(),
            "sala".into(),
            "link".into(),
            "segredo",
            false,
        );
        let (mut peer, rx) = test_peer(0);
        peer.sframe = true;
        hub.peers.lock().unwrap().push(peer);
        hub.peer_count.store(1, Relaxed);
        hub.send_video(vec![0, 0, 0, 1, 0x41, 0x9a, 1, 2, 3].into(), 0, false);
        let Ok(Msg::Video(au, ..)) = rx.try_recv() else {
            panic!("no frame")
        };
        let nals: Vec<_> = crate::media::encoder::nals(&au).collect();
        assert_eq!(nals.len(), 1);
        assert_eq!(nals[0].0, 1);
        // Top 3 bits `111` parse as first_mb=0, slice_type=0, pps_id=0 in Chromium's depacketizer.
        assert_eq!(nals[0].1[1] & 0xe0, 0xe0);
        let c = crate::media::e2ee::FrameCryptor::new("link");
        let plain = crate::media::e2ee::unprotect_annex_b(&c, &au).unwrap();
        assert!(plain.ends_with(&[0x41, 0x9a, 1, 2, 3]));
    }

    #[test]
    fn empty_cid_cannot_hijack_viewer_and_amigo_kick_only_bans_that_id() {
        let hub = Hub::new(6000, 0, 1, Arc::new(|| {}));
        hub.note_relay_viewer("Ana", "cidana001", "s1");
        // Empty cid must never match a viewer who has a real cid.
        assert!(hub.admit("Ana", "", true).is_err());

        let hub2 = Hub::new(6000, 0, 3, Arc::new(|| {}));
        hub2.note_relay_viewer("Amigo", "cidamigo1", "s1");
        hub2.note_relay_viewer("Amigo", "cidamigo2", "s2");
        let id1 = hub2.peers()[0].id;
        hub2.kick(id1);
        assert!(hub2.admit("Amigo", "cidamigo1", true).is_err());
        assert!(hub2.admit("Amigo", "cidamigo2", true).is_ok());
        assert!(
            hub2.try_note_relay_viewer("Amigo", "cidamigo1", "s3")
                .is_err()
        );
    }

    #[test]
    fn private_knock_respects_banned_ids_and_refusal_bans_cid() {
        let hub = Hub::new(6000, 0, 5, Arc::new(|| {}));
        hub.set_private(true);
        assert!(hub.knock_with_cid("Rui", "cidrui001").is_some());
        hub.answer("Rui", false);
        // Same viewer trying again under a new name must not re-enter pending and must be refused.
        assert!(hub.knock_with_cid("Outro", "cidrui001").is_none());
        assert!(hub.admit("Outro", "cidrui001", true).is_err());
    }

    #[test]
    fn full_room_comes_back_all_at_once() {
        let hub = Hub::new(6000, 0, 2, Arc::new(|| {}));
        hub.note_relay_viewer("Ana", "cidana001", "s1");
        hub.note_relay_viewer("Bia", "cidbia001", "s2");
        let bia = hub.admit("Bia", "cidbia001", true);
        assert!(bia.is_ok());
        let ana = hub.admit("Ana", "cidana001", true);
        assert!(ana.is_ok(), "Bia on her way back is not a third person");
        assert!(hub.admit("Rui", "cidrui001", true).is_err());
        assert!(
            hub.admit("Bia", "cidbia001", true).is_err(),
            "one id, one seat"
        );
        // Their old sessions end meanwhile: the seats stay theirs.
        hub.apply_relay_status(&[("s1".into(), "closed".into()), ("s2".into(), "gone".into())]);
        assert!(hub.admit("Rui", "cidrui001", true).is_err());
        drop((ana, bia));
        assert!(hub.admit("Rui", "cidrui001", true).is_ok());
    }

    #[test]
    fn relay_status_removes_only_who_left() {
        let hub = Hub::new(6000, 0, 9, Arc::new(|| {}));
        for (n, s) in [("Ana", "s1"), ("Bia", "s2"), ("Rui", "s3"), ("Leo", "s4")] {
            hub.note_relay_viewer(n, "", s);
        }
        let st = |id: &str, s: &str| (id.to_string(), s.to_string());
        hub.apply_relay_status(&[
            st("s1", "connected"),
            st("s2", "gone"),
            st("s3", "connecting"),
        ]);
        let names: Vec<_> = hub.peers().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["Ana", "Rui", "Leo"], "no news about Leo: keep");
    }

    #[test]
    fn loss_estimator_backs_off_and_recovers() {
        let mut e = LossEstimator::default();
        // Noise: resends make up for the loss, so as much gets through as we send.
        let mut tick = |loss: Option<f32>, sent_kbps: u32| {
            e.tick(PathSample {
                loss,
                sent_kbps,
                wire_kbps: (sent_kbps as f32 / (1.0 - loss.unwrap_or(0.0))) as u32,
                rtt_ms: None,
            })
        };
        assert_eq!(tick(Some(0.5), 6000), None, "one bad second is not enough");
        assert_eq!(tick(Some(0.0), 6000), None);
        assert_eq!(tick(Some(0.2), 6000), None);
        assert_eq!(tick(Some(0.2), 6000), Some(5100));
        assert_eq!(tick(Some(0.05), 5100), Some(5100), "some loss: hold");
        assert_eq!(tick(Some(0.0), 5100), Some(5508));
        assert_eq!(tick(None, 5500), Some(5948));
        assert_eq!(tick(None, 5900), None, "back to normal");
        // A nearly idle screen says nothing about the path.
        assert_eq!(tick(Some(0.9), 100), None);
        assert_eq!(tick(Some(0.9), 100), None);
        // Never below the floor.
        for _ in 0..100 {
            tick(Some(0.9), 800);
        }
        assert_eq!(tick(Some(0.05), 800), Some(MIN_KBPS / 2));
    }

    /// What one simulated second looked like: kbps sent, share of packets the path dropped, RTT.
    struct Second {
        kbps: u32,
        loss: f64,
        rtt_ms: f64,
    }

    /// A 6 Mbps stream over a path with a 200 ms queue, with the encoder's and the loop's delays.
    /// `path` gives kbps and random loss for each second.
    fn over_a_path(secs: usize, base_rtt: f64, path: impl Fn(usize) -> (f64, f64)) -> Vec<Second> {
        const STEP_MS: usize = 10;
        let mut e = LossEstimator::default();
        let (mut kbps, mut target, mut queue) = (6000u32, 6000u32, 0f64);
        let mut resend = vec![0f64; (secs + 3) * 1000 / STEP_MS];
        let mut out = vec![];
        for s in 0..secs {
            let (cap, noise) = path(s);
            let (mut wire, mut lost, mut seen, mut seen_lost, mut rtt) = (0.0, 0.0, 0.0, 0.0, 0.0);
            for i in 0..1000 / STEP_MS {
                // The control loop runs 300 ms after the estimator, in steps of over 10%.
                if i == 30
                    && let Some(bps) = crate::session::next_encoder_bitrate(kbps, target)
                {
                    kbps = bps / 1000;
                }
                let at = s * 1000 / STEP_MS + i;
                // In kbit: frames are uneven, headers add 5%, a key frame every 5 s adds 0.4 Mbit.
                let uneven = if i % 7 < 3 { 1.2 } else { 0.85 };
                let key = if s % 5 == 4 && i == 50 { 400.0 } else { 0.0 };
                let fresh = key + kbps as f64 * 1.05 * uneven * STEP_MS as f64 / 1e3;
                let sent = fresh + resend[at];
                let mut gone = sent * noise;
                queue = (queue + sent - gone - cap * STEP_MS as f64 / 1e3).max(0.0);
                let over = (queue - cap * 0.2).max(0.0);
                queue -= over;
                gone += over;
                rtt = base_rtt + queue / cap * 1e3;
                resend[at + (rtt as usize + 40) / STEP_MS] += gone.min(fresh);
                wire += sent;
                lost += gone;
                // The last round trip has no report yet.
                if ((i * STEP_MS) as f64) < 1000.0 - rtt {
                    seen += sent;
                    seen_lost += gone;
                }
            }
            out.push(Second {
                kbps,
                loss: lost / wire,
                rtt_ms: rtt,
            });
            target = target_kbps(
                6000,
                &[e.tick(PathSample {
                    loss: Some((seen_lost / seen) as f32),
                    sent_kbps: kbps,
                    wire_kbps: wire as u32,
                    rtt_ms: Some(rtt as u32),
                })],
                0,
                1,
            );
        }
        out
    }

    fn lossy(s: &[Second]) -> usize {
        s.iter().filter(|s| s.loss > 0.03).count()
    }

    fn mean_kbps(s: &[Second]) -> u32 {
        s.iter().map(|s| s.kbps).sum::<u32>() / s.len() as u32
    }

    #[test]
    fn slow_upload_settles_instead_of_hitting_the_wall_again_and_again() {
        for (cap, rtt) in [(4000, 30.0), (4000, 200.0), (5000, 30.0), (3000, 30.0)] {
            let s = over_a_path(60, rtt, |_| (cap as f64, 0.0));
            assert!(lossy(&s[..10]) <= 7, "{cap}: {} s", lossy(&s[..10]));
            assert!(lossy(&s[10..]) <= 5, "{cap}: {} s", lossy(&s[10..]));
            let used = mean_kbps(&s[10..]);
            assert!(used >= cap * 3 / 4, "{cap}: only {used} used");
            // The session goes to 30 fps after 3 s in a row below 2 Mbps.
            assert!(
                s.windows(3).all(|w| w.iter().any(|s| s.kbps >= 2000)),
                "{cap}"
            );
        }
    }

    #[test]
    fn enough_upload_or_a_little_noise_changes_nothing() {
        for (cap, noise) in [(8000.0, 0.0), (50e3, 0.01), (50e3, 0.02), (50e3, 0.05)] {
            let s = over_a_path(60, 30.0, |_| (cap, noise));
            assert!(s.iter().all(|s| s.kbps == 6000), "{cap} {noise}");
        }
    }

    #[test]
    fn full_quality_is_back_soon() {
        let back = |s: &[Second], from: usize| {
            s[from..].iter().position(|s| s.kbps >= 5400).unwrap_or(999)
        };
        // Noise is never taken for a full path.
        let s = over_a_path(30, 30.0, |t| {
            (50e3, if (12..16).contains(&t) { 0.2 } else { 0.0 })
        });
        assert!(back(&s, 16) <= 5, "noise: {} s", back(&s, 16));
        // Someone else's download takes most of the upload for a while.
        for dip in [1, 2, 5] {
            let during = 12..12 + dip;
            let s = over_a_path(40, 30.0, |t| {
                (if during.contains(&t) { 3e3 } else { 20e3 }, 0.0)
            });
            let back = back(&s, during.end);
            assert!(back <= 5, "dip of {dip} s: {back} s");
        }
        // More room where there never was: the next try can be 32 s away, and goes in small steps.
        let s = over_a_path(120, 30.0, |t| (if t < 60 { 4e3 } else { 10e3 }, 0.0));
        assert!(back(&s, 60) <= 60, "more room: {} s", back(&s, 60));
    }

    #[test]
    fn one_unlucky_viewer_does_not_take_the_bitrate_far_down_at_once() {
        let mut e = LossEstimator::default();
        let s = PathSample {
            loss: Some(0.9),
            sent_kbps: 6000,
            wire_kbps: 6300,
            rtt_ms: None,
        };
        e.tick(s);
        assert_eq!(e.tick(s), Some(1920), "80% of 40% while the queue empties");
    }

    #[test]
    fn a_step_counts_only_once_it_was_sent() {
        let mut e = LossEstimator {
            limit: Some(4000),
            fits: Some(3000),
            clear_at: 6000,
            trying: true,
            next_step: 1,
            ..Default::default()
        };
        let mut tick = |sent_kbps| {
            e.tick(PathSample {
                sent_kbps,
                ..Default::default()
            })
        };
        for _ in 0..10 {
            assert_eq!(tick(2000), Some(4000), "a calm screen proves nothing");
        }
        assert_eq!(tick(3900), Some(4440));
    }

    #[test]
    fn upload_that_shrinks_is_met_in_a_few_seconds() {
        let s = over_a_path(60, 30.0, |t| (if t < 10 { 10e3 } else { 3e3 }, 0.0));
        assert!(lossy(&s[10..]) <= 7, "{}", lossy(&s[10..]));
        assert!(s[20..].iter().filter(|s| s.rtt_ms > 150.0).count() <= 6);
        assert!(mean_kbps(&s[20..]) >= 2200);
    }

    #[test]
    fn a_try_that_fails_goes_back_and_waits_longer() {
        let mut e = LossEstimator::default();
        let mut tick = |loss: f32, sent_kbps, wire_kbps| {
            e.tick(PathSample {
                loss: Some(loss),
                sent_kbps,
                wire_kbps,
                rtt_ms: None,
            })
        };
        tick(0.5, 6000, 8000);
        assert_eq!(tick(0.5, 6000, 8000), Some(2560), "lets the queue empty");
        tick(0.5, 2560, 3000);
        assert_eq!(
            tick(0.0, 2560, 3000),
            Some(3200),
            "then near what got through"
        );
        for _ in 0..3 {
            assert_eq!(tick(0.0, 3200, 3360), Some(3200), "and waits there");
        }
        assert_eq!(tick(0.0, 3200, 3360), Some(3552), "tries a little more");
        assert_eq!(tick(0.04, 3552, 3800), Some(2560), "did not fit");
        tick(0.0, 2560, 2700);
        assert_eq!(tick(0.0, 2560, 2700), Some(3200));
        for _ in 0..15 {
            assert_eq!(tick(0.0, 3200, 3360), Some(3200), "waits longer now");
        }
        assert_eq!(tick(0.0, 3200, 3360), Some(3552));
    }

    #[test]
    fn nobody_gets_in_after_the_share_ends() {
        let hub = Hub::new(6000, 0, 5, Arc::new(|| {}));
        hub.test_mark_sfu_ready();
        hub.sfu.lock().unwrap().signal_url = "ws://127.0.0.1:9".into();
        hub.close_all();
        hub.start_sfu_publisher();
        assert!(!hub.sfu.lock().unwrap().supervised);
        assert!(hub.admit("Ana", "cidana001", true).is_err());
    }

    /// The signaling server takes the connection and then says nothing, like one behind a firewall
    /// that drops packets: the connecting threads are stuck for seconds when the user stops.
    #[test]
    fn stopping_does_not_wait_for_a_silent_signaling_server() {
        use crate::signal::{HttpServer, Relay, RelayConfig};
        let hub = Hub::new(6000, 0, 5, Arc::new(|| {}));
        let (peer, viewer) = test_peer(0);
        hub.peers.lock().unwrap().push(peer);
        hub.peer_count.store(1, Relaxed);
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}", server.local_addr().unwrap());
        let room = crate::session::Room {
            id: "sala".into(),
            token: "link".into(),
            secret: "segredo".into(),
        };
        let cfg = RelayConfig {
            brokers: vec![format!("{url}/mqtt")],
            viewer_url: "https://example.org/".into(),
            signal_url: url,
        };
        let offers = Arc::new(AtomicUsize::new(0));
        let relay = Relay::start(cfg, &room, {
            let offers = offers.clone();
            Arc::new(move |_: &str| {
                offers.fetch_add(1, Relaxed);
                (200, "{}".into())
            })
        })
        .unwrap();
        let http = HttpServer::for_hub(48787, hub.clone(), room.token.clone()).unwrap();
        let stuck: Vec<_> = (0..2).map(|_| server.accept().unwrap().0).collect();

        let t = Instant::now();
        hub.close_all();
        drop(relay);
        drop(http);
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        assert!(matches!(viewer.try_recv(), Ok(Msg::Close)));

        // The server wakes up now, with an offer in hand: nobody is there to take it.
        let vid = "viewer1";
        let aad = crate::relay::aad_host_v3(&room.id);
        let ts = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let offer = serde_json::json!({ "v": vid, "ts": ts, "body": {} }).to_string();
        let sealed = crate::relay::seal_aad(
            &crate::relay::key_for(&room.token),
            aad.as_bytes(),
            offer.as_bytes(),
        );
        let wire = serde_json::json!({ "v": vid, "p": crate::relay::hex_encode(&sealed) });
        for s in stuck {
            if let Ok(mut ws) = tungstenite::accept(s) {
                let _ = ws.send(tungstenite::Message::text(wire.to_string()));
            }
        }
        let t = Instant::now();
        while Arc::strong_count(&offers) > 1 {
            assert!(t.elapsed() < Duration::from_secs(8), "threads left behind");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(offers.load(Relaxed), 0);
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
        hub.note_relay_viewer("mito", "", "s1");
        hub.note_relay_viewer("Mito", "", "s2");
        hub.note_relay_viewer("mito", "", "s3");
        assert!(hub.has_relay_session("s3") && !hub.has_relay_session("s1"));
        let peers = hub.peers();
        assert_eq!(peers.len(), 1, "retry/reconnect must not duplicate the row");
        assert_eq!(peers[0].name, "mito");
        assert_eq!(peers[0].route, RELAY_ROUTE);
        assert_eq!(peers[0].delivery, "relay");
        assert!(peers[0].connected);
        hub.note_relay_viewer("Ana", "", "s4");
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

    #[test]
    fn direct_reconnect_with_same_cid_replaces_previous_peer() {
        let (mut a, rx_a) = test_peer(0);
        a.cid = "cidana001".into();
        let (mut b, rx_b) = test_peer(0);
        b.cid = "cidbia001".into();
        let (mut sfu, rx_sfu) = test_peer(0);
        sfu.sframe = true;
        sfu.cid = "cidana001".into();
        let mut peers = vec![a, b, sfu];
        drop_replaced_direct(&mut peers, "cidana001");
        assert_eq!(
            peers.len(),
            2,
            "direct reconnect must not take a second seat"
        );
        assert_eq!(peers[0].cid, "cidbia001");
        assert!(peers[1].sframe, "SFU publisher is not a viewer seat");
        assert!(
            matches!(rx_a.try_recv(), Ok(Msg::Close)),
            "replaced peer is told to hang up"
        );
        assert!(rx_b.try_recv().is_err(), "other viewers stay");
        assert!(rx_sfu.try_recv().is_err(), "publisher stays");
        drop_replaced_direct(&mut peers, "");
        assert_eq!(peers.len(), 2, "empty cid must not match anyone");
        // Peer leave: kicking bans the id so a reconnect is refused.
        let hub = Hub::new(6000, 0, 5, Arc::new(|| {}));
        hub.note_relay_viewer("Ana", "cidana001", "s1");
        hub.kick(hub.peers()[0].id);
        assert!(
            hub.admit("Ana", "cidana001", true).is_err(),
            "kicked viewer must not walk back in"
        );
        assert!(hub.admit("Bia", "cidbia001", true).is_ok());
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
                awaiting_kf: Arc::new(AtomicBool::new(false)),
                sframe: false,
                cid: String::new(),
            },
            rx,
        )
    }

    #[test]
    fn stun_is_skipped_only_for_clearly_local_addresses() {
        for a in [
            "192.168.0.9:8787",
            "10.1.2.3:8787",
            "172.16.0.1:80",
            "172.31.255.254:80",
            "[::ffff:192.168.0.9]:8787",
        ] {
            assert!(is_lan_addr(a), "{a}");
        }
        for a in [
            "203.0.113.9:8787",
            "172.15.0.1:80",
            "172.32.0.1:80",
            "192.169.0.1:80",
            "100.64.0.1:8787",
            "100.127.255.254:8787",
            "169.254.3.4:8787",
            "127.0.0.1:8787",
            "[::ffff:203.0.113.9]:8787",
            "[::ffff:100.64.0.1]:8787",
            "[::1]:8787",
            "[fe80::1]:8787",
            "[fd7a:115c:a1e0::1]:8787",
            "[2001:db8::1]:8787",
            "192.168.0.9",
            "192.168.0.9.example.org:8787",
            "meu-pc:8787",
            "",
        ] {
            assert!(!is_lan_addr(a), "{a}");
        }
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

    #[test]
    fn burst_pacer_bypasses_audio_and_rtx_and_paces_idr_bursts() {
        const PT: u8 = 108;
        const RTX_PT: u8 = 109;
        let t0 = Instant::now();
        let mut p = BurstPacer::new(t0);
        let sa: SocketAddr = "127.0.0.1:1".parse().unwrap();
        // RTP header (version 2 + payload type), then a sequence number to check the order.
        let pkt = |pt: u8, seq: u8, len: usize| {
            let mut v = vec![0u8; len];
            v[..3].copy_from_slice(&[0x80, pt, seq]);
            v
        };
        let sent = std::cell::RefCell::new(Vec::new());
        let mut emit = |_: SocketAddr, _: SocketAddr, b: &[u8]| {
            sent.borrow_mut().push((b[1] & 0x7f, b[2]));
        };

        // 18-packet keyframe whose last fragment is tiny (marker bit set): the first BURST_PKTS go
        // now, the rest queue, and the tail must not overtake them.
        for seq in 0..17 {
            p.send_or_queue(t0, Some(PT), sa, sa, pkt(PT, seq, 1200), &mut emit);
        }
        p.send_or_queue(t0, Some(PT), sa, sa, pkt(PT | 0x80, 17, 90), &mut emit);
        assert_eq!(sent.borrow().len(), BurstPacer::BURST_PKTS);
        assert!(p.next_due().is_some());

        // Audio AND full-size video RTX retransmissions bypass pacing immediately.
        p.send_or_queue(t0, Some(PT), sa, sa, pkt(111, 0, 120), &mut emit);
        assert_eq!(sent.borrow().last().copied(), Some((111, 0)));
        p.send_or_queue(t0, Some(PT), sa, sa, pkt(RTX_PT, 7, 1200), &mut emit);
        assert_eq!(sent.borrow().last().copied(), Some((RTX_PT, 7)));

        // Advance time until all queued video packets drain, still in order.
        while let Some(due) = p.next_due() {
            assert!(due <= t0 + Duration::from_millis(10));
            p.flush_due(due, &mut emit);
        }
        let video: Vec<u8> = sent
            .borrow()
            .iter()
            .filter(|(pt, _)| *pt == PT)
            .map(|(_, seq)| *seq)
            .collect();
        assert_eq!(video, (0..18).collect::<Vec<u8>>());
    }

    #[test]
    fn burst_pacer_congestion_clears_after_drain_and_ignores_idle_gaps() {
        const PT: u8 = 108;
        let t0 = Instant::now();
        let mut p = BurstPacer::new(t0);
        let sa: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let pkt = |seq: u8| {
            let mut v = vec![0u8; 1200];
            v[..3].copy_from_slice(&[0x80, PT, seq]);
            v
        };
        let mut emit = |_: SocketAddr, _: SocketAddr, _: &[u8]| {};

        // Enqueue a large >230 KB burst (200 packets): actively congested while unsent.
        for i in 0..200u16 {
            p.send_or_queue(t0, Some(PT), sa, sa, pkt(i as u8), &mut emit);
        }
        assert!(p.is_congested(t0));

        // Drain the burst completely.
        let mut now = t0;
        while let Some(due) = p.next_due() {
            now = due;
            p.flush_due(now, &mut emit);
        }
        // Once drained, neither the previous burst size nor a >100 ms idle gap may falsely trip
        // congestion (regression for str0m NullPacer's stale `queue_info()`).
        assert!(!p.is_congested(now));
        assert!(!p.is_congested(now + Duration::from_millis(150)));

        // A genuinely stuck queued packet older than MAX_SEND_QUEUE_AGE DOES trip congestion.
        for i in 0..(BurstPacer::BURST_PKTS + 1) {
            p.send_or_queue(now, Some(PT), sa, sa, pkt(i as u8), &mut emit);
        }
        assert!(!p.is_congested(now + Duration::from_millis(50)));
        assert!(p.is_congested(now + MAX_SEND_QUEUE_AGE + Duration::from_millis(1)));
    }

    #[test]
    fn send_video_skips_orphaned_deltas_until_keyframe_after_drop() {
        let kf_reqs = Arc::new(AtomicUsize::new(0));
        let kf2 = kf_reqs.clone();
        let hub = Hub::new(
            6000,
            0,
            5,
            Arc::new(move || {
                kf2.fetch_add(1, Relaxed);
            }),
        );
        let (peer, rx) = test_peer(0);
        peer.queued_video.store(MAX_QUEUED_VIDEO, Relaxed);
        let qv = peer.queued_video.clone();
        {
            let mut peers = hub.peers.lock().unwrap();
            peers.push(peer);
            hub.peer_count.store(1, Relaxed);
        }
        // Queue full -> delta dropped, awaiting_kf armed, immediate keyframe requested.
        hub.send_video(vec![0, 0, 0, 1, 0x41, 1].into(), 100, false);
        assert!(rx.try_recv().is_err());
        assert_eq!(kf_reqs.load(Relaxed), 1);

        // Even after queue drains, subsequent delta frames are skipped (no orphaned refs).
        qv.store(0, Relaxed);
        hub.send_video(vec![0, 0, 0, 1, 0x41, 2].into(), 200, false);
        assert!(rx.try_recv().is_err());

        // Fresh keyframe clears awaiting_kf and resumes delivery.
        hub.send_video(vec![0, 0, 0, 1, 0x65, 3].into(), 300, true);
        assert!(matches!(rx.try_recv(), Ok(Msg::Video(_, 300, true))));
        hub.send_video(vec![0, 0, 0, 1, 0x41, 4].into(), 400, false);
        assert!(matches!(rx.try_recv(), Ok(Msg::Video(_, 400, false))));
    }

    #[test]
    fn admit_and_sfu_supervise_lock_order_never_deadlocks() {
        let hub = Arc::new(Hub::new(6000, 0, 10, Arc::new(|| {})));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let h1 = hub.clone();
        let h2 = hub.clone();
        std::thread::spawn(move || {
            let t1 = std::thread::spawn(move || {
                for i in 0..5_000u32 {
                    let _g = h1.admit(&format!("v{i}"), &format!("cid-{i}"), false);
                }
            });
            let t2 = std::thread::spawn(move || {
                for _ in 0..5_000u32 {
                    // Exact lock sequence from `supervise_sfu`: `sfu -> relay_viewers -> joining`.
                    // When `relay_viewers` is empty, `!is_empty()` is false so `joining` IS locked
                    // while `sfu` is held.
                    let g = h2.sfu.lock().unwrap();
                    std::thread::yield_now();
                    let _ = !h2.relay_viewers.lock().unwrap().is_empty()
                        || !h2.joining.lock().unwrap().is_empty();
                    drop(g);
                }
            });
            t1.join().unwrap();
            t2.join().unwrap();
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "AB-BA deadlock between Hub::admit and supervise_sfu lock order"
        );
    }

    #[test]
    fn kick_and_close_never_race_try_note_relay_viewer() {
        // After a relay viewer is kicked, a racing reconnect must never be re-admitted or learn
        // the newly rotated E2EE media key.
        for round in 0..200u32 {
            let hub = Arc::new(Hub::new(6000, 0, 10, Arc::new(|| {})));
            hub.note_relay_viewer("Carol", "cid-carol", "sess-1");
            let id = hub.peers()[0].id;
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let (h1, b1) = (hub.clone(), barrier.clone());
            let kicker = std::thread::spawn(move || {
                b1.wait();
                h1.kick(id);
            });
            barrier.wait();
            let res = hub.try_note_relay_viewer("Carol", "cid-carol", &format!("sess-{round}"));
            kicker.join().unwrap();
            let rotated = hub.rotated_media_key();
            assert!(
                rotated.is_some(),
                "kick of relay viewer must rotate media key"
            );
            assert!(
                !hub.has_relay_session(&format!("sess-{round}")),
                "kicked viewer remained in relay_viewers after kick"
            );
            if let Ok(key_given) = res {
                // If `try_note_relay_viewer` ran BEFORE `kick`, it must NOT have received the
                // post-kick rotated key (pre-kick `rotated_key` was None).
                assert_ne!(
                    key_given, rotated,
                    "kicked viewer received the post-kick rotated E2EE key"
                );
            }
        }

        // Concurrent `close_all` and `try_note_relay_viewer` must never leave a zombie viewer.
        for round in 0..200u32 {
            let hub = Arc::new(Hub::new(6000, 0, 10, Arc::new(|| {})));
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let (h1, b1) = (hub.clone(), barrier.clone());
            let closer = std::thread::spawn(move || {
                b1.wait();
                h1.close_all();
            });
            barrier.wait();
            let _ = hub.try_note_relay_viewer("Dave", "cid-dave", &format!("s-{round}"));
            closer.join().unwrap();
            assert!(
                hub.relay_viewers.lock().unwrap().is_empty(),
                "zombie RelayViewer left behind after close_all"
            );
        }
    }
}
