//! Browser members (web/servidor.html). The page talks WebRTC to the host's app; here a regular
//! server client (voice.rs) joins the host's own server on the browser's behalf:
//! - the browser's mic arrives as Opus/RTP, is decoded and fed to that client as its microphone;
//! - the room's mix (only the browser user's voice channel) goes back as one Opus track;
//! - channels, members and messages travel as JSON on a data channel.
//! Browser <-> this PC is DTLS-encrypted; the browser user trusts the host's app as their client.

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use str0m::change::SdpOffer;
use str0m::channel::ChannelId;
use str0m::format::Codec;
use str0m::media::{Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use crate::community::clean;
use crate::voice::{Mic, Phase, Voice};

enum Ev {
    Packet {
        data: Vec<u8>,
        source: SocketAddr,
        dest: SocketAddr,
    },
    /// One 20 ms Opus packet of the room mix, for the browser.
    Out(Vec<u8>),
}

/// Answers a browser's offer and serves it on its own thread. `code`/`local`: our own server.
pub fn accept(offer: &Value, code: String, local: SocketAddr) -> Result<String> {
    let offer: SdpOffer = serde_json::from_value(offer.clone()).context("oferta SDP inválida")?;
    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_opus(true, false)
        .build(Instant::now());
    let sockets = crate::rtc::gather_candidates(&mut rtc)?;
    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|e| anyhow!("SDP: {e}"))?;
    let sockets: Vec<Arc<UdpSocket>> = sockets.into_iter().map(Arc::new).collect();
    let (tx, rx) = channel::<Ev>();
    {
        let tx = tx.clone();
        crate::rtc::spawn_udp_readers(&sockets, move |data, source, dest| {
            tx.send(Ev::Packet { data, source, dest }).is_ok()
        })?;
    }
    std::thread::Builder::new()
        .name("instscreen-web".into())
        .spawn(move || {
            if let Err(e) = Bridge::new(code, local).run(rtc, &sockets, rx, tx) {
                eprintln!("[web] encerrado: {e:#}");
            }
        })?;
    Ok(serde_json::to_string(&answer)?)
}

struct Bridge {
    code: String,
    local: SocketAddr,
    voice: Option<Voice>,
    /// Browser mic -> the client's microphone (10 ms mono frames).
    feed_tx: Sender<Vec<f32>>,
    feed_rx: Option<Receiver<Vec<f32>>>,
    dec: rusty_opus::OpusDecoder,
    pcm: Vec<f32>,
    /// Lines already sent to the browser.
    sent: usize,
}

impl Bridge {
    fn new(code: String, local: SocketAddr) -> Self {
        let (feed_tx, feed_rx) = channel();
        Self {
            code,
            local,
            voice: None,
            feed_tx,
            feed_rx: Some(feed_rx),
            dec: rusty_opus::OpusDecoder::new(48_000, 1).expect("opus 48k mono"),
            pcm: vec![],
            sent: 0,
        }
    }

    /// One command from the page.
    fn command(&mut self, data: &[u8], out: &Sender<Ev>) {
        let Ok(v) = serde_json::from_slice::<Value>(data) else {
            return;
        };
        match (v["op"].as_str(), &self.voice) {
            (Some("hello"), None) => {
                let name = match clean(v["name"].as_str().unwrap_or(""), 24) {
                    n if n.is_empty() => "Amigo".to_string(),
                    n => n,
                };
                let auth = v["auth"].as_str().unwrap_or("");
                if !(16..=64).contains(&auth.len())
                    || !auth.chars().all(|c| c.is_ascii_alphanumeric())
                {
                    return;
                }
                let Some(feed) = self.feed_rx.take() else {
                    return;
                };
                let out = out.clone();
                let mut enc =
                    match rusty_opus::OpusEncoder::new(48_000, 1, rusty_opus::Application::Voip) {
                        Ok(e) => e,
                        Err(_) => return,
                    };
                enc.bitrate_bps = 64_000;
                let mut packet = vec![0u8; 1500];
                let mut mono = vec![0f32; 960];
                let speaker: crate::voice::Speaker = Box::new(move |stereo: &[f32]| {
                    for (m, lr) in mono.iter_mut().zip(stereo.chunks_exact(2)) {
                        *m = (lr[0] + lr[1]) * 0.5;
                    }
                    if let Ok(n) = enc.encode(&mono, 960, &mut packet) {
                        let _ = out.send(Ev::Out(packet[..n].to_vec()));
                    }
                });
                match Voice::join(
                    &self.code,
                    &name,
                    auth,
                    vec![],
                    Some(self.local),
                    Mic::Feed(Arc::new(Mutex::new(feed))),
                    1.0,
                    Arc::new(|| {}),
                    Some(speaker),
                ) {
                    Ok(voice) => self.voice = Some(voice),
                    Err(e) => eprintln!("[web] cliente: {e:#}"),
                }
            }
            (Some("post"), Some(voice)) => {
                if let (Some(ch), Some(text)) = (v["ch"].as_u64(), v["text"].as_str()) {
                    voice.post(ch as u32, text);
                }
            }
            (Some("voice"), Some(voice)) => voice.set_voice(v["ch"].as_u64().map(|c| c as u32)),
            (Some("mute"), Some(voice)) => voice
                .muted
                .store(v["on"].as_bool().unwrap_or(false), Relaxed),
            _ => {}
        }
    }

    /// Browser mic packet -> 10 ms frames for the client.
    fn mic(&mut self, opus: &[u8]) {
        let mut buf = vec![0f32; 5760];
        if let Ok(n) = self.dec.decode(opus, 5760, &mut buf) {
            self.pcm.extend_from_slice(&buf[..n]);
        }
        while self.pcm.len() >= 480 {
            let frame: Vec<f32> = self.pcm.drain(..480).collect();
            let _ = self.feed_tx.send(frame);
        }
    }

    /// What the page shows, plus up to 120 new messages.
    fn snapshot(&mut self) -> Option<Value> {
        let st = self.voice.as_ref()?.state();
        let lines: Vec<Value> = st
            .msgs
            .iter()
            .skip(self.sent)
            .take(120)
            .map(|l| json!({ "seq": l.seq, "ch": l.ch, "uid": l.uid, "ts": l.ts, "name": l.name, "text": l.text }))
            .collect();
        self.sent += lines.len();
        let members: Vec<Value> = st
            .members
            .iter()
            .map(|m| json!({ "name": m.name, "vc": m.vc, "muted": m.muted, "speaking": m.speaking(), "stream": m.stream }))
            .collect();
        let muted = self.voice.as_ref()?.muted.load(Relaxed);
        Some(json!({
            "op": "state",
            "live": st.phase == Phase::Live,
            "phase": match &st.phase { Phase::Connecting(m) | Phase::Ended(m) => m.clone(), Phase::Live => String::new() },
            "server": st.server.as_ref().map(|s| json!({ "name": s.name, "channels": s.channels })),
            "members": members,
            "me": { "uid": st.uid, "voice_ch": st.voice_ch, "speaking": st.me_speaking, "muted": muted },
            "ping": st.ping_ms,
            "lines": lines,
        }))
    }

    fn run(
        mut self,
        mut rtc: Rtc,
        sockets: &[Arc<UdpSocket>],
        rx: Receiver<Ev>,
        out: Sender<Ev>,
    ) -> Result<()> {
        let mut chan: Option<ChannelId> = None;
        let mut audio: Option<(Mid, Pt)> = None;
        let mut connected = false;
        let started = Instant::now();
        let mut rtp = 0u64;
        let mut last_push = Instant::now();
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
                        Event::Connected => connected = true,
                        Event::MediaAdded(m) if m.kind == MediaKind::Audio => {
                            audio = crate::rtc::pick_pt(&mut rtc, m.mid, Codec::Opus)
                                .map(|pt| (m.mid, pt));
                        }
                        Event::ChannelOpen(id, _) => chan = Some(id),
                        Event::ChannelData(d) => self.command(&d.data, &out),
                        Event::MediaData(d) if audio.is_some_and(|(mid, _)| mid == d.mid) => {
                            self.mic(&d.data)
                        }
                        Event::ChannelClose(_)
                        | Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                            return Ok(());
                        }
                        _ => {}
                    },
                }
            };
            if !connected && started.elapsed() > Duration::from_secs(30) {
                return Err(anyhow!("o navegador não conectou em 30 s"));
            }
            let wait = timeout
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50));
            let now = Instant::now();
            match rx.recv_timeout(wait) {
                Ok(Ev::Packet { data, source, dest }) => {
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
                Ok(Ev::Out(opus)) => {
                    if let (true, Some((mid, pt))) = (connected, audio) {
                        if let Some(w) = rtc.writer(mid) {
                            w.write(
                                pt,
                                now,
                                MediaTime::new(rtp, Frequency::FORTY_EIGHT_KHZ),
                                opus,
                            )?;
                        }
                    }
                    rtp += 960;
                }
                Err(RecvTimeoutError::Timeout) => rtc.handle_input(Input::Timeout(now))?,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            if last_push.elapsed() >= Duration::from_millis(300) {
                last_push = Instant::now();
                if let Some(id) = chan {
                    if let Some(v) = self.snapshot() {
                        if let Some(mut c) = rtc.channel(id) {
                            let _ = c.write(false, v.to_string().as_bytes());
                        }
                    }
                }
            }
        }
    }
}
