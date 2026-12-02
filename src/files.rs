//! Attachments (photos, videos, files) of a hosted server.
//!
//! The sender's app cuts the file into 1000-byte chunks and seals each one with the room key
//! (bound to its file id and index). The host keeps only those sealed chunks on disk
//! (%APPDATA%\instScreen\anexos), checks each one opens before storing it, and serves them back
//! by index. File name and size travel inside the sealed chat message, never in clear.
//!
//! Datagrams (after the usual 18-byte header):
//! - FPUT member -> host: [file id 8][index u32][sealed chunk]
//! - FGET member -> host: [file id 8][first index u32][count u16]
//! - FDATA host -> member: [file id 8][index u32][sealed chunk]
//! - JSON over REQ/RES: {"op":"fnew","id","size"} and {"op":"fhave","id"} -> {"op":"fhave","id",
//!   "missing":[[from,to],..]} or {"op":"fhave","id","error"}; {"op":"fgone","id"} when absent.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::community::{hex, unhex};
use crate::relay::Cipher;

pub const CHUNK: usize = 1000;
pub const MAX_FILE: u64 = 25 * 1024 * 1024;
/// shortcut: the oldest files go past this; per-channel cleanup would need the host to read messages.
const QUOTA: u64 = 2 * 1024 * 1024 * 1024;
/// One sealed chunk on disk: nonce + (id, index) + data + tag.
const SLOT: usize = 12 + 12 + CHUNK + 16;
/// Most chunks one FGET asks for (bounded reply to a verified member).
pub const MAX_GET: u16 = 32;
/// Ranges per "fhave" reply: keeps it in one packet.
const MAX_RANGES: usize = 40;
/// Uploads in progress at once, and how long one may sit idle: a member who starts uploads and
/// never finishes them can't pile up open files and .part data on the host.
const MAX_UPLOADS: usize = 8;
const STALE: Duration = Duration::from_secs(60);

pub type FileId = [u8; 8];

/// What a chat message carries about its attachment (inside the sealed box).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileRef {
    pub id: String,
    pub name: String,
    pub size: u64,
}

impl FileRef {
    pub fn fid(&self) -> Option<FileId> {
        unhex(&self.id)?.try_into().ok()
    }

    pub fn ext(&self) -> String {
        self.name
            .trim()
            .rsplit_once('.')
            .map(|(_, e)| e.trim().to_ascii_lowercase())
            .unwrap_or_default()
    }

    pub fn is_image(&self) -> bool {
        matches!(
            self.ext().as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp"
        )
    }

    /// Plays inside the chat (Media Foundation reads these; a codec it lacks shows an error).
    pub fn is_video(&self) -> bool {
        matches!(
            self.ext().as_str(),
            "mp4" | "m4v" | "mov" | "wmv" | "avi" | "mkv" | "webm"
        )
    }

    /// Safe to hand to the default app: media and documents only, never anything that runs.
    pub fn openable(&self) -> bool {
        self.is_image()
            || matches!(
                self.ext().as_str(),
                "mp4"
                    | "m4v"
                    | "wmv"
                    | "mov"
                    | "mkv"
                    | "webm"
                    | "avi"
                    | "mp3"
                    | "wav"
                    | "ogg"
                    | "flac"
                    | "m4a"
                    | "pdf"
                    | "txt"
            )
    }
}

pub fn chunks(size: u64) -> u32 {
    size.div_ceil(CHUNK as u64).max(1) as u32
}

/// Plain bytes in chunk `idx` of a file of `size`.
pub fn chunk_len(size: u64, idx: u32) -> usize {
    size.saturating_sub(idx as u64 * CHUNK as u64)
        .min(CHUNK as u64) as usize
}

fn sealed_len(size: u64, idx: u32) -> usize {
    SLOT - CHUNK + chunk_len(size, idx)
}

pub fn seal_chunk_with(cipher: &Cipher, fid: &FileId, idx: u32, data: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(12 + data.len());
    p.extend_from_slice(fid);
    p.extend_from_slice(&idx.to_be_bytes());
    p.extend_from_slice(data);
    cipher.seal(&p)
}

#[cfg(test)]
pub fn seal_chunk(key: &[u8; 32], fid: &FileId, idx: u32, data: &[u8]) -> Vec<u8> {
    seal_chunk_with(&Cipher::new(key), fid, idx, data)
}

/// The chunk's bytes, only if it is really chunk `idx` of file `fid` of this room.
pub fn open_chunk_with(cipher: &Cipher, fid: &FileId, idx: u32, sealed: &[u8]) -> Option<Vec<u8>> {
    let p = cipher.open(sealed)?;
    (p.len() >= 12 && p[..8] == fid[..] && p[8..12] == idx.to_be_bytes()).then(|| p[12..].to_vec())
}

#[cfg(test)]
pub fn open_chunk(key: &[u8; 32], fid: &FileId, idx: u32, sealed: &[u8]) -> Option<Vec<u8>> {
    open_chunk_with(&Cipher::new(key), fid, idx, sealed)
}

/// [id][index] prefix of FPUT/FGET/FDATA payloads.
pub fn parse_id(p: &[u8]) -> Option<(FileId, u32)> {
    Some((
        p.get(..8)?.try_into().ok()?,
        u32::from_be_bytes(p.get(8..12)?.try_into().ok()?),
    ))
}

/// Missing chunk indexes as inclusive ranges.
pub fn ranges(have: &[bool]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = vec![];
    for (i, h) in have.iter().enumerate() {
        let i = i as u32;
        if *h {
            continue;
        }
        match out.last_mut() {
            Some(r) if r.1 + 1 == i => r.1 = i,
            _ => out.push((i, i)),
        }
    }
    out
}

struct Upload {
    size: u64,
    have: Vec<bool>,
    left: u32,
    file: File,
    /// Last chunk (or start): an upload idle for STALE is dropped.
    last: Instant,
}

/// The host's attachment store.
pub struct Store {
    dir: PathBuf,
    uploads: HashMap<FileId, Upload>,
    /// In-memory index of complete `.bin` files so `FGET` never scans the directory on disk.
    index: HashMap<FileId, (PathBuf, u64)>,
}

impl Store {
    pub fn open() -> Option<Self> {
        let dir = PathBuf::from(std::env::var_os("APPDATA")?)
            .join("instScreen")
            .join("anexos");
        Self::at(dir)
    }

    pub fn at(dir: PathBuf) -> Option<Self> {
        std::fs::create_dir_all(&dir).ok()?;
        let mut index = HashMap::new();
        // Uploads cut short in an earlier run never finish: drop them; index completed files.
        for e in std::fs::read_dir(&dir).ok()?.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "part") {
                let _ = std::fs::remove_file(p);
                continue;
            }
            if let Ok(name) = e.file_name().into_string()
                && let Some(stem) = name.strip_suffix(".bin")
                && let Some((id_hex, size_s)) = stem.split_once('_')
                && let Some(fid) = unhex(id_hex).and_then(|v| v.try_into().ok())
                && let Ok(size) = size_s.parse::<u64>()
            {
                index.insert(fid, (p, size));
            }
        }
        Some(Self {
            dir,
            uploads: HashMap::new(),
            index,
        })
    }

    fn path(&self, fid: &FileId, size: u64, done: bool) -> PathBuf {
        self.dir.join(format!(
            "{}_{size}.{}",
            hex(fid),
            if done { "bin" } else { "part" }
        ))
    }

    /// (path, size) of a complete file.
    fn find(&self, fid: &FileId) -> Option<(PathBuf, u64)> {
        self.index.get(fid).cloned()
    }

    /// Deletes the oldest complete files until `need` more bytes fit in the quota.
    fn make_room(&mut self, need: u64) {
        let mut all: Vec<(std::time::SystemTime, u64, PathBuf, Option<FileId>)> =
            std::fs::read_dir(&self.dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    let m = e.metadata().ok()?;
                    let p = e.path();
                    let fid = e
                        .file_name()
                        .into_string()
                        .ok()
                        .and_then(|n| n.strip_suffix(".bin")?.split_once('_').map(|(h, _)| h.to_string()))
                        .and_then(|h| unhex(&h))
                        .and_then(|v| v.try_into().ok());
                    Some((m.modified().ok()?, m.len(), p, fid))
                })
                .collect();
        all.sort_by_key(|a| a.0);
        let reserved: u64 = self
            .uploads
            .values()
            .map(|u| chunks(u.size) as u64 * SLOT as u64)
            .sum();
        let mut used: u64 = all
            .iter()
            .filter(|a| a.2.extension().is_some_and(|x| x == "bin"))
            .map(|a| a.1)
            .sum::<u64>()
            .saturating_add(reserved);
        for (_, len, p, fid) in all {
            if used.saturating_add(need) <= QUOTA {
                break;
            }
            if p.extension().is_some_and(|x| x == "bin") && std::fs::remove_file(&p).is_ok() {
                used = used.saturating_sub(len);
                if let Some(id) = fid {
                    self.index.remove(&id);
                }
            }
        }
    }

    /// Public periodic purge for idle `.part` uploads.
    pub fn purge_now(&mut self) {
        self.purge(Instant::now());
    }

    fn create(&mut self, fid: FileId, size: u64) -> Result<(), String> {
        if size > MAX_FILE {
            return Err("Arquivo maior que 25 MB.".into());
        }
        if self.uploads.contains_key(&fid) || self.find(&fid).is_some() {
            return Ok(()); // a resent "fnew"
        }
        self.purge(Instant::now());
        if self.uploads.len() >= MAX_UPLOADS {
            return Err("Muitos envios ao mesmo tempo; tente de novo em instantes.".into());
        }
        let n = chunks(size);
        self.make_room(n as u64 * SLOT as u64);
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(self.path(&fid, size, false))
            .map_err(|_| "Não deu para guardar o arquivo no PC de quem hospeda.".to_string())?;
        self.uploads.insert(
            fid,
            Upload {
                size,
                have: vec![false; n as usize],
                left: n,
                file,
                last: Instant::now(),
            },
        );
        Ok(())
    }

    /// Drops uploads idle for STALE (and their .part files).
    fn purge(&mut self, now: Instant) {
        let stale: Vec<(FileId, u64)> = self
            .uploads
            .iter()
            .filter(|(_, u)| now.duration_since(u.last) >= STALE)
            .map(|(f, u)| (*f, u.size))
            .collect();
        for (fid, size) in stale {
            self.uploads.remove(&fid); // closes the file first
            let _ = std::fs::remove_file(self.path(&fid, size, false));
        }
    }

    /// Stores one sealed chunk if it really belongs to an upload in progress.
    #[cfg(test)]
    pub fn put(&mut self, key: &[u8; 32], fid: FileId, idx: u32, sealed: &[u8]) {
        self.put_with(&Cipher::new(key), fid, idx, sealed);
    }

    pub fn put_with(&mut self, cipher: &Cipher, fid: FileId, idx: u32, sealed: &[u8]) {
        let Some(up) = self.uploads.get_mut(&fid) else {
            return;
        };
        let i = idx as usize;
        if i >= up.have.len()
            || up.have[i]
            || sealed.len() != sealed_len(up.size, idx)
            || open_chunk_with(cipher, &fid, idx, sealed).is_none()
        {
            return;
        }
        let ok = up
            .file
            .seek(SeekFrom::Start(i as u64 * SLOT as u64))
            .is_ok()
            && up.file.write_all(sealed).is_ok();
        if !ok {
            return;
        }
        up.have[i] = true;
        up.last = Instant::now();
        up.left -= 1;
        if up.left == 0 {
            let size = up.size;
            self.uploads.remove(&fid); // closes the file before the rename
            let final_path = self.path(&fid, size, true);
            if std::fs::rename(self.path(&fid, size, false), &final_path).is_ok() {
                self.index.insert(fid, (final_path, size));
            }
        }
    }

    /// Up to `count` sealed chunks of a complete file, from `idx` on (single seek + bulk read).
    pub fn get(&self, fid: &FileId, idx: u32, count: u16) -> Vec<(u32, Vec<u8>)> {
        let Some((path, size)) = self.find(fid) else {
            return vec![];
        };
        let end = chunks(size).min(idx.saturating_add(count.min(MAX_GET) as u32));
        if idx >= end {
            return vec![];
        }
        let Ok(mut f) = File::open(path) else {
            return vec![];
        };
        let n = (end - idx) as usize;
        let last_len = sealed_len(size, end - 1);
        let total_bytes = (n - 1) * SLOT + last_len;
        let mut bulk = vec![0u8; total_bytes];
        if f.seek(SeekFrom::Start(idx as u64 * SLOT as u64)).is_err()
            || f.read_exact(&mut bulk).is_err()
        {
            return vec![];
        }
        let mut out = Vec::with_capacity(n);
        for k in 0..n {
            let i = idx + k as u32;
            let start = k * SLOT;
            let len = if k + 1 == n { last_len } else { SLOT };
            out.push((i, bulk[start..start + len].to_vec()));
        }
        out
    }

    pub fn exists(&self, fid: &FileId) -> bool {
        self.find(fid).is_some()
    }

    /// "fnew" / "fhave" requests. None if it isn't a file request.
    pub fn handle(&mut self, req: &Value) -> Option<Value> {
        let op = req["op"].as_str()?;
        if op != "fnew" && op != "fhave" {
            return None;
        }
        let id = req["id"].as_str().unwrap_or("");
        let fid: FileId = unhex(id)?.try_into().ok()?;
        if op == "fnew" {
            if let Err(e) = self.create(fid, req["size"].as_u64().unwrap_or(u64::MAX)) {
                return Some(json!({ "op": "fhave", "id": id, "error": e }));
            }
        }
        let missing = match self.uploads.get(&fid) {
            Some(up) => ranges(&up.have),
            None if self.exists(&fid) => vec![],
            None => return Some(json!({ "op": "fhave", "id": id, "error": "Envio expirou." })),
        };
        let missing: Vec<_> = missing.into_iter().take(MAX_RANGES).collect();
        Some(json!({ "op": "fhave", "id": id, "missing": missing }))
    }
}

// ---------- member side ----------

fn is_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

fn is_windows_reserved(stem: &str) -> bool {
    let up = stem.to_ascii_uppercase();
    matches!(
        up.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Where a downloaded attachment lives: %LOCALAPPDATA%\instScreen\anexos\<id>\<name>.
fn cache_path(f: &FileRef) -> Option<PathBuf> {
    let name: String = f
        .name
        .chars()
        .filter(|c| !is_bidi(*c))
        .map(|c| {
            if c.is_control() || r#"<>:"/\|?*"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let name = name.trim_matches(['.', ' ']);
    let name = if name.is_empty() {
        "arquivo".to_string()
    } else {
        let stem = name.split('.').next().unwrap_or(name);
        if is_windows_reserved(stem) {
            format!("_{name}")
        } else {
            name.to_string()
        }
    };
    Some(
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("instScreen")
            .join("anexos")
            .join(f.fid().map(|i| hex(&i))?)
            .join(name),
    )
}

/// Already downloaded (right size)?
pub fn cached(f: &FileRef) -> Option<PathBuf> {
    let p = cache_path(f)?;
    (std::fs::metadata(&p).ok()?.len() == f.size).then_some(p)
}

/// Writes a download to the cache, marked as coming from the internet (Mark of the Web), so
/// SmartScreen and Office's protected view treat it like any other downloaded file.
pub fn save_cache(f: &FileRef, data: &[u8]) -> Result<PathBuf, String> {
    let p = cache_path(f).ok_or("Sem pasta para salvar.")?;
    let fail = |e: std::io::Error| format!("Não deu para salvar: {e}");
    std::fs::create_dir_all(p.parent().unwrap()).map_err(fail)?;
    std::fs::write(&p, data).map_err(fail)?;
    let mut ads = p.clone().into_os_string();
    ads.push(":Zone.Identifier");
    let _ = std::fs::write(ads, "[ZoneTransfer]\r\nZoneId=3\r\n");
    Ok(p)
}

/// What a transfer needs from the server connection (voice.rs).
pub trait Conn: Send + Sync {
    fn request(&self, v: &Value);
    /// One datagram of `kind` with this payload, to the host.
    fn send(&self, kind: u8, payload: &[u8]);
    fn key(&self) -> [u8; 32];
    fn stopped(&self) -> bool;
}

/// One upload or download, as the UI shows it.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub name: String,
    pub upload: bool,
    /// 0..1
    pub done: f32,
    pub error: Option<String>,
    /// The downloaded file, decrypted, in the local cache.
    pub path: Option<PathBuf>,
    /// RGBA preview of an image: (width, height, pixels).
    pub thumb: Option<Arc<(usize, usize, Vec<u8>)>>,
}

struct Down {
    size: u64,
    parts: Vec<Option<Vec<u8>>>,
    gone: bool,
}

#[derive(Default)]
pub struct Transfers {
    /// Host's answer per upload: missing ranges, or why it refused.
    ups: Mutex<HashMap<FileId, Result<Vec<(u32, u32)>, String>>>,
    downs: Mutex<HashMap<FileId, Down>>,
    /// By file id (hex).
    pub progress: Mutex<HashMap<String, Progress>>,
    /// One download at a time: opening a channel full of photos must not flood the host.
    pub gate: Mutex<()>,
}

/// Adaptive AIMD pacing bounds: ramps up to ~32 Mbit/s on clean fiber/LAN, backs down to ~1.4 Mbit/s
/// on loss so file transfers never crowd voice or screen shares.
const MIN_BATCH: usize = 6;
const MAX_BATCH: usize = 32;
const MIN_GAP_MS: u64 = 8;
const MAX_GAP_MS: u64 = 35;
const GET_RUN: u16 = 16;

fn fid_of(v: &Value) -> Option<FileId> {
    unhex(v["id"].as_str()?)?.try_into().ok()
}

impl Transfers {
    /// Host replies about files. True if `v` was one.
    pub fn on_res(&self, v: &Value) -> bool {
        let Some(fid) = fid_of(v) else { return false };
        match v["op"].as_str() {
            Some("fhave") => {
                let ans = match v["error"].as_str() {
                    Some(e) => Err(e.to_string()),
                    None => serde_json::from_value(v["missing"].clone())
                        .map_err(|_| "Resposta de arquivo inválida.".to_string()),
                };
                self.ups.lock().unwrap().insert(fid, ans);
            }
            Some("fgone") => {
                if let Some(d) = self.downs.lock().unwrap().get_mut(&fid) {
                    d.gone = true;
                }
            }
            _ => return false,
        }
        true
    }

    /// One FDATA payload using a pre-expanded `Cipher` (decrypts outside the `downs` mutex).
    pub fn on_data_with(&self, cipher: &Cipher, p: &[u8]) {
        let Some((fid, idx)) = parse_id(p) else {
            return;
        };
        let expected_len = {
            let downs = self.downs.lock().unwrap();
            let Some(d) = downs.get(&fid) else { return };
            let Some(slot) = d.parts.get(idx as usize) else {
                return;
            };
            if slot.is_some() {
                return;
            }
            chunk_len(d.size, idx)
        };
        let Some(data) = open_chunk_with(cipher, &fid, idx, &p[12..]) else {
            return;
        };
        if data.len() != expected_len {
            return;
        }
        let mut downs = self.downs.lock().unwrap();
        if let Some(d) = downs.get_mut(&fid)
            && let Some(slot) = d.parts.get_mut(idx as usize)
            && slot.is_none()
        {
            *slot = Some(data);
        }
    }

    /// One FDATA payload: kept only if it opens as the chunk it claims to be.
    #[cfg(test)]
    pub fn on_data(&self, key: &[u8; 32], p: &[u8]) {
        self.on_data_with(&Cipher::new(key), p);
    }

    fn set(&self, id: &str, f: impl FnOnce(&mut Progress)) {
        f(self
            .progress
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_default());
    }

    /// Sends `ask` until the host answers about `fid` (5 tries, 1 s each).
    fn ask(&self, c: &dyn Conn, fid: &FileId, ask: &Value) -> Result<Vec<(u32, u32)>, String> {
        for _ in 0..5 {
            self.ups.lock().unwrap().remove(fid);
            c.request(ask);
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(1) {
                if let Some(a) = self.ups.lock().unwrap().remove(fid) {
                    return a;
                }
                if c.stopped() {
                    return Err("Saiu do servidor.".into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Err("Sem resposta de quem hospeda.".into())
    }

    /// Uploads `data` to the host; the returned reference goes into a chat message.
    pub fn upload(&self, c: &dyn Conn, data: &[u8], name: &str) -> Result<FileRef, String> {
        let size = data.len() as u64;
        if size > MAX_FILE {
            return Err("Arquivo maior que 25 MB.".into());
        }
        let fid: FileId = rand::random();
        let id = hex(&fid);
        self.set(&id, |p| {
            p.name = name.into();
            p.upload = true;
        });
        let r = self.upload_rounds(c, data, name, fid);
        if let Err(e) = &r {
            self.set(&id, |p| p.error = Some(e.clone()));
        }
        r
    }

    fn upload_rounds(
        &self,
        c: &dyn Conn,
        data: &[u8],
        name: &str,
        fid: FileId,
    ) -> Result<FileRef, String> {
        let (size, id) = (data.len() as u64, hex(&fid));
        let n = chunks(size);
        let cipher = Cipher::new(&c.key());
        let mut ask = json!({ "op": "fnew", "id": id, "size": size });
        let mut prev_missing = usize::MAX;
        let mut sent_last = 0usize;
        let mut stalled = 0u32;
        let mut batch = 12usize;
        let mut gap_ms = 15u64;
        loop {
            let missing = self.ask(c, &fid, &ask)?;
            if missing.is_empty() {
                self.set(&id, |p| p.done = 1.0);
                return Ok(FileRef {
                    id,
                    name: name.into(),
                    size,
                });
            }
            let todo: Vec<u32> = missing
                .iter()
                .flat_map(|&(a, b)| a..=b.min(n - 1))
                .collect();
            if sent_last > 0 {
                let loss = todo.len() as f32 / sent_last as f32;
                if loss < 0.02 {
                    batch = (batch + 4).min(MAX_BATCH);
                    gap_ms = gap_ms.saturating_sub(2).max(MIN_GAP_MS);
                } else if loss > 0.08 {
                    batch = (batch / 2).max(MIN_BATCH);
                    gap_ms = (gap_ms + 6).min(MAX_GAP_MS);
                }
            }
            if todo.len() < prev_missing {
                prev_missing = todo.len();
                stalled = 0;
            } else {
                stalled += 1;
                if stalled >= 12 {
                    return Err("O envio não terminou (rede instável).".into());
                }
            }
            sent_last = todo.len();
            let gap = Duration::from_millis(gap_ms);
            for (k, &i) in todo.iter().enumerate() {
                let start = i as usize * CHUNK;
                let part = &data[start..start + chunk_len(size, i)];
                let mut p = Vec::with_capacity(12 + SLOT);
                p.extend_from_slice(&fid);
                p.extend_from_slice(&i.to_be_bytes());
                p.extend(seal_chunk_with(&cipher, &fid, i, part));
                c.send(crate::voice_host::FPUT, &p);
                if (k + 1) % batch == 0 {
                    std::thread::sleep(gap);
                    if c.stopped() {
                        return Err("Saiu do servidor.".into());
                    }
                    let left = todo.len() - k;
                    self.set(&id, |p| p.done = 1.0 - left as f32 / n as f32);
                }
            }
            ask = json!({ "op": "fhave", "id": id });
        }
    }

    /// Downloads and decrypts an attachment.
    pub fn download(&self, c: &dyn Conn, f: &FileRef) -> Result<Vec<u8>, String> {
        let fid = f.fid().ok_or("Anexo inválido.")?;
        let n = chunks(f.size);
        {
            let mut downs = self.downs.lock().unwrap();
            if downs.contains_key(&fid) {
                return Err("Download já em andamento.".into());
            }
            downs.insert(
                fid,
                Down {
                    size: f.size,
                    parts: vec![None; n as usize],
                    gone: false,
                },
            );
        }
        let r = self.download_loop(c, f, fid, n);
        let d = self.downs.lock().unwrap().remove(&fid);
        r?;
        Ok(d.map(|d| d.parts.into_iter().flatten().flatten().collect())
            .unwrap_or_default())
    }

    fn download_loop(&self, c: &dyn Conn, f: &FileRef, fid: FileId, n: u32) -> Result<(), String> {
        let (mut best, mut since) = (0usize, Instant::now());
        let mut req_gap_ms = 20u64;
        let mut requested_last = 0usize;
        loop {
            let (missing, gone) = {
                let downs = self.downs.lock().unwrap();
                let Some(d) = downs.get(&fid) else {
                    return Err("Download cancelado.".into());
                };
                let have: Vec<bool> = d.parts.iter().map(Option::is_some).collect();
                (ranges(&have), d.gone)
            };
            if gone {
                return Err("O arquivo não está mais no servidor.".into());
            }
            if missing.is_empty() {
                self.set(&f.id, |p| p.done = 1.0);
                return Ok(());
            }
            if c.stopped() {
                return Err("Saiu do servidor.".into());
            }
            let left: usize = missing.iter().map(|r| (r.1 - r.0 + 1) as usize).sum();
            if requested_last > 0 {
                let loss = left as f32 / requested_last as f32;
                if loss < 0.02 {
                    req_gap_ms = req_gap_ms.saturating_sub(3).max(8);
                } else if loss > 0.10 {
                    req_gap_ms = (req_gap_ms + 8).min(55);
                }
            }
            requested_last = left;
            let got = n as usize - left;
            self.set(&f.id, |p| p.done = got as f32 / n as f32);
            if got > best {
                (best, since) = (got, Instant::now());
            } else if since.elapsed() > Duration::from_secs(10) {
                return Err("Sem resposta de quem hospeda.".into());
            }
            let req_gap = Duration::from_millis(req_gap_ms);
            let mut reqs = 0u32;
            for (a, b) in missing {
                let mut i = a;
                while i <= b {
                    let count = (b - i + 1).min(GET_RUN as u32) as u16;
                    let mut p = fid.to_vec();
                    p.extend(i.to_be_bytes());
                    p.extend(count.to_be_bytes());
                    c.send(crate::voice_host::FGET, &p);
                    std::thread::sleep(req_gap);
                    i += count as u32;
                    reqs += 1;
                    // Update progress and check cancellation/gone/stall inside long downloads.
                    if reqs.is_multiple_of(4) {
                        if c.stopped() {
                            return Err("Saiu do servidor.".into());
                        }
                        let (got_now, gone_now) = {
                            let downs = self.downs.lock().unwrap();
                            let Some(d) = downs.get(&fid) else {
                                return Err("Download cancelado.".into());
                            };
                            (d.parts.iter().filter(|x| x.is_some()).count(), d.gone)
                        };
                        if gone_now {
                            return Err("O arquivo não está mais no servidor.".into());
                        }
                        self.set(&f.id, |p| p.done = got_now as f32 / n as f32);
                        if got_now > best {
                            (best, since) = (got_now, Instant::now());
                        } else if since.elapsed() > Duration::from_secs(10) {
                            return Err("Sem resposta de quem hospeda.".into());
                        }
                    }
                }
            }
            // Stragglers of the last run.
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    /// A connection straight into a host store, dropping some datagrams.
    struct Fake {
        store: Mutex<Store>,
        t: Arc<Transfers>,
        n: std::sync::atomic::AtomicU32,
    }

    impl Conn for Fake {
        fn request(&self, v: &Value) {
            if let Some(r) = self.store.lock().unwrap().handle(v) {
                self.t.on_res(&r);
            }
        }
        fn send(&self, kind: u8, p: &[u8]) {
            // Every 7th datagram is lost.
            if self.n.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 7 == 3 {
                return;
            }
            let (fid, idx) = parse_id(p).unwrap();
            let mut s = self.store.lock().unwrap();
            if kind == crate::voice_host::FPUT {
                s.put(&KEY, fid, idx, &p[12..]);
            } else {
                let count = u16::from_be_bytes([p[12], p[13]]);
                for (i, sealed) in s.get(&fid, idx, count) {
                    let mut d = fid.to_vec();
                    d.extend(i.to_be_bytes());
                    d.extend(sealed);
                    self.t.on_data(&KEY, &d);
                }
            }
        }
        fn key(&self) -> [u8; 32] {
            KEY
        }
        fn stopped(&self) -> bool {
            false
        }
    }

    #[test]
    fn upload_then_download_with_loss() {
        let dir = std::env::temp_dir().join(format!("instscreen-tr-{}", rand::random::<u32>()));
        let t = Arc::new(Transfers::default());
        let c = Fake {
            store: Mutex::new(Store::at(dir.clone()).unwrap()),
            t: t.clone(),
            n: Default::default(),
        };
        let data: Vec<u8> = (0..45_321u32).map(|i| (i * 7) as u8).collect();
        let f = t.upload(&c, &data, "foto.png").unwrap();
        assert_eq!((f.size, f.name.as_str()), (data.len() as u64, "foto.png"));
        assert_eq!(t.download(&c, &f).unwrap(), data);
        assert_eq!(t.progress.lock().unwrap()[&f.id].done, 1.0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn upload_store_and_serve() {
        let dir = std::env::temp_dir().join(format!("instscreen-anexos-{}", rand::random::<u32>()));
        let mut s = Store::at(dir.clone()).unwrap();
        let data: Vec<u8> = (0..2500u32).map(|i| i as u8).collect();
        let fid: FileId = [1, 2, 3, 4, 5, 6, 7, 8];
        let id = hex(&fid);
        let r = s
            .handle(&json!({"op":"fnew","id":id,"size":data.len()}))
            .unwrap();
        assert_eq!(r["missing"], json!([[0, 2]]));
        let big = s.handle(&json!({"op":"fnew","id":"0000000000000009","size":MAX_FILE + 1}));
        assert!(big.unwrap()["error"].is_string());
        // Junk, wrong index binding and a foreign key are all refused.
        s.put(&KEY, fid, 0, &[0; 50]);
        s.put(&KEY, fid, 0, &seal_chunk(&KEY, &fid, 1, &data[..1000]));
        s.put(&KEY, fid, 0, &seal_chunk(&[1; 32], &fid, 0, &data[..1000]));
        s.put(&KEY, fid, 2, &seal_chunk(&KEY, &fid, 2, &data[2000..]));
        let r = s.handle(&json!({"op":"fhave","id":id})).unwrap();
        assert_eq!(r["missing"], json!([[0, 1]]));
        assert!(
            s.get(&fid, 0, 3).is_empty(),
            "not served before it is complete"
        );
        for i in 0..2u32 {
            let part = &data[i as usize * CHUNK..(i as usize + 1) * CHUNK];
            s.put(&KEY, fid, i, &seal_chunk(&KEY, &fid, i, part));
        }
        assert_eq!(
            s.handle(&json!({"op":"fhave","id":id})).unwrap()["missing"],
            json!([])
        );
        let got = s.get(&fid, 0, 99);
        assert_eq!(got.len(), 3);
        let back: Vec<u8> = got
            .iter()
            .flat_map(|(i, b)| open_chunk(&KEY, &fid, *i, b).unwrap())
            .collect();
        assert_eq!(back, data);
        // Only sealed bytes on disk.
        let disk = std::fs::read(s.find(&fid).unwrap().0).unwrap();
        assert!(!disk.windows(32).any(|w| w == &data[100..132]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unfinished_uploads_are_bounded() {
        let dir = std::env::temp_dir().join(format!("instscreen-lim-{}", rand::random::<u32>()));
        let mut s = Store::at(dir.clone()).unwrap();
        let fnew = |i: u8| json!({"op":"fnew","id":hex(&[i; 8]),"size":5000});
        for i in 0..MAX_UPLOADS as u8 {
            assert!(s.handle(&fnew(i)).unwrap()["missing"].is_array());
        }
        assert!(
            s.handle(&fnew(99)).unwrap()["error"].is_string(),
            "too many at once"
        );
        assert!(
            s.handle(&fnew(0)).unwrap()["missing"].is_array(),
            "a resend still works"
        );
        let parts = || std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(parts(), MAX_UPLOADS);
        s.purge(Instant::now() + STALE);
        assert_eq!(
            (s.uploads.len(), parts()),
            (0, 0),
            "idle uploads and their files are gone"
        );
        assert!(s.handle(&fnew(99)).unwrap()["missing"].is_array());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn helpers() {
        assert_eq!(
            ranges(&[true, false, false, true, false]),
            vec![(1, 2), (4, 4)]
        );
        assert_eq!((chunks(0), chunks(1000), chunks(1001)), (1, 1, 2));
        assert_eq!((chunk_len(1500, 1), chunk_len(0, 0)), (500, 0));
        let f = |n: &str| FileRef {
            id: "00".into(),
            name: n.into(),
            size: 1,
        };
        assert!(f("a.PNG").is_image() && f("v.mp4").openable());
        assert!(f("v.MOV").is_video() && !f("a.png").is_video());
        assert!(!f("virus.exe").openable() && !f("x.bat").openable() && !f("semext").openable());
        assert!(f("a.png ").is_image());
    }

    #[test]
    fn cache_path_sanitizes_reserved_and_bidi_and_malformed_fhave() {
        let f1 = FileRef {
            id: "0102030405060708".into(),
            name: "CON.txt".into(),
            size: 1,
        };
        let p1 = cache_path(&f1).unwrap();
        let n1 = p1.file_name().unwrap().to_string_lossy();
        assert!(!n1.eq_ignore_ascii_case("CON.txt") && n1.contains("CON"));
        let f2 = FileRef {
            id: "0102030405060708".into(),
            name: "foto\u{202E}gpj.exe".into(),
            size: 1,
        };
        let p2 = cache_path(&f2).unwrap();
        let n2 = p2.file_name().unwrap().to_string_lossy();
        assert!(!n2.contains('\u{202E}'));

        // Malformed fhave JSON must resolve to Err, not Ok(vec![]).
        let t = Transfers::default();
        let fid: FileId = [0x11; 8];
        t.on_res(&json!({"op": "fhave", "id": hex(&fid), "missing": "not-an-array"}));
        let res = t.ups.lock().unwrap().remove(&fid).unwrap();
        assert!(res.is_err());
    }
}
