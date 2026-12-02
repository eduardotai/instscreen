//! A hosted server: name, text/voice channels and the message history. It lives on the host's PC
//! (%APPDATA%\instScreen\servidor.json) and keeps the same invite code across restarts.
//! The host is the authority: it numbers every message (`seq`) and friends pull what they miss.
//!
//! End-to-end encrypted text: each message (author name + text) is sealed by its author's app
//! with the room key; this store only ever holds the sealed box plus routing data (channel, author
//! id, time). The room token, from which the key derives, is kept on disk protected by Windows
//! DPAPI (only this Windows account can read it).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

use crate::session::{Room, random_id};

/// Characters a person can type in one message.
pub const MAX_TEXT: usize = 450;
/// Hex chars of one sealed message: one message always fits in one UDP packet.
const MAX_SEALED: usize = 1100;
const MAX_CHANNELS: usize = 20;
const MAX_NAME: usize = 24;
/// JSON bytes of messages per sync reply (one packet).
const SYNC_BUDGET: usize = 900;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Channel {
    pub id: u32,
    pub name: String,
    pub voice: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Msg {
    pub seq: u64,
    pub ch: u32,
    /// Stable id of the author (from their local key), or "discord:<id>" for imported history.
    pub uid: String,
    /// Unix seconds.
    pub ts: u64,
    /// Author's own id for this message: lets a resend be recognized.
    #[serde(default)]
    pub cid: u64,
    /// hex(AES-256-GCM(room key, {"n": name, "t": text})). Empty once deleted.
    pub sealed: String,
    /// Direct message: the recipient's id (DMs live in their own log, `dms`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub to: String,
    /// "" a message; "edit" | "del" | "react": a change to message `re` (same log).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub k: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub re: u64,
    /// Reaction emoji (one of REACTIONS).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub e: String,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// The reactions people can add to a message.
pub const REACTIONS: [&str; 8] = ["👍", "❤️", "😂", "😮", "😢", "🔥", "🎉", "👀"];
/// Friends, requests in and out, people blocked (each list capped so one reply fits a packet).
const MAX_FRIENDS: usize = 40;
const MAX_REQUESTS: usize = 10;
const MAX_BLOCKED: usize = 20;

/// One person's friends and blocks, as the host keeps them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rel {
    pub fr: Vec<String>,
    #[serde(rename = "in")]
    pub inc: Vec<String>,
    pub out: Vec<String>,
    pub bl: Vec<String>,
}

/// Who a reply goes to.
#[derive(Clone, Debug, PartialEq)]
pub enum To {
    All,
    /// Only the member who asked.
    Me,
    /// Every app signed in as this id.
    Uid(String),
}

/// A public id (12 hex chars).
pub fn is_uid(s: &str) -> bool {
    s.len() == 12 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Community {
    pub id: String,
    /// In memory only; on disk it is `token_dpapi`.
    #[serde(skip)]
    pub token: String,
    token_dpapi: String,
    pub name: String,
    pub channels: Vec<Channel>,
    pub msgs: Vec<Msg>,
    /// Direct messages: their own log and seq, each one only sent to its two people.
    pub dms: Vec<Msg>,
    /// The host's id: the only one who can server-mute, kick, or ban.
    pub owner: String,
    /// Server-muted ids: the host drops their voice.
    pub smute: Vec<String>,
    /// Server-banned ids: host rejects their packets and connections.
    pub banned: Vec<String>,
    /// Monotonic channel log sequence (never rolls back when a channel is deleted).
    pub next_seq: u64,
    /// Monotonic channel id (never reuses a deleted channel's id).
    pub next_ch: u32,
    /// Friends and blocks, by id.
    pub rels: std::collections::HashMap<String, Rel>,
    /// Last name each id used.
    pub names: std::collections::HashMap<String, String>,
    /// Post budget per author (uid -> tokens, last refill): memory only.
    #[serde(skip)]
    budget: std::collections::HashMap<String, (f32, std::time::Instant)>,
    /// Changed since the last save (voice_host.rs saves it off the voice thread).
    #[serde(skip)]
    pub dirty: bool,
}

impl Default for Community {
    fn default() -> Self {
        Self {
            id: random_id(10),
            token: random_id(22),
            token_dpapi: String::new(),
            name: "Meu servidor".into(),
            channels: vec![
                Channel {
                    id: 1,
                    name: "geral".into(),
                    voice: false,
                },
                Channel {
                    id: 2,
                    name: "Voz".into(),
                    voice: true,
                },
            ],
            msgs: vec![],
            dms: vec![],
            owner: String::new(),
            smute: vec![],
            banned: vec![],
            next_seq: 0,
            next_ch: 2,
            rels: Default::default(),
            names: Default::default(),
            budget: Default::default(),
            dirty: false,
        }
    }
}

pub fn clean(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn hex(b: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(b.len() * 2);
    for &x in b {
        out.push(LUT[(x >> 4) as usize] as char);
        out.push(LUT[(x & 0x0f) as usize] as char);
    }
    out
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if bytes.len() % 2 != 0 {
        return None;
    }
    let nib = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        out.push((nib(pair[0])? << 4) | nib(pair[1])?);
    }
    Some(out)
}

/// Seals one message for the room. Long text is cut until the box fits one packet.
pub fn seal_text(key: &[u8; 32], name: &str, text: &str) -> String {
    seal_msg(key, name, text, None, None)
}

/// A message with an optional attachment and link preview (all inside the box).
pub fn seal_msg(
    key: &[u8; 32],
    name: &str,
    text: &str,
    file: Option<&crate::files::FileRef>,
    embed: Option<&crate::preview::Embed>,
) -> String {
    let name = clean(name, MAX_NAME);
    let mut text: String = clean(text, MAX_TEXT);
    let file = file.map(|f| crate::files::FileRef {
        name: clean(&f.name.replace('\n', " "), 60),
        ..f.clone()
    });
    let mut embed = embed.cloned();
    loop {
        let mut v = json!({ "n": name, "t": text });
        if let Some(f) = &file {
            v["f"] = json!(f);
        }
        if let Some(e) = &embed {
            v["e"] = json!(e);
        }
        let sealed = hex(&crate::relay::seal(key, v.to_string().as_bytes()));
        if sealed.len() <= MAX_SEALED {
            return sealed;
        }
        // Too big for one packet: shorten the text, then the preview's description and title.
        if !text.is_empty() {
            let keep = text.chars().count() * 9 / 10;
            text = text.chars().take(keep).collect();
            continue;
        }
        let half = |s: &str| s.chars().take(s.chars().count() / 2).collect::<String>();
        match embed.as_mut() {
            Some(e) if !e.d.is_empty() => e.d = half(&e.d),
            Some(e) if !e.ti.is_empty() => e.ti = half(&e.ti),
            Some(e) if !e.s.is_empty() => e.s.clear(),
            Some(_) => embed = None,
            None => return sealed,
        }
    }
}

/// (name, text) of a sealed message, None if it isn't for this room.
#[cfg(test)]
pub fn open_text(key: &[u8; 32], sealed: &str) -> Option<(String, String)> {
    open_msg(key, sealed).map(|o| (o.name, o.text))
}

/// A sealed message, opened.
pub struct Opened {
    pub name: String,
    pub text: String,
    pub file: Option<crate::files::FileRef>,
    pub embed: Option<crate::preview::Embed>,
}

pub fn open_msg(key: &[u8; 32], sealed: &str) -> Option<Opened> {
    let v: Value = serde_json::from_slice(&crate::relay::open(key, &unhex(sealed)?)?).ok()?;
    let name = match clean(v["n"].as_str()?, MAX_NAME) {
        n if n.is_empty() => "Amigo".to_string(),
        n => n,
    };
    // Someone else's box: only a well-formed reference within the limits counts.
    let file = serde_json::from_value::<crate::files::FileRef>(v["f"].clone())
        .ok()
        .filter(|f| f.fid().is_some() && f.size <= crate::files::MAX_FILE)
        .map(|f| crate::files::FileRef {
            name: match clean(&f.name, 60).replace(['/', '\\', ':'], "_") {
                n if n.is_empty() => "arquivo".into(),
                n => n,
            },
            ..f
        });
    let embed = serde_json::from_value::<crate::preview::Embed>(v["e"].clone())
        .ok()
        .and_then(|e| e.sanitized());
    Some(Opened {
        name,
        text: clean(v["t"].as_str()?, MAX_TEXT),
        file,
        embed,
    })
}

/// Public id derived from a person's secret `auth`: others see it, nobody can derive `auth` back.
pub fn uid(auth: &str) -> String {
    hex(&Sha256::digest(format!("instscreen-uid:{auth}").as_bytes())[..6])
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("instScreen").join("servidor.json"))
}

/// Windows DPAPI: encrypt/decrypt with a key only the current Windows user can use.
fn dpapi(data: &[u8], protect: bool) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CryptProtectData, CryptUnprotectData,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        let r = if protect {
            CryptProtectData(&input, None, None, None, None, 0, &mut out)
        } else {
            CryptUnprotectData(&input, None, None, None, None, 0, &mut out)
        };
        r.ok()?;
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        Some(v)
    }
}

impl Community {
    pub fn load() -> Self {
        let p = path();
        let c = p
            .as_ref()
            .and_then(|p| Self::parse(&std::fs::read_to_string(p).ok()?));
        let c = match (c, &p) {
            (Some(c), _) => c,
            (None, Some(p)) if p.exists() => {
                // Unreadable (other Windows account, broken JSON): keep it aside, never overwrite history.
                let aside = p.with_extension(format!("ilegivel-{}.json", now_secs()));
                eprintln!(
                    "[servidor] servidor.json ilegível, guardado em {}",
                    aside.display()
                );
                // shortcut: if the rename fails too (file locked), the next save overwrites it; add a retry if that's ever seen.
                let _ = std::fs::rename(p, &aside);
                Self::default()
            }
            _ => Self::default(),
        };
        c.save();
        c
    }

    fn parse(s: &str) -> Option<Self> {
        let mut c = serde_json::from_str::<Community>(s).ok()?;
        c.token = String::from_utf8(dpapi(&unhex(&c.token_dpapi)?, false)?).ok()?;
        c.next_seq = c
            .next_seq
            .max(c.msgs.last().map(|m| m.seq).unwrap_or(0));
        c.next_ch = c
            .next_ch
            .max(c.channels.iter().map(|ch| ch.id).max().unwrap_or(0));
        Some(c)
    }

    /// Generates a new room token, invalidating the previous invite link.
    pub fn rotate_token(&mut self) {
        self.token = random_id(22);
        self.dirty = true;
        self.save();
    }

    /// shortcut: rewrites the whole file on every change; fine for tens of thousands of
    /// messages, move to an append-only log if a server ever gets bigger.
    pub fn save(&self) {
        if cfg!(test) {
            return; // tests never touch the real server file
        }
        self.clone().save_owned();
    }

    /// Saves an already-owned snapshot without cloning the entire history a second time.
    pub fn save_owned(mut self) {
        if cfg!(test) {
            return; // tests never touch the real server file
        }
        let Some(p) = path() else { return };
        let Some(protected) = dpapi(self.token.as_bytes(), true) else {
            return; // never write the token in clear
        };
        self.token_dpapi = hex(&protected);
        let Ok(bytes) = serde_json::to_vec(&self) else {
            return;
        };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Write-then-rename with unique temp name: a crash or concurrent save never corrupts history.
        let tmp = p.with_extension(format!(
            "json.{}.{}.tmp",
            std::process::id(),
            rand::random::<u32>()
        ));
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }

    pub fn room(&self) -> Room {
        Room {
            id: self.id.clone(),
            token: self.token.clone(),
        }
    }

    pub fn latest(&self) -> u64 {
        self.next_seq
            .max(self.msgs.last().map(|m| m.seq).unwrap_or(0))
    }

    pub fn dlatest(&self) -> u64 {
        self.dms.last().map(|m| m.seq).unwrap_or(0)
    }

    pub fn info(&self) -> Value {
        json!({ "op": "state", "name": self.name, "channels": self.channels, "latest": self.latest(), "dl": self.dlatest() })
    }

    pub fn add_channel(&mut self, name: &str, voice: bool) -> Option<u32> {
        let name = clean(name, MAX_NAME);
        if name.is_empty() || self.channels.len() >= MAX_CHANNELS {
            return None;
        }
        let max_existing = self.channels.iter().map(|c| c.id).max().unwrap_or(0);
        let id = self.next_ch.max(max_existing) + 1;
        self.next_ch = id;
        self.channels.push(Channel { id, name, voice });
        Some(id)
    }

    pub fn remove_channel(&mut self, id: u32) {
        self.next_seq = self.latest();
        self.channels.retain(|c| c.id != id);
        self.msgs.retain(|m| m.ch != id);
    }

    /// Appends a sealed message to a text channel. None if rejected or a resend already kept.
    pub fn append(&mut self, ch: u32, uid: &str, sealed: &str, cid: u64, ts: u64) -> Option<Msg> {
        if !well_formed(sealed) || !self.channels.iter().any(|c| c.id == ch && !c.voice) {
            return None;
        }
        push_seq(
            &mut self.msgs,
            &mut self.next_seq,
            Msg {
                ch,
                uid: uid.to_string(),
                ts,
                cid,
                sealed: sealed.to_string(),
                ..Default::default()
            },
        )
    }

    /// Messages after `from`, as many as fit in one packet, plus `upto` seq reached
    /// (so clients cleanly skip over gaps left by deleted channels).
    pub fn since(&self, from: u64) -> (Vec<Msg>, u64) {
        let start = self.msgs.partition_point(|m| m.seq <= from);
        let mut out = vec![];
        let mut size = 0;
        let mut upto = from;
        let mut truncated = false;
        for m in &self.msgs[start..] {
            size += serde_json::to_string(m).map(|s| s.len()).unwrap_or(0);
            if !out.is_empty() && size > SYNC_BUDGET {
                truncated = true;
                break;
            }
            upto = m.seq;
            out.push(m.clone());
        }
        if !truncated {
            upto = upto.max(self.latest());
        }
        (out, upto)
    }

    /// `me`'s direct messages after `from` (one packet), and the seq the scan reached.
    pub fn dsince(&self, me: &str, from: u64) -> (Vec<Msg>, u64) {
        let start = self.dms.partition_point(|m| m.seq <= from);
        let (mut out, mut size, mut upto) = (vec![], 0, from);
        for m in &self.dms[start..] {
            if m.uid == me || m.to == me {
                size += serde_json::to_string(m).map(|s| s.len()).unwrap_or(0);
                if !out.is_empty() && size > SYNC_BUDGET {
                    break;
                }
                out.push(m.clone());
            }
            upto = m.seq;
        }
        (out, upto)
    }

    fn rel(&mut self, id: &str) -> &mut Rel {
        self.rels.entry(id.to_string()).or_default()
    }

    fn is_blocked(&self, by: &str, who: &str) -> bool {
        self.rels
            .get(by)
            .is_some_and(|r| r.bl.iter().any(|v| v == who))
    }

    /// Someone's friends and blocks, as sent to them.
    fn me(&self, id: &str) -> Value {
        let mut v = json!(self.rels.get(id).cloned().unwrap_or_default());
        v["op"] = "me".into();
        v
    }

    fn mods(&self) -> Value {
        json!({ "op": "mod", "owner": self.owner, "smute": self.smute, "banned": self.banned })
    }

    /// Both people of a DM: there is something new in the DM log.
    fn dm_note(&self, m: &Msg) -> Vec<(To, Value)> {
        let v = json!({ "op": "dl", "latest": self.dlatest() });
        vec![(To::Uid(m.uid.clone()), v.clone()), (To::Uid(m.to.clone()), v)]
    }

    /// No friendship, request or pending request between `a` and `b` any more.
    fn unlink(&mut self, a: &str, b: &str) {
        for (x, y) in [(a, b), (b, a)] {
            let r = self.rel(x);
            r.fr.retain(|v| v != y);
            r.inc.retain(|v| v != y);
            r.out.retain(|v| v != y);
        }
    }

    fn friend(&mut self, me: &str, a: &str, other: &str) -> Vec<(To, Value)> {
        if !is_uid(other) || other == me {
            return vec![];
        }
        let o = other.to_string();
        let blocked = self.is_blocked(me, other) || self.is_blocked(other, me);
        match a {
            "add" | "accept" if blocked || self.rel(me).fr.contains(&o) => {}
            "add" | "accept" if self.rel(me).inc.contains(&o) => {
                self.unlink(me, other);
                if self.rel(me).fr.len() < MAX_FRIENDS && self.rel(other).fr.len() < MAX_FRIENDS {
                    self.rel(me).fr.push(o.clone());
                    self.rel(other).fr.push(me.to_string());
                }
            }
            "add" => {
                let room = self.rel(me).out.len() < MAX_REQUESTS
                    && self.rel(other).inc.len() < MAX_REQUESTS;
                if room && !self.rel(me).out.contains(&o) {
                    self.rel(me).out.push(o.clone());
                    self.rel(other).inc.push(me.to_string());
                }
            }
            "accept" => {}
            "decline" | "remove" => self.unlink(me, other),
            "block" => {
                self.unlink(me, other);
                let bl = &mut self.rel(me).bl;
                if bl.len() < MAX_BLOCKED && !bl.contains(&o) {
                    bl.push(o.clone());
                }
            }
            "unblock" => self.rel(me).bl.retain(|v| *v != o),
            _ => return vec![],
        }
        self.dirty = true;
        vec![(To::Uid(me.into()), self.me(me)), (To::Uid(o), self.me(other))]
    }

    /// An edit, delete or reaction by `me` to a message (channel or DM). The change is a new
    /// entry in the same log, so everyone who has the message learns of it by the usual sync.
    fn change(&mut self, me: &str, req: &Value) -> Option<(bool, Msg)> {
        let dm = req["dm"].as_bool().unwrap_or(false);
        let k = req["op"].as_str()?;
        let re = req["seq"].as_u64()?;
        let owner = !self.owner.is_empty() && self.owner == me;
        let t = {
            let log = if dm { &self.dms } else { &self.msgs };
            let i = log.binary_search_by_key(&re, |m| m.seq).ok()?;
            log[i].clone()
        };
        if !t.k.is_empty() || t.sealed.is_empty() {
            return None; // not a message, or already deleted
        }
        // A blocked person cannot edit or react on old DMs with whoever blocked them.
        if dm && k != "del" {
            let other = if t.uid == me { &t.to } else { &t.uid };
            if self.is_blocked(other, me) || self.is_blocked(me, other) {
                return None;
            }
        }
        let mut m = Msg {
            ch: t.ch,
            uid: me.to_string(),
            ts: now_secs(),
            cid: req["cid"].as_u64().unwrap_or(0),
            k: k.to_string(),
            re,
            to: t.to.clone(),
            ..Default::default()
        };
        match k {
            "edit" => {
                let sealed = req["sealed"].as_str().unwrap_or("");
                if t.uid != me || !well_formed(sealed) {
                    return None;
                }
                m.sealed = sealed.to_string();
            }
            // The author; in a channel also the host.
            "del" if t.uid == me || (owner && !dm) => {}
            "react" => {
                let e = req["e"].as_str().unwrap_or("");
                if !REACTIONS.contains(&e) || (dm && t.uid != me && t.to != me) {
                    return None;
                }
                if dm {
                    m.to = if t.uid == me { t.to.clone() } else { t.uid.clone() };
                }
                m.e = e.to_string();
            }
            _ => return None,
        }
        let m = if dm {
            push(&mut self.dms, m)?
        } else {
            push_seq(&mut self.msgs, &mut self.next_seq, m)?
        };
        let log = if dm { &mut self.dms } else { &mut self.msgs };
        if let Ok(i) = log.binary_search_by_key(&re, |x| x.seq) {
            match k {
                "edit" => log[i].sealed = m.sealed.clone(),
                "del" => {
                    // The text leaves the disk: the message and every edit of it.
                    log[i].sealed.clear();
                    for x in log.iter_mut().filter(|x| x.re == re && x.k == "edit") {
                        x.sealed.clear();
                    }
                }
                _ => {}
            }
        }
        Some((dm, m))
    }

    /// Flood guard: a burst of 10, then 2 per second. A refused write is resent by its
    /// author's app every second, so it arrives late, never lost.
    fn spend(&mut self, me: &str) -> bool {
        let now = std::time::Instant::now();
        let b = self.budget.entry(me.to_string()).or_insert((10.0, now));
        b.0 = (b.0 + now.duration_since(b.1).as_secs_f32() * 2.0).min(10.0);
        b.1 = now;
        if b.0 < 1.0 {
            return false;
        }
        b.0 -= 1.0;
        true
    }

    /// One request from a member: the replies and who each one goes to.
    pub fn handle(&mut self, req: &Value) -> Vec<(To, Value)> {
        let op = req["op"].as_str().unwrap_or("");
        let from = req["from"].as_u64().unwrap_or(0);
        if op == "sync" {
            let (items, upto) = self.since(from);
            return vec![(To::Me, json!({ "op": "msgs", "items": items, "upto": upto }))];
        }
        let auth = req["auth"].as_str().unwrap_or("");
        if auth.len() < 16 {
            return vec![];
        }
        let me = uid(auth);
        if self.banned.iter().any(|b| b == &me) {
            return vec![(
                To::Me,
                json!({ "op": "banned", "why": "Você foi banido deste servidor." }),
            )];
        }
        match op {
            "hi" => {
                let name = clean(req["name"].as_str().unwrap_or(""), MAX_NAME);
                if !name.is_empty() && self.names.get(&me) != Some(&name) {
                    self.names.insert(me.clone(), name);
                    self.dirty = true;
                }
                return vec![(To::Me, self.me(&me)), (To::Me, self.mods())];
            }
            "dsync" => {
                let (items, upto) = self.dsince(&me, from);
                return vec![(To::Me, json!({ "op": "dms", "items": items, "upto": upto }))];
            }
            "names" => {
                let items: serde_json::Map<String, Value> = req["uids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(10)
                    .filter_map(|u| {
                        let u = u.as_str()?;
                        Some((u.to_string(), json!(self.names.get(u)?)))
                    })
                    .collect();
                return vec![(To::Me, json!({ "op": "names", "items": items }))];
            }
            _ => {}
        }
        if !self.spend(&me) {
            return vec![];
        }
        let cid = req["cid"].as_u64().unwrap_or(0);
        let sealed = req["sealed"].as_str().unwrap_or("");
        let out = match op {
            "post" => match req["to"].as_str().unwrap_or("") {
                "" => {
                    let ch = req["ch"].as_u64().unwrap_or(0) as u32;
                    if !self.channels.iter().any(|c| c.id == ch) {
                        return vec![(
                            To::Me,
                            json!({ "op": "refused", "cid": cid, "why": "Esse canal não existe mais." }),
                        )];
                    }
                    self.append(ch, &me, sealed, cid, now_secs())
                        .map(|m| vec![(To::All, json!({ "op": "msgs", "items": [m] }))])
                }
                to if !is_uid(to) || to == me || !well_formed(sealed) => None,
                to if self.is_blocked(to, &me) => {
                    return vec![(
                        To::Me,
                        json!({ "op": "refused", "cid": cid, "why": "Essa pessoa não recebe mensagens suas." }),
                    )];
                }
                to => {
                    let m = Msg {
                        uid: me.clone(),
                        to: to.to_string(),
                        ts: now_secs(),
                        cid,
                        sealed: sealed.to_string(),
                        ..Default::default()
                    };
                    push(&mut self.dms, m).map(|m| self.dm_note(&m))
                }
            },
            "edit" | "del" | "react" => self.change(&me, req).map(|(dm, m)| match dm {
                true => self.dm_note(&m),
                false => vec![(To::All, json!({ "op": "msgs", "items": [m] }))],
            }),
            "friend" => {
                let (a, o) = (req["a"].as_str().unwrap_or(""), req["uid"].as_str().unwrap_or(""));
                return self.friend(&me, a, o);
            }
            "smute" => {
                let o = req["uid"].as_str().unwrap_or("");
                if self.owner != me || !is_uid(o) {
                    return vec![];
                }
                self.smute.retain(|v| v != o);
                if req["on"].as_bool().unwrap_or(false) && self.smute.len() < 50 {
                    self.smute.push(o.to_string());
                }
                Some(vec![(To::All, self.mods())])
            }
            "kick" => {
                let o = req["uid"].as_str().unwrap_or("");
                if self.owner != me || !is_uid(o) || o == me {
                    return vec![];
                }
                return vec![(
                    To::Uid(o.to_string()),
                    json!({ "op": "kicked", "why": "Você foi expulso deste servidor." }),
                )];
            }
            "ban" => {
                let o = req["uid"].as_str().unwrap_or("");
                if self.owner != me || !is_uid(o) || o == me {
                    return vec![];
                }
                let on = req["on"].as_bool().unwrap_or(true);
                self.banned.retain(|v| v != o);
                let mut r = vec![];
                if on && self.banned.len() < 100 {
                    self.banned.push(o.to_string());
                    r.push((
                        To::Uid(o.to_string()),
                        json!({ "op": "banned", "why": "Você foi banido deste servidor." }),
                    ));
                }
                r.push((To::All, self.mods()));
                Some(r)
            }
            _ => None,
        };
        match out {
            Some(r) => {
                self.dirty = true; // saved within a second by the host's saver thread
                r
            }
            None => vec![],
        }
    }
}

fn well_formed(sealed: &str) -> bool {
    !sealed.is_empty() && sealed.len() <= MAX_SEALED && sealed.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Numbers `m` at the end of `log` using monotonic `next_seq`; None if it is a resend.
fn push_seq(log: &mut Vec<Msg>, next_seq: &mut u64, mut m: Msg) -> Option<Msg> {
    if m.cid != 0
        && log
            .iter()
            .rev()
            .take(500)
            .any(|x| x.cid == m.cid && x.uid == m.uid)
    {
        return None;
    }
    let seq = (*next_seq).max(log.last().map(|x| x.seq).unwrap_or(0)) + 1;
    *next_seq = seq;
    m.seq = seq;
    log.push(m.clone());
    Some(m)
}

/// Numbers `m` at the end of `log`; None if it is a resend of one already there.
fn push(log: &mut Vec<Msg>, mut m: Msg) -> Option<Msg> {
    if m.cid != 0 && log.iter().rev().take(500).any(|x| x.cid == m.cid && x.uid == m.uid) {
        return None;
    }
    m.seq = log.last().map(|x| x.seq).unwrap_or(0) + 1;
    log.push(m.clone());
    Some(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [9; 32];

    #[test]
    fn posts_dedupe_and_sync() {
        let mut c = Community::default();
        let auth = "a-long-enough-secret";
        let post = |cid: u64, text: &str| json!({ "op": "post", "ch": 1, "sealed": seal_text(&KEY, "Bia", text), "cid": cid, "auth": auth });
        let r = c.handle(&post(7, "oi"));
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].0, To::All, "new messages go to everyone");
        assert!(c.dirty, "a post is saved later, off the voice thread");
        assert!(
            c.handle(&post(7, "oi")).is_empty(),
            "a resend is not stored twice"
        );
        let voice = json!({"op":"post","ch":2,"sealed":"abcd","cid":1,"auth":auth});
        assert!(c.handle(&voice).is_empty(), "no text in voice channels");
        let short = json!({"op":"post","ch":1,"sealed":"abcd","cid":1,"auth":"curto"});
        assert!(c.handle(&short).is_empty());
        let not_hex = json!({"op":"post","ch":1,"sealed":"oi em claro","cid":2,"auth":auth});
        assert!(
            c.handle(&not_hex).is_empty(),
            "only sealed boxes are stored"
        );
        // A flood from one author: the first burst passes, the rest waits for its resend.
        c.budget.clear(); // junk and resends above spent tokens too
        for i in 0..30 {
            c.handle(&post(100 + i, &"x".repeat(200)));
        }
        assert_eq!(c.latest(), 11, "a burst of 10, the rest refused");
        // Their apps resend every second; with time passing everything gets in, once.
        for i in 0..30 {
            c.budget.clear();
            c.handle(&post(100 + i, &"x".repeat(200)));
        }
        assert_eq!(c.latest(), 31, "every post gets in eventually, none twice");
        assert_eq!(c.msgs[0].uid, uid(auth));
        assert_ne!(c.msgs[0].uid, auth, "the secret is never published");
        // The store never holds the text; only the room key opens it.
        let stored = serde_json::to_string(&c.msgs).unwrap();
        assert!(!stored.contains("Bia") && !stored.contains("xxxx"));
        assert_eq!(
            open_text(&KEY, &c.msgs[0].sealed),
            Some(("Bia".into(), "oi".into()))
        );
        assert_eq!(open_text(&[1; 32], &c.msgs[0].sealed), None);
        // Sync pages: every message arrives once, in order, each page fits a packet.
        let mut have = 0;
        let mut pages = 0;
        while have < c.latest() {
            let r = c.handle(&json!({ "op": "sync", "from": have }));
            let v = &r[0].1;
            assert!(v.to_string().len() < 1300);
            let items: Vec<Msg> = serde_json::from_value(v["items"].clone()).unwrap();
            assert_eq!(items[0].seq, have + 1);
            have = items.last().unwrap().seq;
            pages += 1;
        }
        assert!(pages > 1);
    }

    #[test]
    fn long_text_fits_one_packet() {
        let worst = "\"é😀".repeat(400);
        let s = seal_text(&KEY, &"N".repeat(50), &worst);
        assert!(s.len() <= MAX_SEALED);
        let (name, text) = open_text(&KEY, &s).unwrap();
        assert_eq!(name.chars().count(), MAX_NAME);
        assert!(!text.is_empty() && worst.starts_with(&text));
        assert_eq!(unhex(&hex(&[0, 255, 16])), Some(vec![0, 255, 16]));
        assert_eq!(unhex("zz"), None);
        let f = crate::files::FileRef {
            id: "0102030405060708".into(),
            name: "..\\..\\x.png\n".repeat(20),
            size: 10,
        };
        let s = seal_msg(&KEY, "Bia", &"t".repeat(450), Some(&f), None);
        assert!(s.len() <= MAX_SEALED, "an attachment still fits one packet");
        let back = open_msg(&KEY, &s).unwrap().file;
        let back = back.unwrap();
        assert_eq!((back.id.as_str(), back.size), ("0102030405060708", 10));
        assert!(!back.name.contains(['\\', '/', '\n']), "never a path");
        let e = crate::preview::Embed {
            u: format!("https://a.com/{}", "x".repeat(280)),
            s: "é".repeat(40),
            ti: "😀".repeat(100),
            d: "ç".repeat(160),
            img: Some(crate::files::FileRef {
                name: "previa.jpg".into(),
                ..f.clone()
            }),
            vid: Some(crate::files::FileRef {
                name: "video.mp4".into(),
                ..f.clone()
            }),
        };
        let s = seal_msg(&KEY, "Bia", "", None, Some(&e));
        assert!(
            s.len() <= MAX_SEALED,
            "a big preview is shortened, not dropped"
        );
        let back = open_msg(&KEY, &s).unwrap().embed.unwrap();
        assert_eq!((back.u, back.img.is_some(), back.vid.is_some()), (e.u, true, true));
    }

    #[test]
    fn edits_deletes_reactions() {
        let mut c = Community::default();
        let (bia, ana) = ("bia-secret-long-enough", "ana-secret-long-enough");
        let req = |auth: &str, v: Value| {
            let mut v = v;
            v["auth"] = auth.into();
            v
        };
        c.handle(&req(bia, json!({"op":"post","ch":1,"cid":1,"sealed":seal_text(&KEY,"Bia","oi")})));
        let edit = json!({"op":"edit","seq":1,"cid":2,"sealed":seal_text(&KEY,"Bia","olá")});
        assert!(c.handle(&req(ana, edit.clone())).is_empty(), "only the author edits");
        let r = c.handle(&req(bia, edit.clone()));
        assert_eq!(r[0].0, To::All);
        assert!(c.handle(&req(bia, edit)).is_empty(), "a resend changes nothing twice");
        assert_eq!(open_text(&KEY, &c.msgs[0].sealed).unwrap().1, "olá");
        assert_eq!((c.msgs[1].k.as_str(), c.msgs[1].re), ("edit", 1));
        let react = |e: &str, cid: u64| json!({"op":"react","seq":1,"cid":cid,"e":e});
        assert!(c.handle(&req(ana, react("💩", 3))).is_empty(), "only the listed emoji");
        assert_eq!(c.handle(&req(ana, react("🔥", 3)))[0].0, To::All);
        assert!(c.handle(&req(ana, json!({"op":"react","seq":3,"cid":4,"e":"👍"}))).is_empty(), "no reacting to a reaction");
        assert!(c.handle(&req(ana, json!({"op":"del","seq":1,"cid":5}))).is_empty(), "not hers");
        c.handle(&req(bia, json!({"op":"del","seq":1,"cid":6})));
        assert!(c.msgs[0].sealed.is_empty() && c.msgs[1].sealed.is_empty(), "text and edits leave the disk");
        assert_eq!(c.msgs.last().unwrap().k, "del");
        assert!(c.handle(&req(bia, json!({"op":"edit","seq":1,"cid":7,"sealed":"ab"}))).is_empty(), "deleted stays deleted");
        // The host can delete anyone's channel message.
        c.owner = uid(ana);
        c.handle(&req(bia, json!({"op":"post","ch":1,"cid":8,"sealed":"abcd"})));
        let seq = c.latest();
        assert!(!c.handle(&req(ana, json!({"op":"del","seq":seq,"cid":9}))).is_empty());
    }

    #[test]
    fn dms_friends_blocks() {
        let mut c = Community::default();
        let (bia, ana, rui) = ("bia-secret-long-enough", "ana-secret-long-enough", "rui-secret-long-enough");
        let (b, a) = (uid(bia), uid(ana));
        let req = |auth: &str, v: Value| {
            let mut v = v;
            v["auth"] = auth.into();
            v
        };
        let dm = |to: &str, cid: u64| json!({"op":"post","to":to,"cid":cid,"sealed":"abcd"});
        let r = c.handle(&req(bia, dm(&a, 1)));
        assert_eq!(r.iter().map(|x| x.0.clone()).collect::<Vec<_>>(), vec![To::Uid(b.clone()), To::Uid(a.clone())], "only the two people hear of it");
        assert!(c.msgs.is_empty(), "DMs are not in the channel log");
        assert_eq!((c.dms[0].uid.as_str(), c.dms[0].to.as_str()), (b.as_str(), a.as_str()));
        c.handle(&req(rui, dm(&b, 1)));
        let dsync = |c: &mut Community, auth: &str, from: u64| {
            let r = c.handle(&req(auth, json!({"op":"dsync","from":from})));
            let items: Vec<Msg> = serde_json::from_value(r[0].1["items"].clone()).unwrap();
            (items.len(), r[0].1["upto"].as_u64().unwrap())
        };
        assert_eq!(dsync(&mut c, ana, 0), (1, 2), "Ana sees only hers, and the scan reached 2");
        assert_eq!(dsync(&mut c, bia, 0), (2, 2));
        assert_eq!(dsync(&mut c, rui, 1), (1, 2));
        // A DM reaction goes to the other person; strangers can't touch it.
        assert!(c.handle(&req(rui, json!({"op":"react","dm":true,"seq":1,"cid":5,"e":"👍"}))).is_empty());
        c.handle(&req(ana, json!({"op":"react","dm":true,"seq":1,"cid":5,"e":"👍"})));
        assert_eq!(c.dms.last().unwrap().to, b);
        // Friends: request, accept, remove.
        let me = |c: &mut Community, auth: &str| c.handle(&req(auth, json!({"op":"hi","name":"X"})))[0].1.clone();
        let f = |a2: &str, o: &str| json!({"op":"friend","a":a2,"uid":o});
        c.handle(&req(bia, f("add", &a)));
        assert_eq!(me(&mut c, ana)["in"], json!([b]));
        assert_eq!(me(&mut c, bia)["out"], json!([a]));
        c.handle(&req(ana, f("accept", &b)));
        assert_eq!((me(&mut c, ana)["fr"].clone(), me(&mut c, bia)["fr"].clone()), (json!([b]), json!([a])));
        assert_eq!(me(&mut c, bia)["out"], json!([]));
        c.handle(&req(bia, f("remove", &a)));
        assert_eq!(me(&mut c, ana)["fr"], json!([]));
        // Two requests crossing make friends right away.
        c.handle(&req(bia, f("add", &a)));
        c.handle(&req(ana, f("add", &b)));
        assert_eq!(me(&mut c, ana)["fr"], json!([b]));
        // Blocking ends the friendship, stops DMs and requests.
        c.handle(&req(ana, f("block", &b)));
        assert_eq!((me(&mut c, ana)["bl"].clone(), me(&mut c, bia)["fr"].clone()), (json!([b]), json!([])));
        let r = c.handle(&req(bia, dm(&a, 9)));
        assert_eq!((r[0].0.clone(), r[0].1["op"].as_str()), (To::Me, Some("refused")));
        c.handle(&req(bia, f("add", &a)));
        assert_eq!(me(&mut c, ana)["in"], json!([]), "no requests from someone blocked");
        c.handle(&req(ana, f("unblock", &b)));
        assert_eq!(me(&mut c, ana)["bl"], json!([]));
        assert_eq!(c.handle(&req(rui, json!({"op":"names","uids":[a]})))[0].1["items"][&a], "X");
        // Server mute: only the host.
        c.owner = a.clone();
        assert!(c.handle(&req(bia, json!({"op":"smute","uid":uid(rui),"on":true}))).is_empty());
        c.handle(&req(ana, json!({"op":"smute","uid":uid(rui),"on":true})));
        assert_eq!(c.smute, vec![uid(rui)]);
        c.handle(&req(ana, json!({"op":"smute","uid":uid(rui),"on":false})));
        assert!(c.smute.is_empty());
    }

    #[test]
    fn channels() {
        let mut c = Community::default();
        let id = c.add_channel("  jogos\u{7} ", false).unwrap();
        assert_eq!(c.channels.last().unwrap().name, "jogos");
        c.append(id, "u", "ab", 0, 0).unwrap();
        c.remove_channel(id);
        assert!(c.msgs.is_empty());
        assert!(c.add_channel("   ", true).is_none());
    }

    #[test]
    fn token_is_protected_on_disk() {
        let p = dpapi(b"segredo", true).unwrap();
        assert!(!p.windows(7).any(|w| w == b"segredo"));
        assert_eq!(dpapi(&p, false).unwrap(), b"segredo");
        let mut c = Community::default();
        c.token_dpapi = hex(&p);
        let disk = serde_json::to_string(&c).unwrap();
        assert!(
            !disk.contains(&c.token),
            "the token itself is never serialized"
        );
        assert_eq!(Community::parse(&disk).unwrap().token, "segredo");
        assert!(Community::parse("{lixo").is_none(), "load() moves it aside");
        assert!(Community::parse(r#"{"token_dpapi":"zz"}"#).is_none());
    }

    #[test]
    fn monotonic_seqs_channels_moderation_and_blocks() {
        let mut c = Community::default();
        let (owner, bia, ana) = (
            "owner-secret-long-enough",
            "bia-secret-long-enough",
            "ana-secret-long-enough",
        );
        c.owner = uid(owner);
        let req = |auth: &str, v: Value| {
            let mut v = v;
            v["auth"] = auth.into();
            v
        };
        let old_tok = c.token.clone();
        c.rotate_token();
        assert_ne!(c.token, old_tok, "rotate_token generates a fresh secret");

        // Deleting a channel with messages leaves a monotonic seq gap and never reuses channel IDs.
        let ch_tmp = c.add_channel("temp", false).unwrap();
        c.append(1, &uid(bia), "abcd", 1, 1).unwrap(); // seq 1
        c.append(ch_tmp, &uid(bia), "abcd", 2, 2).unwrap(); // seq 2
        c.append(ch_tmp, &uid(bia), "abcd", 3, 3).unwrap(); // seq 3
        c.remove_channel(ch_tmp);
        let ch_next = c.add_channel("novo", false).unwrap();
        assert!(ch_next > ch_tmp, "channel IDs never reuse deleted IDs");
        assert_eq!(c.latest(), 3, "latest advances past deleted-channel seqs");
        let (items, upto) = c.since(1);
        assert!(items.is_empty());
        assert_eq!(upto, 3, "since advances upto past deleted-channel gaps");
        // Posting to a deleted channel is explicitly refused.
        let r = c.handle(&req(
            bia,
            json!({"op":"post","ch":ch_tmp,"cid":4,"sealed":"abcd"}),
        ));
        assert_eq!(r[0].1["op"], "refused");

        // Blocking prevents editing/reacting on earlier DMs too.
        c.handle(&req(
            bia,
            json!({"op":"post","to":uid(ana),"cid":10,"sealed":"abcd"}),
        ));
        c.handle(&req(
            ana,
            json!({"op":"friend","a":"block","uid":uid(bia)}),
        ));
        assert!(
            c.handle(&req(
                bia,
                json!({"op":"react","dm":true,"seq":1,"cid":11,"e":"👍"})
            ))
            .is_empty(),
            "blocked sender cannot react on existing DM"
        );
        assert!(
            c.handle(&req(
                bia,
                json!({"op":"edit","dm":true,"seq":1,"cid":12,"sealed":"ef01"})
            ))
            .is_empty(),
            "blocked sender cannot edit existing DM"
        );

        // Owner can kick and ban/unban; non-owners cannot; banned users are rejected.
        assert!(
            c.handle(&req(bia, json!({"op":"kick","uid":uid(ana)})))
                .is_empty()
        );
        let k = c.handle(&req(owner, json!({"op":"kick","uid":uid(bia)})));
        assert_eq!(k[0].0, To::Uid(uid(bia)));
        assert_eq!(k[0].1["op"], "kicked");
        let b = c.handle(&req(owner, json!({"op":"ban","uid":uid(bia),"on":true})));
        assert!(b.iter().any(|(to, v)| *to == To::Uid(uid(bia)) && v["op"] == "banned"));
        let rej = c.handle(&req(bia, json!({"op":"hi","name":"Bia"})));
        assert_eq!(rej[0].1["op"], "banned");
        c.handle(&req(owner, json!({"op":"ban","uid":uid(bia),"on":false})));
        let ok = c.handle(&req(bia, json!({"op":"hi","name":"Bia"})));
        assert_eq!(ok[0].1["op"], "me");
    }

    #[test]
    fn hex_unhex_roundtrip() {
        let all: Vec<u8> = (0..=255).collect();
        let h = hex(&all);
        assert_eq!(h.len(), 512);
        assert_eq!(unhex(&h).as_deref(), Some(all.as_slice()));
        assert_eq!(unhex("0A1bFf").as_deref(), Some(&[0x0a, 0x1b, 0xff][..]));
        assert!(unhex("abc").is_none());
        assert!(unhex("zz").is_none());
        assert_eq!(unhex("").as_deref(), Some(&[][..]));
    }
}
