//! Native viewer: watches a share inside the app, with the SAME link the browser uses.
//! Signaling is identical to web/index.html (we send the offer, the host answers), so the host
//! needs no change: to it, the app is just one more viewer.

use anyhow::{Context, Result, anyhow};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use str0m::change::{SdpAnswer, SdpOffer};
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, RtcConfig};

use crate::decoder::{Decoder, Nv12};
use crate::playback::Playback;
use crate::room::ScreenInfo;

#[derive(Clone, Debug, PartialEq)]
pub enum Link {
    /// `http://ip:port/#t=TOKEN` (served by the host on the LAN).
    Lan { addr: String, token: String },
    /// `https://pages/#s=ROOM&k=KEY` (legacy `#t=` is the same key). Signaling through the
    /// Worker, with public MQTT brokers as fallback.
    Internet { room: String, token: String },
}

pub fn parse_link(s: &str) -> Result<Link> {
    let s = s.trim();
    if s.chars().any(|c| c.is_control() || c.is_whitespace()) {
        anyhow::bail!("Esse link não funciona. Confira se copiou ele inteiro.");
    }
    let (base, frag) = s
        .split_once('#')
        .context("Esse link não parece ser do instScreen. Confira se copiou ele inteiro.")?;
    let kv = |k: &str| {
        frag.split('&')
            .find_map(|p| p.strip_prefix(&format!("{k}=")))
            .map(String::from)
    };
    let token = kv("k")
        .filter(|t| !t.is_empty())
        .or_else(|| kv("t").filter(|t| !t.is_empty()))
        .context("O link está incompleto. Peça para seu amigo copiar e mandar de novo.")?;
    if let Some(room) = kv("s") {
        if room.is_empty() || (!base.starts_with("https://") && !base.starts_with("http://")) {
            anyhow::bail!("Esse link não funciona. Confira se copiou ele inteiro.");
        }
        return Ok(Link::Internet { room, token });
    }
    let addr = base
        .strip_prefix("http://")
        .context("Esse link de rede local não funciona. Confira se copiou ele inteiro.")?
        .trim_end_matches('/')
        .to_string();
    if addr.is_empty() {
        anyhow::bail!("Esse link de rede local não funciona. Confira se copiou ele inteiro.");
    }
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
    /// Which screen of the link this is. Without an id until the host tells (or never, if the host
    /// is from before a link could have several).
    showing: Arc<Mutex<ScreenInfo>>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// The host's latest list. None until it sends one (older hosts never do).
type Screens = Arc<Mutex<Option<Vec<ScreenInfo>>>>;

enum List {
    Screens(Vec<ScreenInfo>),
    /// Removed, or the link changed.
    Refused(String),
    Unknown,
}

/// How often to ask what screens there are. On our network it costs nothing.
const POLL_LAN: Duration = Duration::from_secs(3);
const POLL_INTERNET: Duration = Duration::from_secs(15);

/// Someone watching a link: opens its screens, and hears about the ones that come later.
/// To the host it is one person, however many screens are open.
pub struct LinkWatch {
    link: Link,
    name: String,
    cid: String,
    brokers: Vec<String>,
    signal_url: String,
    repaint: Repaint,
    screens: Screens,
    /// Why the host turned us away, once it did.
    refused: Arc<Mutex<Option<String>>>,
    /// Already handed out by `fresh`: a screen the user closed does not open again by itself.
    known: Vec<String>,
    stop: Arc<AtomicBool>,
}

impl LinkWatch {
    pub fn new(
        link: &str,
        name: &str,
        brokers: Vec<String>,
        signal_url: String,
        repaint: Repaint,
    ) -> Result<Self> {
        let w = Self {
            link: parse_link(link)?,
            name: name.to_string(),
            cid: crate::session::random_id(16),
            brokers,
            signal_url,
            repaint,
            screens: Arc::default(),
            refused: Arc::default(),
            known: Vec::new(),
            stop: Arc::default(),
        };
        w.follow_list()?;
        Ok(w)
    }

    /// Opens a screen. None: whichever comes first, when we do not know what there is yet.
    pub fn open(&self, screen: Option<&ScreenInfo>, volume: f32) -> Result<Watch> {
        self.refused.lock().unwrap().take();
        Watch::spawn(self, screen, volume)
    }

    /// Screens that came up since last time. `open` is what is already being watched.
    pub fn fresh<'a>(&mut self, open: impl IntoIterator<Item = &'a Watch>) -> Vec<ScreenInfo> {
        let Some(list) = self.screens.lock().unwrap().clone() else {
            return Vec::new();
        };
        let open = open.into_iter().map(|w| w.info().id);
        self.known.extend(open.filter(|id| !id.is_empty()));
        let new: Vec<_> = list
            .into_iter()
            .filter(|s| !self.known.contains(&s.id))
            .collect();
        self.known.extend(new.iter().map(|s| s.id.clone()));
        new
    }

    /// Lets `fresh` hand out again the screens the user closed.
    pub fn reopen_closed(&mut self) {
        self.known.clear();
    }

    pub fn on_air(&self, id: &str) -> bool {
        let list = self.screens.lock().unwrap();
        list.as_ref().is_none_or(|l| l.iter().any(|s| s.id == id))
    }

    fn follow_list(&self) -> Result<()> {
        let (link, name, cid) = (self.link.clone(), self.name.clone(), self.cid.clone());
        let (brokers, url) = (self.brokers.clone(), self.signal_url.clone());
        let refused = self.refused.clone();
        let (screens, stop, repaint) = (
            self.screens.clone(),
            self.stop.clone(),
            self.repaint.clone(),
        );
        let every = match &link {
            Link::Lan { .. } => POLL_LAN,
            Link::Internet { .. } => POLL_INTERNET,
        };
        std::thread::Builder::new()
            .name("instscreen-screens".into())
            .spawn(move || {
                let mut wait = every;
                let mut no = 0;
                while sleep_unless(&stop, wait) {
                    wait = every;
                    let before = screens.lock().unwrap().clone();
                    if before.is_none() {
                        continue; // not in yet, or an older host
                    }
                    let who = Who {
                        link: &link,
                        name: &name,
                        cid: &cid,
                        screen: "",
                        brokers: &brokers,
                        signal_url: &url,
                        restarting: false,
                    };
                    match who.ask_list() {
                        Ok(List::Screens(new)) => {
                            no = 0;
                            let mut now = screens.lock().unwrap();
                            // Changed while we asked: what we got may be the older of the two.
                            if *now == before && before.as_ref() != Some(&new) {
                                *now = Some(new);
                                drop(now);
                                repaint();
                            }
                        }
                        // Asked twice, to be sure.
                        Ok(List::Refused(why)) => {
                            no += 1;
                            if no >= 2 {
                                *refused.lock().unwrap() = Some(why);
                                wait = every * 4;
                            } else {
                                wait = Duration::from_millis(1500);
                            }
                        }
                        Ok(List::Unknown) | Err(_) => wait = every * 4,
                    }
                }
            })?;
        Ok(())
    }
}

impl Drop for LinkWatch {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
    }
}

/// Which screens start with sound, given what each one carries (`ScreenInfo::sound`), in order.
/// Several screens often carry the same sound, and hearing it twice is an echo. The whole PC
/// includes any single app.
pub fn with_sound(sounds: &[&str]) -> Vec<bool> {
    let pc = sounds.iter().position(|s| *s == "pc");
    (0..sounds.len())
        .map(|i| match (sounds[i], pc) {
            ("", _) => true, // silent, or an older host that does not say
            (_, Some(first)) => i == first,
            (s, None) => !sounds[..i].contains(&s),
        })
        .collect()
}

pub type Repaint = Arc<dyn Fn() + Send + Sync>;

impl Watch {
    fn spawn(room: &LinkWatch, screen: Option<&ScreenInfo>, volume: f32) -> Result<Self> {
        let mut w = Self {
            phase: Arc::new(Mutex::new(Phase::Connecting("Preparando conexão…".into()))),
            frame: Arc::default(),
            stats: Arc::default(),
            volume: Arc::new(AtomicU32::new(volume.to_bits())),
            showing: Arc::new(Mutex::new(screen.cloned().unwrap_or_default())),
            paused: Arc::default(),
            stop: Arc::default(),
            thread: None,
        };
        let ctx = Ctx {
            phase: w.phase.clone(),
            frame: w.frame.clone(),
            stats: w.stats.clone(),
            volume: w.volume.clone(),
            paused: w.paused.clone(),
            stop: w.stop.clone(),
            showing: w.showing.clone(),
            screens: room.screens.clone(),
            refused: room.refused.clone(),
            repaint: room.repaint.clone(),
        };
        let (link, name, cid) = (room.link.clone(), room.name.clone(), room.cid.clone());
        let (brokers, signal_url) = (room.brokers.clone(), room.signal_url.clone());
        let thread = std::thread::Builder::new()
            .name("instscreen-watch".into())
            .spawn(move || watch_loop(&ctx, &link, &name, &cid, &brokers, &signal_url))?;
        w.thread = Some(thread);
        Ok(w)
    }

    pub fn phase(&self) -> Phase {
        self.phase.lock().unwrap().clone()
    }

    pub fn info(&self) -> ScreenInfo {
        self.showing.lock().unwrap().clone()
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.clamp(0.0, 1.0).to_bits(), Relaxed);
    }

    /// Nobody can see the picture: stop decoding it. Sound, stats and the connection go on.
    pub fn set_paused(&self, on: bool) {
        self.paused.store(on, Relaxed);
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
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    showing: Arc<Mutex<ScreenInfo>>,
    screens: Screens,
    refused: Arc<Mutex<Option<String>>>,
    repaint: Repaint,
}

impl Ctx {
    /// The host told us that this is over. A direct connection says nothing when it ends, so
    /// without this it takes many seconds to notice.
    fn over(&self) -> Option<End> {
        if let Some(why) = self.refused.lock().unwrap().clone() {
            return Some(End::Refused(why));
        }
        let id = self.showing.lock().unwrap().id.clone();
        let list = self.screens.lock().unwrap();
        let gone = !id.is_empty() && list.as_ref().is_some_and(|l| l.iter().all(|s| s.id != id));
        gone.then_some(End::Gone)
    }

    /// What the host says about its screens, in any of its answers.
    fn note_screens(&self, res: &serde_json::Value) {
        let Some(list) = read_screens(res) else {
            return;
        };
        if let Some(id) = res["screen"].as_str() {
            // Before the list: whoever reads it must know this one is already open.
            if let Some(mine) = list.iter().find(|s| s.id == id) {
                *self.showing.lock().unwrap() = mine.clone();
            }
        }
        *self.screens.lock().unwrap() = Some(list);
        (self.repaint)();
    }

    fn set(&self, p: Phase) {
        *self.phase.lock().unwrap() = p;
        (self.repaint)();
    }
}

/// User-facing end states (same wording as the web viewer).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum End {
    Refused(String),
    /// A private stream: waiting for the streamer to let us in (we ask again).
    Wait(String),
    Signal(String),
    Ice {
        local_v6: bool,
        remote_v6: bool,
    },
    /// The relay did not work out this time: try a direct connection.
    Relay(String),
    /// The relay said goodbye: the stream is most likely restarting (someone was removed).
    Goodbye,
    Dropped,
    Stopped,
    /// This screen is not shared anymore; others of the same link may be.
    Gone,
}

/// The screens in a host's answer. None: an older host.
fn read_screens(res: &serde_json::Value) -> Option<Vec<ScreenInfo>> {
    serde_json::from_value(res.get("screens")?.clone()).ok()
}

/// True if the SDP contains at least one IPv6 `a=candidate:` (checks field 4, the IP address,
/// not the whole line — `"a=candidate:"` itself contains `:`).
pub(crate) fn sdp_has_ipv6(sdp: &str) -> bool {
    sdp.lines().any(|l| {
        l.starts_with("a=candidate:")
            && l.split_whitespace()
                .nth(4)
                .is_some_and(|ip| ip.contains(':'))
    })
}

/// Sleeps `d` unless the viewer is closed meanwhile (then false).
fn pause(ctx: &Ctx, d: Duration) -> bool {
    sleep_unless(&ctx.stop, d)
}

fn sleep_unless(stop: &AtomicBool, d: Duration) -> bool {
    let until = Instant::now() + d;
    while Instant::now() < until {
        if stop.load(Relaxed) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RetryStep {
    Stop,
    Wait(String),
    End(End),
    Retry(u64),
}

pub(crate) fn step_watch_retry(
    res: std::result::Result<(), (End, bool)>,
    ever_live: &mut bool,
    retries: &mut u64,
) -> RetryStep {
    let end = match res {
        Ok(()) | Err((End::Stopped, _)) => return RetryStep::Stop,
        Err((End::Wait(msg), _)) => return RetryStep::Wait(msg),
        Err((e @ (End::Refused(_) | End::Gone), _)) => return RetryStep::End(e),
        Err((e, was_live)) => {
            if was_live {
                *ever_live = true;
                *retries = 0;
            }
            e
        }
    };
    if !*ever_live || *retries >= 3 {
        return RetryStep::End(end);
    }
    *retries += 1;
    RetryStep::Retry(*retries)
}

/// How long a stream that restarts (someone was removed) may take to settle.
const RESTART_WINDOW: Duration = Duration::from_secs(10);

/// The relay said goodbye while we were watching: the stream is restarting, and will be back in a
/// moment. After silence we know nothing, so none of this applies.
#[derive(Default)]
pub(crate) struct Restart {
    /// Last goodbye.
    at: Option<Instant>,
    /// Failed tries since then.
    tries: u64,
}

impl Restart {
    fn recent(&self, now: Instant) -> bool {
        self.at.is_some_and(|t| now - t < RESTART_WINDOW)
    }

    /// Pause before asking for the relay again; None: the usual rules. These tries come on top of
    /// the usual ones, which start over as after any drop.
    pub(crate) fn step(
        &mut self,
        res: &std::result::Result<(), (End, bool)>,
        ever_live: &mut bool,
        retries: &mut u64,
        now: Instant,
    ) -> Option<Duration> {
        let recent = self.recent(now);
        match res {
            Err((End::Goodbye, true)) => {
                (*ever_live, *retries) = (true, 0);
                (self.at, self.tries) = (Some(now), 0);
                // Everyone gets the goodbye at once: not all back in the same instant. Several
                // people removed in a row: give it time, each return is a new relay session.
                Some(Duration::from_millis(match recent {
                    true => 2000,
                    false => rand::random_range(100..400),
                }))
            }
            // Again while we were coming back. The relay is still the way: everyone going direct
            // would be one upload each for the host.
            Err((End::Goodbye | End::Relay(_), false)) if recent && *ever_live => {
                self.tries += 1;
                Some(Duration::from_secs(2 * self.tries))
            }
            _ => None,
        }
    }
}

fn watch_loop(ctx: &Ctx, link: &Link, name: &str, cid: &str, brokers: &[String], signal_url: &str) {
    // Network blip: reconnect by ourselves a few times before showing the end screen (CP6).
    let mut retries = 0u64;
    let mut ever_live = false;
    let mut restart = Restart::default();
    loop {
        // Once we know which screen this is, a reconnect must not land on another one.
        let screen = ctx.showing.lock().unwrap().id.clone();
        let who = Who {
            link,
            name,
            cid,
            screen: &screen,
            brokers,
            signal_url,
            restarting: restart.recent(Instant::now()),
        };
        let res = session(ctx, &who, false);
        if let Some(d) = restart.step(&res, &mut ever_live, &mut retries, Instant::now()) {
            ctx.set(Phase::Connecting("Conexão caiu. Reconectando…".into()));
            if !pause(ctx, d) {
                return;
            }
            continue;
        }
        let attempt = match res {
            // Relay offered but no video came through: ask for a direct connection once.
            Err((e @ (End::Relay(_) | End::Goodbye), false)) => {
                eprintln!("[watch] relé: {e:?}");
                session(ctx, &who, true)
            }
            Err((ice @ End::Ice { .. }, false)) if matches!(link, Link::Internet { .. }) => {
                ctx.set(Phase::Connecting("Tentando outro caminho…".into()));
                let mut body = who.request(serde_json::json!({ "type": "offer", "sdp": "x" }));
                body["fallback"] = true.into();
                match signal(link, body, brokers, signal_url) {
                    Ok(res) if res["relay"].as_bool() == Some(true) => {
                        match sfu_play(ctx, &who, &res) {
                            // Neither way works: the network explanation is the useful one.
                            Err((End::Relay(_) | End::Goodbye, false)) => Err((ice, false)),
                            other => other,
                        }
                    }
                    _ => Err((ice, false)),
                }
            }
            other => other,
        };
        match step_watch_retry(attempt, &mut ever_live, &mut retries) {
            RetryStep::Stop => return,
            RetryStep::Wait(msg) => {
                ctx.set(Phase::Connecting(msg));
                if !pause(ctx, Duration::from_secs(3)) {
                    return;
                }
            }
            RetryStep::End(end) => return ctx.set(end_phase(end, link)),
            RetryStep::Retry(n) => {
                ctx.set(Phase::Connecting(format!(
                    "Conexão caiu. Reconectando ({n}/3)…"
                )));
                if !pause(ctx, Duration::from_secs(2 * n)) {
                    return;
                }
            }
        }
    }
}

pub(crate) fn end_phase(e: End, link: &Link) -> Phase {
    let (title, text) = match e {
        End::Refused(t) | End::Wait(t) => ("Não deu para entrar".into(), t),
        End::Signal(detail) | End::Relay(detail) => {
            eprintln!("[watch] sem resposta: {detail}");
            (
                "Não encontramos a transmissão".into(),
                match link {
                    Link::Internet { .. } => {
                        "Ela pode ter acabado, ou o link é antigo. Peça um link novo para seu amigo."
                    }
                    Link::Lan { .. } => {
                        "O PC do seu amigo não respondeu. Vocês precisam estar na mesma rede (o mesmo Wi-Fi, por exemplo)."
                    }
                }
                .into(),
            )
        }
        End::Ice {
            local_v6,
            remote_v6,
        } => (
            "Não foi possível conectar".into(),
            match (local_v6, remote_v6) {
                (true, true) => "Alguma coisa bloqueou a conexão, provavelmente o firewall ou o antivírus. Libere o instScreen nos dois PCs e tente de novo.",
                (false, true) => "Sua internet bloqueou a conexão. Tente outra rede, como o 4G do celular, ou ative o IPv6 no seu roteador.",
                (true, false) => "A internet de quem transmite bloqueou a conexão. Peça para essa pessoa tentar outra rede ou ativar o IPv6 no roteador.",
                (false, false) => "Não achamos um caminho entre vocês. Tente outra rede, como o 4G do celular. Se não der, ativem o IPv6 no roteador dos dois lados.",
            }
            .into(),
        ),
        End::Gone => (
            "Essa tela não está mais no ar".into(),
            "Quem transmite parou de mostrar esta tela.".into(),
        ),
        End::Goodbye | End::Dropped | End::Stopped => (
            "A transmissão terminou".into(),
            "Quem transmite parou, removeu você ou ficou sem conexão.".into(),
        ),
    };
    Phase::Ended { title, text }
}

/// Sends the offer body, returns the host's `res` JSON ({answer} or {error}).
pub(crate) fn signal(
    link: &Link,
    body: serde_json::Value,
    brokers: &[String],
    signal_url: &str,
) -> Result<serde_json::Value> {
    match link {
        Link::Lan { addr, .. } => http_post(addr, "/offer", &body.to_string()),
        Link::Internet { room, token } => {
            let v = crate::relay::viewer_offer(
                signal_url,
                brokers,
                room,
                token,
                body,
                Duration::from_secs(20),
            )?;
            Ok(v.get("res").cloned().unwrap_or(v))
        }
    }
}

fn http_post(addr: &str, path: &str, body: &str) -> Result<serde_json::Value> {
    let addrs: Vec<SocketAddr> = addr.to_socket_addrs()?.collect();
    let mut tcp = None;
    let mut last_err = None;
    for sa in addrs {
        match TcpStream::connect_timeout(&sa, Duration::from_secs(5)) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut s = tcp.ok_or_else(|| {
        last_err
            .map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow!("endereço inválido"))
    })?;
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    write!(
        s,
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut resp = String::new();
    s.take(256 * 1024).read_to_string(&mut resp)?;
    let json = resp
        .split_once("\r\n\r\n")
        .map(|x| x.1)
        .context("resposta HTTP inválida")?;
    Ok(serde_json::from_str(json)?)
}

/// Everything needed to ask the host to let us in.
struct Who<'a> {
    link: &'a Link,
    name: &'a str,
    /// Same id for the whole watch: a reconnect is not a second viewer.
    cid: &'a str,
    /// "" = whichever comes first.
    screen: &'a str,
    brokers: &'a [String],
    signal_url: &'a str,
    /// The stream is restarting (see `Restart`).
    restarting: bool,
}

impl Who<'_> {
    fn token(&self) -> &str {
        match self.link {
            Link::Lan { token, .. } | Link::Internet { token, .. } => token,
        }
    }

    /// Offer body. `mk`: we understand a media key that is not the one in the link.
    fn request(&self, sdp: serde_json::Value) -> serde_json::Value {
        let mut body = serde_json::json!({
            "sdp": sdp, "name": self.name, "cid": self.cid, "t": self.token(),
            "sframe": true, "mk": 1,
        });
        if !self.screen.is_empty() {
            body["screen"] = self.screen.into();
        }
        body
    }

    /// The screens there are now.
    fn ask_list(&self) -> Result<List> {
        let body = serde_json::json!({
            "screens": 1, "name": self.name, "cid": self.cid, "t": self.token(),
        });
        let res = match self.link {
            // Asked over and over: only our own server, not the public ones too.
            Link::Internet { room, token } if !self.signal_url.trim().is_empty() => {
                let (vid, ts) = crate::relay::new_viewer_id();
                let limit = Duration::from_secs(8);
                let url = self.signal_url;
                let v = crate::relay::viewer_request_worker(
                    url, room, token, &vid, ts, body, limit, None,
                )?;
                v.get("res").cloned().unwrap_or(v)
            }
            _ => signal(self.link, body, self.brokers, self.signal_url)?,
        };
        Ok(match (read_screens(&res), res["error"].as_str()) {
            (Some(list), _) => List::Screens(list),
            (None, Some(why)) => List::Refused(why.into()),
            _ => List::Unknown,
        })
    }
}

/// One connection attempt. Err carries (why, was it live).
fn session(ctx: &Ctx, who: &Who, force_p2p: bool) -> std::result::Result<(), (End, bool)> {
    let link = who.link;
    let sig = |e: anyhow::Error| (End::Signal(format!("{e:#}")), false);
    let _timer = crate::prio::HighResTimer::acquire();
    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, false)
        // A lost audio packet held everything back for 15 packets (~300 ms): Opus PLC covers the gap.
        .set_reordering_size_audio(2)
        .set_reordering_timeout_audio(Some(Duration::from_millis(40)))
        // Tighter video reordering (default 30 packets can stall low-latency streams on a single drop).
        .set_reordering_size_video(8)
        .set_stats_interval(Some(Duration::from_secs(1)))
        .build(Instant::now());
    let stun = !matches!(link, Link::Lan { addr, .. } if crate::rtc::is_lan_addr(addr));
    let sockets = crate::rtc::gather_candidates(&mut rtc, stun).map_err(sig)?;
    let local_v6 = sockets
        .iter()
        .any(|s| s.local_addr().is_ok_and(|a| a.is_ipv6()));
    let mut api = rtc.sdp_api();
    let vmid = api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let amid = api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
    let (offer, pending) = api.apply().ok_or_else(|| sig(anyhow!("oferta vazia")))?;
    ctx.set(Phase::Connecting("Falando com quem transmite…".into()));
    let mut body = who.request(serde_json::to_value(&offer).map_err(|e| sig(e.into()))?);
    if force_p2p {
        body["force_p2p"] = true.into();
    }
    let res = signal(link, body, who.brokers, who.signal_url).map_err(sig)?;
    ctx.note_screens(&res);
    if res["gone"].as_bool() == Some(true) {
        return Err((End::Gone, false));
    }
    if let Some(w) = res["wait"].as_str() {
        return Err((End::Wait(w.chars().take(80).collect()), false));
    }
    if let Some(e) = res["error"].as_str() {
        return Err((End::Refused(e.to_string()), false));
    }
    if res["relay"].as_bool() == Some(true) {
        return sfu_play(ctx, who, &res);
    }
    let remote_v6 = res["answer"]["sdp"].as_str().is_some_and(sdp_has_ipv6);
    let answer: SdpAnswer =
        serde_json::from_value(res["answer"].clone()).map_err(|e| sig(e.into()))?;
    rtc.sdp_api()
        .accept_answer(pending, answer)
        .map_err(|e| sig(anyhow!("SDP: {e}")))?;
    if ctx.stop.load(Relaxed) {
        return Err((End::Stopped, false));
    }
    ctx.set(Phase::Connecting("Quase lá…".into()));
    run(
        ctx,
        rtc,
        sockets,
        Some(vmid),
        Some(amid),
        local_v6,
        remote_v6,
        None,
    )
}

/// How to read a stream that comes through the relay.
struct RelayMedia {
    cryptor: crate::media::e2ee::FrameCryptor,
    /// The host always sends video, even for a still screen, so silence means a dead connection.
    heartbeat: bool,
    /// Longest wait for the connection itself.
    connect_limit: Duration,
}

/// No video for this long on a relay whose host promised a heartbeat (5 frames/s when still).
const RELAY_SILENCE: Duration = Duration::from_secs(6);
/// The first picture may take longer (keyframe request, slow link).
const RELAY_FIRST_VIDEO: Duration = Duration::from_secs(15);
/// While the stream restarts, a session can end before we connect to it, and then nobody can tell
/// us. Better to ask for another one soon.
const RELAY_RESTART_CONNECT: Duration = Duration::from_secs(5);

/// Did the relay stop delivering? `since`: last good video, or when we connected if none yet.
fn relay_stalled(got_video: bool, heartbeat: bool, since: Duration) -> bool {
    if got_video {
        heartbeat && since > RELAY_SILENCE
    } else {
        since > RELAY_FIRST_VIDEO
    }
}

/// Watches the play session the host minted for us. Any failure before the first picture is
/// `End::Relay`, so the caller can try another way.
fn sfu_play(
    ctx: &Ctx,
    who: &Who,
    minted: &serde_json::Value,
) -> std::result::Result<(), (End, bool)> {
    let sig = |e: anyhow::Error| (End::Relay(format!("{e:#}")), false);
    let Link::Internet { room, token } = who.link else {
        return Err((End::Relay("relé só na internet".into()), false));
    };
    ctx.set(Phase::Connecting("Conectando pelo servidor…".into()));
    let offer: SdpOffer =
        serde_json::from_value(minted["sessionDescription"].clone()).map_err(|e| sig(e.into()))?;
    let session_id = minted["sessionId"]
        .as_str()
        .ok_or_else(|| sig(anyhow!("relé sem sessionId")))?
        .to_string();
    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, false)
        .set_reordering_size_audio(2)
        .set_reordering_timeout_audio(Some(Duration::from_millis(40)))
        .set_reordering_size_video(8)
        .set_stats_interval(Some(Duration::from_secs(1)))
        .build(Instant::now());
    // The relay has a public address and learns ours from our first packet.
    let sockets = crate::rtc::gather_candidates(&mut rtc, false).map_err(sig)?;
    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|e| sig(anyhow!("SDP: {e}")))?;
    let answer_json = serde_json::to_value(&answer).map_err(|e| sig(e.into()))?;
    // Through the host, which checks that we are still welcome. Directly only if it is an older
    // host that does not take answers.
    let mut body = who.request(serde_json::Value::Null);
    body["sfu_answer"] = true.into();
    body["sessionId"] = session_id.as_str().into();
    body["sessionDescription"] = answer_json.clone();
    let sent = signal(who.link, body, who.brokers, who.signal_url);
    match sent {
        Ok(r) if r["ok"].as_bool() == Some(true) => {}
        // Explicit host rejection (e.g., kicked or superseded session): never bypass via Worker.
        Ok(r) if r["error"].is_string() => {
            let msg = r["error"].as_str().unwrap_or("recusado").into();
            return Err((End::Relay(msg), false));
        }
        _ => {
            let auth = crate::relay::sfu_auth_token(room, token);
            crate::sfu::mint_answer(who.signal_url, room, &auth, &session_id, &answer_json)
                .map_err(sig)?;
        }
    }
    if ctx.stop.load(Relaxed) {
        return Err((End::Stopped, false));
    }
    let relay = RelayMedia {
        cryptor: crate::media::e2ee::FrameCryptor::new(minted["mk"].as_str().unwrap_or(token)),
        heartbeat: minted["hb"].as_u64().is_some_and(|v| v >= 1),
        connect_limit: match who.restarting {
            true => RELAY_RESTART_CONNECT,
            false => RELAY_FIRST_VIDEO,
        },
    };
    match run(ctx, rtc, sockets, None, None, false, false, Some(relay)) {
        Err((End::Ice { .. } | End::Dropped | End::Signal(_), false)) => {
            Err((End::Relay("sem vídeo pelo relé".into()), false))
        }
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    ctx: &Ctx,
    mut rtc: str0m::Rtc,
    sockets: Vec<UdpSocket>,
    mut vmid: Option<Mid>,
    mut amid: Option<Mid>,
    local_v6: bool,
    remote_v6: bool,
    relay: Option<RelayMedia>,
) -> std::result::Result<(), (End, bool)> {
    let sframe = relay.is_some();
    let heartbeat = relay.as_ref().is_some_and(|r| r.heartbeat);
    let connect_limit = relay
        .as_ref()
        .map_or(Duration::from_secs(20), |r| r.connect_limit);
    let cryptor = relay.map(|r| r.cryptor);
    let sockets: Vec<Arc<UdpSocket>> = sockets.into_iter().map(Arc::new).collect();
    let sock_map: Vec<(SocketAddr, Arc<UdpSocket>)> = sockets
        .iter()
        .filter_map(|s| s.local_addr().ok().map(|a| (a, s.clone())))
        .collect();
    let (tx, rx) = channel::<(crate::rtc::PacketBuf, SocketAddr, SocketAddr)>();
    crate::rtc::spawn_udp_readers(&sockets, move |d, s, t| tx.send((d, s, t)).is_ok())
        .map_err(|e| (End::Signal(format!("{e:#}")), false))?;

    // Decode off the network thread.
    // Set until a keyframe arrives: we join mid-stream, and nothing can be drawn before one.
    let need_kf = Arc::new(AtomicBool::new(true));
    let (mut vtx, vrx) = DecodeQueue::new();
    let resumed = Arc::new(AtomicBool::new(false));
    let decoder = {
        let (frame, stats, repaint, need_kf, resumed) = (
            ctx.frame.clone(),
            ctx.stats.clone(),
            ctx.repaint.clone(),
            need_kf.clone(),
            resumed.clone(),
        );
        std::thread::Builder::new()
            .name("instscreen-decode".into())
            .spawn(move || decode_loop(vrx, frame, stats, repaint, need_kf, resumed))
            .map_err(|e| (End::Signal(e.to_string()), false))?
    };
    let audio = Playback::start(ctx.volume.clone(), crate::playback::STREAM)
        .map_err(|e| eprintln!("[watch] sem áudio: {e:#}"))
        .ok();
    let mut opus = rusty_opus::OpusDecoder::new(48_000, 2).ok();
    let mut pcm = vec![0f32; 5760 * 2];

    let started = Instant::now();
    // Kick str0m's ICE agent immediately so connectivity checks don't stall waiting for the first
    // rx timeout / stats tick.
    if rtc.handle_input(Input::Timeout(started)).is_err() {
        drop(vtx);
        let _ = decoder.join();
        return Err((
            End::Ice {
                local_v6,
                remote_v6,
            },
            false,
        ));
    }
    let mut connected = false;
    // Direct: live once connected. Relay: only when a picture we can read arrives, because the
    // SFU connects just the same when there is nothing behind it.
    let mut live = false;
    let mut last_video = started;
    let mut disconnected_at: Option<Instant> = None;
    let mut decoder_dead = false;
    let mut goodbye = false;
    let mut have_picture = false;
    // The decoder missed frames while paused: it can only go on from a keyframe.
    let mut skipped = false;
    let mut last_kf = Instant::now() - Duration::from_secs(10);
    let mut bytes = 0u64;
    let mut mark = Instant::now();
    let result = loop {
        if ctx.stop.load(Relaxed) {
            crate::rtc::hang_up(&mut rtc, sframe, &sock_map);
            break Err((End::Stopped, live));
        }
        let paused = ctx.paused.load(Relaxed);
        if skipped && !paused {
            need_kf.store(true, Relaxed);
        }
        let timeout = loop {
            let out = match rtc.poll_output() {
                Ok(o) => o,
                Err(_) => break None,
            };
            match out {
                Output::Timeout(t) => break Some(t),
                Output::Transmit(t) => {
                    if let Some((_, s)) = sock_map.iter().find(|(a, _)| *a == t.source) {
                        let _ = s.send_to(&t.contents, t.destination);
                    }
                }
                Output::Event(e) => match e {
                    Event::Connected => {
                        connected = true;
                        disconnected_at = None;
                        last_video = Instant::now();
                        if !sframe {
                            live = true;
                            ctx.set(Phase::Live);
                        }
                    }
                    Event::MediaAdded(m) => {
                        if m.kind == MediaKind::Video {
                            vmid = Some(m.mid);
                        } else if m.kind == MediaKind::Audio {
                            amid = Some(m.mid);
                        }
                    }
                    Event::MediaData(d) if vmid == Some(d.mid) => {
                        bytes += d.data.len() as u64;
                        let whole = d.contiguous;
                        let payload: Arc<[u8]> = if let Some(c) = cryptor.as_ref() {
                            match crate::media::e2ee::unprotect_video(c, &d.data) {
                                Some(p) => Arc::from(p),
                                None => {
                                    need_kf.store(true, Relaxed);
                                    continue;
                                }
                            }
                        } else {
                            d.data
                        };
                        let key = crate::media::encoder::nals(&payload).any(|(t, _)| t == 5);
                        if key {
                            have_picture = true;
                            // Only clear keyframe request on a complete IDR; a truncated IDR still
                            // needs a clean keyframe so the decoder does not stay corrupted.
                            need_kf.store(!whole, Relaxed);
                            // Relay: "live" is a picture on screen, not just data coming in.
                            if !live {
                                live = true;
                                ctx.set(Phase::Live);
                            }
                        } else if !whole {
                            need_kf.store(true, Relaxed);
                        }
                        if !have_picture {
                            continue;
                        }
                        last_video = Instant::now();
                        if paused || (skipped && !key) {
                            skipped = true;
                            continue;
                        }
                        if !decoder_dead {
                            if skipped {
                                resumed.store(true, Relaxed);
                            }
                            match vtx.send(payload, key, last_video) {
                                Ok(()) => skipped = false,
                                Err(TrySendError::Full(_)) => need_kf.store(true, Relaxed),
                                Err(TrySendError::Disconnected(_)) => {
                                    decoder_dead = true;
                                    need_kf.store(false, Relaxed);
                                }
                            }
                        }
                    }
                    Event::MediaData(d) if amid == Some(d.mid) => {
                        bytes += d.data.len() as u64;
                        let pkt: Arc<[u8]> = if let Some(c) = cryptor.as_ref() {
                            match crate::media::e2ee::unprotect_opus(c, &d.data) {
                                Some(p) => Arc::from(p),
                                None => continue,
                            }
                        } else {
                            d.data
                        };
                        if let (Some(dec), Some(out)) = (opus.as_mut(), audio.as_ref()) {
                            if !d.contiguous
                                && let Ok(n) = dec.decode(&[], 960, &mut pcm)
                            {
                                out.push(&pcm[..n * 2]);
                            }
                            if let Ok(n) = dec.decode(&pkt, 5760, &mut pcm) {
                                out.push(&pcm[..n * 2]);
                            }
                        }
                    }
                    Event::PeerStats(s) => {
                        let mut st = ctx.stats.lock().unwrap();
                        if sframe {
                            st.route = crate::rtc::RELAY_ROUTE.into();
                        }
                        if let Some(pair) = &s.selected_candidate_pair {
                            if let Some(r) = pair.current_round_trip_time {
                                st.rtt_ms = Some(r.as_millis() as u32);
                            }
                            if !sframe {
                                st.route =
                                    crate::rtc::route_label(pair.local.addr, pair.remote.addr);
                            }
                        }
                        if let Some(r) = s.rtt {
                            st.rtt_ms = Some(r.as_millis() as u32);
                        }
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
            let end = if sframe { End::Goodbye } else { End::Dropped };
            break Err((end, live));
        }
        let Some(timeout) = timeout else {
            break Err((
                if connected {
                    End::Dropped
                } else {
                    End::Ice {
                        local_v6,
                        remote_v6,
                    }
                },
                live,
            ));
        };
        if disconnected_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(4)) {
            break Err((
                if connected {
                    End::Dropped
                } else {
                    End::Ice {
                        local_v6,
                        remote_v6,
                    }
                },
                live,
            ));
        }
        if sframe && connected && relay_stalled(live, heartbeat, last_video.elapsed()) {
            crate::rtc::hang_up(&mut rtc, sframe, &sock_map);
            break Err((End::Dropped, live));
        }
        if !connected && started.elapsed() > connect_limit {
            break Err((
                End::Ice {
                    local_v6,
                    remote_v6,
                },
                false,
            ));
        }
        if connected
            && !decoder_dead
            && need_kf.load(Relaxed)
            // Paused: one picture tells that the stream works, more would be for nothing.
            && !(paused && have_picture)
            && last_kf.elapsed() > Duration::from_millis(500)
            && let Some(mid) = vmid
            && let Some(mut w) = rtc.writer(mid)
            && w.request_keyframe(None, KeyframeRequestKind::Pli).is_ok()
        {
            // Asked again until it comes: the request or the keyframe itself can get lost.
            last_kf = Instant::now();
        }
        if mark.elapsed() >= Duration::from_secs(1) {
            let mut st = ctx.stats.lock().unwrap();
            st.kbps = (bytes as f64 * 8.0 / 1000.0 / mark.elapsed().as_secs_f64()) as u32;
            (bytes, mark) = (0, Instant::now());
            drop(st);
            if let Some(end) = ctx.over() {
                crate::rtc::hang_up(&mut rtc, sframe, &sock_map);
                break Err((end, live));
            }
        }
        let now = Instant::now();
        if now >= timeout {
            if rtc.handle_input(Input::Timeout(now)).is_err() {
                break Err((
                    if connected {
                        End::Dropped
                    } else {
                        End::Ice {
                            local_v6,
                            remote_v6,
                        }
                    },
                    live,
                ));
            }
            continue;
        }
        let wait = timeout
            .saturating_duration_since(now)
            // Paused: notice soon that the picture is wanted again.
            .min(Duration::from_millis(if paused { 20 } else { 100 }));
        let ok = match rx.recv_timeout(wait) {
            Ok(first) => {
                let batch_now = Instant::now();
                let mut cur = Some(first);
                let mut batch = 0usize;
                let mut all_ok = true;
                while let Some((data, source, destination)) = cur {
                    if let Ok(contents) = (&*data).try_into() {
                        let input = Input::Receive(
                            batch_now,
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination,
                                contents,
                            },
                        );
                        if rtc.accepts(&input) && rtc.handle_input(input).is_err() {
                            all_ok = false;
                            break;
                        }
                    }
                    batch += 1;
                    if batch >= 32 {
                        break;
                    }
                    cur = rx.try_recv().ok();
                }
                if all_ok {
                    let after = Instant::now();
                    if after >= timeout && rtc.handle_input(Input::Timeout(after)).is_err() {
                        all_ok = false;
                    }
                }
                all_ok
            }
            Err(RecvTimeoutError::Timeout) => {
                rtc.handle_input(Input::Timeout(Instant::now())).is_ok()
            }
            Err(RecvTimeoutError::Disconnected) => false,
        };
        if !ok {
            break Err((
                if connected {
                    End::Dropped
                } else {
                    End::Ice {
                        local_v6,
                        remote_v6,
                    }
                },
                live,
            ));
        }
    };
    drop(vtx);
    let _ = decoder.join();
    result
}

/// Frames on their way to the decoder. Each one builds on the one before, so a burst passes whole
/// and once a frame is dropped the rest is too, until the next keyframe.
struct DecodeQueue {
    tx: SyncSender<(usize, Arc<[u8]>)>,
    waiting: Arc<AtomicUsize>,
    /// Since when more than `NORMAL` frames wait.
    behind: Option<Instant>,
    skipping: bool,
    /// Goes up with the keyframe after a gap. The decoder passes over frames from before.
    run: Arc<AtomicUsize>,
}

impl DecodeQueue {
    /// About half a second at 60 fps. Frames arrive together after a Wi-Fi hiccup, or once a lost
    /// packet that held them back was sent again.
    const MAX: usize = 32;
    const NORMAL: usize = 2;
    /// A decoder still behind after this long is not catching up from a burst: it is too slow.
    /// It shows the queued frames until the next keyframe, one per 500 ms at most: with a shorter
    /// limit they run out and the picture stands still.
    const MAX_BEHIND: Duration = Duration::from_millis(300);

    fn new() -> (Self, impl Iterator<Item = Arc<[u8]>> + Send + 'static) {
        let (tx, rx) = sync_channel(Self::MAX);
        let (waiting, run) = (Arc::<AtomicUsize>::default(), Arc::<AtomicUsize>::default());
        let queue = Self {
            tx,
            waiting: waiting.clone(),
            behind: None,
            skipping: false,
            run: run.clone(),
        };
        let frames = rx.into_iter().filter_map(move |(of, au)| {
            waiting.fetch_sub(1, Relaxed);
            (of >= run.load(Relaxed)).then_some(au)
        });
        (queue, frames)
    }

    /// `Full`: dropped, and nothing gets through before the next keyframe.
    fn send(
        &mut self,
        au: Arc<[u8]>,
        key: bool,
        now: Instant,
    ) -> std::result::Result<(), TrySendError<()>> {
        if self.waiting.load(Relaxed) <= Self::NORMAL {
            self.behind = None;
        } else if now.duration_since(*self.behind.get_or_insert(now)) > Self::MAX_BEHIND {
            self.skipping = true;
        }
        if self.skipping && !key {
            return Err(TrySendError::Full(()));
        }
        let run = self.run.load(Relaxed) + usize::from(self.skipping);
        // Counted first: the decoder may take it before we are back.
        self.waiting.fetch_add(1, Relaxed);
        if let Err(e) = self.tx.try_send((run, au)) {
            self.waiting.fetch_sub(1, Relaxed);
            self.skipping = true;
            return Err(match e {
                TrySendError::Full(_) => TrySendError::Full(()),
                TrySendError::Disconnected(_) => TrySendError::Disconnected(()),
            });
        }
        if self.skipping {
            self.run.store(run, Relaxed);
            (self.skipping, self.behind) = (false, None);
        }
        Ok(())
    }
}

impl Drop for DecodeQueue {
    /// Whoever waits for the decoder to end does not wait for the frames still queued.
    fn drop(&mut self) {
        self.run.store(usize::MAX, Relaxed);
    }
}

pub fn decode_loop(
    rx: impl IntoIterator<Item = Arc<[u8]>>,
    frame: Arc<Mutex<Option<Nv12>>>,
    stats: Arc<Mutex<WatchStats>>,
    repaint: Repaint,
    need_kf: Arc<AtomicBool>,
    // Set with the first frame after a pause: that gap is not a freeze.
    resumed: Arc<AtomicBool>,
) {
    #[cfg(windows)]
    let _com = crate::audio::ComGuard::init();
    let mut dec = match Decoder::new() {
        Ok(d) => d,
        Err(e) => return eprintln!("[watch] decoder: {e:#}"),
    };
    let (mut n, mut mark, mut last_frame) = (0u32, Instant::now(), Instant::now());
    let mut seen_any = false;
    let mut last_size = (0u32, 0u32);
    for au in rx {
        if resumed.swap(false, Relaxed) {
            seen_any = false;
            (n, mark) = (0, Instant::now());
        }
        let r = dec.decode(&au, |f| {
            let now = Instant::now();
            let freeze =
                seen_any && now.saturating_duration_since(last_frame) > Duration::from_millis(250);
            let size_changed = (f.w, f.h) != last_size;
            if size_changed || freeze {
                let mut st = stats.lock().unwrap();
                if size_changed {
                    (st.w, st.h) = (f.w, f.h);
                    last_size = (f.w, f.h);
                }
                if freeze {
                    st.freezes += 1;
                }
            }
            seen_any = true;
            last_frame = now;
            n += 1;
            *frame.lock().unwrap() = Some(f);
            repaint();
        });
        if r.is_err() {
            need_kf.store(true, Relaxed);
        }
        let elapsed = mark.elapsed();
        if elapsed >= Duration::from_secs(1) {
            stats.lock().unwrap().fps = n as f32 / elapsed.as_secs_f32();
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
            parse_link("https://instscreen.com.br/#s=room1&t=tok&n=Ana").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
        // Old GitHub Pages links still open in the app.
        assert_eq!(
            parse_link("https://eduardotai.github.io/instscreen/#s=room1&t=tok").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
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
        assert_eq!(
            parse_link("https://instscreen.com.br/#s=room1&k=tok").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
        assert_eq!(
            parse_link("https://instscreen.com.br/#s=room1&k=novo&t=velho").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "novo".into()
            }
        );
        assert!(parse_link("https://x/#s=r&t=").is_err());
        assert!(parse_link("javascript:alert(1)#s=r&t=k").is_err());
        assert!(parse_link("https://x/#s=&t=k").is_err());
        assert!(parse_link("http://192.168.0.5:8787\r\n/#t=abc").is_err());
    }

    #[test]
    fn relay_watchdog() {
        let s = Duration::from_secs;
        assert!(!relay_stalled(false, true, s(10)), "first picture: patient");
        assert!(relay_stalled(false, false, s(16)));
        assert!(!relay_stalled(true, true, s(5)));
        assert!(relay_stalled(true, true, s(7)));
        assert!(
            !relay_stalled(true, false, s(600)),
            "a browser host may be silent while the screen is still"
        );
    }

    /// Pauses (s) before each new try when nothing comes back, given how the picture was lost.
    fn pauses(lost: End) -> Vec<u64> {
        let (mut ever_live, mut retries, mut restart) = (false, 0, Restart::default());
        let (now, mut res) = (Instant::now(), Err((lost, true)));
        let mut out = vec![];
        loop {
            if let Some(d) = restart.step(&res, &mut ever_live, &mut retries, now) {
                assert!(d.as_millis() >= 100 && d.as_millis() < 400, "{d:?}");
                out.push(0);
            } else {
                match step_watch_retry(res, &mut ever_live, &mut retries) {
                    RetryStep::Retry(n) => out.push(2 * n),
                    _ => return out,
                }
            }
            res = Err((End::Signal("nada".into()), false));
        }
    }

    #[test]
    fn a_goodbye_adds_a_quick_try_and_silence_changes_nothing() {
        assert_eq!(pauses(End::Goodbye), [0, 2, 4, 6]);
        assert_eq!(pauses(End::Dropped), [2, 4, 6]);
    }

    #[test]
    fn a_stream_that_keeps_restarting_is_asked_less_often() {
        let (mut ever_live, mut retries, mut restart) = (false, 2, Restart::default());
        let t = Instant::now();
        let mut step = |end, live, at| {
            let at = t + Duration::from_secs(at);
            let d = restart.step(&Err((end, live)), &mut ever_live, &mut retries, at);
            d.map(|d| d.as_secs())
        };
        let refused = || End::Relay("x".into());
        assert_eq!(step(End::Goodbye, false, 0), None, "first join: go direct");
        assert_eq!(step(End::Goodbye, true, 0), Some(0));
        // Someone else removed right after, then again while we were coming back.
        assert_eq!(step(End::Goodbye, true, 1), Some(2));
        assert_eq!(step(refused(), false, 3), Some(2));
        assert_eq!(step(End::Goodbye, false, 5), Some(4));
        // The relay is not coming back: the usual rules, which try a direct connection.
        assert_eq!(step(refused(), false, 12), None);
        assert_eq!(step(End::Goodbye, true, 30), Some(0), "settled long ago");
        assert_eq!(retries, 0, "watching again starts the count over");
    }

    /// 64x64 H.264 keyframe of raw grey blocks (I_PCM), so the tests need no encoder.
    fn grey_keyframe() -> Arc<[u8]> {
        // SPS, PPS, slice header and the start of the first block.
        let mut au = vec![
            0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1e, 0xda, 0x10, 0x99, 0, 0, 0, 1, 0x68, 0xce, 0x3c,
            0x80, 0, 0, 0, 1, 0x65, 0x88, 0x84, 0xa0, 0xd0,
        ];
        for block in 0..16 {
            if block > 0 {
                au.extend([0x0d, 0]);
            }
            au.extend([128; 384]);
        }
        au.push(0x80);
        au.into()
    }

    #[test]
    fn a_burst_is_decoded_whole() {
        let (mut queue, frames) = DecodeQueue::new();
        // All here before the decoder takes the first one.
        for i in 0..8 {
            assert!(queue.send(grey_keyframe(), i == 0, Instant::now()).is_ok());
        }
        let shown = Arc::new(AtomicU32::new(0));
        let need_kf = Arc::new(AtomicBool::new(false));
        let decoder = std::thread::spawn({
            let (shown, need_kf) = (shown.clone(), need_kf.clone());
            let repaint: Repaint = Arc::new(move || {
                shown.fetch_add(1, Relaxed);
            });
            move || {
                decode_loop(
                    frames,
                    Arc::default(),
                    Arc::default(),
                    repaint,
                    need_kf,
                    Arc::default(),
                )
            }
        });
        let t = Instant::now();
        while shown.load(Relaxed) < 8 {
            assert!(t.elapsed() < Duration::from_secs(10), "{shown:?} of 8");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!need_kf.load(Relaxed));
        drop(queue);
        decoder.join().unwrap();
    }

    #[test]
    fn a_decoder_that_stays_behind_skips_to_the_next_keyframe() {
        let (mut queue, mut frames) = DecodeQueue::new();
        let au = |i: usize| -> Arc<[u8]> { vec![i as u8].into() };
        let start = Instant::now();
        // 60 fps in, 30 fps out, for two seconds.
        let (mut sent, mut most, mut gaps) = (vec![], 0, 0);
        for i in 0..120 {
            let ok = queue
                .send(au(i), i == 0, start + Duration::from_millis(i as u64 * 16))
                .is_ok();
            gaps += u32::from(!ok && sent.last() == Some(&true));
            sent.push(ok);
            let waiting = queue.waiting.load(Relaxed);
            most = most.max(waiting);
            if i % 2 == 1 && waiting > 0 {
                frames.next();
            }
        }
        assert!(most < 16, "{most} waiting");
        assert_eq!(gaps, 1, "one keyframe to ask for, not one per frame");
        let now = start + Duration::from_secs(2);
        assert!(queue.send(au(1), false, now).is_err(), "builds on a gap");
        assert!(queue.send(au(2), true, now).is_ok());
        assert!(queue.send(au(3), false, now).is_ok());
        assert_eq!((frames.next(), frames.next()), (Some(au(2)), Some(au(3))));

        // Never more than the queue holds, not even at once. The keyframe after that goes first.
        let burst = (0..100).filter(|&i| queue.send(au(i), false, now).is_ok());
        assert_eq!(burst.count(), DecodeQueue::MAX);
        assert_eq!(frames.next(), Some(au(0)));
        assert!(queue.send(au(200), true, now).is_ok());
        assert_eq!(frames.next(), Some(au(200)));

        // Stopping does not wait for what is queued.
        assert!(queue.send(au(4), false, now).is_ok());
        drop(queue);
        assert_eq!(frames.count(), 0);
        // A decoder that died is told apart.
        let (mut queue, frames) = DecodeQueue::new();
        drop(frames);
        assert!(matches!(
            queue.send(au(0), true, now),
            Err(TrySendError::Disconnected(_))
        ));
    }

    #[test]
    fn viewer_notices_a_goodbye_at_once() {
        for relay in [true, false] {
            let (rtc, socket, video, audio, far) = crate::rtc::test_connection();
            let ctx = Ctx {
                phase: Arc::new(Mutex::new(Phase::Live)),
                frame: Arc::default(),
                stats: Arc::default(),
                volume: Arc::default(),
                paused: Arc::default(),
                stop: Arc::default(),
                showing: Arc::default(),
                screens: Arc::default(),
                refused: Arc::default(),
                repaint: Arc::new(|| {}),
            };
            let media = relay.then(|| RelayMedia {
                cryptor: crate::media::e2ee::FrameCryptor::new("t"),
                heartbeat: true,
                connect_limit: RELAY_FIRST_VIDEO,
            });
            let (tx, ended) = channel();
            std::thread::spawn(move || {
                let s = vec![Arc::into_inner(socket).unwrap()];
                let (v, a) = (Some(video), Some(audio));
                let _ = tx.send(run(&ctx, rtc, s, v, a, false, false, media));
            });
            let soon = Duration::from_secs(10);
            assert_eq!(far.events.recv_timeout(soon), Ok("connected"));
            std::thread::sleep(Duration::from_millis(300)); // our end finishes connecting
            far.leave.store(true, Relaxed);
            let end = ended.recv_timeout(Duration::from_secs(2)).expect("ended");
            let want = if relay { End::Goodbye } else { End::Dropped };
            assert_eq!(end, Err((want, !relay)));
        }
    }

    /// 64x64 H.264 without an encoder: a keyframe of raw blocks (I_PCM), or a frame that repeats
    /// the previous one.
    fn tiny_h264(key: bool, frame_num: u32) -> Arc<[u8]> {
        #[derive(Default)]
        struct Bits(Vec<bool>);
        impl Bits {
            fn u(&mut self, n: u32, v: u32) {
                self.0.extend((0..n).rev().map(|i| v >> i & 1 == 1));
            }
            fn ue(&mut self, v: u32) {
                let len = (v + 1).ilog2();
                self.u(len, 0);
                self.u(len + 1, v + 1);
            }
            /// Ends the NAL. Our samples are never 0, so only small headers need no escaping.
            fn nal(mut self, header: u8) -> Vec<u8> {
                self.u(1, 1);
                let bytes = self.0.chunks(8).map(|c| {
                    let v = c.iter().fold(0, |v, b| v << 1 | u8::from(*b));
                    v << (8 - c.len())
                });
                [0, 0, 0, 1, header].into_iter().chain(bytes).collect()
            }
        }
        let mut slice = Bits::default();
        slice.ue(0); // first macroblock
        slice.ue(if key { 7 } else { 5 });
        slice.ue(0); // PPS
        slice.u(4, frame_num % 16);
        if !key {
            slice.u(3, 0); // default references, sliding window
            slice.ue(0); // QP delta
            slice.ue(1); // no deblocking
            slice.ue(16); // all 16 macroblocks skipped
            return slice.nal(0x41).into();
        }
        slice.ue(0); // idr_pic_id
        slice.u(2, 0);
        slice.ue(0);
        slice.ue(1);
        for _ in 0..16 {
            slice.ue(25); // I_PCM
            while slice.0.len() % 8 != 0 {
                slice.u(1, 0);
            }
            (0..384).for_each(|_| slice.u(8, 128));
        }
        let mut sps = Bits::default();
        sps.u(24, 0x42_C0_1E); // constrained baseline, level 3.0
        [0, 0, 2, 1].into_iter().for_each(|v| sps.ue(v)); // 4-bit frame_num, no reordering, 1 reference
        sps.u(1, 0);
        [3, 3].into_iter().for_each(|v| sps.ue(v)); // 4x4 macroblocks
        sps.u(4, 0b1100); // progressive, no crop, no VUI
        let mut pps = Bits::default();
        [0, 0].into_iter().for_each(|v| pps.ue(v));
        pps.u(2, 0);
        [0, 0, 0].into_iter().for_each(|v| pps.ue(v));
        pps.u(3, 0);
        [0, 0, 0].into_iter().for_each(|v| pps.ue(v)); // QPs (signed 0)
        pps.u(3, 0b100); // deblocking set per slice
        [sps.nal(0x67), pps.nal(0x68), slice.nal(0x65)]
            .concat()
            .into()
    }

    /// A real host and watcher on this machine: a paused watch decodes nothing, stays live, and is
    /// back with one keyframe.
    #[test]
    fn a_paused_watch_does_not_decode_and_comes_back() {
        let asked = Arc::new(AtomicU32::new(0));
        let hub = crate::rtc::Hub::new(4000, 0, 5, {
            let asked = asked.clone();
            Arc::new(move || {
                asked.fetch_add(1, Relaxed);
            })
        });
        let http = crate::signal::HttpServer::for_hub(18890, hub.clone(), "tok".into()).unwrap();
        let feeding = Arc::new(AtomicBool::new(true));
        let feeder = std::thread::spawn({
            let (hub, asked, feeding) = (hub.clone(), asked.clone(), feeding.clone());
            move || {
                let (mut served, mut n) = (0, 0);
                while feeding.load(Relaxed) {
                    let want = asked.load(Relaxed);
                    let key = want != served;
                    (served, n) = (want, if key { 0 } else { n + 1 });
                    hub.send_video(tiny_h264(key, n), crate::rtc::qpc_now_100ns(), key);
                    std::thread::sleep(Duration::from_millis(16));
                }
            }
        });
        let link = format!("http://127.0.0.1:{}/#t=tok", http.port);
        let room = LinkWatch::new(&link, "Ana", vec![], String::new(), Arc::new(|| {})).unwrap();
        let watch = || room.open(None, 0.0).unwrap();
        let until = |what: &str, ok: &dyn Fn() -> bool| {
            let t = Instant::now();
            while !ok() {
                assert!(t.elapsed() < Duration::from_secs(15), "timeout: {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let sleep = |ms| std::thread::sleep(Duration::from_millis(ms));
        let picture = |w: &Watch| w.frame.lock().unwrap().take().is_some();

        let w = watch();
        until("first picture", &|| picture(&w));
        sleep(700); // no request left over from joining
        w.set_paused(true);
        sleep(200);
        picture(&w);
        let before = asked.load(Relaxed);
        sleep(700);
        assert!(!picture(&w), "decoded while paused");
        assert_eq!(asked.load(Relaxed), before, "asked for a keyframe");
        assert_eq!(w.phase(), Phase::Live);
        w.set_paused(false);
        until("picture after the pause", &|| picture(&w));
        sleep(700);
        assert_eq!(asked.load(Relaxed), before + 1, "one keyframe per return");
        assert!(picture(&w), "goes on");
        let st = w.stats.lock().unwrap().clone();
        assert_eq!((st.w, st.h, st.freezes), (64, 64, 0));

        // Minimized and restored in a hurry: every viewer pays for each keyframe.
        let (before, t) = (asked.load(Relaxed), Instant::now());
        for i in 0..40 {
            w.set_paused(i % 2 == 0);
            sleep(40);
        }
        until("picture after the hurry", &|| picture(&w));
        sleep(600);
        let most = t.elapsed().as_millis() as u32 / 500 + 1;
        assert!(asked.load(Relaxed) - before <= most);
        drop(w);

        // Joined with the window already minimized.
        let w = watch();
        w.set_paused(true);
        until("live", &|| w.phase() == Phase::Live);
        sleep(700);
        assert!(!picture(&w));
        w.set_paused(false);
        until("first picture after a paused join", &|| picture(&w));

        drop(w);
        feeding.store(false, Relaxed);
        feeder.join().unwrap();
        hub.close_all();
    }

    #[test]
    fn the_same_sound_plays_once() {
        assert_eq!(with_sound(&["pc", "pc", ""]), [true, false, true]);
        // An app is already in the sound of the whole PC, whichever came first.
        assert_eq!(with_sound(&["app7", "pc", "app7"]), [false, true, false]);
        assert_eq!(with_sound(&["app7", "app9", "app7"]), [true, true, false]);
        assert_eq!(with_sound(&["", ""]), [true, true], "older hosts");
    }

    /// A real room and a real viewer on this machine: one link brings every screen, a screen added
    /// later shows up, one that stops leaves, and the first one is not special.
    #[test]
    fn one_link_brings_every_screen_as_they_come_and_go() {
        use crate::audio::AudioMode;
        use crate::capture::Source;
        use crate::rtc::{Door, Hub};
        let door = Door::new(1); // one person, however many screens
        let room = crate::room::ShareRoom::open(door.clone(), 18990, None).unwrap();
        let monitor = Source::Monitor {
            index: 0,
            name: "segredo".into(),
            w: 64,
            h: 64,
        };
        let camera = Source::Webcam {
            name: "segredo".into(),
            link: String::new(),
        };
        let feeding = Arc::new(AtomicBool::new(true));
        let screen = |source: &Source| {
            let hub = Hub::behind(door.clone(), 4000, 0, Arc::new(|| {}));
            let id = room.add(source, &AudioMode::Off, &hub);
            let (h, on) = (hub.clone(), feeding.clone());
            std::thread::spawn(move || {
                while on.load(Relaxed) {
                    h.send_video(tiny_h264(true, 0), crate::rtc::qpc_now_100ns(), true);
                    std::thread::sleep(Duration::from_millis(33));
                }
            });
            (hub, id)
        };
        let until = |what: &str, ok: &mut dyn FnMut() -> bool| {
            let t = Instant::now();
            while !ok() {
                assert!(t.elapsed() < Duration::from_secs(20), "timeout: {what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let (first, first_id) = screen(&monitor);
        let (second, _) = screen(&camera);
        let port = room.lan_links().first().cloned();
        let port = port.as_deref().and_then(|l| l.rsplit_once(':'));
        let Some((_, rest)) = port else { return }; // no network here
        let link = format!("http://127.0.0.1:{rest}");

        let mut ana = LinkWatch::new(&link, "Ana", vec![], String::new(), Arc::new(|| {})).unwrap();
        let mut open = vec![ana.open(None, 0.0).unwrap()];
        let mut grow = |open: &mut Vec<Watch>, n: usize| {
            until("screens open and live", &mut || {
                let new = ana.fresh(open.iter());
                open.extend(new.iter().map(|s| ana.open(Some(s), 0.0).unwrap()));
                open.len() == n && open.iter().all(|w| w.phase() == Phase::Live)
            });
        };
        grow(&mut open, 2);
        let labels =
            |open: &[Watch]| -> Vec<String> { open.iter().map(|w| w.info().label).collect() };
        assert_eq!(labels(&open), ["Tela", "Câmera"]);
        let people = first.people();
        assert_eq!(
            (people.len(), people[0].1),
            (1, 2),
            "one person, two screens"
        );

        let (third, _) = screen(&monitor);
        grow(&mut open, 3);
        assert_eq!(labels(&open), ["Tela", "Câmera", "Tela 2"]);

        room.remove(&first_id);
        first.close_all();
        until("the first one is off the list", &mut || {
            !ana.on_air(&first_id)
        });
        assert!(second.len() == 1 && third.len() == 1, "the others go on");
        until("and says why", &mut || {
            open[0].phase() == end_phase(End::Gone, &ana.link)
        });

        // Bia does not fit, on any screen.
        let bia = LinkWatch::new(&link, "Bia", vec![], String::new(), Arc::new(|| {})).unwrap();
        let w = bia.open(None, 0.0).unwrap();
        until("full", &mut || matches!(w.phase(), Phase::Ended { .. }));

        // Removed from one screen: out of all of them.
        third.kick(third.peers()[0].id);
        assert_eq!((second.len(), third.len()), (0, 0));
        until("told why", &mut || {
            open[1..]
                .iter()
                .all(|w| matches!(w.phase(), Phase::Ended { text, .. } if text.contains("removeu")))
        });
        let again = ana.open(None, 0.0).unwrap();
        until("and stays out", &mut || {
            matches!(again.phase(), Phase::Ended { .. })
        });
        feeding.store(false, Relaxed);
        second.close_all();
        third.close_all();
    }

    #[test]
    fn detects_ipv6_candidates_accurately() {
        let ipv4_only = "v=0\r\n\
            a=candidate:1 1 udp 2122260223 192.168.0.28 50000 typ host\r\n\
            a=candidate:2 1 udp 1686052607 177.192.7.129 4500 typ srflx raddr 0.0.0.0 rport 0\r\n";
        assert!(!sdp_has_ipv6(ipv4_only));

        let with_v6 = "v=0\r\n\
            a=candidate:1 1 udp 2122260223 192.168.0.28 50000 typ host\r\n\
            a=candidate:2 1 udp 2130706431 2804:14d:5c40:4bc4::11a8 50001 typ host\r\n";
        assert!(sdp_has_ipv6(with_v6));
        assert!(!sdp_has_ipv6(""));
    }

    #[test]
    fn ice_error_distinguishes_ipv6_sides() {
        let link = Link::Internet {
            room: "r".into(),
            token: "t".into(),
        };
        let msg = |local_v6, remote_v6| match end_phase(
            End::Ice {
                local_v6,
                remote_v6,
            },
            &link,
        ) {
            Phase::Ended { text, .. } => text,
            other => panic!("unexpected phase: {other:?}"),
        };
        assert!(msg(true, true).contains("firewall"));
        assert!(msg(false, true).contains("Sua internet"));
        assert!(msg(true, false).contains("internet de quem transmite"));
        assert!(msg(false, false).contains("dois lados"));
    }
}
