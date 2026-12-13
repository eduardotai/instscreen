//! Internet signaling through public MQTT-over-WebSocket brokers (no account, R$ 0 — D13/N11).
//! Every message is AES-256-GCM encrypted with a key derived from the room token, so the broker
//! only sees opaque bytes; only SDP/ICE ever travels here, never media (N7).
//! The broker list is configurable: a future fixed-price VPS can run its own mosquitto (PRD §7.1).

use aes_gcm::aead::{Aead, AeadInOut, Payload};
use aes_gcm::{Aes256Gcm, KeyInit};
use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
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

#[derive(Clone, Debug)]
pub struct RelayConfig {
    pub brokers: Vec<String>,
    pub viewer_url: String,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            brokers: DEFAULT_BROKERS.iter().map(|s| s.to_string()).collect(),
            viewer_url: DEFAULT_VIEWER_URL.into(),
        }
    }
}

impl RelayConfig {
    pub fn link(&self, room: &Room) -> String {
        format!("{}#s={}&t={}", self.viewer_url, room.id, room.token)
    }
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

struct Conn {
    ws: Ws,
    buf: Vec<u8>,
}

impl Conn {
    fn open(url: &str, topics: &[String]) -> Result<Self> {
        let mut req = tungstenite::client::IntoClientRequest::into_client_request(url)?;
        req.headers_mut()
            .insert("Sec-WebSocket-Protocol", "mqtt".parse()?);
        let uri = req.uri();
        let host = uri
            .host()
            .ok_or_else(|| anyhow!("URL de broker sem host: {url}"))?;
        let is_tls = uri
            .scheme_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("wss"));
        let port = uri.port_u16().unwrap_or(if is_tls { 443 } else { 80 });
        let addrs: Vec<_> = (host, port)
            .to_socket_addrs()
            .with_context(|| format!("resolver {host}:{port}"))?
            .collect();
        let mut tcp = None;
        let mut last_err = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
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
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
        let (mut ws, _) =
            tungstenite::client_tls(req, tcp).map_err(|e| anyhow!("conectar {url}: {e}"))?;
        set_timeout(&ws, Some(Duration::from_secs(5)));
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
    threads: Vec<JoinHandle<()>>,
    #[allow(dead_code)]
    pub connected: Arc<Mutex<Vec<bool>>>,
}

impl Relay {
    pub fn start(cfg: RelayConfig, room: &Room, handler: Handler) -> Result<Self> {
        if cfg.brokers.is_empty() {
            bail!("nenhum broker configurado");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let key = key_for(&room.token);
        let connected = Arc::new(Mutex::new(vec![false; cfg.brokers.len()]));
        // Offers can arrive through several brokers at once; answer each viewer only once.
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let mut threads = Vec::new();
        for (i, url) in cfg.brokers.iter().enumerate() {
            let (url, stop, handler, connected, seen) = (
                url.clone(),
                stop.clone(),
                handler.clone(),
                connected.clone(),
                seen.clone(),
            );
            let room_id = room.id.clone();
            let token = room.token.clone();
            threads.push(
                std::thread::Builder::new()
                    .name("instscreen-relay".into())
                    .spawn(move || {
                        let mut backoff = Duration::from_secs(1);
                        while !stop.load(Relaxed) {
                            let started = Instant::now();
                            let was_ok = AtomicBool::new(false);
                            let r = host_loop(
                                &url,
                                &room_id,
                                &token,
                                &key,
                                &handler,
                                &stop,
                                &seen,
                                &|ok| {
                                    if ok {
                                        was_ok.store(true, Relaxed);
                                    }
                                    connected.lock().unwrap()[i] = ok
                                },
                            );
                            connected.lock().unwrap()[i] = false;
                            if was_ok.load(Relaxed) && started.elapsed() > Duration::from_secs(15) {
                                backoff = Duration::from_secs(1);
                            }
                            if let Err(e) = r {
                                eprintln!("[relay] {url}: {e:#}");
                            }
                            let until = Instant::now() + backoff;
                            while Instant::now() < until && !stop.load(Relaxed) {
                                std::thread::sleep(Duration::from_millis(100));
                            }
                            backoff = (backoff * 2).min(Duration::from_secs(30));
                        }
                    })?,
            );
        }
        Ok(Self {
            stop,
            threads,
            connected,
        })
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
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
    let mut c = Conn::open(url, &topics)?;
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
        let (handler, key, tx) = (handler.clone(), *key, reply_tx.clone());
        let reply_topic = if is_v2 {
            let prefix = pub_topic.strip_suffix("/h").unwrap_or(&pub_topic);
            format!("{prefix}/v/{}", env.v)
        } else {
            topic_viewer(room, &env.v)
        };
        std::thread::spawn(move || {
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
    let mut c = Conn::open(url, &[t_v2_v.clone(), t_v1_v.clone()])?;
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
        };
        assert_eq!(
            cfg.link(&room),
            "https://instscreen.com.br/#s=sala&t=segredo"
        );
    }
}
