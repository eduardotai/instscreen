//! Native viewer: watches a share inside the app, with the SAME link the browser uses.
//! Signaling is identical to web/index.html (we send the offer, the host answers), so the host
//! needs no change: to it, the app is just one more viewer.

use anyhow::{Context, Result, anyhow};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{RecvTimeoutError, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use str0m::change::SdpAnswer;
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, RtcConfig};

use crate::decoder::{Decoder, Nv12};
use crate::playback::Playback;

#[derive(Clone, Debug, PartialEq)]
pub enum Link {
    /// `http://ip:port/#t=TOKEN` (served by the host on the LAN).
    Lan { addr: String, token: String },
    /// `https://pages/#s=ROOM&t=TOKEN` (signaling through the MQTT brokers).
    Internet { room: String, token: String },
}

pub fn parse_link(s: &str) -> Result<Link> {
    let s = s.trim();
    let (base, frag) = s
        .split_once('#')
        .context("Esse link não parece do instScreen (falta o código da sala).")?;
    let kv = |k: &str| {
        frag.split('&')
            .find_map(|p| p.strip_prefix(&format!("{k}=")))
            .map(String::from)
    };
    let token = kv("t")
        .filter(|t| !t.is_empty())
        .context("Link incompleto: falta o código da sala.")?;
    if let Some(room) = kv("s") {
        return Ok(Link::Internet { room, token });
    }
    let addr = base
        .strip_prefix("http://")
        .context("Link de rede local inválido.")?
        .trim_end_matches('/')
        .to_string();
    Ok(Link::Lan { addr, token })
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Connecting(String),
    Live,
    Ended { title: String, text: String },
}

#[derive(Clone, Debug, Default)]
pub struct WatchStats {
    pub w: u32,
    pub h: u32,
    pub fps: f32,
    pub kbps: u32,
    pub rtt_ms: Option<u32>,
    pub route: String,
    pub freezes: u32,
}

/// A running watch. Drop it to leave.
pub struct Watch {
    pub phase: Arc<Mutex<Phase>>,
    /// Newest decoded picture, taken by the renderer.
    pub frame: Arc<Mutex<Option<Nv12>>>,
    pub stats: Arc<Mutex<WatchStats>>,
    /// 0..1 as f32 bits.
    pub volume: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

pub type Repaint = Arc<dyn Fn() + Send + Sync>;

impl Watch {
    pub fn start(
        link: &str,
        name: &str,
        brokers: Vec<String>,
        volume: f32,
        repaint: Repaint,
    ) -> Result<Self> {
        let link = parse_link(link)?;
        let mut w = Self {
            phase: Arc::new(Mutex::new(Phase::Connecting("Preparando conexão…".into()))),
            frame: Arc::default(),
            stats: Arc::default(),
            volume: Arc::new(AtomicU32::new(volume.to_bits())),
            stop: Arc::default(),
            thread: None,
        };
        let ctx = Ctx {
            phase: w.phase.clone(),
            frame: w.frame.clone(),
            stats: w.stats.clone(),
            volume: w.volume.clone(),
            stop: w.stop.clone(),
            repaint,
        };
        let name = name.to_string();
        let thread = std::thread::Builder::new()
            .name("instscreen-watch".into())
            .spawn(move || watch_loop(&ctx, &link, &name, &brokers))?;
        w.thread = Some(thread);
        Ok(w)
    }

    pub fn phase(&self) -> Phase {
        self.phase.lock().unwrap().clone()
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.clamp(0.0, 1.0).to_bits(), Relaxed);
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // Don't join: signaling can block for up to 20 s and this runs on the UI thread.
        // The thread sees `stop` at its next step and cleans up by itself.
        self.stop.store(true, Relaxed);
        self.thread.take();
    }
}

struct Ctx {
    phase: Arc<Mutex<Phase>>,
    frame: Arc<Mutex<Option<Nv12>>>,
    stats: Arc<Mutex<WatchStats>>,
    volume: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    repaint: Repaint,
}

impl Ctx {
    fn set(&self, p: Phase) {
        *self.phase.lock().unwrap() = p;
        (self.repaint)();
    }
}

/// User-facing end states (same wording as the web viewer).
enum End {
    Refused(String),
    Signal(String),
    Ice,
    Dropped,
    Stopped,
}

fn watch_loop(ctx: &Ctx, link: &Link, name: &str, brokers: &[String]) {
    // Network blip: reconnect by ourselves a few times before showing the end screen (CP6).
    let mut retries = 0;
    loop {
        let was_live = match session(ctx, link, name, brokers) {
            Ok(()) => return,
            Err((End::Stopped, _)) => return,
            Err((End::Dropped, live)) => live,
            Err((e, _)) => return ctx.set(end_phase(e, link)),
        };
        if !was_live || retries >= 3 {
            return ctx.set(end_phase(End::Dropped, link));
        }
        retries += 1;
        ctx.set(Phase::Connecting(format!(
            "Conexão caiu. Reconectando ({retries}/3)…"
        )));
        let until = Instant::now() + Duration::from_secs(2 * retries);
        while Instant::now() < until {
            if ctx.stop.load(Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn end_phase(e: End, link: &Link) -> Phase {
    let (title, text) = match e {
        End::Refused(t) => ("Não deu para entrar".into(), t),
        End::Signal(detail) => (
            "Não foi possível falar com quem transmite".into(),
            match link {
                Link::Internet { .. } => format!(
                    "O serviço de sinalização não respondeu. A transmissão pode ter parado, ou o link é antigo. ({detail})"
                ),
                Link::Lan { .. } => format!("O PC de quem transmite não respondeu nesta rede. ({detail})"),
            },
        ),
        End::Ice => (
            "Não foi possível conectar".into(),
            "A conexão direta entre as duas redes foi bloqueada (CGNAT, firewall ou NAT restritivo). Ativar o IPv6 no roteador, de um dos dois lados, resolve a maioria dos casos."
                .into(),
        ),
        End::Dropped | End::Stopped => (
            "A transmissão terminou".into(),
            "Quem transmite parou, te removeu da sala, ou a conexão caiu.".into(),
        ),
    };
    Phase::Ended { title, text }
}

/// Sends the offer body, returns the host's `res` JSON ({answer} or {error}).
pub(crate) fn signal(
    link: &Link,
    body: serde_json::Value,
    brokers: &[String],
) -> Result<serde_json::Value> {
    match link {
        Link::Lan { addr, .. } => http_post(addr, "/offer", &body.to_string()),
        Link::Internet { room, token } => {
            // Same as the web viewer: ask through every broker at once, first answer wins.
            let (tx, rx) = channel();
            for b in brokers {
                let (tx, b, room, token, body) = (
                    tx.clone(),
                    b.clone(),
                    room.clone(),
                    token.clone(),
                    body.clone(),
                );
                std::thread::spawn(move || {
                    let _ = tx.send(crate::relay::viewer_request(
                        &b,
                        &room,
                        &token,
                        body,
                        Duration::from_secs(20),
                    ));
                });
            }
            drop(tx);
            let mut last = anyhow!("nenhum servidor de sinalização configurado");
            for r in rx {
                match r {
                    Ok(v) => return Ok(v["res"].clone()),
                    Err(e) => last = e,
                }
            }
            Err(last)
        }
    }
}

fn http_post(addr: &str, path: &str, body: &str) -> Result<serde_json::Value> {
    let sa: SocketAddr = addr
        .to_socket_addrs()?
        .next()
        .context("endereço inválido")?;
    let mut s = TcpStream::connect_timeout(&sa, Duration::from_secs(5))?;
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    write!(
        s,
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut resp = String::new();
    s.read_to_string(&mut resp)?;
    let json = resp
        .split_once("\r\n\r\n")
        .map(|x| x.1)
        .context("resposta HTTP inválida")?;
    Ok(serde_json::from_str(json)?)
}

/// One connection attempt. Err carries (why, was it live).
fn session(
    ctx: &Ctx,
    link: &Link,
    name: &str,
    brokers: &[String],
) -> std::result::Result<(), (End, bool)> {
    let sig = |e: anyhow::Error| (End::Signal(format!("{e:#}")), false);
    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, false)
        .set_stats_interval(Some(Duration::from_secs(1)))
        .build(Instant::now());
    let sockets = crate::rtc::gather_candidates(&mut rtc).map_err(sig)?;
    let mut api = rtc.sdp_api();
    let vmid = api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let amid = api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
    let (offer, pending) = api.apply().ok_or_else(|| sig(anyhow!("oferta vazia")))?;
    ctx.set(Phase::Connecting("Falando com quem transmite…".into()));
    let token = match link {
        Link::Lan { token, .. } | Link::Internet { token, .. } => token,
    };
    let body = serde_json::json!({ "sdp": offer, "name": name, "t": token });
    let res = signal(link, body, brokers).map_err(sig)?;
    if let Some(e) = res["error"].as_str() {
        return Err((End::Refused(e.to_string()), false));
    }
    let answer: SdpAnswer =
        serde_json::from_value(res["answer"].clone()).map_err(|e| sig(e.into()))?;
    rtc.sdp_api()
        .accept_answer(pending, answer)
        .map_err(|e| sig(anyhow!("SDP: {e}")))?;
    if ctx.stop.load(Relaxed) {
        return Err((End::Stopped, false));
    }
    ctx.set(Phase::Connecting("Abrindo conexão direta…".into()));
    run(ctx, rtc, sockets, vmid, amid)
}

fn run(
    ctx: &Ctx,
    mut rtc: str0m::Rtc,
    sockets: Vec<UdpSocket>,
    vmid: Mid,
    amid: Mid,
) -> std::result::Result<(), (End, bool)> {
    let sockets: Vec<Arc<UdpSocket>> = sockets.into_iter().map(Arc::new).collect();
    let (tx, rx) = channel::<(Vec<u8>, SocketAddr, SocketAddr)>();
    crate::rtc::spawn_udp_readers(&sockets, move |d, s, t| tx.send((d, s, t)).is_ok())
        .map_err(|e| (End::Signal(format!("{e:#}")), false))?;

    // Decode off the network thread; a full queue drops the frame and asks for a keyframe.
    let need_kf = Arc::new(AtomicBool::new(false));
    let (vtx, vrx) = sync_channel::<Arc<[u8]>>(4);
    let decoder = {
        let (frame, stats, repaint, need_kf) = (
            ctx.frame.clone(),
            ctx.stats.clone(),
            ctx.repaint.clone(),
            need_kf.clone(),
        );
        std::thread::Builder::new()
            .name("instscreen-decode".into())
            .spawn(move || decode_loop(vrx, frame, stats, repaint, need_kf))
            .map_err(|e| (End::Signal(e.to_string()), false))?
    };
    let audio = Playback::start(ctx.volume.clone(), crate::playback::STREAM)
        .map_err(|e| eprintln!("[watch] sem áudio: {e:#}"))
        .ok();
    let mut opus = rusty_opus::OpusDecoder::new(48_000, 2).ok();
    let mut pcm = vec![0f32; 5760 * 2];

    let started = Instant::now();
    let mut connected = false;
    let mut last_kf = Instant::now() - Duration::from_secs(10);
    let mut bytes = 0u64;
    let mut mark = Instant::now();
    let result = loop {
        if ctx.stop.load(Relaxed) {
            rtc.disconnect();
            break Err((End::Stopped, connected));
        }
        let timeout = loop {
            let out = match rtc.poll_output() {
                Ok(o) => o,
                Err(_) => break None,
            };
            match out {
                Output::Timeout(t) => break Some(t),
                Output::Transmit(t) => {
                    if let Some(s) = sockets
                        .iter()
                        .find(|s| s.local_addr().map(|a| a == t.source).unwrap_or(false))
                    {
                        let _ = s.send_to(&t.contents, t.destination);
                    }
                }
                Output::Event(e) => match e {
                    Event::Connected => {
                        connected = true;
                        ctx.set(Phase::Live);
                    }
                    Event::MediaData(d) if d.mid == vmid => {
                        bytes += d.data.len() as u64;
                        if !d.contiguous {
                            need_kf.store(true, Relaxed);
                        }
                        if let Err(TrySendError::Full(_)) = vtx.try_send(d.data.clone()) {
                            need_kf.store(true, Relaxed);
                        }
                    }
                    Event::MediaData(d) if d.mid == amid => {
                        bytes += d.data.len() as u64;
                        if let (Some(dec), Some(out)) = (opus.as_mut(), audio.as_ref()) {
                            if let Ok(n) = dec.decode(&d.data, 5760, &mut pcm) {
                                out.push(&pcm[..n * 2]);
                            }
                        }
                    }
                    Event::PeerStats(s) => {
                        let mut st = ctx.stats.lock().unwrap();
                        if let Some(pair) = &s.selected_candidate_pair {
                            st.rtt_ms = pair
                                .current_round_trip_time
                                .map(|r| r.as_millis() as u32)
                                .or(st.rtt_ms);
                            st.route = crate::rtc::route_label(pair.local.addr, pair.remote.addr);
                        }
                        if let Some(r) = s.rtt {
                            st.rtt_ms = Some(r.as_millis() as u32);
                        }
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        break None;
                    }
                    _ => {}
                },
            }
        };
        let Some(timeout) = timeout else {
            break Err((if connected { End::Dropped } else { End::Ice }, connected));
        };
        if !connected && started.elapsed() > Duration::from_secs(20) {
            break Err((End::Ice, false));
        }
        if connected && need_kf.load(Relaxed) && last_kf.elapsed() > Duration::from_millis(500) {
            if let Some(mut w) = rtc.writer(vmid) {
                if w.request_keyframe(None, KeyframeRequestKind::Pli).is_ok() {
                    need_kf.store(false, Relaxed);
                    last_kf = Instant::now();
                }
            }
        }
        if mark.elapsed() >= Duration::from_secs(1) {
            let mut st = ctx.stats.lock().unwrap();
            st.kbps = (bytes as f64 * 8.0 / 1000.0 / mark.elapsed().as_secs_f64()) as u32;
            (bytes, mark) = (0, Instant::now());
        }
        let wait = timeout
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(100));
        let ok = match rx.recv_timeout(wait) {
            Ok((data, source, destination)) => match data.as_slice().try_into() {
                Ok(contents) => {
                    let input = Input::Receive(
                        Instant::now(),
                        Receive {
                            proto: Protocol::Udp,
                            source,
                            destination,
                            contents,
                        },
                    );
                    !rtc.accepts(&input) || rtc.handle_input(input).is_ok()
                }
                Err(_) => true,
            },
            Err(RecvTimeoutError::Timeout) => {
                rtc.handle_input(Input::Timeout(Instant::now())).is_ok()
            }
            Err(RecvTimeoutError::Disconnected) => false,
        };
        if !ok {
            break Err((End::Dropped, connected));
        }
    };
    drop(vtx);
    let _ = decoder.join();
    result
}

fn decode_loop(
    rx: std::sync::mpsc::Receiver<Arc<[u8]>>,
    frame: Arc<Mutex<Option<Nv12>>>,
    stats: Arc<Mutex<WatchStats>>,
    repaint: Repaint,
    need_kf: Arc<AtomicBool>,
) {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        );
    }
    let mut dec = match Decoder::new() {
        Ok(d) => d,
        Err(e) => return eprintln!("[watch] decoder: {e:#}"),
    };
    let (mut n, mut mark, mut last_frame) = (0u32, Instant::now(), Instant::now());
    for au in rx {
        let r = dec.decode(&au, |f| {
            let mut st = stats.lock().unwrap();
            (st.w, st.h) = (f.w, f.h);
            // A gap well above the frame interval is what a viewer perceives as a freeze.
            if n > 0 && last_frame.elapsed() > Duration::from_millis(250) {
                st.freezes += 1;
            }
            drop(st);
            last_frame = Instant::now();
            n += 1;
            *frame.lock().unwrap() = Some(f);
            repaint();
        });
        if r.is_err() {
            need_kf.store(true, Relaxed);
        }
        if mark.elapsed() >= Duration::from_secs(1) {
            stats.lock().unwrap().fps = n as f32 / mark.elapsed().as_secs_f32();
            (n, mark) = (0, Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn links() {
        assert_eq!(
            parse_link("https://x.github.io/instscreen/#s=room1&t=tok&n=Ana").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
        assert_eq!(
            parse_link(" http://192.168.0.5:8787/#t=abc ").unwrap(),
            Link::Lan {
                addr: "192.168.0.5:8787".into(),
                token: "abc".into()
            }
        );
        assert!(parse_link("https://example.com").is_err());
        assert!(parse_link("https://x/#s=r&t=").is_err());
    }
}
