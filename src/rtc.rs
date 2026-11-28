//! WebRTC fan-out: one str0m `Rtc` per viewer, all fed from the SAME encoded frames (D6).
//! Media goes P2P (DTLS-SRTP); nothing passes through a server (N7).

use anyhow::{Context, Result, anyhow, bail};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

/// Minimum per-viewer bitrate; below this a new viewer is refused (CP4, M4.7).
pub const MIN_KBPS: u32 = 1500;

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
        data: Vec<u8>,
        source: SocketAddr,
        dest: SocketAddr,
    },
    Video(Arc<[u8]>, i64),
    Audio(Arc<[u8]>, u64),
    Close,
}

struct Peer {
    tx: Sender<Msg>,
    info: Arc<Mutex<PeerInfo>>,
}

/// Callbacks from peers back into the session (keyframe requests).
pub type KeyframeFn = Arc<dyn Fn() + Send + Sync>;

pub struct Hub {
    peers: Mutex<Vec<Peer>>,
    /// Names kicked this session: refused on (auto-)reconnect.
    banned: Mutex<Vec<String>>,
    next_id: AtomicU64,
    pub max_peers: Mutex<usize>,
    /// Upload budget in kbps (0 = unknown, rely on BWE only).
    pub upload_kbps: Mutex<u32>,
    pub preset_kbps: Mutex<u32>,
    on_keyframe: KeyframeFn,
    qpc: QpcClock,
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
            banned: Mutex::new(Vec::new()),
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
        self.peers.lock().unwrap().len()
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
            peers.len(),
        )
    }

    /// Refusal reason if one more viewer does not fit (M4.7), else None.
    pub fn admission(&self) -> Option<String> {
        admission(
            self.len(),
            *self.max_peers.lock().unwrap(),
            *self.upload_kbps.lock().unwrap(),
        )
    }

    pub fn kick(&self, id: u64) {
        let mut peers = self.peers.lock().unwrap();
        peers.retain(|p| {
            let info = p.info.lock().unwrap();
            let keep = info.id != id;
            if !keep {
                self.banned.lock().unwrap().push(info.name.clone());
                let _ = p.tx.send(Msg::Close);
            }
            keep
        });
    }

    pub fn close_all(&self) {
        for p in self.peers.lock().unwrap().drain(..) {
            let _ = p.tx.send(Msg::Close);
        }
    }

    /// Same encoded access unit to every peer: one encode, N copies (D6).
    pub fn send_video(&self, data: &[u8], capture_time_100ns: i64) {
        let data: Arc<[u8]> = Arc::from(data);
        self.peers.lock().unwrap().retain(|p| {
            p.tx.send(Msg::Video(data.clone(), capture_time_100ns))
                .is_ok()
        });
    }

    /// Opus packet; `rtp_time` in 48 kHz units.
    pub fn send_audio(&self, data: &[u8], rtp_time: u64) {
        let data: Arc<[u8]> = Arc::from(data);
        self.peers
            .lock()
            .unwrap()
            .retain(|p| p.tx.send(Msg::Audio(data.clone(), rtp_time)).is_ok());
    }

    /// Takes a browser SDP offer (JSON `{type, sdp}`), returns the answer JSON. Spawns the peer.
    pub fn accept_offer(self: &Arc<Self>, offer_json: &str, name: &str) -> Result<String> {
        if self.banned.lock().unwrap().contains(&clean_name(name)) {
            bail!("Você foi removido desta transmissão.");
        }
        if let Some(reason) = self.admission() {
            bail!(reason);
        }
        let offer: SdpOffer = serde_json::from_str(offer_json).context("oferta SDP inválida")?;
        let preset = *self.preset_kbps.lock().unwrap();
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .enable_bwe(Some(Bitrate::kbps(preset as u64)))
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
            name: clean_name(name),
            ..Default::default()
        }));
        let (tx, rx) = channel::<Msg>();
        let sockets: Vec<Arc<UdpSocket>> = sockets.into_iter().map(Arc::new).collect();
        {
            let tx = tx.clone();
            spawn_udp_readers(&sockets, move |data, source, dest| {
                tx.send(Msg::Packet { data, source, dest }).is_ok()
            })?;
        }
        let hub = Arc::downgrade(self);
        let info2 = info.clone();
        let kf = self.on_keyframe.clone();
        let qpc = self.qpc;
        std::thread::Builder::new()
            .name("instscreen-peer".into())
            .spawn(move || {
                crate::prio::below_normal("Network");
                let started = Instant::now();
                if let Err(e) = run_peer(rtc, sockets, rx, info2.clone(), kf, qpc) {
                    eprintln!("[peer {id}] encerrado: {e:#}");
                }
                let i = info2.lock().unwrap().clone();
                log_connection(i.connected, &i.route, started.elapsed());
                if let Some(h) = hub.upgrade() {
                    h.peers
                        .lock()
                        .unwrap()
                        .retain(|p| p.info.lock().unwrap().id != id);
                }
            })?;
        self.peers.lock().unwrap().push(Peer { tx, info });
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
pub fn spawn_udp_readers(
    sockets: &[Arc<UdpSocket>],
    on_packet: impl Fn(Vec<u8>, SocketAddr, SocketAddr) -> bool + Clone + Send + 'static,
) -> Result<()> {
    for s in sockets {
        let s = s.clone();
        let on_packet = on_packet.clone();
        std::thread::Builder::new()
            .name("instscreen-udp".into())
            .spawn(move || {
                let dest = match s.local_addr() {
                    Ok(a) => a,
                    Err(_) => return,
                };
                let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
                let mut buf = vec![0u8; 2048];
                loop {
                    match s.recv_from(&mut buf) {
                        Ok((n, source)) => {
                            if !on_packet(buf[..n].to_vec(), source, dest) {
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

/// min(preset, worst connected peer's BWE, 70% of upload / N), never below MIN_KBPS/2.
pub fn target_kbps(preset: u32, bwes: &[Option<u32>], upload: u32, n: usize) -> u32 {
    let mut t = preset;
    for b in bwes.iter().flatten() {
        t = t.min((*b).max(MIN_KBPS / 2));
    }
    if upload > 0 && n > 0 {
        t = t.min(upload * 7 / 10 / n as u32);
    }
    t.max(MIN_KBPS / 2)
}

pub fn admission(n: usize, max: usize, upload: u32) -> Option<String> {
    if n >= max {
        return Some(format!("A sala está cheia ({max} viewers)."));
    }
    if upload > 0 && upload * 7 / 10 / (n as u32 + 1) < MIN_KBPS {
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

/// One UDP socket per usable local address (so str0m knows the exact local candidate).
fn bind_sockets() -> Result<Vec<UdpSocket>> {
    let mut out = Vec::new();
    for iface in if_addrs::get_if_addrs().unwrap_or_default() {
        let ip = iface.ip();
        if ip.is_loopback() {
            continue;
        }
        match ip {
            IpAddr::V4(v) if v.is_link_local() => continue,
            IpAddr::V6(v) if (v.segments()[0] & 0xe000) != 0x2000 => continue, // only global IPv6
            _ => {}
        }
        if let Ok(s) = UdpSocket::bind(SocketAddr::new(ip, 0)) {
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
    let (mut c, mut f) = (0i64, 0i64);
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
        let _ = QueryPerformanceFrequency(&mut f);
    }
    (c as i128 * 10_000_000 / f.max(1) as i128) as i64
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

fn run_peer(
    mut rtc: Rtc,
    sockets: Vec<Arc<UdpSocket>>,
    rx: Receiver<Msg>,
    info: Arc<Mutex<PeerInfo>>,
    on_keyframe: KeyframeFn,
    qpc: QpcClock,
) -> Result<()> {
    let mut video: Option<(Mid, Pt)> = None;
    let mut audio: Option<(Mid, Pt)> = None;
    let mut connected = false;
    let mut last_kf = Instant::now() - Duration::from_secs(10);
    let mut sent_bytes = 0u64;
    let mut sent_mark = (Instant::now(), 0u64);
    let started = Instant::now();
    loop {
        let timeout = loop {
            match rtc.poll_output()? {
                Output::Timeout(t) => break t,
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
                        if let Some(rtt) = s.rtt {
                            i.rtt_ms = Some(rtt.as_millis() as u32);
                        }
                        if let Some(pair) = &s.selected_candidate_pair {
                            if let Some(rtt) = pair.current_round_trip_time {
                                i.rtt_ms.get_or_insert(rtt.as_millis() as u32);
                            }
                            i.route = route_label(pair.local.addr, pair.remote.addr);
                        }
                        i.loss_pct = s.egress_loss_fraction.map(|f| f * 100.0);
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        bail!("conexão perdida");
                    }
                    _ => {}
                },
            }
        };
        if !connected && started.elapsed() > Duration::from_secs(30) {
            bail!("não conectou em 30 s");
        }
        let now = Instant::now();
        let wait = timeout.saturating_duration_since(now);
        let msg = match rx.recv_timeout(wait) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        let now = Instant::now();
        match msg {
            None => rtc.handle_input(Input::Timeout(now))?,
            Some(Msg::Packet { data, source, dest }) => {
                if let Ok(contents) = data.as_slice().try_into() {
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
            Some(Msg::Video(data, t)) => {
                if let (true, Some((mid, pt))) = (connected, video) {
                    if let Some(w) = rtc.writer(mid) {
                        sent_bytes += data.len() as u64;
                        let rtp = MediaTime::from_90khz((t.max(0) as u64) * 9 / 1000);
                        w.write(pt, qpc.instant(t), rtp, data)?;
                    }
                }
            }
            Some(Msg::Audio(data, rtp_time)) => {
                if let (true, Some((mid, pt))) = (connected, audio) {
                    if let Some(w) = rtc.writer(mid) {
                        sent_bytes += data.len() as u64;
                        w.write(
                            pt,
                            now,
                            MediaTime::new(rtp_time, str0m::media::Frequency::FORTY_EIGHT_KHZ),
                            data,
                        )?;
                    }
                }
            }
            Some(Msg::Close) => {
                rtc.disconnect();
                return Ok(());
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
}
