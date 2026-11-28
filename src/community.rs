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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    /// hex(AES-256-GCM(room key, {"n": name, "t": text})).
    pub sealed: String,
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
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Seals one message for the room. Long text is cut until the box fits one packet.
pub fn seal_text(key: &[u8; 32], name: &str, text: &str) -> String {
    let name = clean(name, MAX_NAME);
    let mut text: String = clean(text, MAX_TEXT);
    loop {
        let sealed = hex(&crate::relay::seal(
            key,
            json!({ "n": name, "t": text }).to_string().as_bytes(),
        ));
        if sealed.len() <= MAX_SEALED || text.is_empty() {
            return sealed;
        }
        let keep = text.chars().count() * 9 / 10;
        text = text.chars().take(keep).collect();
    }
}

/// (name, text) of a sealed message, None if it isn't for this room.
pub fn open_text(key: &[u8; 32], sealed: &str) -> Option<(String, String)> {
    let v: Value = serde_json::from_slice(&crate::relay::open(key, &unhex(sealed)?)?).ok()?;
    let name = match clean(v["n"].as_str()?, MAX_NAME) {
        n if n.is_empty() => "Amigo".to_string(),
        n => n,
    };
    Some((name, clean(v["t"].as_str()?, MAX_TEXT)))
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
        let c = path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<Community>(&s).ok())
            .and_then(|mut c| {
                c.token = String::from_utf8(dpapi(&unhex(&c.token_dpapi)?, false)?).ok()?;
                Some(c)
            })
            .unwrap_or_default();
        c.save();
        c
    }

    /// shortcut: rewrites the whole file on every change; fine for tens of thousands of
    /// messages, move to an append-only log if a server ever gets bigger.
    pub fn save(&self) {
        if cfg!(test) {
            return; // tests never touch the real server file
        }
        let Some(p) = path() else { return };
        let Some(protected) = dpapi(self.token.as_bytes(), true) else {
            return; // never write the token in clear
        };
        let mut disk = self.clone();
        disk.token_dpapi = hex(&protected);
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Write-then-rename: a crash mid-write never loses the history.
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, serde_json::to_vec(&disk).unwrap_or_default()).is_ok() {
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
        self.msgs.last().map(|m| m.seq).unwrap_or(0)
    }

    pub fn info(&self) -> Value {
        json!({ "op": "state", "name": self.name, "channels": self.channels, "latest": self.latest() })
    }

    pub fn add_channel(&mut self, name: &str, voice: bool) -> Option<u32> {
        let name = clean(name, MAX_NAME);
        if name.is_empty() || self.channels.len() >= MAX_CHANNELS {
            return None;
        }
        let id = self.channels.iter().map(|c| c.id).max().unwrap_or(0) + 1;
        self.channels.push(Channel { id, name, voice });
        Some(id)
    }

    pub fn remove_channel(&mut self, id: u32) {
        self.channels.retain(|c| c.id != id);
        self.msgs.retain(|m| m.ch != id);
    }

    /// Appends a sealed message to a text channel. None if rejected or a resend already kept.
    pub fn append(&mut self, ch: u32, uid: &str, sealed: &str, cid: u64, ts: u64) -> Option<Msg> {
        let well_formed = !sealed.is_empty()
            && sealed.len() <= MAX_SEALED
            && sealed.bytes().all(|b| b.is_ascii_hexdigit());
        if !well_formed || !self.channels.iter().any(|c| c.id == ch && !c.voice) {
            return None;
        }
        if cid != 0
            && self
                .msgs
                .iter()
                .rev()
                .take(500)
                .any(|m| m.cid == cid && m.uid == uid)
        {
            return None;
        }
        let m = Msg {
            seq: self.latest() + 1,
            ch,
            uid: uid.to_string(),
            ts,
            cid,
            sealed: sealed.to_string(),
        };
        self.msgs.push(m.clone());
        Some(m)
    }

    /// Messages after `from`, as many as fit in one packet (at least one).
    pub fn since(&self, from: u64) -> Vec<Msg> {
        let start = self.msgs.partition_point(|m| m.seq <= from);
        let mut out = vec![];
        let mut size = 0;
        for m in &self.msgs[start..] {
            size += serde_json::to_string(m).map(|s| s.len()).unwrap_or(0);
            if !out.is_empty() && size > SYNC_BUDGET {
                break;
            }
            out.push(m.clone());
        }
        out
    }

    /// One request from a member. Returns (send to everyone?, reply).
    pub fn handle(&mut self, req: &Value) -> Vec<(bool, Value)> {
        match req["op"].as_str() {
            Some("post") => {
                let auth = req["auth"].as_str().unwrap_or("");
                if auth.len() < 16 {
                    return vec![];
                }
                let m = self.append(
                    req["ch"].as_u64().unwrap_or(0) as u32,
                    &uid(auth),
                    req["sealed"].as_str().unwrap_or(""),
                    req["cid"].as_u64().unwrap_or(0),
                    now_secs(),
                );
                match m {
                    Some(m) => {
                        self.save();
                        vec![(true, json!({ "op": "msgs", "items": [m] }))]
                    }
                    None => vec![],
                }
            }
            Some("sync") => {
                let items = self.since(req["from"].as_u64().unwrap_or(0));
                vec![(false, json!({ "op": "msgs", "items": items }))]
            }
            _ => vec![],
        }
    }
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
        assert!(r[0].0, "new messages go to everyone");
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
        for i in 0..30 {
            c.handle(&post(100 + i, &"x".repeat(200)));
        }
        assert_eq!(c.latest(), 31);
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
    }
}
