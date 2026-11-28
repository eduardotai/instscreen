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
//! - Anything else from an unregistered address (member expired) gets a CHALLENGE; the client
//!   answers with a JOIN, so a seat heals by itself.

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash, Hasher};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::community::Community;
use crate::relay::{Relay, RelayConfig, open, seal};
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
/// shortcut: always the default page address; follow `viewer_url` if someone hosts the page elsewhere.
pub fn code(room: &Room) -> String {
    format!(
        "{}servidor.html#s={}&t={}",
        crate::relay::DEFAULT_VIEWER_URL,
        room.id,
        room.token
    )
}

struct Member {
    addr: SocketAddr,
    seen: Instant,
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

    fn challenge(&self, src: SocketAddr) -> Vec<(SocketAddr, Vec<u8>)> {
        let mut c = header(CHALLENGE, &self.room);
        c.extend_from_slice(&self.cookie(src));
        vec![(src, c)]
    }

    /// Where one datagram goes: (destination, bytes) pairs.
    pub fn route(
        &mut self,
        now: Instant,
        src: SocketAddr,
        pkt: &[u8],
    ) -> Vec<(SocketAddr, Vec<u8>)> {
        if pkt.len() < HEADER
            || pkt.len() > MAX_PACKET
            || pkt[0] != VERSION
            || pkt[2..HEADER] != self.room
        {
            return vec![];
        }
        let kind = pkt[1];
        if kind == PING {
            return vec![(src, pkt.to_vec())];
        }
        let member = self.members.iter().position(|m| m.addr == src);
        if kind == JOIN {
            if pkt.len() != HEADER + 8 {
                return vec![];
            }
            if pkt[HEADER..] != self.cookie(src) {
                return self.challenge(src);
            }
            match member {
                Some(i) => self.members[i].seen = now,
                None if self.members.len() < MAX_MEMBERS => self.members.push(Member {
                    addr: src,
                    seen: now,
                }),
                None => {}
            }
            return vec![];
        }
        let Some(i) = member else {
            // Never answer with more bytes than were sent (no amplification).
            return if kind == BYE || pkt.len() < HEADER + 8 {
                vec![]
            } else {
                self.challenge(src)
            };
        };
        self.members[i].seen = now;
        let out = match kind {
            ECHO => vec![(src, pkt.to_vec())],
            VOICE | HELLO | BYE => self
                .members
                .iter()
                .filter(|m| m.addr != src)
                .map(|m| (m.addr, pkt.to_vec()))
                .collect(),
            _ => vec![],
        };
        if kind == BYE {
            self.members.remove(i);
        }
        out
    }

    pub fn is_member(&self, addr: SocketAddr) -> bool {
        self.members.iter().any(|m| m.addr == addr)
    }

    pub fn members(&self) -> Vec<SocketAddr> {
        self.members.iter().map(|m| m.addr).collect()
    }

    pub fn expire(&mut self, now: Instant) {
        self.members.retain(|m| now.duration_since(m.seen) < EXPIRE);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.members.len()
    }
}

/// A hosted server. Drop it to close it.
pub struct VoiceHost {
    pub room: Room,
    pub port: u16,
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
        let room = community.lock().unwrap().room();
        // IPv4 on a fixed port (so it can be forwarded on the router by hand), IPv6 on the same one.
        let (v4, port) = (port..port + 10)
            .find_map(|p| UdpSocket::bind(("0.0.0.0", p)).ok().map(|s| (s, p)))
            .with_context(|| format!("nenhuma porta UDP livre entre {port} e {}", port + 9))?;
        let mut sockets = vec![Arc::new(v4)];
        if let Ok(s) = UdpSocket::bind(("::", port)) {
            sockets.push(Arc::new(s));
        }
        let public = crate::stun::public_addr(&sockets[0], Duration::from_millis(700));
        let candidates = candidates(port, public);
        if candidates.is_empty() {
            bail!("nenhuma rede disponível");
        }

        let fwd = Arc::new(Mutex::new(Forwarder::new(room_id(&room.token))));
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = vec![];
        let key = room_key(&room.token);
        for (i, s) in sockets.iter().enumerate() {
            let (s, all, fwd, stop, com) = (
                s.clone(),
                sockets.clone(),
                fwd.clone(),
                stop.clone(),
                community.clone(),
            );
            let host = Host {
                all,
                fwd,
                com,
                key,
                // One thread announces the server state, so members don't get it twice.
                announce: i == 0,
            };
            threads.push(
                std::thread::Builder::new()
                    .name("instscreen-voz-host".into())
                    .spawn(move || host.run(&s, &stop))?,
            );
        }

        let handler: crate::relay::Handler = {
            let (token, sockets, room, invite) = (
                room.token.clone(),
                sockets.clone(),
                room_id(&room.token),
                code(&room),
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
                    return match crate::web_bridge::accept(&req["sdp"], invite.clone(), local) {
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
                (200, serde_json::json!({ "addrs": candidates }).to_string())
            })
        };
        let relay = Relay::start(
            RelayConfig {
                brokers,
                ..Default::default()
            },
            &room,
            handler,
        )?;
        Ok(Self {
            room,
            port,
            stop,
            threads,
            _relay: relay,
        })
    }

    pub fn code(&self) -> String {
        code(&self.room)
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
    all: Vec<Arc<UdpSocket>>,
    fwd: Arc<Mutex<Forwarder>>,
    com: Arc<Mutex<Community>>,
    key: [u8; 32],
    announce: bool,
}

impl Host {
    fn send(&self, dst: SocketAddr, bytes: &[u8]) {
        if let Some(s) = self.all.iter().find(|s| family(s) == dst.is_ipv4()) {
            let _ = s.send_to(bytes, dst);
        }
    }

    fn reply(&self, dst: &[SocketAddr], v: &serde_json::Value) {
        let room = self.fwd.lock().unwrap().room;
        let mut p = header(RES, &room);
        p.extend(seal(&self.key, v.to_string().as_bytes()));
        for d in dst {
            self.send(*d, &p);
        }
    }

    fn run(&self, sock: &UdpSocket, stop: &AtomicBool) {
        let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));
        let mut buf = [0u8; 2048];
        let mut sweep = Instant::now();
        while !stop.load(Relaxed) {
            // Errors include Windows' ICMP "port unreachable" (WSAECONNRESET) after a peer leaves: keep going.
            if let Ok((n, src)) = sock.recv_from(&mut buf) {
                let pkt = &buf[..n];
                let out = self.fwd.lock().unwrap().route(Instant::now(), src, pkt);
                for (dst, bytes) in out {
                    self.send(dst, &bytes);
                }
                if pkt.len() > HEADER && pkt[1] == REQ && self.fwd.lock().unwrap().is_member(src) {
                    self.request(src, &pkt[HEADER..]);
                }
            }
            if sweep.elapsed() >= Duration::from_secs(1) {
                sweep = Instant::now();
                let members = {
                    let mut f = self.fwd.lock().unwrap();
                    f.expire(sweep);
                    f.members()
                };
                if self.announce {
                    let info = self.com.lock().unwrap().info();
                    self.reply(&members, &info);
                }
            }
        }
    }

    fn request(&self, src: SocketAddr, sealed: &[u8]) {
        let Some(req) = open(&self.key, sealed).and_then(|p| serde_json::from_slice(&p).ok())
        else {
            return;
        };
        let replies = self.com.lock().unwrap().handle(&req);
        for (everyone, v) in replies {
            let dst = if everyone {
                self.fwd.lock().unwrap().members()
            } else {
                vec![src]
            };
            self.reply(&dst, &v);
        }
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
