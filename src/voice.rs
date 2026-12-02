//! Server client (one per joined server). Text: requests to the host, which numbers messages;
//! we pull what we miss (`sync`) and resend our posts until they show up in the history.
//! Voice: mic (WASAPI) -> Opus 10 ms -> AES-256-GCM (room key) -> UDP -> the host's
//! forwarder (voice_host.rs) -> friends. Incoming voice is decoded per person (loss concealment +
//! in-band FEC) into its own short jitter buffer, and the buffers are mixed on output.

use anyhow::{Context, Result, anyhow};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{RecvTimeoutError, Sender as MpscSender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::audio::{ComGuard, Event, RATE, wave_format};
use crate::community::{Channel, Msg};
use crate::playback::Playback;
use crate::relay::Cipher;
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
    /// Their id, checked by the host ("" for an older app).
    pub uid: String,
    pub name: String,
    pub muted: bool,
    pub last_voice: Option<Instant>,
    /// Voice channel they are in.
    pub vc: Option<u32>,
    /// Their screen share links while they stream (link, people watching).
    pub streams: Vec<(String, u32)>,
    pub bio: String,
    /// Profile picture (an attachment).
    pub av: Option<crate::files::FileRef>,
    /// "on" | "idle" | "dnd" | "inv".
    pub st: String,
    pub(crate) seen: Instant,
}

impl Default for Member {
    fn default() -> Self {
        Self {
            ssrc: 0,
            uid: String::new(),
            name: String::new(),
            muted: false,
            last_voice: None,
            vc: None,
            streams: vec![],
            bio: String::new(),
            av: None,
            st: String::new(),
            seen: Instant::now(),
        }
    }
}

impl Member {
    pub fn speaking(&self) -> bool {
        self.last_voice
            .is_some_and(|t| t.elapsed() < Duration::from_millis(250))
    }

    /// Their first screen share link.
    pub fn stream(&self) -> Option<&str> {
        self.streams.first().map(|s| s.0.as_str())
    }
}

/// What we show others about ourselves.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Profile {
    pub name: String,
    pub bio: String,
    pub av: Option<crate::files::FileRef>,
    pub st: String,
}

pub const MAX_BIO: usize = 100;

/// Where a message goes: a text channel or one person.
#[derive(Clone, Debug, PartialEq)]
pub enum Dest {
    Ch(u32),
    Dm(String),
}

#[derive(Clone, Debug)]
pub struct State {
    pub phase: Phase,
    pub members: Vec<Member>,
    pub ping_ms: Option<u32>,
    pub me_speaking: bool,
    pub route: String,
    pub server: Option<ServerInfo>,
    /// Channel messages, ordered by seq (deleted ones gone). Shared so the per-frame `state()`
    /// clone stays cheap.
    pub msgs: Arc<Vec<Line>>,
    /// Our direct messages (sent and received), ordered by seq.
    pub dms: Arc<Vec<Line>>,
    /// Channel log seq we hold with no gap before it (changes included).
    pub have: u64,
    /// DM log seq our view reached, and the host's latest.
    pub dm_have: u64,
    pub dl: u64,
    /// Voice channel we are in (None = text only, mic closed).
    pub voice_ch: Option<u32>,
    /// When we entered it (the call timer).
    pub voice_since: Option<Instant>,
    pub uid: String,
    pub mic_error: Option<String>,
    /// Our friends, requests and blocks (kept by the host).
    pub rel: crate::community::Rel,
    /// The host's id, who it server-muted, and who is banned.
    pub owner: String,
    pub smute: Vec<String>,
    pub banned: Vec<String>,
    /// Names by id: from members, messages and the host's directory.
    pub names: Arc<std::collections::HashMap<String, String>>,
    /// Bumped by every edit, delete or reaction (a line's `rev` says when it changed).
    pub edits: u64,
    /// Channel messages deleted after we had them (the web page drops them too).
    pub deleted: Arc<Vec<u64>>,
    /// Why the host refused something of ours (shown once by the app, then cleared).
    pub refused: Vec<String>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            phase: Phase::Connecting("Preparando…".into()),
            members: vec![],
            ping_ms: None,
            me_speaking: false,
            route: String::new(),
            server: None,
            msgs: Default::default(),
            dms: Default::default(),
            have: 0,
            dm_have: 0,
            dl: 0,
            voice_ch: None,
            voice_since: None,
            uid: String::new(),
            mic_error: None,
            rel: Default::default(),
            owner: String::new(),
            smute: vec![],
            banned: vec![],
            names: Default::default(),
            edits: 0,
            deleted: Default::default(),
            refused: vec![],
        }
    }
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct ServerInfo {
    pub name: String,
    pub channels: Vec<Channel>,
    pub latest: u64,
    #[serde(default)]
    pub dl: u64,
}

/// A message opened with the room key, ready to show.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Line {
    pub seq: u64,
    pub ch: u32,
    pub uid: String,
    pub ts: u64,
    pub cid: u64,
    pub name: String,
    pub text: String,
    pub file: Option<crate::files::FileRef>,
    pub embed: Option<crate::preview::Embed>,
    /// DM recipient ("" in a channel).
    pub to: String,
    pub edited: bool,
    /// (emoji, ids who reacted), in order of the first reaction.
    pub reacts: Vec<(String, Vec<String>)>,
    /// `State::edits` when it last changed (0: never).
    pub rev: u64,
}

impl Line {
    /// The other person of a DM, seen from `me`.
    pub fn peer(&self, me: &str) -> &str {
        if self.uid == me { &self.to } else { &self.uid }
    }
}

/// Applies one log entry to a list of lines: a new message, or a change to one we hold.
/// Returns the seq of a line it deleted.
fn apply(
    lines: &mut Vec<Line>,
    key: &[u8; 32],
    m: Msg,
    edits: &mut u64,
    names: &mut std::collections::HashMap<String, String>,
) -> Option<u64> {
    if m.k.is_empty() {
        if m.sealed.is_empty() {
            return None; // deleted before we got it
        }
        let o = crate::community::open_msg(key, &m.sealed).unwrap_or_else(|| {
            crate::community::Opened {
                name: "?".into(),
                text: "(mensagem que não abre com a chave desta sala)".into(),
                file: None,
                embed: None,
            }
        });
        if !m.uid.starts_with("discord:") {
            names.insert(m.uid.clone(), o.name.clone());
        }
        lines.push(Line {
            seq: m.seq,
            ch: m.ch,
            uid: m.uid,
            ts: m.ts,
            cid: m.cid,
            name: o.name,
            text: o.text,
            file: o.file,
            embed: o.embed,
            to: m.to,
            ..Default::default()
        });
        return None;
    }
    let i = lines.binary_search_by_key(&m.re, |l| l.seq).ok()?;
    *edits += 1;
    match m.k.as_str() {
        "edit" => {
            // An emptied edit belongs to a message deleted later: its delete comes next.
            let o = crate::community::open_msg(key, &m.sealed)?;
            let l = &mut lines[i];
            (l.text, l.edited, l.rev) = (o.text, true, *edits);
        }
        "del" => return Some(lines.remove(i).seq),
        "react" => {
            let l = &mut lines[i];
            l.rev = *edits;
            match l.reacts.iter_mut().position(|r| r.0 == m.e) {
                Some(k) => {
                    let who = &mut l.reacts[k].1;
                    match who.iter().position(|u| *u == m.uid) {
                        Some(j) => {
                            who.remove(j);
                            if who.is_empty() {
                                l.reacts.remove(k);
                            }
                        }
                        None => who.push(m.uid),
                    }
                }
                None => l.reacts.push((m.e, vec![m.uid])),
            }
        }
        _ => {}
    }
    None
}

impl State {
    /// Opens and keeps entries in order. When `upto > 0` (a `sync` page), advances across
    /// gaps left by deleted channels; for live broadcasts (`upto == 0`), requires `have + 1`.
    fn add(&mut self, key: &[u8; 32], items: Vec<Msg>, upto: u64) -> usize {
        let mut added = 0;
        for m in items {
            if upto > 0 {
                if m.seq <= self.have {
                    continue;
                }
            } else if m.seq != self.have + 1 {
                continue;
            }
            self.have = m.seq;
            let names = Arc::make_mut(&mut self.names);
            if let Some(gone) = apply(
                Arc::make_mut(&mut self.msgs),
                key,
                m,
                &mut self.edits,
                names,
            ) {
                Arc::make_mut(&mut self.deleted).push(gone);
            }
            added += 1;
        }
        if upto > 0 {
            self.have = self.have.max(upto);
        }
        added
    }

    /// A DM page: every entry of ours in (from, upto], in order.
    fn add_dms(&mut self, key: &[u8; 32], items: Vec<Msg>, upto: u64) {
        for m in items {
            if m.seq <= self.dm_have || !(m.uid == self.uid || m.to == self.uid) {
                continue;
            }
            self.dm_have = m.seq;
            let names = Arc::make_mut(&mut self.names);
            apply(Arc::make_mut(&mut self.dms), key, m, &mut self.edits, names);
        }
        self.dm_have = self.dm_have.max(upto);
    }

    /// Our own message (channel or DM) by seq.
    pub fn line(&self, seq: u64, dm: bool) -> Option<&Line> {
        let l = if dm { &self.dms } else { &self.msgs };
        l.binary_search_by_key(&seq, |l| l.seq).ok().map(|i| &l[i])
    }

    /// A name for an id: a member online, else the last one we saw.
    pub fn name_of(&self, uid: &str) -> String {
        self.members
            .iter()
            .find(|m| m.uid == uid)
            .map(|m| m.name.clone())
            .or_else(|| self.names.get(uid).cloned())
            .unwrap_or_else(|| format!("#{}", uid.chars().take(6).collect::<String>()))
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
    cipher: Cipher,
    ssrc: u32,
}

impl Target {
    fn send_into(&self, kind: u8, plain: &[u8], out: &mut Vec<u8>) {
        out.clear();
        out.push(VERSION);
        out.push(kind);
        out.extend_from_slice(&self.room);
        self.cipher.seal_append(plain, out);
        let _ = self.sock.send_to(out, self.addr);
    }

    fn send(&self, kind: u8, plain: &[u8]) {
        let mut p = Vec::with_capacity(HEADER + 12 + plain.len() + 16);
        self.send_into(kind, plain, &mut p);
    }
}

struct Shared {
    state: Arc<Mutex<State>>,
    muted: Arc<AtomicBool>,
    echo: Arc<AtomicBool>,
    /// Lock-free mirrors of `state.voice_ch.is_some()` and `state.smute.contains(&uid)` for the 100 Hz mic thread.
    in_vc: AtomicBool,
    smuted: AtomicBool,
    /// Noise gate RMS threshold (f32 bits; 0.0 = always open). Cuts idle voice bandwidth by ~80%.
    vad_threshold: AtomicU32,
    /// Push-to-talk mode + Win32 virtual key code (e.g. VK_LMENU=0xA4, VK_XBUTTON1=0x05, 'V'=0x56).
    ptt_mode: AtomicBool,
    ptt_vk: AtomicU32,
    /// Microphone input gain (f32 bits, 0.0..=3.0).
    input_gain: AtomicU32,
    /// Latest measured mic RMS (f32 bits) for the live UI level meter.
    mic_level: AtomicU32,
    stop: Arc<AtomicBool>,
    target: Mutex<Option<Arc<Target>>>,
    repaint: Repaint,
    /// Our name, bio, picture and status (the name also goes inside every message we seal).
    profile: Mutex<Profile>,
    /// The profile changed: tell everyone on the next tick.
    profile_new: AtomicBool,
    auth: String,
    /// Room key: seals what we post, opens what we read.
    key: [u8; 32],
    /// Writes not yet seen in the history (resent every second), and when they were made.
    outbox: Mutex<Vec<(Instant, serde_json::Value)>>,
    /// Our screen shares (link, people watching), shown on our card in a voice channel.
    stream: Mutex<Vec<(String, u32)>>,
    /// Volume per person by id (0 = muted for us; 1 = as is; up to 2).
    gains: Mutex<std::collections::HashMap<String, f32>>,
    /// Our voice packet counter: survives leaving and rejoining voice, so friends never see it go back.
    seq: std::sync::atomic::AtomicU32,
    /// Stop flag of the running mic thread, plus generation counter to prevent reopen races.
    mic_stop: Mutex<Option<Arc<AtomicBool>>>,
    mic_gen: AtomicU64,
    /// Signals `net_loop` to flush queued speaker buffers after leaving/switching voice channel.
    flush_playback: AtomicBool,
    /// Attachments going up or coming down.
    files: crate::files::Transfers,
    /// Bounded single-worker queue for attachment downloads and thumbnail decoding.
    fetch_tx: Mutex<Option<MpscSender<crate::files::FileRef>>>,
    /// Fetch link previews for our own messages.
    previews: AtomicBool,
}

impl Shared {
    fn request(&self, v: &serde_json::Value) {
        if let Some(t) = self.target.lock().unwrap().as_ref() {
            let plain = v.to_string();
            t.send(REQ, plain.as_bytes());
        }
    }

    fn stop_mic(&self) {
        self.mic_gen.fetch_add(1, Relaxed);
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
            uid: crate::community::uid(auth),
            ..Default::default()
        }));
        let sh = Arc::new(Shared {
            state: state.clone(),
            muted: Arc::default(),
            echo: Arc::default(),
            in_vc: AtomicBool::new(false),
            smuted: AtomicBool::new(false),
            vad_threshold: AtomicU32::new(0.0f32.to_bits()),
            ptt_mode: AtomicBool::new(false),
            ptt_vk: AtomicU32::new(0x56), // 'V'
            input_gain: AtomicU32::new(1.0f32.to_bits()),
            mic_level: AtomicU32::new(0.0f32.to_bits()),
            stop: Arc::default(),
            target: Mutex::new(None),
            repaint,
            profile: Mutex::new(Profile {
                name: name.to_string(),
                st: "on".into(),
                ..Default::default()
            }),
            profile_new: AtomicBool::new(true),
            auth: auth.to_string(),
            key,
            outbox: Mutex::default(),
            stream: Mutex::default(),
            gains: Mutex::default(),
            mic_stop: Mutex::default(),
            mic_gen: AtomicU64::new(0),
            flush_playback: AtomicBool::new(false),
            seq: Default::default(),
            files: Default::default(),
            fetch_tx: Mutex::default(),
            previews: AtomicBool::new(false),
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
            Some(out) => Some(Playback::start_virtual(crate::playback::VOICE, out)?),
            None => Playback::start(v.volume.clone(), crate::playback::VOICE)
                .map_err(|e| eprintln!("[voz] sem alto-falante (modo texto): {e:#}"))
                .ok(),
        };
        let s2 = sh.clone();
        v.threads.push(
            std::thread::Builder::new()
                .name("instscreen-voz-net".into())
                .spawn(move || {
                    let end = match net_loop(&s2, &link, &brokers, local, playback.as_ref()) {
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

    /// Configures voice gate (VAD RMS threshold; 0 = off), Push-to-Talk, and microphone gain.
    pub fn set_audio_processing(&self, vad_threshold: f32, ptt_mode: bool, ptt_vk: u32, gain: f32) {
        self.sh
            .vad_threshold
            .store(vad_threshold.clamp(0.0, 0.25).to_bits(), Relaxed);
        self.sh.ptt_mode.store(ptt_mode, Relaxed);
        self.sh.ptt_vk.store(ptt_vk, Relaxed);
        self.sh
            .input_gain
            .store(gain.clamp(0.0, 3.0).to_bits(), Relaxed);
    }

    /// Live mic RMS level (0..~0.5) for the Audio settings level bar.
    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.sh.mic_level.load(Relaxed))
    }

    /// Enters a voice channel (opens the mic; falls back to listen-only if mic fails) or leaves voice.
    pub fn set_voice(&self, ch: Option<u32>) {
        let changed = {
            let mut s = self.state.lock().unwrap();
            let diff = s.voice_ch != ch;
            if diff {
                s.voice_since = ch.map(|_| Instant::now());
                s.voice_ch = ch;
                self.sh.in_vc.store(ch.is_some(), Relaxed);
            }
            diff
        };
        if changed {
            self.sh.flush_playback.store(true, Relaxed);
        }
        if ch.is_none() {
            self.sh.stop_mic();
            self.state.lock().unwrap().me_speaking = false;
        } else if self.sh.mic_stop.lock().unwrap().is_none() {
            let my_gen = self.sh.mic_gen.fetch_add(1, Relaxed) + 1;
            let stop = Arc::new(AtomicBool::new(false));
            let (sh, mic, s) = (self.sh.clone(), self.mic.clone(), stop.clone());
            let spawned = std::thread::Builder::new()
                .name("instscreen-voz-mic".into())
                .spawn(move || {
                    let r = mic_loop(&sh, mic, &s);
                    // Only touch shared state if no newer mic thread replaced us.
                    if sh.mic_gen.load(Relaxed) == my_gen {
                        let mut st = sh.state.lock().unwrap();
                        st.me_speaking = false;
                        if let Err(e) = r {
                            eprintln!("[voz] microfone: {e:#}");
                            // Stay in voice channel in listen-only mode instead of kicking out!
                            st.mic_error = Some(format!("Microfone indisponível (só ouvindo): {e:#}"));
                            drop(st);
                            *sh.mic_stop.lock().unwrap() = None;
                        }
                        (sh.repaint)();
                    }
                });
            if spawned.is_ok() {
                self.state.lock().unwrap().mic_error = None;
                *self.sh.mic_stop.lock().unwrap() = Some(stop);
            }
        }
        (self.sh.repaint)();
    }

    /// The microphone choice changed: in voice, restart the mic on the new device.
    pub fn reopen_mic(&self) {
        let ch = self.state.lock().unwrap().voice_ch;
        if ch.is_some() {
            self.sh.stop_mic();
            self.set_voice(ch);
        }
    }

    /// Sends a message to a text channel or a person; it is resent until the host has it.
    pub fn post(&self, to: &Dest, text: &str) {
        self.sh.post(to, text, None);
        // Link preview: fetched here (our IP only), then posted right under the message.
        let Some(url) = crate::preview::first_link(text).filter(|_| self.sh.previews.load(Relaxed))
        else {
            return;
        };
        let (sh, to) = (self.sh.clone(), to.clone());
        let _ = std::thread::Builder::new()
            .name("instscreen-previa".into())
            .spawn(move || {
                let up = |b: &[u8], name: &str| sh.files.upload(&*sh, b, name).ok();
                if let Some(e) = crate::preview::fetch(&url, &up) {
                    sh.post_full(&to, "", None, Some(&e));
                }
            });
    }

    /// Link previews on/off. Off by default: only the desktop app turns it on (a browser member
    /// goes through the host's app, so a fetch there would expose the host instead of the sender).
    pub fn set_previews(&self, on: bool) {
        self.sh.previews.store(on, Relaxed);
    }

    /// Uploads a file (photo, video, anything up to 25 MB) and posts it to a channel or a person.
    pub fn send_file(&self, to: Dest, path: std::path::PathBuf, text: String) {
        upload_file(&self.sh, path, crate::files::MAX_FILE, move |sh, f| {
            sh.post(&to, &text, Some(&f))
        });
    }

    /// Our picture: an image of up to 2 MB, uploaded like an attachment and shown on our card.
    pub fn set_avatar(&self, path: std::path::PathBuf) {
        upload_file(&self.sh, path, 2 * 1024 * 1024, |sh, f| {
            sh.profile.lock().unwrap().av = Some(f);
            sh.profile_new.store(true, Relaxed);
        });
    }

    /// What the host refused since the last call (e.g. a DM to someone who blocked us).
    pub fn take_refused(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().refused)
    }

    pub fn profile(&self) -> Profile {
        self.sh.profile.lock().unwrap().clone()
    }

    /// New name, bio, status (picture: `set_avatar`, or None here to remove it). Friends see it
    /// within a second; new messages carry the new name.
    pub fn set_profile(&self, p: Profile) {
        let p = Profile {
            name: match crate::community::clean(&p.name, 24) {
                n if n.is_empty() => "Amigo".into(),
                n => n,
            },
            bio: crate::community::clean(&p.bio.replace('\n', " "), MAX_BIO),
            ..p
        };
        *self.sh.profile.lock().unwrap() = p;
        self.sh.profile_new.store(true, Relaxed);
    }

    /// Volume per person by id; 0 silences them for us only.
    #[allow(dead_code)]
    pub fn set_gains(&self, g: std::collections::HashMap<String, f32>) {
        *self.sh.gains.lock().unwrap() = g;
    }

    /// Updates per-person gains only when the effective map actually differs (zero allocs per UI frame).
    pub fn sync_gains(
        &self,
        base: &std::collections::HashMap<String, f32>,
        muted: &[String],
        blocked: &[String],
    ) {
        let mut cur = self.sh.gains.lock().unwrap();
        let expected_len = {
            let mut extra = 0usize;
            for u in muted.iter().chain(blocked) {
                if !base.contains_key(u) {
                    extra += 1;
                }
            }
            // Note: duplicates between muted and blocked are possible, so check exact equivalence below.
            base.len() + extra
        };
        let same = cur.len() <= expected_len
            && base.iter().all(|(k, &v)| {
                let want = if muted.contains(k) || blocked.contains(k) {
                    0.0
                } else {
                    v
                };
                cur.get(k).is_some_and(|&c| c.to_bits() == want.to_bits())
            })
            && muted
                .iter()
                .chain(blocked)
                .all(|u| cur.get(u).is_some_and(|&c| c == 0.0))
            && cur
                .keys()
                .all(|k| base.contains_key(k) || muted.contains(k) || blocked.contains(k));
        if same {
            return;
        }
        cur.clear();
        for (k, &v) in base {
            cur.insert(k.clone(), v);
        }
        for u in muted.iter().chain(blocked) {
            cur.insert(u.clone(), 0.0);
        }
    }

    /// Edits one of our messages (text only; its attachment and preview stay).
    pub fn edit(&self, seq: u64, dm: bool, text: &str) {
        let text = crate::community::clean(text, crate::community::MAX_TEXT);
        let Some(l) = self.state.lock().unwrap().line(seq, dm).cloned() else {
            return;
        };
        if text.is_empty() && l.file.is_none() {
            return self.delete(seq, dm);
        }
        let name = self.sh.profile.lock().unwrap().name.clone();
        let sealed = crate::community::seal_msg(
            &self.sh.key,
            &name,
            &text,
            l.file.as_ref(),
            l.embed.as_ref(),
        );
        self.sh
            .write(serde_json::json!({ "op": "edit", "seq": seq, "dm": dm, "sealed": sealed }));
    }

    pub fn delete(&self, seq: u64, dm: bool) {
        self.sh
            .write(serde_json::json!({ "op": "del", "seq": seq, "dm": dm }));
    }

    /// Adds our reaction, or takes it back if it is there.
    pub fn react(&self, seq: u64, dm: bool, emoji: &str) {
        self.sh
            .write(serde_json::json!({ "op": "react", "seq": seq, "dm": dm, "e": emoji }));
    }

    /// "add" | "accept" | "decline" | "remove" | "block" | "unblock" someone.
    pub fn friend(&self, action: &str, uid: &str) {
        self.sh
            .write(serde_json::json!({ "op": "friend", "a": action, "uid": uid }));
    }

    /// Host only: silences someone's voice for everyone (or gives it back).
    pub fn server_mute(&self, uid: &str, on: bool) {
        self.sh
            .write(serde_json::json!({ "op": "smute", "uid": uid, "on": on }));
    }

    /// Host only: kicks someone out of the server.
    pub fn kick(&self, uid: &str) {
        self.sh
            .write(serde_json::json!({ "op": "kick", "uid": uid }));
    }

    /// Host only: bans (or unbans) someone from the server.
    pub fn ban(&self, uid: &str, on: bool) {
        self.sh
            .write(serde_json::json!({ "op": "ban", "uid": uid, "on": on }));
    }

    /// Downloads an attachment into the local cache (once) via a single bounded worker thread.
    pub fn fetch(&self, f: &crate::files::FileRef) {
        // Our own finished upload shares the id: it still gets downloaded (and previewed).
        {
            let mut prog = self.sh.files.progress.lock().unwrap();
            if prog.get(&f.id).is_some_and(|p| !p.upload) {
                return;
            }
            prog.insert(
                f.id.clone(),
                crate::files::Progress {
                    name: f.name.clone(),
                    ..Default::default()
                },
            );
        }
        let tx = {
            let mut slot = self.sh.fetch_tx.lock().unwrap();
            if slot.is_none() {
                let (tx, rx) = channel::<crate::files::FileRef>();
                let sh = self.sh.clone();
                if std::thread::Builder::new()
                    .name("instscreen-anexo-baixa".into())
                    .spawn(move || {
                        while !sh.stop.load(Relaxed) {
                            let f = match rx.recv_timeout(Duration::from_millis(250)) {
                                Ok(f) => f,
                                Err(RecvTimeoutError::Timeout) => continue,
                                Err(RecvTimeoutError::Disconnected) => break,
                            };
                            let r = crate::files::cached(&f)
                                .map(Ok)
                                .unwrap_or_else(|| {
                                    let _one = sh.files.gate.lock().unwrap();
                                    sh.files
                                        .download(&*sh, &f)
                                        .and_then(|d| crate::files::save_cache(&f, &d))
                                })
                                .map(|path| (crate::thumb::decode(&path, f.is_image()), path));
                            let mut all = sh.files.progress.lock().unwrap();
                            let p = all.entry(f.id.clone()).or_default();
                            match r {
                                Ok((thumb, path)) => {
                                    p.done = 1.0;
                                    p.thumb = thumb.map(Arc::new);
                                    p.path = Some(path);
                                }
                                Err(e) => p.error = Some(e),
                            }
                            drop(all);
                            (sh.repaint)();
                        }
                    })
                    .is_ok()
                {
                    *slot = Some(tx);
                }
            }
            slot.clone()
        };
        if let Some(tx) = tx {
            let _ = tx.send(f.clone());
        }
    }

    /// Uploads and downloads by file id (uploads that failed early: by "local:<path>").
    pub fn transfers(&self) -> std::collections::HashMap<String, crate::files::Progress> {
        self.sh.files.progress.lock().unwrap().clone()
    }

    /// Forget a failed transfer (so it can be retried or dismissed).
    pub fn forget(&self, id: &str) {
        self.sh.files.progress.lock().unwrap().remove(id);
    }

    /// Our screen shares (link, people watching), shown on our card while we are in a voice channel.
    pub fn set_stream(&self, links: Vec<(String, u32)>) {
        let mut cur = self.sh.stream.lock().unwrap();
        if *cur != links {
            *cur = links;
        }
    }
}

/// Reads a file of up to `max` bytes on its own thread, uploads it, then hands its reference
/// to `then`. Errors land on the upload's progress entry.
fn upload_file(
    sh: &Arc<Shared>,
    path: std::path::PathBuf,
    max: u64,
    then: impl FnOnce(&Shared, crate::files::FileRef) + Send + 'static,
) {
    let sh = sh.clone();
    let _ = std::thread::Builder::new()
        .name("instscreen-anexo-envio".into())
        .spawn(move || {
            // Right after joining (our picture): wait until the host answered.
            let t = Instant::now();
            while sh.target.lock().unwrap().is_none() && t.elapsed() < Duration::from_secs(30) {
                if sh.stop.load(Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "arquivo".into());
            let data = match std::fs::metadata(&path) {
                Ok(m) if m.len() > max => {
                    Err(format!("Arquivo maior que {} MB.", max / (1024 * 1024)))
                }
                Ok(_) => {
                    std::fs::read(&path).map_err(|e| format!("Não deu para ler o arquivo: {e}"))
                }
                Err(e) => Err(format!("Não deu para ler o arquivo: {e}")),
            };
            match data {
                Ok(d) => {
                    if let Ok(f) = sh.files.upload(&*sh, &d, &name) {
                        then(&sh, f);
                    }
                }
                Err(e) => {
                    sh.files.progress.lock().unwrap().insert(
                        format!("local:{}", path.display()),
                        crate::files::Progress {
                            name,
                            upload: true,
                            error: Some(e),
                            ..Default::default()
                        },
                    );
                }
            }
            (sh.repaint)();
        });
}

impl Drop for Voice {
    fn drop(&mut self) {
        // Don't join: signaling can block for seconds and this runs on the UI thread.
        self.stop.store(true, Relaxed);
        self.sh.fetch_tx.lock().unwrap().take();
        self.threads.clear();
        self.sh.stop_mic();
    }
}

impl crate::files::Conn for Shared {
    fn request(&self, v: &serde_json::Value) {
        Shared::request(self, v);
    }
    fn send(&self, kind: u8, payload: &[u8]) {
        if let Some(t) = self.target.lock().unwrap().as_ref() {
            let mut p = header(kind, &t.room);
            p.extend_from_slice(payload);
            let _ = t.sock.send_to(&p, t.addr);
        }
    }
    fn key(&self) -> [u8; 32] {
        self.key
    }
    fn stopped(&self) -> bool {
        self.stop.load(Relaxed)
    }
}

impl Shared {
    /// Posts a message (text and/or attachment); it is resent until the host has it.
    fn post(&self, to: &Dest, text: &str, file: Option<&crate::files::FileRef>) {
        self.post_full(to, text, file, None);
    }

    fn post_full(
        &self,
        to: &Dest,
        text: &str,
        file: Option<&crate::files::FileRef>,
        embed: Option<&crate::preview::Embed>,
    ) {
        let text = crate::community::clean(text, crate::community::MAX_TEXT);
        if text.is_empty() && file.is_none() && embed.is_none() {
            return;
        }
        let name = self.profile.lock().unwrap().name.clone();
        let sealed = crate::community::seal_msg(&self.key, &name, &text, file, embed);
        self.write(match to {
            Dest::Ch(ch) => serde_json::json!({ "op": "post", "ch": ch, "sealed": sealed }),
            Dest::Dm(uid) => serde_json::json!({ "op": "post", "to": uid, "sealed": sealed }),
        });
    }

    /// A write to the history (post, edit, delete, reaction): signed, numbered, and resent
    /// every second until it shows up in the history (the host keeps it once).
    fn write(&self, mut req: serde_json::Value) {
        req["cid"] = (rand::random::<u64>() | 1).into();
        req["auth"] = self.auth.clone().into();
        self.request(&req);
        self.outbox.lock().unwrap().push((Instant::now(), req));
    }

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
    playback: Option<&Playback>,
) -> Result<()> {
    let Link::Internet { token, .. } = link else {
        unreachable!()
    };
    let (room, key, ssrc) = (room_id(token), room_key(token), rand::random::<u32>());
    let v4 = UdpSocket::bind(("0.0.0.0", 0))?;
    crate::rtc::tune_udp_socket(&v4, 256 * 1024);
    let v4 = Arc::new(v4);
    let v6 = UdpSocket::bind(("::", 0)).ok().map(|s| {
        crate::rtc::tune_udp_socket(&s, 256 * 1024);
        Arc::new(s)
    });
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
    let (tx, rx) = channel::<(crate::rtc::PacketBuf, SocketAddr)>();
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
    let cipher = Cipher::new(&key);
    let target = Arc::new(Target {
        sock: sock.clone(),
        addr,
        room,
        cipher: cipher.clone(),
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
    let mut plain_buf: Vec<u8> = Vec::with_capacity(1400);
    let mut tick = 0u32;
    let mut was_echo = false;
    while !sh.stop.load(Relaxed) {
        if sh.flush_playback.swap(false, Relaxed) {
            if let Some(pb) = playback {
                for p in &peers {
                    pb.remove(p.ssrc);
                }
                pb.remove(ssrc);
            }
            peers.clear();
        }
        let now_echo = sh.echo.load(Relaxed);
        if was_echo && !now_echo {
            peers.retain(|p| p.ssrc != ssrc);
            if let Some(pb) = playback {
                pb.remove(ssrc);
            }
        }
        was_echo = now_echo;
        if last_tick.elapsed() >= Duration::from_secs(1) {
            last_tick = Instant::now();
            tick += 1;
            let (vc, have, latest, dm_have, dl, unknown) = {
                let s = sh.state.lock().unwrap();
                let r = &s.rel;
                let unknown: Vec<String> = [&r.fr, &r.inc, &r.out, &r.bl]
                    .into_iter()
                    .flatten()
                    .filter(|u| {
                        !s.names.contains_key(*u) && !s.members.iter().any(|m| m.uid == **u)
                    })
                    .take(10)
                    .cloned()
                    .collect();
                (
                    s.voice_ch,
                    s.have,
                    s.server.as_ref().map(|i| i.latest).unwrap_or(0),
                    s.dm_have,
                    s.dl,
                    unknown,
                )
            };
            // The profile (bio, picture) rides every 5th hello, and right after it changes.
            let p = sh.profile.lock().unwrap().clone();
            let fresh = sh.profile_new.swap(false, Relaxed);
            let streams: Vec<(String, u32)> = match vc {
                Some(_) => sh.stream.lock().unwrap().iter().take(3).cloned().collect(),
                None => vec![],
            };
            let mut hello = serde_json::json!({
                "name": p.name, "uid": crate::community::uid(&sh.auth), "muted": sh.muted.load(Relaxed),
                "vc": vc, "st": p.st, "stream": streams.first().map(|s| &s.0), "ss": streams,
            });
            if fresh || tick % 5 == 1 {
                hello["bio"] = p.bio.clone().into();
                hello["av"] = serde_json::json!(p.av);
            }
            // Signs us in first (the host forwards our hello only once it knows which id this
            // address is) and fetches friends and blocks.
            if fresh || tick % 3 == 1 {
                sh.request(&serde_json::json!({ "op": "hi", "auth": sh.auth, "name": p.name }));
            }
            let mut plain = ssrc.to_be_bytes().to_vec();
            plain.extend(hello.to_string().bytes());
            target.send(HELLO, &plain);
            {
                let mut out = sh.outbox.lock().unwrap();
                // Bounded retry windows so rejected/dropped ops never spin forever.
                out.retain(|(t, r)| match r["op"].as_str() {
                    Some("post") => t.elapsed() < Duration::from_secs(120),
                    Some("friend" | "smute" | "kick" | "ban") => {
                        t.elapsed() < Duration::from_secs(8)
                    }
                    _ => t.elapsed() < Duration::from_secs(30),
                });
                for (_, req) in out.iter() {
                    sh.request(req);
                }
            }
            if have < latest {
                sh.request(&serde_json::json!({ "op": "sync", "from": have }));
            }
            if dm_have < dl {
                sh.request(&serde_json::json!({ "op": "dsync", "from": dm_have, "auth": sh.auth }));
            }
            if !unknown.is_empty() && tick % 5 == 3 {
                sh.request(&serde_json::json!({ "op": "names", "uids": unknown, "auth": sh.auth }));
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
            if let Some(pb) = playback {
                for g in gone {
                    pb.remove(g);
                }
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
                if !cipher.open_into(&p[HEADER..], &mut plain_buf) {
                    continue;
                }
                let Ok(v) = serde_json::from_slice::<serde_json::Value>(&plain_buf) else {
                    continue;
                };
                if sh.files.on_res(&v) {
                    continue;
                }
                on_reply(sh, &key, v);
                (sh.repaint)();
            }
            FDATA => sh.files.on_data_with(&cipher, &p[HEADER..]),
            kind @ (VOICE | ECHO | HELLO | BYE) => {
                if !cipher.open_into(&p[HEADER..], &mut plain_buf) || plain_buf.len() < 4 {
                    continue;
                }
                let from = u32::from_be_bytes(plain_buf[..4].try_into().unwrap());
                let body = &plain_buf[4..];
                match kind {
                    HELLO => {
                        let Ok(j) = serde_json::from_slice::<serde_json::Value>(body) else {
                            continue;
                        };
                        on_hello(sh, from, &j);
                        (sh.repaint)();
                    }
                    BYE => {
                        sh.state.lock().unwrap().members.retain(|m| m.ssrc != from);
                        peers.retain(|p| p.ssrc != from);
                        if let Some(pb) = playback {
                            pb.remove(from);
                        }
                        (sh.repaint)();
                    }
                    _ => {
                        if body.len() < 4 {
                            continue;
                        }
                        let seq = u32::from_be_bytes(body[..4].try_into().unwrap());
                        // Only voices from our own voice channel (and our own echo test), at
                        // the volume we chose for that person (never play server-muted peers).
                        let gain = {
                            let s = sh.state.lock().unwrap();
                            let m = s.members.iter().find(|m| m.ssrc == from);
                            match (s.voice_ch, m) {
                                (None, _) => None,
                                _ if from == ssrc => Some(1.0),
                                (vc, Some(m)) if m.vc == vc && !s.smute.contains(&m.uid) => Some(
                                    sh.gains.lock().unwrap().get(&m.uid).copied().unwrap_or(1.0),
                                ),
                                _ => None,
                            }
                        };
                        let Some(gain) = gain else {
                            continue;
                        };
                        let i = match peers.iter().position(|p| p.ssrc == from) {
                            Some(i) => i,
                            None => {
                                peers.push(Peer::new(from)?);
                                peers.len() - 1
                            }
                        };
                        let mut speaking = false;
                        for f in peers[i].receive(seq, &body[4..]).chunks_exact(FRAME) {
                            stereo.clear();
                            stereo.extend(f.iter().flat_map(|x| [*x * gain, *x * gain]));
                            speaking |= rms(f) > SPEAKING_RMS;
                            if let Some(pb) = playback {
                                pb.push_from(from, &stereo);
                            }
                        }
                        if speaking {
                            let mut rep = false;
                            {
                                let mut s = sh.state.lock().unwrap();
                                if let Some(m) = s.members.iter_mut().find(|m| m.ssrc == from) {
                                    if !m.speaking() {
                                        rep = true;
                                    }
                                    m.last_voice = Some(Instant::now());
                                } else if from == ssrc && !s.me_speaking {
                                    s.me_speaking = true; // echo test
                                    rep = true;
                                }
                            }
                            if rep {
                                (sh.repaint)();
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Someone's presence: name, voice channel, screen shares, profile.
fn on_hello(sh: &Shared, from: u32, j: &serde_json::Value) {
    let text = |k: &str, max: usize| -> String {
        crate::community::clean(&j[k].as_str().unwrap_or("").replace('\n', " "), max)
    };
    let name = match text("name", 24) {
        n if n.is_empty() => "Amigo".to_string(),
        n => n,
    };
    let uid = j["uid"]
        .as_str()
        .filter(|u| crate::community::is_uid(u))
        .unwrap_or("")
        .to_string();
    // Only links we can open as a stream get a button.
    let link_ok = |l: &str| l.len() < 300 && crate::viewer::parse_link(l).is_ok();
    let mut streams: Vec<(String, u32)> = j["ss"]
        .as_array()
        .into_iter()
        .flatten()
        .take(3)
        .filter_map(|s| {
            let l = s[0].as_str().filter(|l| link_ok(l))?;
            Some((l.to_string(), s[1].as_u64().unwrap_or(0).min(99) as u32))
        })
        .collect();
    if streams.is_empty() {
        // An older app: one link, no audience count.
        streams.extend(
            j["stream"]
                .as_str()
                .filter(|l| link_ok(l))
                .map(|l| (l.to_string(), 0)),
        );
    }
    let st = match j["st"].as_str() {
        Some(s @ ("idle" | "dnd" | "inv")) => s.to_string(),
        _ => "on".to_string(),
    };
    let mut s = sh.state.lock().unwrap();
    if !uid.is_empty() {
        Arc::make_mut(&mut s.names).insert(uid.clone(), name.clone());
    }
    let i = match s.members.iter().position(|m| m.ssrc == from) {
        Some(i) => i,
        None => {
            s.members.push(Member {
                ssrc: from,
                ..Default::default()
            });
            s.members.len() - 1
        }
    };
    let m = &mut s.members[i];
    (m.name, m.uid, m.streams, m.st) = (name, uid, streams, st);
    m.muted = j["muted"].as_bool().unwrap_or(false);
    m.vc = j["vc"].as_u64().map(|c| c as u32);
    m.seen = Instant::now();
    // Bio and picture come every few hellos; between them, keep what we have.
    if j.get("bio").is_some() {
        m.bio = text("bio", MAX_BIO);
        m.av = serde_json::from_value::<crate::files::FileRef>(j["av"].clone())
            .ok()
            .filter(|f| f.fid().is_some() && f.is_image() && f.size <= 2 * 1024 * 1024);
    }
}

/// A reply from the host (sealed text side).
fn on_reply(sh: &Shared, key: &[u8; 32], v: serde_json::Value) {
    let mut s = sh.state.lock().unwrap();
    let dsync = |s: &State| {
        sh.request(&serde_json::json!({ "op": "dsync", "from": s.dm_have, "auth": sh.auth }))
    };
    match v["op"].as_str() {
        Some("state") => {
            if let Ok(info) = serde_json::from_value::<ServerInfo>(v) {
                if info.latest > s.have {
                    sh.request(&serde_json::json!({ "op": "sync", "from": s.have }));
                }
                s.dl = info.dl;
                if info.dl > s.dm_have {
                    dsync(&s);
                }
                // Our voice channel was deleted: leave voice.
                if s.voice_ch
                    .is_some_and(|c| !info.channels.iter().any(|x| x.id == c && x.voice))
                {
                    s.voice_ch = None;
                    s.voice_since = None;
                    sh.in_vc.store(false, Relaxed);
                    sh.stop_mic();
                }
                s.server = Some(info);
            }
        }
        Some(op @ ("msgs" | "dms")) => {
            let items: Vec<Msg> = serde_json::from_value(v["items"].clone()).unwrap_or_default();
            // Our writes that made it into the history leave the outbox.
            let mine: Vec<u64> = items
                .iter()
                .filter(|m| m.uid == s.uid)
                .map(|m| m.cid)
                .collect();
            sh.outbox
                .lock()
                .unwrap()
                .retain(|(_, r)| !mine.contains(&r["cid"].as_u64().unwrap_or(0)));
            if op == "dms" {
                s.add_dms(key, items, v["upto"].as_u64().unwrap_or(0));
                if s.dm_have < s.dl {
                    dsync(&s);
                }
            } else {
                let prev_have = s.have;
                let fresh = s.add(key, items, v["upto"].as_u64().unwrap_or(0));
                let latest = s.server.as_ref().map(|i| i.latest).unwrap_or(0);
                if (fresh > 0 || s.have > prev_have) && s.have < latest {
                    sh.request(&serde_json::json!({ "op": "sync", "from": s.have }));
                }
            }
        }
        Some("dl") => {
            s.dl = s.dl.max(v["latest"].as_u64().unwrap_or(0));
            if s.dl > s.dm_have {
                dsync(&s);
            }
        }
        Some("me") => {
            if let Ok(r) = serde_json::from_value(v) {
                s.rel = r;
                sh.outbox
                    .lock()
                    .unwrap()
                    .retain(|(_, req)| req["op"] != "friend");
            }
        }
        Some("mod") => {
            s.owner = v["owner"].as_str().unwrap_or("").to_string();
            s.smute = serde_json::from_value(v["smute"].clone()).unwrap_or_default();
            s.banned = serde_json::from_value(v["banned"].clone()).unwrap_or_default();
            sh.smuted.store(s.smute.contains(&s.uid), Relaxed);
            sh.outbox
                .lock()
                .unwrap()
                .retain(|(_, req)| !matches!(req["op"].as_str(), Some("smute" | "ban" | "kick")));
        }
        Some("kicked" | "banned") => {
            let why = crate::community::clean(
                v["why"].as_str().unwrap_or("Você foi removido deste servidor."),
                120,
            );
            s.phase = Phase::Ended(why);
            s.voice_ch = None;
            s.voice_since = None;
            sh.in_vc.store(false, Relaxed);
            sh.stop_mic();
            sh.stop.store(true, Relaxed);
        }
        Some("names") => {
            if let Some(items) = v["items"].as_object() {
                let names = Arc::make_mut(&mut s.names);
                for (u, n) in items {
                    if let (true, Some(n)) = (crate::community::is_uid(u), n.as_str()) {
                        names.insert(u.clone(), crate::community::clean(n, 24));
                    }
                }
            }
        }
        Some("refused") => {
            let cid = v["cid"].as_u64().unwrap_or(0);
            sh.outbox
                .lock()
                .unwrap()
                .retain(|(_, r)| r["cid"].as_u64() != Some(cid));
            let why =
                crate::community::clean(v["why"].as_str().unwrap_or("Não foi entregue."), 120);
            s.refused.push(why);
        }
        _ => {}
    }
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

/// One remote speaker: its decoder, sequence tracking, and reusable scratch buffers (zero alloc/pkt).
struct Peer {
    ssrc: u32,
    dec: rusty_opus::OpusDecoder,
    next: Option<u32>,
    /// Reusable single-frame decode scratch buffer.
    buf: Vec<f32>,
    /// Flat PCM output buffer (multiple of `FRAME`) populated by `receive`.
    out: Vec<f32>,
}

impl Peer {
    fn new(ssrc: u32) -> Result<Self> {
        Ok(Self {
            ssrc,
            dec: rusty_opus::OpusDecoder::new(RATE as i32, 1)
                .map_err(|e| anyhow!("opus: {e:?}"))?,
            next: None,
            buf: vec![0f32; FRAME],
            out: Vec::with_capacity(FRAME * 4),
        })
    }

    /// Decodes one packet, concealing up to 3 lost ones before it (PLC, then FEC for the last).
    /// Returns decoded mono frames concatenated in `out` (empty for a late or duplicate packet).
    fn receive(&mut self, seq: u32, packet: &[u8]) -> &[f32] {
        self.out.clear();
        let gap = match self.next {
            // Behind us: late or duplicate, unless it's far behind (the sender restarted).
            Some(n) if seq.wrapping_sub(n) > u32::MAX / 2 && n.wrapping_sub(seq) < 1000 => {
                return &self.out;
            }
            Some(n) if seq.wrapping_sub(n) <= u32::MAX / 2 => seq.wrapping_sub(n),
            _ => 0,
        };
        self.next = Some(seq.wrapping_add(1));
        if (1..=3).contains(&gap) {
            for _ in 0..gap - 1 {
                if let Ok(n) = self.dec.decode(&[], FRAME, &mut self.buf) {
                    self.out.extend_from_slice(&self.buf[..n]);
                }
            }
            if let Ok(n) = self.dec.decode_fec(packet, FRAME, &mut self.buf) {
                self.out.extend_from_slice(&self.buf[..n]);
            }
        }
        if let Ok(n) = self.dec.decode(packet, FRAME, &mut self.buf) {
            self.out.extend_from_slice(&self.buf[..n]);
        }
        &self.out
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

fn ptt_key_down(vk: u32) -> bool {
    if vk == 0 {
        return false;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetAsyncKeyState(vkey: i32) -> i16;
    }
    unsafe { (GetAsyncKeyState(vk as i32) as u16) & 0x8000 != 0 }
}

/// Encodes 10 ms frames from `pcm` with gain, noise gate (VAD + 300 ms hangover), and optional
/// Push-to-Talk. Skips encoding and network sends during silence (cuts host upload ~70–90%).
struct Sender {
    enc: rusty_opus::OpusEncoder,
    packet: Vec<u8>,
    plain: Vec<u8>,
    wire: Vec<u8>,
    scaled: Vec<f32>,
    /// Remaining 10 ms hangover frames after voice drops below the noise gate threshold.
    hangover: u8,
    /// Cached speaking state so we only acquire `sh.state` when the indicator actually flips.
    was_speaking: bool,
}

impl Sender {
    fn frame(&mut self, sh: &Shared, frame: &[f32]) -> Result<()> {
        let in_vc = sh.in_vc.load(Relaxed);
        let muted = sh.muted.load(Relaxed) || sh.smuted.load(Relaxed);
        let gain = f32::from_bits(sh.input_gain.load(Relaxed));
        let pcm: &[f32] = if (gain - 1.0).abs() > 0.01 {
            self.scaled.clear();
            self.scaled
                .extend(frame.iter().map(|&x| (x * gain).clamp(-1.0, 1.0)));
            &self.scaled
        } else {
            frame
        };
        let level = rms(pcm);
        sh.mic_level.store(level.to_bits(), Relaxed);

        let ptt_on = sh.ptt_mode.load(Relaxed);
        let gate_open = if ptt_on {
            let down = ptt_key_down(sh.ptt_vk.load(Relaxed));
            if down {
                self.hangover = 15; // 150 ms release tail after releasing PTT key
                true
            } else if self.hangover > 0 {
                self.hangover -= 1;
                true
            } else {
                false
            }
        } else {
            let thr = f32::from_bits(sh.vad_threshold.load(Relaxed));
            if thr <= 0.0 {
                true
            } else if level >= thr {
                self.hangover = 30; // 300 ms smooth hangover so word endings never clip
                true
            } else if self.hangover > 0 {
                self.hangover -= 1;
                true
            } else {
                false
            }
        };

        let speaking = in_vc && !muted && gate_open && (ptt_on || level > SPEAKING_RMS);
        if speaking != self.was_speaking {
            self.was_speaking = speaking;
            let mut s = sh.state.lock().unwrap();
            if s.me_speaking != speaking {
                s.me_speaking = speaking;
                drop(s);
                (sh.repaint)();
            }
        }
        if muted || !in_vc || !gate_open {
            return Ok(());
        }
        let Some(t) = sh.target.lock().unwrap().clone() else {
            return Ok(());
        };
        let len = self
            .enc
            .encode(pcm, FRAME, &mut self.packet)
            .map_err(|e| anyhow!("opus: {e:?}"))?;
        self.plain.clear();
        self.plain.extend_from_slice(&t.ssrc.to_be_bytes());
        self.plain
            .extend_from_slice(&sh.seq.fetch_add(1, Relaxed).to_be_bytes());
        self.plain.extend_from_slice(&self.packet[..len]);
        t.send_into(
            if sh.echo.load(Relaxed) { ECHO } else { VOICE },
            &self.plain,
            &mut self.wire,
        );
        Ok(())
    }
}

fn mic_loop(sh: &Shared, mic: Mic, mic_stop: &AtomicBool) -> Result<()> {
    let _timer = crate::prio::HighResTimer::acquire();
    let stopped = || sh.stop.load(Relaxed) || mic_stop.load(Relaxed);
    let mut tx = Sender {
        enc: encoder()?,
        packet: vec![0u8; 1500],
        plain: Vec::with_capacity(512),
        wire: Vec::with_capacity(512),
        scaled: Vec::with_capacity(FRAME),
        hangover: 0,
        was_speaking: false,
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
    let _com = ComGuard::init();
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        // The chosen mic, else the one people pick for calls in Windows sound settings, else the default.
        let dev =
            crate::audio::open_device(&en, &crate::audio::MIC_DEVICE, eCapture, eCommunications)
                .or_else(|_| en.GetDefaultAudioEndpoint(eCapture, eConsole))
                .context("nenhum microfone encontrado")?;
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let event = Event(CreateEventW(None, false, false, None)?);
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
        client.SetEventHandle(event.0)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let mut mono: Vec<f32> = Vec::with_capacity(FRAME * 8);
        while !stopped() {
            let _ = WaitForSingleObject(event.0, 20);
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
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(what: &str, ok: impl Fn() -> bool) {
        let t = Instant::now();
        while !ok() {
            assert!(t.elapsed() < Duration::from_secs(15), "timeout: {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A real host and two members on this PC: presence with checked ids, DMs, reactions,
    /// edits, deletes, friends, blocks and server mute, all through the wire.
    #[test]
    fn social_end_to_end() {
        let com = Arc::new(Mutex::new(crate::community::Community::default()));
        // A broker nobody answers: members join directly, like the host's own app.
        let host =
            VoiceHost::start(47950, vec!["wss://127.0.0.1:9/mqtt".into()], com.clone()).unwrap();
        let (code, local) = (host.code(), host.local_addr());
        let join = |name: &str, auth: &str| {
            let out: Speaker = Box::new(|_| {});
            Voice::join(
                &code,
                name,
                auth,
                vec![],
                Some(local),
                Mic::Tone,
                1.0,
                Arc::new(|| {}),
                Some(out),
            )
            .unwrap()
        };
        let (a, b) = (
            join("Ana", "ana-secret-long-enough-1"),
            join("Bia", "bia-secret-long-enough-1"),
        );
        let (au, bu) = (a.state().uid, b.state().uid);
        com.lock().unwrap().owner = au.clone();
        wait("each sees the other, with the id the host checked", || {
            a.state()
                .members
                .iter()
                .any(|m| m.uid == bu && m.name == "Bia")
                && b.state().members.iter().any(|m| m.uid == au)
        });
        b.set_profile(Profile {
            name: "Bia Nova".into(),
            bio: "oi, eu sou a Bia".into(),
            av: None,
            st: "dnd".into(),
        });
        wait("new nick, bio and status", || {
            a.state()
                .members
                .iter()
                .any(|m| m.name == "Bia Nova" && m.bio == "oi, eu sou a Bia" && m.st == "dnd")
        });

        // Direct messages: only the two of them, then a reaction, an edit, a delete.
        a.post(&Dest::Dm(bu.clone()), "só pra você");
        wait("DM arrives", || {
            b.state()
                .dms
                .iter()
                .any(|l| l.text == "só pra você" && l.uid == au)
        });
        assert!(b.state().msgs.is_empty(), "never in a channel");
        let seq = b.state().dms[0].seq;
        b.react(seq, true, "👍");
        wait("DM reaction", || {
            a.state().dms[0].reacts == vec![("👍".to_string(), vec![bu.clone()])]
        });
        a.edit(seq, true, "editado");
        wait("DM edit", || {
            b.state().dms[0].text == "editado" && b.state().dms[0].edited
        });
        a.delete(seq, true);
        wait("DM delete", || {
            b.state().dms.is_empty() && a.state().dms.is_empty()
        });

        // A channel message: someone else can't edit it; its author can.
        a.post(&Dest::Ch(1), "no canal");
        wait("channel message", || {
            b.state().msgs.iter().any(|l| l.text == "no canal")
        });
        let seq = b.state().msgs[0].seq;
        b.edit(seq, false, "hackeado");
        b.react(seq, false, "🔥");
        wait("reaction", || a.state().msgs[0].reacts.len() == 1);
        assert_eq!(a.state().msgs[0].text, "no canal", "only the author edits");
        a.edit(seq, false, "no canal (corrigido)");
        wait("edit", || b.state().msgs[0].text == "no canal (corrigido)");
        b.react(seq, false, "🔥");
        wait("reaction taken back", || {
            a.state().msgs[0].reacts.is_empty()
        });
        a.delete(seq, false);
        wait("delete", || {
            b.state().msgs.is_empty() && b.state().deleted.contains(&seq)
        });

        // Friends, then a block: no friendship, no DMs.
        a.friend("add", &bu);
        wait("request", || b.state().rel.inc == vec![au.clone()]);
        b.friend("accept", &au);
        wait("friends", || a.state().rel.fr == vec![bu.clone()]);
        b.friend("block", &au);
        wait("blocked", || {
            a.state().rel.fr.is_empty() && b.state().rel.bl == vec![au.clone()]
        });
        a.post(&Dest::Dm(bu.clone()), "oi?");
        wait("DM refused", || a.state().refused.len() == 1);
        assert!(b.state().dms.is_empty());

        // Server mute: only the host's id can.
        b.server_mute(&au, true);
        a.server_mute(&bu, true);
        wait("server-muted", || b.state().smute == vec![bu.clone()]);
        assert!(!com.lock().unwrap().smute.contains(&au));
    }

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
        let mut count = |seq: u32| peer.receive(seq, &packets[seq as usize]).len() / FRAME;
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
        assert_eq!(last.len(), FRAME);
        assert!(rms(last) > 0.05, "tone survives the codec");
    }
}
