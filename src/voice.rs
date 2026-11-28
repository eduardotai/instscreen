//! Server client (one per joined server). Text: requests to the host, which numbers messages;
//! we pull what we miss (`sync`) and resend our posts until they show up in the history.
//! Voice: mic (WASAPI) -> Opus 10 ms -> AES-256-GCM (room key) -> UDP -> the host's
//! forwarder (voice_host.rs) -> friends. Incoming voice is decoded per person (loss concealment +
//! in-band FEC) into its own short jitter buffer, and the buffers are mixed on output.

use anyhow::{Context, Result, anyhow};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::audio::{RATE, wave_format};
use crate::community::{Channel, Msg};
use crate::playback::Playback;
use crate::relay::{open, seal};
use crate::viewer::{Link, Repaint, parse_link};
use crate::voice_host::*;

/// 10 ms at 48 kHz mono.
const FRAME: usize = 480;
/// Pipeline delay besides the network: capture period + one frame + jitter cushion + device buffer.
pub const PIPELINE_MS: u32 = 10 + 10 + crate::playback::VOICE.target_ms as u32 + 10;
const SPEAKING_RMS: f32 = 0.015;

/// Where the room's mix goes instead of the speakers (20 ms stereo blocks).
pub type Speaker = Box<dyn FnMut(&[f32]) + Send>;

#[derive(Clone)]
pub enum Mic {
    Device,
    /// Synthetic 440 Hz tone (tests without a microphone).
    Tone,
    /// 10 ms mono frames from elsewhere (a browser, through web_bridge.rs).
    Feed(Arc<Mutex<std::sync::mpsc::Receiver<Vec<f32>>>>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Connecting(String),
    Live,
    Ended(String),
}

#[derive(Clone, Debug)]
pub struct Member {
    pub ssrc: u32,
    pub name: String,
    pub muted: bool,
    pub last_voice: Option<Instant>,
    /// Voice channel they are in.
    pub vc: Option<u32>,
    /// Their screen share link while they stream.
    pub stream: Option<String>,
    seen: Instant,
}

impl Member {
    pub fn speaking(&self) -> bool {
        self.last_voice
            .is_some_and(|t| t.elapsed() < Duration::from_millis(250))
    }
}

#[derive(Clone, Debug)]
pub struct State {
    pub phase: Phase,
    pub members: Vec<Member>,
    pub ping_ms: Option<u32>,
    pub me_speaking: bool,
    pub route: String,
    pub server: Option<ServerInfo>,
    /// History, ordered by seq, no gaps.
    pub msgs: Vec<Line>,
    /// Voice channel we are in (None = text only, mic closed).
    pub voice_ch: Option<u32>,
    pub uid: String,
    pub mic_error: Option<String>,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct ServerInfo {
    pub name: String,
    pub channels: Vec<Channel>,
    pub latest: u64,
}

/// A message opened with the room key, ready to show.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub seq: u64,
    pub ch: u32,
    pub uid: String,
    pub ts: u64,
    pub cid: u64,
    pub name: String,
    pub text: String,
}

impl State {
    /// Highest seq we hold (no gap before it).
    fn have(&self) -> u64 {
        self.msgs.last().map(|m| m.seq).unwrap_or(0)
    }

    /// Opens and keeps only the next messages in order; anything after a gap is pulled again by sync.
    fn add(&mut self, key: &[u8; 32], items: Vec<Msg>) -> usize {
        let mut added = 0;
        for m in items {
            if m.seq != self.have() + 1 {
                continue;
            }
            let (name, text) = crate::community::open_text(key, &m.sealed).unwrap_or_else(|| {
                (
                    "?".into(),
                    "(mensagem que não abre com a chave desta sala)".into(),
                )
            });
            self.msgs.push(Line {
                seq: m.seq,
                ch: m.ch,
                uid: m.uid,
                ts: m.ts,
                cid: m.cid,
                name,
                text,
            });
            added += 1;
        }
        added
    }
}

/// A joined room. Drop it to leave.
pub struct Voice {
    pub state: Arc<Mutex<State>>,
    pub muted: Arc<AtomicBool>,
    /// Your voice comes back to you through the host instead of going to the others.
    pub echo: Arc<AtomicBool>,
    /// 0..1 as f32 bits.
    pub volume: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    sh: Arc<Shared>,
    mic: Mic,
}

/// Where and how to send, set once the host answered.
struct Target {
    sock: Arc<UdpSocket>,
    addr: SocketAddr,
    room: RoomId,
    key: [u8; 32],
    ssrc: u32,
}

impl Target {
    fn send(&self, kind: u8, plain: &[u8]) {
        let mut p = header(kind, &self.room);
        p.extend(seal(&self.key, plain));
        let _ = self.sock.send_to(&p, self.addr);
    }
}

struct Shared {
    state: Arc<Mutex<State>>,
    muted: Arc<AtomicBool>,
    echo: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    target: Mutex<Option<Arc<Target>>>,
    repaint: Repaint,
    name: String,
    auth: String,
    /// Room key: seals what we post, opens what we read.
    key: [u8; 32],
    /// Posts not yet seen in the history (resent every second).
    outbox: Mutex<Vec<serde_json::Value>>,
    stream: Mutex<Option<String>>,
    /// Our voice packet counter: survives leaving and rejoining voice, so friends never see it go back.
    seq: std::sync::atomic::AtomicU32,
    /// Stop flag of the running mic thread.
    mic_stop: Mutex<Option<Arc<AtomicBool>>>,
}

impl Shared {
    fn request(&self, v: &serde_json::Value) {
        if let Some(t) = self.target.lock().unwrap().as_ref() {
            let mut p = header(REQ, &t.room);
            p.extend(seal(&t.key, v.to_string().as_bytes()));
            let _ = t.sock.send_to(&p, t.addr);
        }
    }

    fn stop_mic(&self) {
        if let Some(s) = self.mic_stop.lock().unwrap().take() {
            s.store(true, Relaxed);
        }
    }
}

impl Voice {
    /// `local`: the host's own app joins its room directly, without signaling.
    /// `auth`: this person's secret (config), from which their public id is derived.
    #[allow(clippy::too_many_arguments)]
    pub fn join(
        code: &str,
        name: &str,
        auth: &str,
        brokers: Vec<String>,
        local: Option<SocketAddr>,
        mic: Mic,
        volume: f32,
        repaint: Repaint,
        speaker: Option<Speaker>,
    ) -> Result<Self> {
        let link = parse_link(code)?;
        let Link::Internet { token, .. } = &link else {
            return Err(anyhow!("Esse não é um código de servidor."));
        };
        let key = room_key(token);
        let state = Arc::new(Mutex::new(State {
            phase: Phase::Connecting("Preparando…".into()),
            members: vec![],
            ping_ms: None,
            me_speaking: false,
            route: String::new(),
            server: None,
            msgs: vec![],
            voice_ch: None,
            uid: crate::community::uid(auth),
            mic_error: None,
        }));
        let sh = Arc::new(Shared {
            state: state.clone(),
            muted: Arc::default(),
            echo: Arc::default(),
            stop: Arc::default(),
            target: Mutex::new(None),
            repaint,
            name: name.to_string(),
            auth: auth.to_string(),
            key,
            outbox: Mutex::default(),
            stream: Mutex::default(),
            mic_stop: Mutex::default(),
            seq: Default::default(),
        });
        let mut v = Self {
            state,
            muted: sh.muted.clone(),
            echo: sh.echo.clone(),
            volume: Arc::new(AtomicU32::new(volume.clamp(0.0, 1.0).to_bits())),
            stop: sh.stop.clone(),
            threads: vec![],
            sh: sh.clone(),
            mic,
        };
        let playback = match speaker {
            Some(out) => Playback::start_virtual(crate::playback::VOICE, out)?,
            None => Playback::start(v.volume.clone(), crate::playback::VOICE)?,
        };
        let s2 = sh.clone();
        v.threads.push(
            std::thread::Builder::new()
                .name("instscreen-voz-net".into())
                .spawn(move || {
                    let end = match net_loop(&s2, &link, &brokers, local, &playback) {
                        Ok(()) => None,
                        Err(e) => Some(format!("{e:#}")),
                    };
                    if let Some(t) = s2.target.lock().unwrap().take() {
                        t.send(BYE, &t.ssrc.to_be_bytes());
                    }
                    if let Some(e) = end {
                        s2.set_phase(Phase::Ended(e));
                    }
                })?,
        );
        Ok(v)
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.clamp(0.0, 1.0).to_bits(), Relaxed);
    }

    /// Enters a voice channel (opens the mic) or leaves voice (None: closes the mic).
    pub fn set_voice(&self, ch: Option<u32>) {
        self.state.lock().unwrap().voice_ch = ch;
        if ch.is_none() {
            self.sh.stop_mic();
        } else if self.sh.mic_stop.lock().unwrap().is_none() {
            let stop = Arc::new(AtomicBool::new(false));
            let (sh, mic, s) = (self.sh.clone(), self.mic.clone(), stop.clone());
            let spawned = std::thread::Builder::new()
                .name("instscreen-voz-mic".into())
                .spawn(move || {
                    let r = mic_loop(&sh, mic, &s);
                    let mut st = sh.state.lock().unwrap();
                    st.me_speaking = false;
                    if let Err(e) = r {
                        eprintln!("[voz] microfone: {e:#}");
                        st.mic_error = Some(format!("Microfone indisponível: {e:#}"));
                        st.voice_ch = None;
                        drop(st);
                        sh.stop_mic();
                    }
                    (sh.repaint)();
                });
            if spawned.is_ok() {
                self.state.lock().unwrap().mic_error = None;
                *self.sh.mic_stop.lock().unwrap() = Some(stop);
            }
        }
        (self.sh.repaint)();
    }

    /// Sends a message to a text channel; it is resent until the host has it.
    pub fn post(&self, ch: u32, text: &str) {
        let text = crate::community::clean(text, crate::community::MAX_TEXT);
        if text.is_empty() {
            return;
        }
        let req = serde_json::json!({
            "op": "post", "ch": ch, "cid": rand::random::<u64>() | 1, "auth": self.sh.auth,
            "sealed": crate::community::seal_text(&self.sh.key, &self.sh.name, &text),
        });
        self.sh.request(&req);
        self.sh.outbox.lock().unwrap().push(req);
    }

    /// Our screen share link, shown on our card while we stream in a voice channel.
    pub fn set_stream(&self, link: Option<String>) {
        *self.sh.stream.lock().unwrap() = link;
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        // Don't join: signaling can block for seconds and this runs on the UI thread.
        self.stop.store(true, Relaxed);
        self.threads.clear();
        self.sh.stop_mic();
    }
}

impl Shared {
    fn set_phase(&self, p: Phase) {
        let mut s = self.state.lock().unwrap();
        if !matches!(s.phase, Phase::Ended(_)) {
            s.phase = p;
        }
        drop(s);
        (self.repaint)();
    }
}

fn now_us(t0: Instant) -> u64 {
    t0.elapsed().as_micros() as u64 + 1 // 0 marks the host's punch packets
}

fn net_loop(
    sh: &Shared,
    link: &Link,
    brokers: &[String],
    local: Option<SocketAddr>,
    playback: &Playback,
) -> Result<()> {
    let Link::Internet { token, .. } = link else {
        unreachable!()
    };
    let (room, key, ssrc) = (room_id(token), room_key(token), rand::random::<u32>());
    let v4 = Arc::new(UdpSocket::bind(("0.0.0.0", 0))?);
    let v6 = UdpSocket::bind(("::", 0)).ok().map(Arc::new);
    let host_addrs: Vec<SocketAddr> = match local {
        Some(a) => vec![a],
        None => {
            sh.set_phase(Phase::Connecting("Procurando quem hospeda…".into()));
            let public = crate::stun::public_addr(&v4, Duration::from_millis(700));
            let port4 = v4.local_addr()?.port();
            let mut mine = candidates(port4, public);
            if let Some(s) = &v6 {
                let p6 = s.local_addr()?.port();
                mine.retain(|a| !a.starts_with('['));
                mine.extend(
                    candidates(p6, None)
                        .into_iter()
                        .filter(|a| a.starts_with('[')),
                );
            }
            let res = crate::viewer::signal(
                link,
                serde_json::json!({ "t": token, "addrs": mine }),
                brokers,
            )
            .context("Não deu para falar com quem hospeda (a sala ainda está aberta?)")?;
            if let Some(e) = res["error"].as_str() {
                return Err(anyhow!("{e}"));
            }
            parse_addrs(&res["addrs"])
        }
    };
    let socks: Vec<Arc<UdpSocket>> = std::iter::once(v4.clone()).chain(v6.clone()).collect();
    let (tx, rx) = channel::<(Vec<u8>, SocketAddr)>();
    crate::rtc::spawn_udp_readers(&socks, move |data, src, _| tx.send((data, src)).is_ok())?;
    let sock_for = |a: &SocketAddr| {
        if a.is_ipv4() {
            Some(v4.clone())
        } else {
            v6.clone()
        }
    };

    // Knock on every address the host gave us until one answers with a challenge.
    sh.set_phase(Phase::Connecting("Conectando…".into()));
    let mut join0 = header(JOIN, &room);
    join0.extend_from_slice(&[0; 8]);
    let deadline = Instant::now() + Duration::from_secs(8);
    let (addr, cookie) = loop {
        if sh.stop.load(Relaxed) {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(anyhow!(
                "O PC de quem hospeda não respondeu. Tentem ativar o IPv6 no roteador ou abrir a porta UDP {DEFAULT_PORT} para o PC dele."
            ));
        }
        for a in &host_addrs {
            if let Some(s) = sock_for(a) {
                let _ = s.send_to(&join0, *a);
            }
        }
        match rx.recv_timeout(Duration::from_millis(150)) {
            Ok((p, src))
                if host_addrs.contains(&src)
                    && is(&p, CHALLENGE, &room)
                    && p.len() == HEADER + 8 =>
            {
                break (src, p[HEADER..].to_vec());
            }
            _ => {}
        }
    };
    let sock = sock_for(&addr).unwrap();
    let send_join = |cookie: &[u8]| {
        let mut j = header(JOIN, &room);
        j.extend_from_slice(cookie);
        let _ = sock.send_to(&j, addr);
    };
    send_join(&cookie);
    let target = Arc::new(Target {
        sock: sock.clone(),
        addr,
        room,
        key,
        ssrc,
    });
    *sh.target.lock().unwrap() = Some(target.clone());
    {
        let mut s = sh.state.lock().unwrap();
        s.route = if local.is_some() {
            "você hospeda".into()
        } else {
            crate::rtc::route_label(sock.local_addr()?, addr)
        };
    }
    sh.set_phase(Phase::Live);

    let t0 = Instant::now();
    let mut peers: Vec<Peer> = vec![];
    let mut last_tick = Instant::now() - Duration::from_secs(2);
    let mut last_heard = Instant::now();
    let mut stereo: Vec<f32> = Vec::with_capacity(FRAME * 2);
    while !sh.stop.load(Relaxed) {
        if last_tick.elapsed() >= Duration::from_secs(1) {
            last_tick = Instant::now();
            let (vc, have, latest) = {
                let s = sh.state.lock().unwrap();
                (
                    s.voice_ch,
                    s.have(),
                    s.server.as_ref().map(|i| i.latest).unwrap_or(0),
                )
            };
            let hello = serde_json::json!({
                "name": sh.name, "muted": sh.muted.load(Relaxed), "vc": vc,
                "stream": vc.and(sh.stream.lock().unwrap().clone()),
            });
            let mut plain = ssrc.to_be_bytes().to_vec();
            plain.extend(hello.to_string().bytes());
            target.send(HELLO, &plain);
            for req in sh.outbox.lock().unwrap().iter() {
                sh.request(req);
            }
            if have < latest {
                sh.request(&serde_json::json!({ "op": "sync", "from": have }));
            }
            let mut ping = header(PING, &room);
            ping.extend_from_slice(&now_us(t0).to_be_bytes());
            let _ = sock.send_to(&ping, addr);
            let mut s = sh.state.lock().unwrap();
            let gone: Vec<u32> = s
                .members
                .iter()
                .filter(|m| m.seen.elapsed() > Duration::from_secs(4))
                .map(|m| m.ssrc)
                .collect();
            s.members.retain(|m| !gone.contains(&m.ssrc));
            peers.retain(|p| !gone.contains(&p.ssrc));
            for g in gone {
                playback.remove(g);
            }
            let lost = last_heard.elapsed() > Duration::from_secs(4);
            if lost && s.phase == Phase::Live {
                s.phase = Phase::Connecting("Sem resposta de quem hospeda…".into());
            }
            drop(s);
            if last_heard.elapsed() > Duration::from_secs(15) {
                return Err(anyhow!("A sala foi encerrada ou a conexão caiu."));
            }
            (sh.repaint)();
        }
        let (p, src) = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(x) => x,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Err(anyhow!("rede parou")),
        };
        if src != addr || p.len() < HEADER || p[0] != VERSION || p[2..HEADER] != room {
            continue;
        }
        last_heard = Instant::now();
        if sh.state.lock().unwrap().phase != Phase::Live {
            sh.set_phase(Phase::Live);
        }
        match p[1] {
            CHALLENGE if p.len() == HEADER + 8 => send_join(&p[HEADER..]), // seat expired: rejoin
            PING if p.len() == HEADER + 8 => {
                let sent = u64::from_be_bytes(p[HEADER..].try_into().unwrap());
                if sent != 0 {
                    let rtt = now_us(t0).saturating_sub(sent) / 1000;
                    sh.state.lock().unwrap().ping_ms = Some(rtt as u32);
                }
            }
            RES => {
                let Some(v) = open(&key, &p[HEADER..])
                    .and_then(|p| serde_json::from_slice::<serde_json::Value>(&p).ok())
                else {
                    continue;
                };
                let mut s = sh.state.lock().unwrap();
                match v["op"].as_str() {
                    Some("state") => {
                        if let Ok(info) = serde_json::from_value::<ServerInfo>(v) {
                            if info.latest > s.have() {
                                sh.request(&serde_json::json!({ "op": "sync", "from": s.have() }));
                            }
                            // Our voice channel was deleted: leave voice.
                            if s.voice_ch.is_some_and(|c| {
                                !info.channels.iter().any(|x| x.id == c && x.voice)
                            }) {
                                s.voice_ch = None;
                                sh.stop_mic();
                            }
                            s.server = Some(info);
                        }
                    }
                    Some("msgs") => {
                        let items: Vec<Msg> =
                            serde_json::from_value(v["items"].clone()).unwrap_or_default();
                        let fresh = s.add(&key, items);
                        let mine: Vec<u64> = s.msgs[s.msgs.len() - fresh..]
                            .iter()
                            .filter(|m| m.uid == s.uid)
                            .map(|m| m.cid)
                            .collect();
                        sh.outbox
                            .lock()
                            .unwrap()
                            .retain(|r| !mine.contains(&r["cid"].as_u64().unwrap_or(0)));
                        let latest = s.server.as_ref().map(|i| i.latest).unwrap_or(0);
                        if fresh > 0 && s.have() < latest {
                            sh.request(&serde_json::json!({ "op": "sync", "from": s.have() }));
                        }
                    }
                    _ => {}
                }
                drop(s);
                (sh.repaint)();
            }
            kind @ (VOICE | ECHO | HELLO | BYE) => {
                let Some(plain) = open(&key, &p[HEADER..]) else {
                    continue;
                };
                if plain.len() < 4 {
                    continue;
                }
                let from = u32::from_be_bytes(plain[..4].try_into().unwrap());
                let body = &plain[4..];
                match kind {
                    HELLO => {
                        let Ok(j) = serde_json::from_slice::<serde_json::Value>(body) else {
                            continue;
                        };
                        let name: String = j["name"]
                            .as_str()
                            .unwrap_or("Amigo")
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(24)
                            .collect();
                        let muted = j["muted"].as_bool().unwrap_or(false);
                        let vc = j["vc"].as_u64().map(|c| c as u32);
                        // Only links we can open as a stream get a button.
                        let stream = j["stream"]
                            .as_str()
                            .filter(|l| l.len() < 300 && crate::viewer::parse_link(l).is_ok())
                            .map(String::from);
                        let mut s = sh.state.lock().unwrap();
                        match s.members.iter_mut().find(|m| m.ssrc == from) {
                            Some(m) => {
                                m.name = name;
                                m.muted = muted;
                                m.vc = vc;
                                m.stream = stream;
                                m.seen = Instant::now();
                            }
                            None => s.members.push(Member {
                                ssrc: from,
                                name,
                                muted,
                                last_voice: None,
                                vc,
                                stream,
                                seen: Instant::now(),
                            }),
                        }
                    }
                    BYE => {
                        sh.state.lock().unwrap().members.retain(|m| m.ssrc != from);
                        peers.retain(|p| p.ssrc != from);
                        playback.remove(from);
                    }
                    _ => {
                        if body.len() < 4 {
                            continue;
                        }
                        let seq = u32::from_be_bytes(body[..4].try_into().unwrap());
                        // Only voices from our own voice channel (and our own echo test).
                        let same = {
                            let s = sh.state.lock().unwrap();
                            s.voice_ch.is_some()
                                && (from == ssrc
                                    || s.members
                                        .iter()
                                        .any(|m| m.ssrc == from && m.vc == s.voice_ch))
                        };
                        if !same {
                            continue;
                        }
                        let i = match peers.iter().position(|p| p.ssrc == from) {
                            Some(i) => i,
                            None => {
                                peers.push(Peer::new(from)?);
                                peers.len() - 1
                            }
                        };
                        let mut speaking = false;
                        for f in peers[i].receive(seq, &body[4..]) {
                            stereo.clear();
                            stereo.extend(f.iter().flat_map(|x| [*x, *x]));
                            speaking |= rms(f) > SPEAKING_RMS;
                            playback.push_from(from, &stereo);
                        }
                        if speaking {
                            let mut s = sh.state.lock().unwrap();
                            if let Some(m) = s.members.iter_mut().find(|m| m.ssrc == from) {
                                m.last_voice = Some(Instant::now());
                            } else if from == ssrc {
                                s.me_speaking = true; // echo test
                            }
                        }
                    }
                }
                (sh.repaint)();
            }
            _ => {}
        }
    }
    Ok(())
}

fn is(p: &[u8], kind: u8, room: &RoomId) -> bool {
    p.len() >= HEADER && p[0] == VERSION && p[1] == kind && p[2..HEADER] == *room
}

fn rms(x: &[f32]) -> f32 {
    if x.is_empty() {
        return 0.0;
    }
    (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
}

/// One remote speaker: its decoder and where its sequence numbers are.
struct Peer {
    ssrc: u32,
    dec: rusty_opus::OpusDecoder,
    next: Option<u32>,
    /// Frames decoded by the last `receive`.
    frames: Vec<Vec<f32>>,
}

impl Peer {
    fn new(ssrc: u32) -> Result<Self> {
        Ok(Self {
            ssrc,
            dec: rusty_opus::OpusDecoder::new(RATE as i32, 1)
                .map_err(|e| anyhow!("opus: {e:?}"))?,
            next: None,
            frames: vec![],
        })
    }

    /// Decodes one packet, concealing up to 3 lost ones before it (PLC, then FEC for the last).
    /// Returns the frames to play, in order (none for a late or duplicate packet).
    fn receive(&mut self, seq: u32, packet: &[u8]) -> &[Vec<f32>] {
        self.frames.clear();
        let gap = match self.next {
            // Behind us: late or duplicate, unless it's far behind (the sender restarted).
            Some(n) if seq.wrapping_sub(n) > u32::MAX / 2 && n.wrapping_sub(seq) < 1000 => {
                return &self.frames;
            }
            Some(n) if seq.wrapping_sub(n) <= u32::MAX / 2 => seq.wrapping_sub(n),
            _ => 0,
        };
        self.next = Some(seq.wrapping_add(1));
        let mut buf = vec![0f32; FRAME];
        if (1..=3).contains(&gap) {
            for _ in 0..gap - 1 {
                if let Ok(n) = self.dec.decode(&[], FRAME, &mut buf) {
                    self.frames.push(buf[..n].to_vec());
                }
            }
            if let Ok(n) = self.dec.decode_fec(packet, FRAME, &mut buf) {
                self.frames.push(buf[..n].to_vec());
            }
        }
        if let Ok(n) = self.dec.decode(packet, FRAME, &mut buf) {
            self.frames.push(buf[..n].to_vec());
        }
        &self.frames
    }
}

fn encoder() -> Result<rusty_opus::OpusEncoder> {
    let mut e = rusty_opus::OpusEncoder::new(RATE as i32, 1, rusty_opus::Application::Voip)
        .map_err(|e| anyhow!("opus: {e:?}"))?;
    e.bitrate_bps = 64_000; // fullband mono voice: transparent, ~80 kbps on the wire
    e.use_inband_fec = true;
    e.packet_loss_perc = 10;
    e.signal_type = Some(rusty_opus::SignalType::Voice);
    Ok(e)
}

/// Encodes 10 ms frames from `pcm` and sends them while connected and not muted.
struct Sender {
    enc: rusty_opus::OpusEncoder,
    packet: Vec<u8>,
}

impl Sender {
    fn frame(&mut self, sh: &Shared, frame: &[f32]) -> Result<()> {
        let speaking = rms(frame) > SPEAKING_RMS && !sh.muted.load(Relaxed);
        {
            let mut s = sh.state.lock().unwrap();
            if s.me_speaking != speaking {
                s.me_speaking = speaking;
                drop(s);
                (sh.repaint)();
            }
        }
        let Some(t) = sh.target.lock().unwrap().clone() else {
            return Ok(());
        };
        if sh.muted.load(Relaxed) || sh.state.lock().unwrap().voice_ch.is_none() {
            return Ok(());
        }
        let len = self
            .enc
            .encode(frame, FRAME, &mut self.packet)
            .map_err(|e| anyhow!("opus: {e:?}"))?;
        let mut plain = t.ssrc.to_be_bytes().to_vec();
        plain.extend_from_slice(&sh.seq.fetch_add(1, Relaxed).to_be_bytes());
        plain.extend_from_slice(&self.packet[..len]);
        t.send(if sh.echo.load(Relaxed) { ECHO } else { VOICE }, &plain);
        Ok(())
    }
}

fn mic_loop(sh: &Shared, mic: Mic, mic_stop: &AtomicBool) -> Result<()> {
    let stopped = || sh.stop.load(Relaxed) || mic_stop.load(Relaxed);
    let mut tx = Sender {
        enc: encoder()?,
        packet: vec![0u8; 1500],
    };
    if let Mic::Feed(rx) = &mic {
        let rx = rx.lock().unwrap();
        while !stopped() {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(frame) if frame.len() == FRAME => tx.frame(sh, &frame)?,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        return Ok(());
    }
    if matches!(mic, Mic::Tone) {
        let t0 = Instant::now();
        let mut sent = 0u64;
        let mut frame = vec![0f32; FRAME];
        while !stopped() {
            while sent * 10 <= t0.elapsed().as_millis() as u64 {
                for (k, s) in frame.iter_mut().enumerate() {
                    let t = (sent as usize * FRAME + k) as f32 / RATE as f32;
                    *s = 0.25 * (t * 440.0 * std::f32::consts::TAU).sin();
                }
                tx.frame(sh, &frame)?;
                sent += 1;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        return Ok(());
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        // The mic people pick for calls in Windows sound settings, else the default one.
        let dev = en
            .GetDefaultAudioEndpoint(eCapture, eCommunications)
            .or_else(|_| en.GetDefaultAudioEndpoint(eCapture, eConsole))
            .context("nenhum microfone encontrado")?;
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let event: HANDLE = CreateEventW(None, false, false, None)?;
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                200_000, // 20 ms buffer; data still arrives every engine period (~10 ms)
                0,
                &wave_format(),
                None,
            )
            .context("IAudioClient::Initialize (microfone)")?;
        client.SetEventHandle(event)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let mut mono: Vec<f32> = Vec::with_capacity(FRAME * 8);
        while !stopped() {
            let _ = WaitForSingleObject(event, 20);
            loop {
                if capture.GetNextPacketSize()? == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let (mut frames, mut flags) = (0u32, 0u32);
                capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    mono.extend(std::iter::repeat_n(0.0, frames as usize));
                } else {
                    let st = std::slice::from_raw_parts(data as *const f32, frames as usize * 2);
                    mono.extend(st.chunks_exact(2).map(|lr| (lr[0] + lr[1]) * 0.5));
                }
                capture.ReleaseBuffer(frames)?;
            }
            // Never let more than 50 ms pile up (latency over completeness).
            if mono.len() > FRAME * 5 {
                let excess = mono.len() - FRAME;
                mono.drain(..excess - excess % FRAME);
            }
            while mono.len() >= FRAME {
                tx.frame(sh, &mono[..FRAME])?;
                mono.drain(..FRAME);
            }
        }
        let _ = client.Stop();
        let _ = CloseHandle(event);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_10ms_roundtrip_and_loss_concealment() {
        let mut enc = encoder().unwrap();
        let mut peer = Peer::new(7).unwrap();
        let mut pkt = vec![0u8; 1500];
        let mut packets = vec![];
        for f in 0..20 {
            let frame: Vec<f32> = (0..FRAME)
                .map(|k| {
                    0.3 * (((f * FRAME + k) as f32 / 48_000.0) * 440.0 * std::f32::consts::TAU)
                        .sin()
                })
                .collect();
            let n = enc.encode(&frame, FRAME, &mut pkt).unwrap();
            packets.push(pkt[..n].to_vec());
        }
        let mut count = |seq: u32| peer.receive(seq, &packets[seq as usize]).len();
        assert_eq!(count(0), 1);
        assert_eq!(count(1), 1);
        // 2 and 3 lost: one PLC frame, one FEC frame, then 4 itself.
        assert_eq!(count(4), 3);
        // Late 3 is dropped, never played out of order.
        assert_eq!(count(3), 0);
        for s in 5..19 {
            assert_eq!(count(s), 1);
        }
        let last = peer.receive(19, &packets[19]);
        assert!(last.iter().all(|f| f.len() == FRAME));
        assert!(rms(&last[0]) > 0.05, "tone survives the codec");
    }
}
