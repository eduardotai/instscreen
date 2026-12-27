//! One link, several screens. The room owns what the link is made of (keys, signaling, the local web
//! server) and the list of screens on air; each screen keeps its own pipeline and [`Hub`].
//! It lives until the last share in it stops, so any screen can come and go, the first one included.

use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use crate::audio::AudioMode;
use crate::capture::Source;
use crate::rtc::{Door, Hub};
use crate::session::{Room, random_id};
use crate::signal::{HttpServer, OfferReq, Relay, RelayConfig, answer_offer, token_eq};

/// What a viewer is told about a screen. Never a window title or a device name: the link may be with
/// people who should not read them.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ScreenInfo {
    pub id: String,
    /// "Tela", "Câmera 2"...
    pub label: String,
    /// "monitor", "window" or "webcam".
    pub kind: String,
    /// Screens with the same value carry the same sound, so a viewer plays only one of them.
    /// "" = silent, "pc" = everything the PC plays (which includes any single app).
    #[serde(default)]
    pub sound: String,
}

struct Screen {
    info: ScreenInfo,
    hub: Arc<Hub>,
}

/// The part the signaling threads hold.
struct Desk {
    token: Mutex<String>,
    screens: Mutex<Vec<Screen>>,
}

pub struct ShareRoom {
    pub door: Arc<Door>,
    desk: Arc<Desk>,
    keys: Mutex<Room>,
    cfg: Option<RelayConfig>,
    relay: Mutex<Option<Relay>>,
    /// `None` only in the UI tests, which open nothing.
    http: Option<HttpServer>,
    #[cfg(test)]
    pub test_link: Mutex<Option<String>>,
    /// The link's own media key and relay room go to one screen only, once.
    link_key_taken: AtomicBool,
}

fn new_keys() -> Room {
    Room {
        id: random_id(10),
        token: random_id(22),
        secret: random_id(32),
    }
}

fn sound_of(audio: &AudioMode) -> String {
    let apps = |mut pids: Vec<u32>| {
        pids.sort_unstable();
        let ids: Vec<String> = pids.iter().map(u32::to_string).collect();
        format!("app{}", ids.join("-"))
    };
    match audio {
        AudioMode::Off => String::new(),
        AudioMode::System | AudioMode::SystemExcept { .. } => "pc".into(),
        AudioMode::App { pid, .. } => apps(vec![*pid]),
        AudioMode::Apps(a) => apps(a.iter().map(|x| x.0).collect()),
    }
}

/// "Tela", then "Tela 2": the lowest number not on air.
fn free_label(kind: &str, taken: &[&str]) -> String {
    let base = match kind {
        "window" => "Janela",
        "webcam" => "Câmera",
        _ => "Tela",
    };
    (1..)
        .map(|n| match n {
            1 => base.to_string(),
            n => format!("{base} {n}"),
        })
        .find(|l| !taken.contains(&l.as_str()))
        .unwrap_or_default()
}

fn error(status: u16, text: &str) -> (u16, String) {
    (status, serde_json::json!({ "error": text }).to_string())
}

impl Desk {
    fn list(&self) -> Vec<ScreenInfo> {
        let screens = self.screens.lock().unwrap();
        screens.iter().map(|s| s.info.clone()).collect()
    }

    /// One request from a viewer. `body.screen` says which screen; without it (viewers from before
    /// there were several) it is the first one.
    fn answer(&self, body: &str, allow_relay: bool, stun: bool) -> (u16, String) {
        let Ok(req) = serde_json::from_str::<OfferReq>(body) else {
            return error(400, "pedido inválido");
        };
        let token = self.token.lock().unwrap().clone();
        if !token_eq(&req.t, &token) {
            return error(
                403,
                "Esse link não vale mais. Peça um link novo para quem transmite.",
            );
        }
        let (first, wanted, publishing) = {
            let s = self.screens.lock().unwrap();
            let find = |f: &dyn Fn(&Screen) -> bool| s.iter().find(|x| f(x));
            (
                s.first().map(|x| x.hub.clone()),
                match req.screen.is_empty() {
                    true => s.first(),
                    false => find(&|x| x.info.id == req.screen),
                }
                .map(|x| (x.info.id.clone(), x.hub.clone())),
                req.sfu_answer
                    .then(|| find(&|x| x.hub.has_relay_session(req.session_id.trim())))
                    .flatten()
                    .map(|x| (x.info.id.clone(), x.hub.clone())),
            )
        };
        let Some(first) = first else {
            return error(409, "A transmissão terminou.");
        };
        // The answer to a session belongs to the screen that opened it, wherever that is now.
        let wanted = publishing.or(wanted);
        if wanted.is_none() || req.wants_list() {
            // Strangers do not even learn how many screens there are.
            if let Some(why) = first.turned_away(&req.name, &req.cid) {
                return error(409, &why);
            }
            if let Some(wait) = first.knock_with_cid(&req.name, &req.cid) {
                return (200, serde_json::json!({ "wait": wait }).to_string());
            }
        }
        if req.wants_list() {
            return (
                200,
                serde_json::json!({ "screens": self.list() }).to_string(),
            );
        }
        let Some((id, hub)) = wanted else {
            let gone = serde_json::json!({
                "error": "Essa tela não está mais sendo transmitida.",
                "gone": true,
                "screens": self.list(),
            });
            return (410, gone.to_string());
        };
        let (status, res) = answer_offer(&hub, &token, body, allow_relay, stun);
        if *self.token.lock().unwrap() != token {
            // The link changed while we were letting them in.
            hub.send_away(&req.name, &req.cid);
            return error(
                403,
                "Esse link não vale mais. Peça um link novo para quem transmite.",
            );
        }
        let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&res) else {
            return (status, res);
        };
        if v.get("answer").is_none() && v.get("relay").is_none() {
            return (status, res);
        }
        v["screen"] = id.into();
        v["screens"] = serde_json::json!(self.list());
        (status, v.to_string())
    }
}

impl ShareRoom {
    pub fn open(door: Arc<Door>, http_port: u16, cfg: Option<RelayConfig>) -> Result<Arc<Self>> {
        let keys = new_keys();
        let desk = Arc::new(Desk {
            token: Mutex::new(keys.token.clone()),
            screens: Mutex::new(Vec::new()),
        });
        let http = {
            let desk = desk.clone();
            HttpServer::start(
                http_port,
                Arc::new(move |body: &str, on_lan| desk.answer(body, false, !on_lan)),
            )?
        };
        let room = Self {
            door,
            desk,
            relay: Mutex::new(None),
            keys: Mutex::new(keys),
            cfg,
            http: Some(http),
            #[cfg(test)]
            test_link: Mutex::default(),
            link_key_taken: AtomicBool::new(false),
        };
        room.connect();
        Ok(Arc::new(room))
    }

    /// (Re)starts the internet signaling with the current keys.
    fn connect(&self) {
        let Some(cfg) = &self.cfg else { return };
        let desk = self.desk.clone();
        let started = Relay::start(
            cfg.clone(),
            &self.keys.lock().unwrap(),
            Arc::new(move |body: &str| desk.answer(body, true, true)),
        );
        *self.relay.lock().unwrap() = started
            .map_err(|e| eprintln!("[relay] indisponível: {e:#}"))
            .ok();
    }

    /// Relay room and media key of a screen. The first one uses the link's, so that viewers from
    /// before v0.12.8 can still read it. The others get their own, which viewers never learn.
    fn point_to_relay(&self, hub: &Hub) {
        let Some(cfg) = &self.cfg else { return };
        let own = self.link_key_taken.swap(true, Relaxed);
        let k = match own {
            true => new_keys(),
            false => self.keys.lock().unwrap().clone(),
        };
        hub.configure_sfu(cfg.signal_url.clone(), k.id, k.token, &k.secret, own);
    }

    /// Puts a screen on air. Returns its id.
    pub fn add(&self, source: &Source, audio: &AudioMode, hub: &Arc<Hub>) -> String {
        self.point_to_relay(hub);
        if self.cfg.is_some() {
            let hub = hub.clone();
            let _ = std::thread::Builder::new()
                .name("instscreen-sfu-health".into())
                .spawn(move || hub.refresh_sfu_health());
        }
        let kind = match source {
            Source::Monitor { .. } => "monitor",
            Source::Window { .. } => "window",
            Source::Webcam { .. } => "webcam",
        };
        let id = random_id(8);
        let mut screens = self.desk.screens.lock().unwrap();
        let taken: Vec<&str> = screens.iter().map(|s| s.info.label.as_str()).collect();
        let info = ScreenInfo {
            id: id.clone(),
            label: free_label(kind, &taken),
            kind: kind.into(),
            sound: sound_of(audio),
        };
        screens.push(Screen {
            info,
            hub: hub.clone(),
        });
        id
    }

    pub fn remove(&self, id: &str) {
        self.desk
            .screens
            .lock()
            .unwrap()
            .retain(|s| s.info.id != id);
    }

    pub fn screens(&self) -> Vec<ScreenInfo> {
        self.desk.list()
    }

    /// A new link for the same screens. The old one stops working and everybody leaves.
    pub fn renew(&self) {
        let keys = new_keys();
        // The token first: from here on nobody gets in with the old link.
        *self.desk.token.lock().unwrap() = keys.token.clone();
        *self.keys.lock().unwrap() = keys;
        self.link_key_taken.store(false, Relaxed);
        self.door.forget_everyone();
        let screens = self.desk.screens.lock().unwrap();
        let hubs: Vec<_> = screens.iter().map(|s| s.hub.clone()).collect();
        drop(screens);
        for hub in &hubs {
            self.point_to_relay(hub);
            hub.empty();
        }
        self.connect();
    }

    pub fn lan_links(&self) -> Vec<String> {
        match &self.http {
            Some(http) => http.lan_links(&self.desk.token.lock().unwrap()),
            None => vec!["http://192.168.0.2:8787/#t=chave".into()],
        }
    }

    pub fn internet_link(&self) -> Option<String> {
        #[cfg(test)]
        if self.http.is_none() {
            return self.test_link.lock().unwrap().clone();
        }
        self.relay.lock().unwrap().as_ref()?;
        Some(self.cfg.as_ref()?.link(&self.keys.lock().unwrap()))
    }

    /// (servers connected, servers configured) for the internet signaling.
    pub fn relay_status(&self) -> Option<(usize, usize)> {
        self.relay.lock().unwrap().as_ref().map(|r| {
            let c = r.connected.lock().unwrap();
            (c.iter().filter(|x| **x).count(), c.len())
        })
    }
}

#[cfg(test)]
impl ShareRoom {
    /// A link with nothing behind it (no web server, no signaling), for the UI tests.
    pub fn test_live(link: &str, max_peers: usize) -> Arc<Self> {
        let keys = new_keys();
        Arc::new(Self {
            door: Door::new(max_peers),
            desk: Arc::new(Desk {
                token: Mutex::new(keys.token.clone()),
                screens: Mutex::default(),
            }),
            keys: Mutex::new(keys),
            cfg: None,
            relay: Mutex::default(),
            http: None,
            test_link: Mutex::new(Some(link.into())),
            link_key_taken: AtomicBool::new(false),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn monitor() -> Source {
        Source::Monitor {
            index: 0,
            name: "Dell do trabalho".into(),
            w: 1920,
            h: 1080,
        }
    }

    fn window() -> Source {
        Source::Window {
            id: serde_json::from_value(json!(7)).unwrap(),
            title: "Extrato do banco".into(),
        }
    }

    /// A room whose relay looks up, without any network.
    fn room(max: usize, port: u16) -> Arc<ShareRoom> {
        let cfg = RelayConfig {
            brokers: vec!["ws://127.0.0.1:9/mqtt".into()],
            viewer_url: "https://example.org/".into(),
            signal_url: String::new(),
        };
        ShareRoom::open(Door::new(max), port, Some(cfg)).unwrap()
    }

    fn screen(room: &ShareRoom, source: &Source) -> (Arc<Hub>, String) {
        let hub = Hub::behind(room.door.clone(), 4000, 0, Arc::new(|| {}));
        let id = room.add(source, &AudioMode::System, &hub);
        hub.test_force_relay(true);
        (hub, id)
    }

    fn ask(room: &ShareRoom, name: &str, extra: Value) -> (u16, Value) {
        let token = room.desk.token.lock().unwrap().clone();
        let mut body =
            json!({ "t": token, "name": name, "cid": format!("cid{name}00000"), "mk": 1 });
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        let (st, res) = room.desk.answer(&body.to_string(), true, false);
        (st, serde_json::from_str(&res).unwrap())
    }

    fn join(room: &ShareRoom, name: &str, screen: &str) -> (u16, Value) {
        let sdp = json!({ "type": "offer", "sdp": "x" });
        ask(room, name, json!({ "sdp": sdp, "screen": screen }))
    }

    #[test]
    fn one_link_reaches_every_screen_and_says_what_there_is() {
        let room = room(5, 19010);
        let (a, a_id) = screen(&room, &monitor());
        let (b, b_id) = screen(&room, &window());
        // A viewer from before: no screen in the request.
        let (st, v) = join(&room, "Ana", "");
        assert_eq!((st, v["screen"].as_str()), (200, Some(a_id.as_str())));
        assert_eq!(v["screens"].as_array().unwrap().len(), 2);
        assert!(!v.to_string().contains("banco") && !v.to_string().contains("Dell"));
        let (st, v) = join(&room, "Ana", &b_id);
        assert_eq!((st, v["screen"].as_str()), (200, Some(b_id.as_str())));
        assert_eq!((a.len(), b.len()), (1, 1));
        assert_eq!(a.people().len(), 1);
        assert_eq!(a.people()[0].1, 2);

        // The first one stops: the link goes on, and its name is free again.
        room.remove(&a_id);
        a.close_all();
        let (st, v) = join(&room, "Ana", &a_id);
        assert_eq!((st, v["gone"].as_bool()), (410, Some(true)));
        assert_eq!(v["screens"].as_array().unwrap().len(), 1);
        assert_eq!(join(&room, "Bia", "").1["screen"], b_id.as_str());
        let (_, c_id) = screen(&room, &window());
        let labels: Vec<_> = room.screens().into_iter().map(|s| s.label).collect();
        assert_eq!(labels, ["Janela", "Janela 2"]);
        let (_, v) = ask(&room, "Bia", json!({ "screens": 1 }));
        assert_eq!(v["screens"][1]["id"], c_id.as_str());
    }

    #[test]
    fn a_person_takes_one_seat_and_is_removed_from_everywhere() {
        let room = room(2, 19030);
        let (a, a_id) = screen(&room, &monitor());
        let (b, b_id) = screen(&room, &window());
        for name in ["Ana", "Bia"] {
            for id in [&a_id, &b_id] {
                assert_eq!(join(&room, name, id).0, 200, "{name}");
            }
        }
        for id in [&a_id, &b_id] {
            assert_eq!(join(&room, "Rui", id).0, 409, "full");
        }
        let keys = [a.rotated_media_key(), b.rotated_media_key()];
        let ana = a.people()[0].0.id;
        b.kick(ana); // the id is from the other screen
        assert_eq!((a.len(), b.len()), (1, 1));
        assert_ne!(a.rotated_media_key(), keys[0], "Ana knew it");
        assert_ne!(b.rotated_media_key(), keys[1], "Ana knew it");
        for id in [&a_id, &b_id] {
            assert_eq!(join(&room, "Ana", id).0, 409);
        }
        assert_eq!(join(&room, "Rui", &b_id).0, 200, "her seat is free");
        let (st, v) = ask(&room, "Ana", json!({ "screens": 1 }));
        assert_eq!((st, v.get("screens")), (409, None));
    }

    #[test]
    fn strangers_wait_outside_without_learning_what_is_on() {
        let room = room(5, 19050);
        let (a, _) = screen(&room, &monitor());
        let (b, b_id) = screen(&room, &window());
        assert_eq!(join(&room, "Ana", &b_id).0, 200);
        a.set_private(true);
        for extra in [
            json!({ "screens": 1 }),
            json!({ "screen": "naoexiste", "sdp": {} }),
            json!({ "screen": b_id, "sdp": {} }),
        ] {
            let (_, v) = ask(&room, "Rui", extra);
            assert!(v["wait"].is_string() && v.get("screens").is_none(), "{v}");
        }
        assert_eq!(b.pending(), ["Rui"], "asked on any screen, once");
        // Already watching any screen: may open the others.
        let (st, _) = join(&room, "Ana", "");
        assert_eq!(st, 200);
        b.answer("Rui", true);
        assert_eq!(join(&room, "Rui", "").0, 200);
        assert_eq!(join(&room, "Rui", &b_id).0, 200);
    }

    /// Two screens with one key would repeat (key, counter) pairs, which breaks AES-GCM.
    #[test]
    fn no_two_screens_ever_share_a_media_key() {
        let room = room(5, 19070);
        let link_key = |hubs: &[&Arc<Hub>]| {
            let keys: Vec<_> = hubs.iter().filter_map(|h| h.rotated_media_key()).collect();
            let mut unique = keys.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(unique.len(), keys.len());
            hubs.len() - keys.len()
        };
        let (a, a_id) = screen(&room, &monitor());
        let (b, _) = screen(&room, &monitor());
        assert_eq!(link_key(&[&a, &b]), 1);
        room.remove(&a_id);
        a.close_all();
        let (c, _) = screen(&room, &monitor());
        assert_eq!(link_key(&[&b, &c]), 0, "the link key was used already");
        let old = [b.rotated_media_key(), c.rotated_media_key()];
        room.renew();
        assert_eq!(link_key(&[&b, &c]), 1);
        assert_ne!([b.rotated_media_key(), c.rotated_media_key()], old);
    }

    #[test]
    fn a_new_link_keeps_the_screens_and_nobody_else() {
        let room = room(5, 19090);
        let (a, _) = screen(&room, &monitor());
        let (b, b_id) = screen(&room, &window());
        join(&room, "Ana", "");
        join(&room, "Ana", &b_id);
        let old_link = room.internet_link().unwrap();
        let old = room.desk.token.lock().unwrap().clone();
        room.renew();
        assert_ne!(room.internet_link().unwrap(), old_link);
        assert_eq!((a.len(), b.len()), (0, 0));
        let sdp = json!({ "type": "offer", "sdp": "x" });
        assert_eq!(ask(&room, "Ana", json!({ "t": old, "sdp": sdp })).0, 403);
        assert_eq!(join(&room, "Ana", &b_id).0, 200);
        assert_eq!(room.screens().len(), 2);
    }
}
