//! Voice room host: one friend's app forwards everyone's voice (an SFU that never decodes).
//! Voice and presence are end-to-end encrypted with the room key, so the forwarder only routes bytes.
//! Friends reach the host's PC the same way the screen share does: STUN + an encrypted address
//! exchange through the MQTT brokers, then both sides send first (UDP hole punch).
//!
//! Datagram: [VERSION][kind][room id: 16 bytes][payload]
//! - JOIN (payload = 8-byte cookie): the first one gets a CHALLENGE back; echoing the cookie
//!   registers the address. The cookie proves the sender really receives at that address, so a
//!   spoofed source can't aim the room's traffic at a third party.
//! - VOICE / HELLO / BYE: forwarded as-is to every other member.
//! - ECHO: back to the sender only ("hear yourself through the host" test).
//! - REQ (member -> host) / RES (host -> member): the server's text side (community.rs), sealed.
//! - PING: echoed as-is (round trip), same size.
//! - FPUT / FGET (member -> host) and FDATA (host -> member): attachment chunks, see files.rs.
//! - Anything else from an unregistered address (member expired) gets a CHALLENGE; the client
//!   answers with a JOIN, so a seat heals by itself.

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash, Hasher};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::community::{Community, To};
use crate::relay::{Cipher, Relay, RelayConfig};
use crate::session::Room;

pub const VERSION: u8 = 1;
pub const VOICE: u8 = 1;
pub const HELLO: u8 = 2;
pub const PING: u8 = 3;
pub const ECHO: u8 = 4;
pub const BYE: u8 = 5;
pub const CHALLENGE: u8 = 6;
pub const JOIN: u8 = 7;
pub const REQ: u8 = 8;
pub const RES: u8 = 9;
/// Attachment chunks (files.rs).
pub const FPUT: u8 = 10;
pub const FGET: u8 = 11;
pub const FDATA: u8 = 12;

pub const HEADER: usize = 18;
pub const DEFAULT_PORT: u16 = 47800;
const MAX_PACKET: usize = 1400;
const MAX_MEMBERS: usize = 25;
/// Clients say HELLO every second; a few missed ones and the seat is freed.
const EXPIRE: Duration = Duration::from_secs(5);

pub type RoomId = [u8; 16];

/// Room id on the wire and the E2E key, both from the token (the host never needs more).
pub fn room_id(token: &str) -> RoomId {
    Sha256::digest(format!("instscreen-voz-sala:{token}").as_bytes())[..16]
        .try_into()
        .unwrap()
}

pub fn room_key(token: &str) -> [u8; 32] {
    Sha256::digest(format!("instscreen-voz-chave:{token}").as_bytes()).into()
}

pub fn header(kind: u8, room: &RoomId) -> Vec<u8> {
    let mut p = Vec::with_capacity(HEADER + 64);
    p.push(VERSION);
    p.push(kind);
    p.extend_from_slice(room);
    p
}

/// The invite: opens the server in a browser, and the app accepts the same link.
#[cfg(test)]
pub fn code(room: &Room) -> String {
    code_with_url(room, crate::relay::DEFAULT_VIEWER_URL)
}

pub fn code_with_url(room: &Room, viewer_url: &str) -> String {
    let base = if viewer_url.trim().is_empty() {
        crate::relay::DEFAULT_VIEWER_URL
    } else {
        viewer_url.trim()
    };
    let sep = if base.ends_with('/') { "" } else { "/" };
    format!("{base}{sep}servidor.html#s={}&t={}", room.id, room.token)
}

struct Member {
    addr: SocketAddr,
    seen: Instant,
    /// Known voice channel from HELLO: `None` = unknown (legacy/pre-hello), `Some(None)` = text only,
    /// `Some(Some(ch))` = in voice channel `ch`.
    vc: Option<Option<u32>>,
    /// Cached authenticated uid and moderation flags (keeps VOICE hot-path free of extra locks/allocs).
    uid: Option<String>,
    banned: bool,
    smuted: bool,
}

/// What `route_into` asks the socket loop to send without cloning the incoming packet.
pub enum RouteAction {
    None,
    /// Send the incoming packet slice `&pkt` as-is to every address in `out_addrs`.
    ForwardSelf,
    /// Send the freshly built `out_reply` (e.g. CHALLENGE) to `src`.
    ReplySrc,
}

/// The forwarding rules, without sockets (tested below).
pub struct Forwarder {
    room: RoomId,
    members: Vec<Member>,
    /// Keyed SipHash, random keys per run: the cookie is a MAC of the address.
    secret: RandomState,
}

impl Forwarder {
    pub fn new(room: RoomId) -> Self {
        Self {
            room,
            members: vec![],
            secret: RandomState::new(),
        }
    }

    fn cookie(&self, addr: SocketAddr) -> [u8; 8] {
        let mut h = self.secret.build_hasher();
        addr.hash(&mut h);
        h.finish().to_le_bytes()
    }

    fn write_challenge(&self, src: SocketAddr, out: &mut Vec<u8>) {
        out.clear();
        out.push(VERSION);
        out.push(CHALLENGE);
        out.extend_from_slice(&self.room);
        out.extend_from_slice(&self.cookie(src));
    }

    /// Updates a joined member's voice channel so `VOICE` packets are only fanned out to peers
    /// in the same voice channel (saving massive host upload for text-only & multi-channel servers).
    #[cfg(test)]
    pub fn set_vc(&mut self, addr: SocketAddr, vc: Option<u32>) {
        if let Some(m) = self.members.iter_mut().find(|m| m.addr == addr) {
            m.vc = Some(vc);
        }
    }

    fn member_mut(&mut self, addr: SocketAddr) -> Option<&mut Member> {
        self.members.iter_mut().find(|m| m.addr == addr)
    }

    fn set_uid(&mut self, addr: SocketAddr, uid: String, banned: bool, smuted: bool) {
        if let Some(m) = self.member_mut(addr) {
            m.uid = Some(uid);
            m.banned = banned;
            m.smuted = smuted;
        }
    }

    fn sync_moderation(&mut self, banned: &[String], smute: &[String]) {
        for m in &mut self.members {
            if let Some(u) = &m.uid {
                m.banned = banned.contains(u);
                m.smuted = smute.contains(u);
            }
        }
    }

    /// Allocation-free routing into caller-owned scratch buffers. Also reports whether `src` is a
    /// registered member after processing, avoiding extra mutex acquisitions in `Host::run`.
    pub fn route_into(
        &mut self,
        now: Instant,
        src: SocketAddr,
        pkt: &[u8],
        out_addrs: &mut Vec<SocketAddr>,
        out_reply: &mut Vec<u8>,
    ) -> (RouteAction, bool) {
        out_addrs.clear();
        if pkt.len() < HEADER
            || pkt.len() > MAX_PACKET
            || pkt[0] != VERSION
            || pkt[2..HEADER] != self.room
        {
            return (RouteAction::None, false);
        }
        let kind = pkt[1];
        if kind == PING {
            out_addrs.push(src);
            return (RouteAction::ForwardSelf, false);
        }
        let member = self.members.iter().position(|m| m.addr == src);
        if kind == JOIN {
            if pkt.len() != HEADER + 8 {
                return (RouteAction::None, member.is_some());
            }
            if pkt[HEADER..] != self.cookie(src) {
                self.write_challenge(src, out_reply);
                return (RouteAction::ReplySrc, member.is_some());
            }
            match member {
                Some(i) => self.members[i].seen = now,
                None if self.members.len() < MAX_MEMBERS => self.members.push(Member {
                    addr: src,
                    seen: now,
                    vc: None,
                    uid: None,
                    banned: false,
                    smuted: false,
                }),
                None => {}
            }
            return (RouteAction::None, true);
        }
        let Some(i) = member else {
            // Never answer with more bytes than were sent (no amplification).
            if kind == BYE || pkt.len() < HEADER + 8 {
                return (RouteAction::None, false);
            }
            self.write_challenge(src, out_reply);
            return (RouteAction::ReplySrc, false);
        };
        self.members[i].seen = now;
        let sender_vc = self.members[i].vc;
        let action = match kind {
            ECHO => {
                out_addrs.push(src);
                RouteAction::ForwardSelf
            }
            VOICE => {
                // Only fan out voice to members in the same voice channel (or unknown/legacy).
                if sender_vc != Some(None) {
                    for m in &self.members {
                        if m.addr == src {
                            continue;
                        }
                        let match_vc = match (sender_vc, m.vc) {
                            (_, Some(None)) => false,
                            (Some(Some(sv)), Some(Some(mv))) => sv == mv,
                            _ => true,
                        };
                        if match_vc {
                            out_addrs.push(m.addr);
                        }
                    }
                }
                if out_addrs.is_empty() {
                    RouteAction::None
                } else {
                    RouteAction::ForwardSelf
                }
            }
            HELLO | BYE => {
                for m in &self.members {
                    if m.addr != src {
                        out_addrs.push(m.addr);
                    }
                }
                if out_addrs.is_empty() {
                    RouteAction::None
                } else {
                    RouteAction::ForwardSelf
                }
            }
            _ => RouteAction::None,
        };
        let still_member = if kind == BYE {
            self.members.remove(i);
            false
        } else {
            true
        };
        (action, still_member)
    }

    /// Where one datagram goes: (destination, bytes) pairs (convenience wrapper for tests).
    #[cfg(test)]
    pub fn route(
        &mut self,
        now: Instant,
        src: SocketAddr,
        pkt: &[u8],
    ) -> Vec<(SocketAddr, Vec<u8>)> {
        let mut addrs = Vec::new();
        let mut reply = Vec::new();
        match self.route_into(now, src, pkt, &mut addrs, &mut reply).0 {
            RouteAction::None => vec![],
            RouteAction::ForwardSelf => addrs.into_iter().map(|a| (a, pkt.to_vec())).collect(),
            RouteAction::ReplySrc => vec![(src, reply)],
        }
    }

    pub fn members(&self) -> Vec<SocketAddr> {
        self.members.iter().map(|m| m.addr).collect()
    }

    pub fn remove(&mut self, addr: SocketAddr) {
        self.members.retain(|m| m.addr != addr);
    }

    pub fn expire(&mut self, now: Instant) {
        self.members.retain(|m| now.duration_since(m.seen) < EXPIRE);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.members.len()
    }
}

enum FileJob {
    Put {
        fid: crate::files::FileId,
        idx: u32,
        sealed: Vec<u8>,
    },
    Get {
        src: SocketAddr,
        fid: crate::files::FileId,
        idx: u32,
        count: u16,
    },
    Req {
        src: SocketAddr,
        req: serde_json::Value,
    },
}

/// A hosted server. Drop it to close it.
pub struct VoiceHost {
    pub room: Room,
    pub port: u16,
    viewer_url: String,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    _relay: Relay,
}

impl VoiceHost {
    pub fn start(
        port: u16,
        brokers: Vec<String>,
        community: Arc<Mutex<Community>>,
    ) -> Result<Self> {
        Self::start_with_url(
            port,
            brokers,
            crate::relay::DEFAULT_VIEWER_URL.to_string(),
            community,
        )
    }

    pub fn start_with_url(
        port: u16,
        brokers: Vec<String>,
        viewer_url: String,
        community: Arc<Mutex<Community>>,
    ) -> Result<Self> {
        let room = community.lock().unwrap().room();
        // IPv4 on a fixed port (so it can be forwarded on the router by hand), IPv6 on the same one.
        let last_port = port.saturating_add(9);
        let (v4, port) = (port..=last_port)
            .find_map(|p| UdpSocket::bind(("0.0.0.0", p)).ok().map(|s| (s, p)))
            .with_context(|| format!("nenhuma porta UDP livre entre {port} e {last_port}"))?;
        crate::rtc::tune_udp_socket(&v4, 512 * 1024);
        let v4 = Arc::new(v4);
        let v6 = UdpSocket::bind(("::", port)).ok().map(|s| {
            crate::rtc::tune_udp_socket(&s, 512 * 1024);
            Arc::new(s)
        });
        let mut sockets = vec![v4.clone()];
        if let Some(s) = &v6 {
            sockets.push(s.clone());
        }
        let public = crate::stun::public_addr(&sockets[0], Duration::from_millis(700));
        let initial_cands = candidates(port, public);
        if initial_cands.is_empty() {
            bail!("nenhuma rede disponível");
        }
        let cands = Arc::new(Mutex::new(initial_cands));

        let rid = room_id(&room.token);
        let fwd = Arc::new(Mutex::new(Forwarder::new(rid)));
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = vec![];
        let key = room_key(&room.token);
        let cipher = Cipher::new(&key);
        let uids = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let (smute, banned) = {
            let c = community.lock().unwrap();
            (
                Arc::new(Mutex::new(c.smute.clone())),
                Arc::new(Mutex::new(c.banned.clone())),
            )
        };

        // Dedicated file worker so disk I/O (FPUT/FGET/fnew/fhave) never stalls 10 ms voice forwarding.
        let (file_tx, file_rx) = sync_channel::<FileJob>(512);
        {
            let (v4, v6, stop, cipher) = (v4.clone(), v6.clone(), stop.clone(), cipher.clone());
            threads.push(
                std::thread::Builder::new()
                    .name("instscreen-anexos-host".into())
                    .spawn(move || {
                        crate::prio::below_normal("Network");
                        let mut store = crate::files::Store::open();
                        let mut last_purge = Instant::now();
                        let mut scratch = Vec::with_capacity(MAX_PACKET);
                        let send = |dst: SocketAddr, bytes: &[u8]| {
                            let s = if dst.is_ipv4() { Some(&v4) } else { v6.as_ref() };
                            if let Some(s) = s {
                                let _ = s.send_to(bytes, dst);
                            }
                        };
                        let reply = |dst: SocketAddr, v: &serde_json::Value, buf: &mut Vec<u8>| {
                            buf.clear();
                            buf.push(VERSION);
                            buf.push(RES);
                            buf.extend_from_slice(&rid);
                            let plain = v.to_string();
                            cipher.seal_append(plain.as_bytes(), buf);
                            send(dst, buf);
                        };
                        while !stop.load(Relaxed) {
                            match file_rx.recv_timeout(Duration::from_millis(250)) {
                                Ok(FileJob::Put { fid, idx, sealed }) => {
                                    if let Some(st) = store.as_mut() {
                                        st.put_with(&cipher, fid, idx, &sealed);
                                    }
                                }
                                Ok(FileJob::Get {
                                    src,
                                    fid,
                                    idx,
                                    count,
                                }) => {
                                    let Some(st) = store.as_ref() else { continue };
                                    let got = st.get(&fid, idx, count);
                                    if got.is_empty() && !st.exists(&fid) {
                                        let id = crate::community::hex(&fid);
                                        reply(
                                            src,
                                            &serde_json::json!({ "op": "fgone", "id": id }),
                                            &mut scratch,
                                        );
                                        continue;
                                    }
                                    for (i, sealed) in got {
                                        scratch.clear();
                                        scratch.push(VERSION);
                                        scratch.push(FDATA);
                                        scratch.extend_from_slice(&rid);
                                        scratch.extend_from_slice(&fid);
                                        scratch.extend_from_slice(&i.to_be_bytes());
                                        scratch.extend_from_slice(&sealed);
                                        send(src, &scratch);
                                    }
                                }
                                Ok(FileJob::Req { src, req }) => {
                                    if let Some(r) = store.as_mut().and_then(|st| st.handle(&req)) {
                                        reply(src, &r, &mut scratch);
                                    }
                                }
                                Err(RecvTimeoutError::Timeout) => {}
                                Err(RecvTimeoutError::Disconnected) => break,
                            }
                            if last_purge.elapsed() >= Duration::from_secs(30) {
                                last_purge = Instant::now();
                                if let Some(st) = store.as_mut() {
                                    st.purge_now();
                                }
                            }
                        }
                    })?,
            );
        }

        for (i, s) in sockets.iter().enumerate() {
            let (s, fwd, stop, com) = (
                s.clone(),
                fwd.clone(),
                stop.clone(),
                community.clone(),
            );
            let host = Host {
                v4: v4.clone(),
                v6: v6.clone(),
                room: rid,
                fwd,
                com,
                file_tx: file_tx.clone(),
                uids: uids.clone(),
                smute: smute.clone(),
                banned: banned.clone(),
                cipher: cipher.clone(),
                // One thread announces the server state, so members don't get it twice.
                announce: i == 0,
            };
            threads.push(
                std::thread::Builder::new()
                    .name("instscreen-voz-host".into())
                    .spawn(move || {
                        crate::prio::below_normal("Network");
                        host.run(&s, &stop);
                    })?,
            );
        }

        // Saves the history off the voice threads (at most once a second + on close),
        // and periodically refreshes STUN public IPv4 every 60 s so NAT rebinding stays healthy.
        {
            let (com, stop, cands, v4_sock) = (
                community.clone(),
                stop.clone(),
                cands.clone(),
                sockets[0].clone(),
            );
            threads.push(
                std::thread::Builder::new()
                    .name("instscreen-servidor-salva".into())
                    .spawn(move || {
                        let mut last_stun = Instant::now();
                        loop {
                            let last = stop.load(Relaxed);
                            let snap = {
                                let mut c = com.lock().unwrap();
                                std::mem::take(&mut c.dirty).then(|| c.clone())
                            };
                            if let Some(c) = snap {
                                c.save_owned(); // the voice threads never wait on the disk (no double clone)
                            }
                            if last {
                                break;
                            }
                            if last_stun.elapsed() >= Duration::from_secs(60) {
                                last_stun = Instant::now();
                                if let Some(pub_v4) =
                                    crate::stun::public_addr(&v4_sock, Duration::from_millis(500))
                                {
                                    let updated = candidates(port, Some(pub_v4));
                                    if !updated.is_empty() {
                                        *cands.lock().unwrap() = updated;
                                    }
                                }
                            }
                            for _ in 0..10 {
                                if stop.load(Relaxed) {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(100));
                            }
                        }
                    })?,
            );
        }

        let web_active = Arc::new(AtomicUsize::new(0));
        let invite = code_with_url(&room, &viewer_url);
        let handler: crate::relay::Handler = {
            let (token, sockets, room, invite, cands, stop, web_active) = (
                room.token.clone(),
                sockets.clone(),
                rid,
                invite,
                cands.clone(),
                stop.clone(),
                web_active,
            );
            let local = SocketAddr::from(([127, 0, 0, 1], port));
            Arc::new(move |body: &str| {
                let Ok(req) = serde_json::from_str::<serde_json::Value>(body) else {
                    return (400, r#"{"error":"pedido inválido"}"#.into());
                };
                if !crate::signal::token_eq(req["t"].as_str().unwrap_or(""), &token) {
                    return (403, r#"{"error":"Código de sala inválido."}"#.into());
                }
                // A browser: WebRTC offer, served by a bridge client inside this app.
                if req["sdp"].is_object() {
                    return match crate::web_bridge::accept(
                        &req["sdp"],
                        invite.clone(),
                        local,
                        stop.clone(),
                        web_active.clone(),
                    ) {
                        Ok(answer) => (200, format!(r#"{{"answer":{answer}}}"#)),
                        Err(e) => (
                            409,
                            serde_json::json!({ "error": format!("{e:#}") }).to_string(),
                        ),
                    };
                }
                // Open our NAT toward the friend: their JOINs can come in after this.
                let mut punch = header(PING, &room);
                punch.extend_from_slice(&[0; 8]);
                for a in parse_addrs(&req["addrs"]) {
                    if let Some(s) = sockets.iter().find(|s| family(s) == a.is_ipv4()) {
                        for _ in 0..3 {
                            let _ = s.send_to(&punch, a);
                        }
                    }
                }
                let list = cands.lock().unwrap().clone();
                (200, serde_json::json!({ "addrs": list }).to_string())
            })
        };
        let relay = Relay::start(
            RelayConfig {
                brokers,
                viewer_url: viewer_url.clone(),
            },
            &room,
            handler,
        )?;
        Ok(Self {
            room,
            port,
            viewer_url,
            stop,
            threads,
            _relay: relay,
        })
    }

    pub fn code(&self) -> String {
        code_with_url(&self.room, &self.viewer_url)
    }

    /// Where the host's own app joins its room.
    pub fn local_addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.port))
    }
}

impl Drop for VoiceHost {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn family(s: &UdpSocket) -> bool {
    s.local_addr().map(|a| a.is_ipv4()).unwrap_or(true)
}

struct Host {
    v4: Arc<UdpSocket>,
    v6: Option<Arc<UdpSocket>>,
    room: RoomId,
    fwd: Arc<Mutex<Forwarder>>,
    com: Arc<Mutex<Community>>,
    /// Dedicated disk worker queue for attachments.
    file_tx: SyncSender<FileJob>,
    /// The id each member's address signed in with (from the `auth` in its requests).
    uids: Arc<Mutex<std::collections::HashMap<SocketAddr, String>>>,
    /// Server-muted & banned ids (copies of community's, synced into `Forwarder::Member`).
    smute: Arc<Mutex<Vec<String>>>,
    banned: Arc<Mutex<Vec<String>>>,
    cipher: Cipher,
    announce: bool,
}

impl Host {
    #[inline]
    fn send(&self, dst: SocketAddr, bytes: &[u8]) {
        let s = if dst.is_ipv4() {
            Some(&self.v4)
        } else {
            self.v6.as_ref()
        };
        if let Some(s) = s {
            let _ = s.send_to(bytes, dst);
        }
    }

    fn reply(&self, dst: &[SocketAddr], v: &serde_json::Value) {
        if dst.is_empty() {
            return;
        }
        let plain = v.to_string();
        let mut p = Vec::with_capacity(HEADER + 12 + plain.len() + 16);
        p.push(VERSION);
        p.push(RES);
        p.extend_from_slice(&self.room);
        self.cipher.seal_append(plain.as_bytes(), &mut p);
        for d in dst {
            self.send(*d, &p);
        }
    }

    fn run(&self, sock: &UdpSocket, stop: &AtomicBool) {
        let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));
        let mut buf = [0u8; 2048];
        let mut out_addrs: Vec<SocketAddr> = Vec::with_capacity(MAX_MEMBERS);
        let mut out_reply: Vec<u8> = Vec::with_capacity(HEADER + 16);
        let mut hello_plain: Vec<u8> = Vec::with_capacity(512);
        let mut sweep = Instant::now();
        while !stop.load(Relaxed) {
            // Errors include Windows' ICMP "port unreachable" (WSAECONNRESET) after a peer leaves: keep going.
            if let Ok((n, src)) = sock.recv_from(&mut buf) {
                let pkt = &buf[..n];
                // Decrypt & parse HELLO outside `fwd.lock()` so IPv4/IPv6 voice forwarding never waits on JSON.
                let hello_info: Option<(Option<String>, Option<u32>)> =
                    if pkt.len() > HEADER && pkt[0] == VERSION && pkt[1] == HELLO && pkt[2..HEADER] == self.room {
                        if self.cipher.open_into(&pkt[HEADER..], &mut hello_plain) && hello_plain.len() > 4 {
                            serde_json::from_slice::<serde_json::Value>(&hello_plain[4..])
                                .ok()
                                .map(|j| {
                                    (
                                        j["uid"].as_str().map(String::from),
                                        j["vc"].as_u64().map(|c| c as u32),
                                    )
                                })
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                let (action, is_mem) = {
                    let mut fwd = self.fwd.lock().unwrap();
                    if pkt.len() >= HEADER
                        && pkt[0] == VERSION
                        && pkt[2..HEADER] == self.room
                        && let Some(m) = fwd.member_mut(src)
                    {
                        match pkt[1] {
                            VOICE => {
                                // Fast path: zero extra mutex locks, zero allocations per 10 ms voice packet.
                                if m.uid.is_none() || m.banned || m.smuted {
                                    continue;
                                }
                            }
                            HELLO => {
                                if m.banned {
                                    continue;
                                }
                                if let Some((claimed, vc)) = &hello_info {
                                    if claimed.is_some() && claimed.as_deref() != m.uid.as_deref() {
                                        continue;
                                    }
                                    m.vc = Some(*vc);
                                }
                            }
                            _ => {}
                        }
                    }
                    fwd.route_into(Instant::now(), src, pkt, &mut out_addrs, &mut out_reply)
                };
                // If an expired seat rejoined via JOIN while `uids` still remembered it, restore cached uid.
                if is_mem
                    && pkt.len() == HEADER + 8
                    && pkt[1] == JOIN
                    && let Some(u) = self.uids.lock().unwrap().get(&src).cloned()
                {
                    let is_banned = self.banned.lock().unwrap().contains(&u);
                    let is_smuted = self.smute.lock().unwrap().contains(&u);
                    self.fwd
                        .lock()
                        .unwrap()
                        .set_uid(src, u, is_banned, is_smuted);
                }
                match action {
                    RouteAction::None => {}
                    RouteAction::ForwardSelf => {
                        for &dst in &out_addrs {
                            self.send(dst, pkt);
                        }
                    }
                    RouteAction::ReplySrc => self.send(src, &out_reply),
                }
                if is_mem && pkt.len() > HEADER {
                    match pkt[1] {
                        REQ => self.request(src, &pkt[HEADER..]),
                        FPUT | FGET => self.file(src, pkt[1], &pkt[HEADER..]),
                        _ => {}
                    }
                }
            }
            if sweep.elapsed() >= Duration::from_secs(1) {
                sweep = Instant::now();
                let members = {
                    let mut f = self.fwd.lock().unwrap();
                    f.expire(sweep);
                    f.members()
                };
                self.uids.lock().unwrap().retain(|a, _| members.contains(a));
                if self.announce {
                    let info = self.com.lock().unwrap().info();
                    self.reply(&members, &info);
                }
            }
        }
    }

    fn request(&self, src: SocketAddr, sealed: &[u8]) {
        let Some(req) = self
            .cipher
            .open(sealed)
            .and_then(|p| serde_json::from_slice::<serde_json::Value>(&p).ok())
        else {
            return;
        };
        if matches!(req["op"].as_str(), Some("fnew" | "fhave")) {
            let _ = self.file_tx.try_send(FileJob::Req { src, req });
            return;
        }
        if let Some(a) = req["auth"].as_str().filter(|a| a.len() >= 16) {
            let u = crate::community::uid(a);
            let bound = {
                let mut map = self.uids.lock().unwrap();
                // Bind uid once per socket address; reject spoofing another uid from the same address.
                match map.get(&src) {
                    Some(existing) if existing != &u => return,
                    None => {
                        map.insert(src, u.clone());
                        true
                    }
                    Some(_) => false,
                }
            };
            if bound {
                let is_banned = self.banned.lock().unwrap().contains(&u);
                let is_smuted = self.smute.lock().unwrap().contains(&u);
                self.fwd.lock().unwrap().set_uid(src, u, is_banned, is_smuted);
            }
        }
        let (replies, mod_changed, new_banned, new_smute) = {
            let mut c = self.com.lock().unwrap();
            let r = c.handle(&req);
            let mut changed = false;
            let mut sm = self.smute.lock().unwrap();
            if *sm != c.smute {
                *sm = c.smute.clone();
                changed = true;
            }
            let mut bn = self.banned.lock().unwrap();
            if *bn != c.banned {
                *bn = c.banned.clone();
                changed = true;
            }
            let (bn_snap, sm_snap) = if changed {
                (bn.clone(), sm.clone())
            } else {
                (Vec::new(), Vec::new())
            };
            (r, changed, bn_snap, sm_snap)
        };
        if mod_changed {
            self.fwd
                .lock()
                .unwrap()
                .sync_moderation(&new_banned, &new_smute);
        }
        for (to, v) in replies {
            let evict = matches!(v["op"].as_str(), Some("kicked" | "banned"));
            let dst = match to {
                To::All => self.fwd.lock().unwrap().members(),
                To::Me => vec![src],
                To::Uid(u) => {
                    let ids = self.uids.lock().unwrap();
                    self.fwd
                        .lock()
                        .unwrap()
                        .members()
                        .into_iter()
                        .filter(|a| ids.get(a) == Some(&u))
                        .collect()
                }
            };
            self.reply(&dst, &v);
            if evict {
                let mut f = self.fwd.lock().unwrap();
                let mut ids = self.uids.lock().unwrap();
                for a in dst {
                    f.remove(a);
                    ids.remove(&a);
                }
            }
        }
    }
}

impl Host {
    /// Queues an attachment chunk store (FPUT) or read (FGET) on the dedicated disk worker.
    fn file(&self, src: SocketAddr, kind: u8, p: &[u8]) {
        let Some((fid, idx)) = crate::files::parse_id(p) else {
            return;
        };
        if kind == FPUT {
            let _ = self.file_tx.try_send(FileJob::Put {
                fid,
                idx,
                sealed: p[12..].to_vec(),
            });
            return;
        }
        let count = p
            .get(12..14)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .unwrap_or(1);
        let _ = self.file_tx.try_send(FileJob::Get {
            src,
            fid,
            idx,
            count,
        });
    }
}

/// Addresses friends can try, best first: LAN, global IPv6, public IPv4 (from STUN).
pub fn candidates(port: u16, public_v4: Option<SocketAddr>) -> Vec<String> {
    let mut out: Vec<String> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V4(ip) if ip.is_private() => Some(SocketAddr::from((ip, port)).to_string()),
            IpAddr::V6(ip) if (ip.segments()[0] & 0xe000) == 0x2000 => {
                Some(SocketAddr::from((ip, port)).to_string())
            }
            _ => None,
        })
        .collect();
    out.extend(public_v4.map(|a| a.to_string()));
    out.dedup();
    out
}

/// At most 8 addresses from a JSON list; junk is skipped.
pub fn parse_addrs(v: &serde_json::Value) -> Vec<SocketAddr> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str()?.parse().ok())
                .take(8)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(kind: u8, room: &RoomId, payload: &[u8]) -> Vec<u8> {
        let mut p = header(kind, room);
        p.extend_from_slice(payload);
        p
    }

    fn join(f: &mut Forwarder, now: Instant, addr: SocketAddr) {
        let room = f.room;
        let out = f.route(now, addr, &pkt(JOIN, &room, &[0; 8]));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1[1], CHALLENGE);
        assert_eq!(out[0].1.len(), HEADER + 8); // never bigger than the request
        let cookie = out[0].1[HEADER..].to_vec();
        assert!(f.route(now, addr, &pkt(JOIN, &room, &cookie)).is_empty());
    }

    #[test]
    fn forwards_only_to_joined_members() {
        let room = room_id("tok");
        let mut f = Forwarder::new(room);
        let now = Instant::now();
        let (a, b, x): (SocketAddr, SocketAddr, SocketAddr) = (
            "1.1.1.1:1".parse().unwrap(),
            "[2001:db8::2]:2".parse().unwrap(),
            "9.9.9.9:9".parse().unwrap(),
        );
        join(&mut f, now, a);
        join(&mut f, now, b);
        let voice = pkt(VOICE, &room, &[42; 60]);
        assert_eq!(f.route(now, a, &voice), vec![(b, voice.clone())]);
        // A stranger (or a spoofed source) only gets a small challenge; nothing is forwarded.
        let out = f.route(now, x, &pkt(VOICE, &room, &[1; 60]));
        assert_eq!((out.len(), out[0].0, out[0].1[1]), (1, x, CHALLENGE));
        assert_eq!(
            f.route(now, x, &pkt(JOIN, &room, &[1; 8]))[0].1[1],
            CHALLENGE
        ); // wrong cookie
        assert_eq!(f.len(), 2);
        // Other rooms and junk are ignored.
        assert!(
            f.route(now, a, &pkt(VOICE, &room_id("outra"), &[0; 60]))
                .is_empty()
        );
        assert!(f.route(now, a, &[1, 2, 3]).is_empty());
        assert!(f.route(now, a, &pkt(VOICE, &room, &[0; 1500])).is_empty());
        // Echo and ping go back to the sender only.
        let e = pkt(ECHO, &room, &[5; 30]);
        assert_eq!(f.route(now, a, &e), vec![(a, e)]);
        let p = pkt(PING, &room, &[0; 8]);
        assert_eq!(f.route(now, x, &p), vec![(x, p)]);
        // BYE is forwarded and frees the seat.
        let bye = pkt(BYE, &room, &[3; 40]);
        assert_eq!(f.route(now, a, &bye), vec![(b, bye)]);
        assert!(f.route(now, b, &voice).is_empty());
        assert_eq!(f.len(), 1);
        f.expire(now + EXPIRE);
        assert_eq!(f.len(), 0);
    }

    #[test]
    fn voice_forwarded_only_within_same_channel() {
        let room = room_id("tok");
        let mut f = Forwarder::new(room);
        let now = Instant::now();
        let (a, b, c, text_only): (SocketAddr, SocketAddr, SocketAddr, SocketAddr) = (
            "1.1.1.1:1".parse().unwrap(),
            "2.2.2.2:2".parse().unwrap(),
            "3.3.3.3:3".parse().unwrap(),
            "4.4.4.4:4".parse().unwrap(),
        );
        for x in [a, b, c, text_only] {
            join(&mut f, now, x);
        }
        f.set_vc(a, Some(2));
        f.set_vc(b, Some(2));
        f.set_vc(c, Some(3));
        f.set_vc(text_only, None);
        let voice = pkt(VOICE, &room, &[42; 60]);
        let dsts: Vec<SocketAddr> = f.route(now, a, &voice).into_iter().map(|(d, _)| d).collect();
        assert_eq!(dsts, vec![b]);
        // Text-only user's HELLO still reaches everyone.
        let hello = pkt(HELLO, &room, &[9; 30]);
        assert_eq!(f.route(now, text_only, &hello).len(), 3);
    }

    #[test]
    fn addrs_and_code() {
        let v = serde_json::json!(["1.2.3.4:5", "lixo", 7, "[::1]:9"]);
        assert_eq!(parse_addrs(&v).len(), 2);
        let room = Room {
            id: "abc".into(),
            token: "xyz".into(),
        };
        match crate::viewer::parse_link(&code(&room)).unwrap() {
            crate::viewer::Link::Internet { room, token } => {
                assert_eq!((room, token), ("abc".into(), "xyz".into()))
            }
            l => panic!("{l:?}"),
        }
    }
}
