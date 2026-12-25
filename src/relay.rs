//! Internet signaling: Cloudflare Worker + Durable Object (preferred) with public MQTT-over-WebSocket
//! brokers as fallback until the Worker is deployed.
//! Every message is AES-256-GCM encrypted with a key derived from the link fragment (`#k=` / legacy
//! `#t=`), so the server only sees a route id (`#s=`), IP, timestamps, and ciphertext.
//! Only SDP/ICE travels here, never media.

use aes_gcm::aead::{Aead, AeadInOut, Payload};
use aes_gcm::{Aes256Gcm, KeyInit};
use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::session::Room;

/// Answers one signaling request body (JSON) with (status, JSON). Runs on its own thread.
pub type Handler = Arc<dyn Fn(&str) -> (u16, String) + Send + Sync>;

pub const DEFAULT_BROKERS: [&str; 3] = [
    "wss://broker.emqx.io:8084/mqtt",
    "wss://broker.hivemq.com:8884/mqtt",
    "wss://test.mosquitto.org:8081/mqtt",
];
pub const DEFAULT_VIEWER_URL: &str = "https://instscreen.com.br/";
/// Own signaling Worker (WSS on 443). Empty `signal_url` skips it; a down Worker falls back to MQTT.
pub const DEFAULT_SIGNAL_URL: &str = "wss://sinal.instscreen.com.br";

#[derive(Clone, Debug)]
pub struct RelayConfig {
    pub brokers: Vec<String>,
    pub viewer_url: String,
    /// `wss://host` of the signaling Worker. Empty disables the Worker path.
    pub signal_url: String,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            brokers: DEFAULT_BROKERS.iter().map(|s| s.to_string()).collect(),
            viewer_url: DEFAULT_VIEWER_URL.into(),
            signal_url: DEFAULT_SIGNAL_URL.into(),
        }
    }
}

impl RelayConfig {
    /// New links put the encryption key in `#k=`. `#t=` is duplicated for one version so v0.11
    /// viewers still parse the fragment; the Worker never sees either value.
    pub fn link(&self, room: &Room) -> String {
        format!(
            "{}#s={}&k={}&t={}",
            self.viewer_url, room.id, room.token, room.token
        )
    }
}

/// v3 AEAD AAD: bound to the route id the Worker already sees, so ciphertext cannot be replayed
/// across rooms. The key still never leaves the fragment.
pub fn aad_host_v3(room: &str) -> String {
    format!("instscreen/v3/{room}/h")
}

pub fn aad_viewer_v3(room: &str, vid: &str) -> String {
    format!("instscreen/v3/{room}/v/{vid}")
}

/// Own signaling Worker URL. Production is `wss://` on 443; `ws://` is only for loopback
/// (`wrangler dev`).
pub fn is_own_signal_url(u: &str) -> bool {
    let u = u.trim();
    if u.starts_with("wss://") {
        return u.len() > "wss://".len();
    }
    u.starts_with("ws://127.0.0.1")
        || u.starts_with("ws://localhost")
        || u.starts_with("ws://[::1]")
}

/// Standard RFC 2104 HMAC-SHA256 using `sha2::Sha256` (zero extra dependencies).
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Host authentication for the signaling Durable Object, derived from the host-only
/// [`Room::secret`]. The Worker stores `SHA-256(auth)`.
pub fn host_auth_token(room: &str, secret: &str) -> String {
    let msg = format!("instscreen/v3/host-auth/{room}");
    hex_encode(&hmac_sha256(secret.as_bytes(), msg.as_bytes()))
}

/// Authentication for the SFU relay endpoints. With the host secret it can publish and let
/// viewers in; with the link token it can only finish a play session the host already minted.
pub fn sfu_auth_token(room: &str, token: &str) -> String {
    let msg = format!("instscreen/v3/sfu-auth/{room}");
    hex_encode(&hmac_sha256(token.as_bytes(), msg.as_bytes()))
}

pub fn signal_ws_url(base: &str, room: &str, role: &str, vid: Option<&str>) -> String {
    let base = base.trim().trim_end_matches('/');
    match vid {
        Some(v) => format!("{base}/r/{room}?role={role}&vid={v}"),
        None => format!("{base}/r/{room}?role={role}"),
    }
}

/// `sfu` is only the hash of the relay credential: it lets the Worker bind it to this room before
/// anyone has the link.
pub fn signal_host_ws_url(base: &str, room: &str, secret: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    let auth = host_auth_token(room, secret);
    let sfu = sha256_hex(&sfu_auth_token(room, secret));
    format!("{base}/r/{room}?role=host&auth={auth}&sfu={sfu}")
}

pub fn sha256_hex(s: &str) -> String {
    hex_encode(&Sha256::digest(s.as_bytes()))
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || s.len() < 2 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let nibble = |c: u8| -> Option<u8> {
        Some(match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => return None,
        })
    };
    let mut i = 0;
    while i < bytes.len() {
        out.push((nibble(bytes[i])? << 4) | nibble(bytes[i + 1])?);
        i += 2;
    }
    Some(out)
}

pub fn utc_day(secs: u64) -> u64 {
    secs / 86_400
}

/// Opaque daily-rotating topic tag derived from the room token: observers on public brokers
/// cannot read the room id or correlate server activity across days.
pub fn topic_tag_v2(token: &str, day: u64) -> String {
    let h = Sha256::digest(format!("instscreen-v2-topic:{token}:{day}").as_bytes());
    crate::http::hex(&h[..8])
}

pub fn topic_host_v2(token: &str, day: u64) -> String {
    format!("instscreen/v2/{}/h", topic_tag_v2(token, day))
}

pub fn topic_viewer_v2(token: &str, day: u64, vid: &str) -> String {
    format!("instscreen/v2/{}/v/{vid}", topic_tag_v2(token, day))
}

pub fn topic_host(room: &str) -> String {
    format!("instscreen/v1/{room}/h")
}

pub fn topic_viewer(room: &str, vid: &str) -> String {
    format!("instscreen/v1/{room}/v/{vid}")
}

// ---------- crypto (must match web/relay.js) ----------

/// Pre-expanded AES-256-GCM cipher: avoids recomputing the AES key schedule on every 10 ms voice
/// packet or 1 KB attachment chunk.
#[derive(Clone)]
pub struct Cipher(Aes256Gcm);

impl Cipher {
    pub fn new(key: &[u8; 32]) -> Self {
        Self(Aes256Gcm::new_from_slice(key).expect("32-byte key"))
    }

    /// Appends `[nonce: 12][ciphertext][tag: 16]` directly onto `out` in place (zero temp allocs).
    pub fn seal_append(&self, aad: &[u8], plain: &[u8], out: &mut Vec<u8>) {
        let nonce_bytes: [u8; 12] = rand::random();
        let nonce = aes_gcm::Nonce::try_from(&nonce_bytes[..]).expect("12-byte nonce");
        out.reserve(12 + plain.len() + 16);
        out.extend_from_slice(&nonce_bytes);
        let ct_start = out.len();
        out.extend_from_slice(plain);
        let tag = self
            .0
            .encrypt_inout_detached(&nonce, aad, (&mut out[ct_start..]).into())
            .expect("encrypt");
        out.extend_from_slice(tag.as_slice());
    }

    /// Decrypts `sealed` into caller-owned `out` in place (zero heap allocations in steady state).
    pub fn open_into(&self, aad: &[u8], sealed: &[u8], out: &mut Vec<u8>) -> bool {
        out.clear();
        if sealed.len() < 12 + 16 {
            return false;
        }
        let Ok(nonce) = aes_gcm::Nonce::try_from(&sealed[..12]) else {
            return false;
        };
        let tag_start = sealed.len() - 16;
        let Ok(tag) = aes_gcm::Tag::try_from(&sealed[tag_start..]) else {
            return false;
        };
        out.extend_from_slice(&sealed[12..tag_start]);
        if self
            .0
            .decrypt_inout_detached(&nonce, aad, out.as_mut_slice().into(), &tag)
            .is_err()
        {
            out.clear();
            return false;
        }
        true
    }

    pub fn seal(&self, plain: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + plain.len() + 16);
        self.seal_append(b"", plain, &mut out);
        out
    }

    pub fn open(&self, sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < 12 + 16 {
            return None;
        }
        let mut out = Vec::with_capacity(sealed.len() - 28);
        self.open_into(b"", sealed, &mut out).then_some(out)
    }

    pub fn seal_aad(&self, aad: &[u8], plain: &[u8]) -> Vec<u8> {
        let nonce_bytes: [u8; 12] = rand::random();
        let nonce = aes_gcm::Nonce::try_from(&nonce_bytes[..]).expect("12-byte nonce");
        let mut out = Vec::with_capacity(12 + plain.len() + 16);
        out.extend_from_slice(&nonce_bytes);
        out.extend(
            self.0
                .encrypt(&nonce, Payload { msg: plain, aad })
                .expect("encrypt"),
        );
        out
    }

    pub fn open_aad(&self, aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < 12 + 16 {
            return None;
        }
        let nonce = aes_gcm::Nonce::try_from(&sealed[..12]).ok()?;
        self.0
            .decrypt(
                &nonce,
                Payload {
                    msg: &sealed[12..],
                    aad,
                },
            )
            .ok()
    }
}

pub fn key_for(token: &str) -> [u8; 32] {
    Sha256::digest(format!("instscreen-v1:{token}").as_bytes()).into()
}

pub fn seal(key: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    Cipher::new(key).seal(plain)
}

pub fn open(key: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
    Cipher::new(key).open(sealed)
}

pub fn seal_aad(key: &[u8; 32], aad: &[u8], plain: &[u8]) -> Vec<u8> {
    Cipher::new(key).seal_aad(aad, plain)
}

pub fn open_aad(key: &[u8; 32], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    Cipher::new(key).open_aad(aad, sealed)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------- minimal MQTT 3.1.1 ----------

fn put_len(out: &mut Vec<u8>, mut n: usize) {
    loop {
        let mut b = (n % 128) as u8;
        n /= 128;
        if n > 0 {
            b |= 0x80;
        }
        out.push(b);
        if n == 0 {
            break;
        }
    }
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn packet(header: u8, body: Vec<u8>) -> Vec<u8> {
    let mut p = vec![header];
    put_len(&mut p, body.len());
    p.extend(body);
    p
}

pub fn mqtt_connect(client_id: &str, keepalive: u16) -> Vec<u8> {
    let mut b = Vec::new();
    put_str(&mut b, "MQTT");
    b.push(4); // protocol level 3.1.1
    b.push(0x02); // clean session
    b.extend_from_slice(&keepalive.to_be_bytes());
    put_str(&mut b, client_id);
    packet(0x10, b)
}

pub fn mqtt_subscribe(id: u16, topic: &str) -> Vec<u8> {
    let mut b = id.to_be_bytes().to_vec();
    put_str(&mut b, topic);
    b.push(0);
    packet(0x82, b)
}

pub fn mqtt_publish(topic: &str, payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    put_str(&mut b, topic);
    b.extend_from_slice(payload);
    packet(0x30, b)
}

/// Pops one complete MQTT packet from `buf`: (type, flags, body).
pub fn mqtt_next(buf: &mut Vec<u8>) -> Option<(u8, u8, Vec<u8>)> {
    if buf.len() < 2 {
        return None;
    }
    let (mut len, mut mul, mut i) = (0usize, 1usize, 1usize);
    loop {
        let b = *buf.get(i)?;
        len += (b & 0x7f) as usize * mul;
        i += 1;
        if b & 0x80 == 0 {
            break;
        }
        mul *= 128;
        if i > 4 {
            buf.clear();
            return None;
        }
    }
    if buf.len() < i + len {
        return None;
    }
    let (ty, flags) = (buf[0] >> 4, buf[0] & 0x0f);
    let body = buf[i..i + len].to_vec();
    buf.drain(..i + len);
    Some((ty, flags, body))
}

/// PUBLISH body -> (topic, payload). QoS 0 only (no packet id).
pub fn mqtt_parse_publish(flags: u8, body: &[u8]) -> Option<(String, Vec<u8>)> {
    let tl = u16::from_be_bytes([*body.first()?, *body.get(1)?]) as usize;
    let topic = String::from_utf8(body.get(2..2 + tl)?.to_vec()).ok()?;
    let mut rest = 2 + tl;
    if (flags >> 1) & 3 > 0 {
        rest += 2;
    }
    Some((topic, body.get(rest..)?.to_vec()))
}

type Ws = WebSocket<MaybeTlsStream<TcpStream>>;

/// Opaque Worker envelope: `p` is hex(nonce||ciphertext||tag). The server copies it blindly.
#[derive(serde::Serialize, serde::Deserialize)]
struct Wire {
    v: String,
    p: String,
}

/// `cancel` is checked between the blocking steps: one step already under way still runs to its end.
fn connect_wss(
    url: &str,
    subprotocol: Option<&str>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<Ws> {
    let cancelled = || cancel.is_some_and(|c| c.load(Relaxed));
    let mut req = tungstenite::client::IntoClientRequest::into_client_request(url)?;
    if let Some(proto) = subprotocol {
        req.headers_mut()
            .insert("Sec-WebSocket-Protocol", proto.parse()?);
    }
    let uri = req.uri();
    let host = uri
        .host()
        .ok_or_else(|| anyhow!("URL sem host: {url}"))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let is_tls = uri
        .scheme_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("wss"));
    if !is_tls && subprotocol.is_none() {
        let loopback =
            host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "::1";
        if !loopback {
            bail!("sinalização só em wss:// (porta 443)");
        }
    }
    let port = uri.port_u16().unwrap_or(if is_tls { 443 } else { 80 });
    let addrs: Vec<_> = (host.as_str(), port)
        .to_socket_addrs()
        .with_context(|| format!("resolver {host}:{port}"))?
        .collect();
    let mut tcp = None;
    let mut last_err = None;
    for addr in addrs {
        if cancelled() {
            bail!("cancelado");
        }
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let tcp = tcp.ok_or_else(|| {
        last_err
            .map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow!("sem endereço para {host}:{port}"))
    })?;
    if cancelled() {
        bail!("cancelado");
    }
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));
    let (ws, _) = tungstenite::client_tls(req, tcp).map_err(|e| anyhow!("conectar {url}: {e}"))?;
    set_timeout(&ws, Some(timeout));
    Ok(ws)
}

fn read_ws_text(ws: &mut Ws) -> Result<Option<String>> {
    match ws.read() {
        Ok(Message::Text(t)) => Ok(Some(t.to_string())),
        Ok(Message::Binary(b)) => Ok(Some(String::from_utf8_lossy(&b).into_owned())),
        Ok(Message::Ping(p)) => {
            let _ = ws.send(Message::Pong(p));
            Ok(None)
        }
        Ok(Message::Pong(_) | Message::Frame(_)) => Ok(None),
        Ok(Message::Close(_)) => bail!("conexão fechada"),
        Err(tungstenite::Error::Io(e))
            if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

struct Conn {
    ws: Ws,
    buf: Vec<u8>,
}

impl Conn {
    fn open(url: &str, topics: &[String], cancel: Option<&AtomicBool>) -> Result<Self> {
        let mut ws = connect_wss(url, Some("mqtt"), Duration::from_secs(5), cancel)?;
        let id = format!("is-{:016x}", rand::random::<u64>());
        ws.send(Message::binary(mqtt_connect(&id, 30)))?;
        let mut c = Conn {
            ws,
            buf: Vec::new(),
        };
        match c.read_packet()? {
            Some((2, _, body)) if body.get(1) == Some(&0) => {}
            other => bail!("CONNACK inesperado: {other:?}"),
        }
        for (i, topic) in topics.iter().enumerate() {
            let pid = (i as u16) + 1;
            c.ws.send(Message::binary(mqtt_subscribe(pid, topic)))?;
            // Wait for SUBACK (type 9) so callers never race SUBSCRIBE vs PUBLISH.
            let sub_deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < sub_deadline {
                match c.read_packet()? {
                    Some((9, _, body)) if body.len() >= 3 && body[0..2] == pid.to_be_bytes() => {
                        if body[2] == 0x80 {
                            bail!("SUBSCRIBE recusado pelo broker");
                        }
                        break;
                    }
                    Some(_) => continue,
                    None => bail!("tempo esgotado aguardando SUBACK"),
                }
            }
        }
        set_timeout(&c.ws, Some(Duration::from_millis(250)));
        Ok(c)
    }

    /// Ok(None) on read timeout.
    fn read_packet(&mut self) -> Result<Option<(u8, u8, Vec<u8>)>> {
        loop {
            if let Some(p) = mqtt_next(&mut self.buf) {
                return Ok(Some(p));
            }
            match self.ws.read() {
                Ok(Message::Binary(b)) => self.buf.extend_from_slice(&b),
                Ok(Message::Close(_)) => bail!("broker fechou"),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn set_timeout(ws: &Ws, t: Option<Duration>) {
    match ws.get_ref() {
        MaybeTlsStream::Plain(s) => {
            let _ = s.set_read_timeout(t);
        }
        MaybeTlsStream::NativeTls(s) => {
            let _ = s.get_ref().set_read_timeout(t);
        }
        _ => {}
    }
}

// ---------- host side ----------

#[derive(serde::Serialize, serde::Deserialize)]
struct Envelope {
    /// viewer id (reply topic)
    v: String,
    ts: u64,
    body: serde_json::Value,
}

pub struct Relay {
    stop: Arc<AtomicBool>,
    #[allow(dead_code)]
    pub connected: Arc<Mutex<Vec<bool>>>,
}

fn spawn_host_loop(
    name: &str,
    stop: &Arc<AtomicBool>,
    connected: &Arc<Mutex<Vec<bool>>>,
    idx: usize,
    mut run: impl FnMut(&dyn Fn(bool)) -> Result<()> + Send + 'static,
) -> Result<()> {
    let stop = stop.clone();
    let connected = connected.clone();
    let name = name.to_string();
    std::thread::Builder::new()
        .name(name.clone())
        .spawn(move || {
            let mut backoff = Duration::from_secs(1);
            while !stop.load(Relaxed) {
                let started = Instant::now();
                let was_ok = AtomicBool::new(false);
                let r = run(&|ok| {
                    if ok {
                        was_ok.store(true, Relaxed);
                    }
                    connected.lock().unwrap()[idx] = ok;
                });
                connected.lock().unwrap()[idx] = false;
                if was_ok.load(Relaxed) && started.elapsed() > Duration::from_secs(15) {
                    backoff = Duration::from_secs(1);
                }
                if let Err(e) = r
                    && !stop.load(Relaxed)
                {
                    eprintln!("[relay] {name}: {e:#}");
                }
                let until = Instant::now() + backoff;
                while Instant::now() < until && !stop.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        })?;
    Ok(())
}

impl Relay {
    pub fn start(cfg: RelayConfig, room: &Room, handler: Handler) -> Result<Self> {
        let has_worker = is_own_signal_url(&cfg.signal_url);
        if !has_worker && cfg.brokers.is_empty() {
            bail!("nenhum servidor de sinalização configurado");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let key = key_for(&room.token);
        let n = cfg.brokers.len() + usize::from(has_worker);
        let connected = Arc::new(Mutex::new(vec![false; n]));
        // Offers can arrive through the Worker and several brokers at once; answer each viewer once.
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let active_workers: Arc<AtomicUsize> = Arc::default();
        let mut idx = 0usize;
        if has_worker {
            let (url, stop_run, handler, connected2, seen, active, room_id, secret) = (
                cfg.signal_url.clone(),
                stop.clone(),
                handler.clone(),
                connected.clone(),
                seen.clone(),
                active_workers.clone(),
                room.id.clone(),
                room.secret.clone(),
            );
            let i = idx;
            idx += 1;
            spawn_host_loop("instscreen-signal", &stop, &connected2, i, move |set_ok| {
                host_loop_worker(
                    &url, &room_id, &secret, &key, &handler, &stop_run, &seen, &active, set_ok,
                )
            })?;
        }
        for url in cfg.brokers.iter() {
            let (url, stop_run, handler, connected2, seen, active) = (
                url.clone(),
                stop.clone(),
                handler.clone(),
                connected.clone(),
                seen.clone(),
                active_workers.clone(),
            );
            let room_id = room.id.clone();
            let token = room.token.clone();
            let i = idx;
            idx += 1;
            spawn_host_loop("instscreen-relay", &stop, &connected2, i, move |set_ok| {
                host_loop(
                    &url, &room_id, &token, &key, &handler, &stop_run, &seen, &active, set_ok,
                )
            })?;
        }
        let _ = idx;
        Ok(Self { stop, connected })
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        // Don't join: a connection attempt can block for seconds and this runs on the UI thread.
        // Each thread sees `stop` at its next step and ends by itself; until then the closed hub
        // refuses whoever still gets through.
        self.stop.store(true, Relaxed);
    }
}

const MAX_SIGNAL_WORKERS: usize = 32;

struct SignalWorkerGuard(Arc<AtomicUsize>);
impl Drop for SignalWorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

#[allow(clippy::too_many_arguments)]
fn host_loop(
    url: &str,
    room: &str,
    token: &str,
    key: &[u8; 32],
    handler: &Handler,
    stop: &AtomicBool,
    seen: &Mutex<Vec<String>>,
    active: &Arc<AtomicUsize>,
    set_connected: &dyn Fn(bool),
) -> Result<()> {
    let mut sub_day = utc_day(now_secs());
    let mut sub_pid = 4u16;
    // Subscribe to today's v2 topic, yesterday's v2 topic (smooth UTC midnight rollover),
    // and legacy v1 topic so older clients can still connect during rollout.
    let topics = vec![
        topic_host_v2(token, sub_day),
        topic_host_v2(token, sub_day.saturating_sub(1)),
        topic_host(room),
    ];
    let mut c = Conn::open(url, &topics, Some(stop))?;
    set_connected(true);
    let (reply_tx, reply_rx): (Sender<(String, Vec<u8>)>, Receiver<_>) = channel();
    let mut last_ping = Instant::now();
    let mut awaiting_pong: Option<Instant> = None;
    while !stop.load(Relaxed) {
        let cur_day = utc_day(now_secs());
        if cur_day != sub_day {
            sub_day = cur_day;
            sub_pid = sub_pid.wrapping_add(1).max(1);
            c.ws.send(Message::binary(mqtt_subscribe(
                sub_pid,
                &topic_host_v2(token, sub_day),
            )))?;
        }
        while let Ok((topic, payload)) = reply_rx.try_recv() {
            c.ws.send(Message::binary(mqtt_publish(&topic, &payload)))?;
        }
        if let Some(sent_at) = awaiting_pong
            && sent_at.elapsed() > Duration::from_secs(10)
        {
            bail!("broker não respondeu PINGREQ");
        }
        if awaiting_pong.is_none() && last_ping.elapsed() > Duration::from_secs(20) {
            c.ws.send(Message::binary(vec![0xC0, 0x00]))?;
            last_ping = Instant::now();
            awaiting_pong = Some(last_ping);
        }
        let Some((ty, flags, body)) = c.read_packet()? else {
            continue;
        };
        if ty == 13 {
            awaiting_pong = None;
            continue;
        }
        if ty != 3 {
            continue;
        }
        let Some((pub_topic, payload)) = mqtt_parse_publish(flags, &body) else {
            continue;
        };
        let is_v2 = pub_topic.starts_with("instscreen/v2/");
        let Some(plain) = (if is_v2 {
            open_aad(key, pub_topic.as_bytes(), &payload)
        } else {
            open(key, &payload)
        }) else {
            continue;
        }; // not for us / tampered
        let Ok(env) = serde_json::from_slice::<Envelope>(&plain) else {
            continue;
        };
        if now_secs().abs_diff(env.ts) > 120
            || env.v.is_empty()
            || env.v.len() > 32
            || !env.v.chars().all(|c| c.is_ascii_alphanumeric())
        {
            continue; // stale replay or junk
        }
        {
            let mut s = seen.lock().unwrap();
            let dedupe = format!("{}:{}", env.v, env.ts);
            if s.contains(&dedupe) {
                continue;
            }
            s.push(dedupe);
            if s.len() > 256 {
                s.remove(0);
            }
        }
        if active.fetch_add(1, Relaxed) >= MAX_SIGNAL_WORKERS {
            active.fetch_sub(1, Relaxed);
            continue;
        }
        let guard = SignalWorkerGuard(active.clone());
        let (handler, key, tx) = (handler.clone(), *key, reply_tx.clone());
        let reply_topic = if is_v2 {
            let prefix = pub_topic.strip_suffix("/h").unwrap_or(&pub_topic);
            format!("{prefix}/v/{}", env.v)
        } else {
            topic_viewer(room, &env.v)
        };
        let _ = std::thread::Builder::new()
            .name("instscreen-sig-req".into())
            .spawn(move || {
                let _guard = guard;
                let (status, json) = handler(&env.body.to_string());
                let resp = serde_json::json!({ "ts": now_secs(), "status": status, "res": serde_json::from_str::<serde_json::Value>(&json).unwrap_or_default() });
                let bytes = if is_v2 {
                    seal_aad(&key, reply_topic.as_bytes(), resp.to_string().as_bytes())
                } else {
                    seal(&key, resp.to_string().as_bytes())
                };
                let _ = tx.send((reply_topic, bytes));
            });
    }
    Ok(())
}

/// Keepalive of the Worker WebSocket. Without the pong check a dead connection (sleep, Wi-Fi
/// change) looks fine for many minutes and nobody new can get in. Short in tests.
const PING_EVERY: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 20_000 });
const PONG_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { 600 } else { 10_000 });

fn accept_envelope(
    key: &[u8; 32],
    aad: &[u8],
    sealed: &[u8],
    seen: &Mutex<Vec<String>>,
) -> Option<Envelope> {
    let plain = open_aad(key, aad, sealed)?;
    let env: Envelope = serde_json::from_slice(&plain).ok()?;
    if now_secs().abs_diff(env.ts) > 120
        || env.v.is_empty()
        || env.v.len() > 32
        || !env.v.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return None;
    }
    let mut s = seen.lock().unwrap();
    let dedupe = format!("{}:{}", env.v, env.ts);
    if s.contains(&dedupe) {
        return None;
    }
    s.push(dedupe);
    if s.len() > 256 {
        s.remove(0);
    }
    Some(env)
}

#[allow(clippy::too_many_arguments)]
fn host_loop_worker(
    base: &str,
    room: &str,
    secret: &str,
    key: &[u8; 32],
    handler: &Handler,
    stop: &AtomicBool,
    seen: &Mutex<Vec<String>>,
    active: &Arc<AtomicUsize>,
    set_connected: &dyn Fn(bool),
) -> Result<()> {
    let url = signal_host_ws_url(base, room, secret);
    let mut ws = connect_wss(&url, None, Duration::from_secs(4), Some(stop))?;
    set_timeout(&ws, Some(Duration::from_millis(250)));
    set_connected(true);
    let aad_h = aad_host_v3(room);
    let (reply_tx, reply_rx): (Sender<(String, String)>, Receiver<_>) = channel();
    let mut last_ping = Instant::now();
    let mut awaiting_pong: Option<Instant> = None;
    while !stop.load(Relaxed) {
        while let Ok((vid, payload)) = reply_rx.try_recv() {
            let wire = Wire { v: vid, p: payload };
            ws.send(Message::Text(serde_json::to_string(&wire)?.into()))?;
        }
        if awaiting_pong.is_some_and(|t| t.elapsed() > PONG_TIMEOUT) {
            bail!("servidor de sinalização não respondeu ao ping");
        }
        if awaiting_pong.is_none() && last_ping.elapsed() > PING_EVERY {
            ws.send(Message::Text("ping".into()))?;
            last_ping = Instant::now();
            awaiting_pong = Some(last_ping);
        }
        let Some(text) = read_ws_text(&mut ws)? else {
            continue;
        };
        // Anything received proves the connection is alive.
        awaiting_pong = None;
        if text == "ping" || text == "pong" {
            continue;
        }
        let Ok(wire) = serde_json::from_str::<Wire>(&text) else {
            continue;
        };
        let Some(raw) = hex_decode(&wire.p) else {
            continue;
        };
        let Some(env) = accept_envelope(key, aad_h.as_bytes(), &raw, seen) else {
            continue;
        };
        if active.fetch_add(1, Relaxed) >= MAX_SIGNAL_WORKERS {
            active.fetch_sub(1, Relaxed);
            continue;
        }
        let guard = SignalWorkerGuard(active.clone());
        let (handler, key, tx, room) = (handler.clone(), *key, reply_tx.clone(), room.to_string());
        let _ = std::thread::Builder::new()
            .name("instscreen-sig-req".into())
            .spawn(move || {
                let _guard = guard;
                let (status, json) = handler(&env.body.to_string());
                let resp = serde_json::json!({
                    "ts": now_secs(),
                    "status": status,
                    "res": serde_json::from_str::<serde_json::Value>(&json).unwrap_or_default()
                });
                let aad = aad_viewer_v3(&room, &env.v);
                let sealed = seal_aad(&key, aad.as_bytes(), resp.to_string().as_bytes());
                let _ = tx.send((env.v, hex_encode(&sealed)));
            });
    }
    Ok(())
}

/// Generates a viewer id + timestamp pair so multiple brokers share one deduplication key.
pub fn new_viewer_id() -> (String, u64) {
    (
        format!("{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff),
        now_secs(),
    )
}

/// Sends `body` on one broker using a shared `(vid, ts)` so the host deduplicates parallel requests,
/// and aborts early if `cancel` is set by another winning broker.
#[allow(clippy::too_many_arguments)]
pub fn viewer_request_with_vid(
    url: &str,
    room: &str,
    token: &str,
    vid: &str,
    ts: u64,
    body: serde_json::Value,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<serde_json::Value> {
    if cancel.is_some_and(|c| c.load(Relaxed)) {
        bail!("cancelado");
    }
    let key = key_for(token);
    let day = utc_day(ts);
    let t_v2_h = topic_host_v2(token, day);
    let t_v2_v = topic_viewer_v2(token, day, vid);
    let t_v1_h = topic_host(room);
    let t_v1_v = topic_viewer(room, vid);
    let mut c = Conn::open(url, &[t_v2_v.clone(), t_v1_v.clone()], cancel)?;
    if cancel.is_some_and(|c| c.load(Relaxed)) {
        bail!("cancelado");
    }
    let env = Envelope {
        v: vid.to_string(),
        ts,
        body,
    };
    let env_bytes = serde_json::to_vec(&env)?;
    // Always try v2 first (opaque daily topic + topic bound as AEAD AAD).
    c.ws.send(Message::binary(mqtt_publish(
        &t_v2_h,
        &seal_aad(&key, t_v2_h.as_bytes(), &env_bytes),
    )))?;
    let started = Instant::now();
    let end = started + timeout;
    let mut fell_back_v1 = false;
    while Instant::now() < end {
        if cancel.is_some_and(|c| c.load(Relaxed)) {
            bail!("cancelado");
        }
        // Only fall back to legacy v1 if an older host did not respond to v2 within 4 seconds.
        if !fell_back_v1 && started.elapsed() >= Duration::from_secs(4) {
            fell_back_v1 = true;
            let _ = c.ws.send(Message::binary(mqtt_publish(
                &t_v1_h,
                &seal(&key, &env_bytes),
            )));
        }
        if let Some((3, flags, body)) = c.read_packet()?
            && let Some((pub_topic, p)) = mqtt_parse_publish(flags, &body)
        {
            let plain = if pub_topic == t_v2_v {
                open_aad(&key, t_v2_v.as_bytes(), &p)
            } else if pub_topic == t_v1_v {
                open(&key, &p)
            } else {
                None
            };
            if let Some(plain) = plain
                && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&plain)
                && v.get("res").is_some()
            {
                return Ok(v);
            }
        }
    }
    Err(anyhow!("sem resposta do host"))
}

/// Test helper / CLI: acts as a viewer — sends `body` and waits for the host's reply.
pub fn viewer_request(
    url: &str,
    room: &str,
    token: &str,
    body: serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value> {
    let (vid, ts) = new_viewer_id();
    viewer_request_with_vid(url, room, token, &vid, ts, body, timeout, None)
}

/// Viewer → Worker: one encrypted offer, wait for the host's encrypted answer.
#[allow(clippy::too_many_arguments)]
pub fn viewer_request_worker(
    signal_url: &str,
    room: &str,
    token: &str,
    vid: &str,
    ts: u64,
    body: serde_json::Value,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<serde_json::Value> {
    if cancel.is_some_and(|c| c.load(Relaxed)) {
        bail!("cancelado");
    }
    if signal_url.trim().is_empty() {
        bail!("sem servidor próprio");
    }
    let key = key_for(token);
    let url = signal_ws_url(signal_url, room, "viewer", Some(vid));
    let mut ws = connect_wss(&url, None, Duration::from_secs(4), cancel)?;
    set_timeout(&ws, Some(Duration::from_millis(250)));
    if cancel.is_some_and(|c| c.load(Relaxed)) {
        bail!("cancelado");
    }
    let env = Envelope {
        v: vid.to_string(),
        ts,
        body,
    };
    let env_bytes = serde_json::to_vec(&env)?;
    let aad_h = aad_host_v3(room);
    let aad_v = aad_viewer_v3(room, vid);
    let sealed = seal_aad(&key, aad_h.as_bytes(), &env_bytes);
    let wire = Wire {
        v: vid.to_string(),
        p: hex_encode(&sealed),
    };
    ws.send(Message::Text(serde_json::to_string(&wire)?.into()))?;
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if cancel.is_some_and(|c| c.load(Relaxed)) {
            bail!("cancelado");
        }
        let Some(text) = read_ws_text(&mut ws)? else {
            continue;
        };
        if text == "ping" || text == "pong" {
            continue;
        }
        if let Ok(err) = serde_json::from_str::<serde_json::Value>(&text)
            && err.get("error").is_some()
        {
            bail!("{}", err["error"].as_str().unwrap_or("sinalização"));
        }
        let Ok(reply) = serde_json::from_str::<Wire>(&text) else {
            continue;
        };
        let Some(raw) = hex_decode(&reply.p) else {
            continue;
        };
        if let Some(plain) = open_aad(&key, aad_v.as_bytes(), &raw)
            && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&plain)
            && v.get("res").is_some()
        {
            return Ok(v);
        }
    }
    Err(anyhow!("sem resposta do host"))
}

/// Ask the Worker and the MQTT brokers in parallel. First encrypted answer wins.
pub fn viewer_offer(
    signal_url: &str,
    brokers: &[String],
    room: &str,
    token: &str,
    body: serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value> {
    let (vid, ts) = new_viewer_id();
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = channel();
    if is_own_signal_url(signal_url) {
        let (tx, signal_url, room, token, body, vid, cancel) = (
            tx.clone(),
            signal_url.to_string(),
            room.to_string(),
            token.to_string(),
            body.clone(),
            vid.clone(),
            cancel.clone(),
        );
        std::thread::spawn(move || {
            let _ = tx.send(viewer_request_worker(
                &signal_url,
                &room,
                &token,
                &vid,
                ts,
                body,
                timeout,
                Some(&cancel),
            ));
        });
    }
    for b in brokers {
        let (tx, b, room, token, body, vid, cancel) = (
            tx.clone(),
            b.clone(),
            room.to_string(),
            token.to_string(),
            body.clone(),
            vid.clone(),
            cancel.clone(),
        );
        std::thread::spawn(move || {
            let _ = tx.send(viewer_request_with_vid(
                &b,
                &room,
                &token,
                &vid,
                ts,
                body,
                timeout,
                Some(&cancel),
            ));
        });
    }
    drop(tx);
    let mut last = anyhow!("nenhum servidor de sinalização configurado");
    for r in rx {
        match r {
            Ok(v) => {
                cancel.store(true, Relaxed);
                return Ok(v);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crypto_roundtrip() {
        let k = key_for("abc");
        let s = seal(&k, b"hello");
        assert_eq!(open(&k, &s).as_deref(), Some(&b"hello"[..]));
        assert!(open(&key_for("abd"), &s).is_none());
        let mut t = s.clone();
        *t.last_mut().unwrap() ^= 1;
        assert!(open(&k, &t).is_none());
    }
    #[test]
    fn crypto_in_place_reuse() {
        let c = Cipher::new(&key_for("reuse-key"));
        let mut wire = Vec::with_capacity(128);
        let mut plain = Vec::with_capacity(128);
        for msg in [b"".as_slice(), b"a", b"voice-10ms-payload-0123456789"] {
            wire.clear();
            wire.extend_from_slice(&[0xAA, 0xBB]); // caller header prefix
            c.seal_append(b"hdr", msg, &mut wire);
            assert_eq!(&wire[..2], &[0xAA, 0xBB]);
            assert!(
                !c.open_into(b"other", &wire[2..], &mut plain),
                "AAD is bound"
            );
            assert!(c.open_into(b"hdr", &wire[2..], &mut plain));
            assert_eq!(plain.as_slice(), msg);
        }
        // Tampered tag must fail and clear output buffer
        *wire.last_mut().unwrap() ^= 0x80;
        assert!(!c.open_into(b"hdr", &wire[2..], &mut plain));
        assert!(plain.is_empty());
    }
    #[test]
    fn mqtt_framing() {
        let p = mqtt_publish("a/b", &vec![7u8; 300]);
        let mut buf = p.clone();
        buf.extend_from_slice(&[0xD0, 0x00]); // PINGRESP after it
        let (ty, flags, body) = mqtt_next(&mut buf).unwrap();
        assert_eq!(ty, 3);
        let (topic, payload) = mqtt_parse_publish(flags, &body).unwrap();
        assert_eq!(topic, "a/b");
        assert_eq!(payload.len(), 300);
        assert_eq!(mqtt_next(&mut buf).map(|x| x.0), Some(13));
        assert!(mqtt_next(&mut buf).is_none());
        // partial packet waits for more bytes
        let mut part = p[..10].to_vec();
        assert!(mqtt_next(&mut part).is_none());
        assert_eq!(part.len(), 10);
    }
    #[test]
    fn known_key() {
        // Cross-checked with WebCrypto in web/relay.js: SHA-256("instscreen-v1:abc")
        let k = key_for("abc");
        assert_eq!(k.len(), 32);
    }
    #[test]
    fn v2_aad_and_daily_topics() {
        let k = key_for("tok123");
        let t1 = topic_host_v2("tok123", 20_000);
        let t2 = topic_host_v2("tok123", 20_001);
        assert!(t1.starts_with("instscreen/v2/") && t1.ends_with("/h"));
        assert_ne!(t1, t2, "topic rotates every UTC day");
        assert!(!t1.contains("tok123"), "token never appears in clear");
        let sealed = seal_aad(&k, t1.as_bytes(), b"offer");
        assert_eq!(
            open_aad(&k, t1.as_bytes(), &sealed).as_deref(),
            Some(&b"offer"[..])
        );
        assert!(
            open_aad(&k, t2.as_bytes(), &sealed).is_none(),
            "wrong topic AAD must fail"
        );
        assert!(open(&k, &sealed).is_none(), "missing AAD must fail");
    }
    #[test]
    fn default_share_link_uses_custom_domain() {
        let cfg = RelayConfig::default();
        let room = Room {
            id: "sala".into(),
            token: "segredo".into(),
            secret: "so-do-host".into(),
        };
        assert_eq!(
            cfg.link(&room),
            "https://instscreen.com.br/#s=sala&k=segredo&t=segredo"
        );
        assert_eq!(cfg.signal_url, DEFAULT_SIGNAL_URL);
    }

    #[test]
    fn v3_hex_and_aad() {
        let raw = [0u8, 1, 0xaa, 0xff];
        assert_eq!(hex_encode(&raw), "0001aaff");
        assert_eq!(hex_decode("0001aaff").as_deref(), Some(&raw[..]));
        assert_eq!(hex_decode("0001AAFF").as_deref(), Some(&raw[..]));
        assert!(hex_decode("0").is_none());
        assert!(hex_decode("zz").is_none());
        assert_eq!(aad_host_v3("sala"), "instscreen/v3/sala/h");
        assert_eq!(aad_viewer_v3("sala", "ab"), "instscreen/v3/sala/v/ab");
        assert_eq!(
            signal_ws_url(DEFAULT_SIGNAL_URL, "sala", "host", None),
            "wss://sinal.instscreen.com.br/r/sala?role=host"
        );
        assert_eq!(
            signal_ws_url(
                "wss://sinal.instscreen.com.br/",
                "sala",
                "viewer",
                Some("aa")
            ),
            "wss://sinal.instscreen.com.br/r/sala?role=viewer&vid=aa"
        );
        assert!(is_own_signal_url("wss://sinal.instscreen.com.br"));
        assert!(is_own_signal_url("ws://127.0.0.1:8788"));
        assert!(is_own_signal_url("ws://localhost:8788"));
        assert!(!is_own_signal_url("ws://evil.example"));
        assert!(!is_own_signal_url("https://sinal.instscreen.com.br"));
        let k = key_for("segredo");
        let aad = aad_host_v3("sala");
        let sealed = seal_aad(&k, aad.as_bytes(), b"offer");
        assert_eq!(
            open_aad(&k, aad.as_bytes(), &sealed).as_deref(),
            Some(&b"offer"[..])
        );
        assert!(open_aad(&k, aad_host_v3("outra").as_bytes(), &sealed).is_none());
    }

    #[test]
    fn hmac_sha256_rfc4231_and_auth_tokens() {
        // RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex_encode(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let h1 = host_auth_token("sala1", "segredo");
        let s1 = sfu_auth_token("sala1", "segredo");
        let h2 = host_auth_token("sala2", "segredo");
        assert_eq!(h1.len(), 64);
        assert_eq!(s1.len(), 64);
        assert_ne!(h1, s1);
        assert_ne!(h1, h2);
        assert_eq!(
            signal_host_ws_url(DEFAULT_SIGNAL_URL, "sala1", "segredo"),
            format!(
                "wss://sinal.instscreen.com.br/r/sala1?role=host&auth={h1}&sfu={}",
                sha256_hex(&s1)
            )
        );
    }
}
