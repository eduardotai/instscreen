//! Persistent settings in %APPDATA%\instScreen\config.json (M5.5).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SourceChoice {
    Monitor(usize),
    Window(String),
    Webcam(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AudioChoice {
    /// System minus Discord when Discord runs, else whole system.
    Auto,
    System,
    App(String),
    /// Only these apps, mixed (older configs hold one `App`).
    Apps(Vec<String>),
    Off,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub source: SourceChoice,
    pub audio: AudioChoice,
    pub preset: usize,
    /// 0 = unknown (BWE only).
    pub upload_mbps: f32,
    pub max_viewers: usize,
    pub viewer_url: String,
    pub brokers: Vec<String>,
    /// Own signaling Worker (`wss://…`). Empty skips it; default is `relay::DEFAULT_SIGNAL_URL`.
    pub signal_url: String,
    /// Optional custom STUN servers (`host:port`); empty uses `stun::SERVERS`.
    pub stun_servers: Vec<String>,
    pub http_port: u16,
    /// Native viewer: name shown to the host.
    pub viewer_name: String,
    /// Native viewer: stream watch volume (0..1).
    pub stream_volume: f32,
    /// Playback device (WASAPI / PipeWire endpoint id); empty = system default.
    pub out_device: String,
    /// Our own bitrate for the chosen resolution (kbps); 0 = the preset's.
    pub custom_kbps: u32,
    /// Private stream: we accept each viewer (else anyone with the link gets in).
    pub private_stream: bool,
    /// Capture mouse cursor on screen shares.
    pub cursor: bool,
    /// Zero-cost Instant Replay buffer in seconds (0 = disabled).
    pub replay_secs: u32,
    /// Linux: follow the live Omarchy theme (off = the Foco palette).
    /// Kept on Windows too so a config file moves between systems unchanged; unused there.
    pub follow_omarchy_theme: bool,
    /// Linux: portal ScreenCast restore tokens of saved monitor picks, by connector name
    /// ("DP-3"; "portal" when the monitor is unknown). Rotated after every successful start.
    /// Kept on Windows too so a config file moves between systems unchanged; unused there.
    pub screencast_tokens: std::collections::BTreeMap<String, String>,
    /// Linux: restore token of the last "one window" pick. Unused on Windows.
    pub screencast_window_token: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            source: SourceChoice::Monitor(0),
            audio: AudioChoice::Auto,
            preset: 2, // 1080p60
            upload_mbps: 0.0,
            max_viewers: 5,
            viewer_url: crate::relay::DEFAULT_VIEWER_URL.into(),
            brokers: crate::relay::DEFAULT_BROKERS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            signal_url: crate::relay::DEFAULT_SIGNAL_URL.into(),
            stun_servers: vec![],
            http_port: 8787,
            viewer_name: String::new(),
            stream_volume: 1.0,
            out_device: String::new(),
            custom_kbps: 0,
            private_stream: false,
            cursor: true,
            replay_secs: 30,
            follow_omarchy_theme: cfg!(target_os = "linux"),
            screencast_tokens: Default::default(),
            screencast_window_token: None,
        }
    }
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn path() -> Option<PathBuf> {
    Some(crate::platform::paths::config_dir().join("config.json"))
}

impl AppConfig {
    pub fn load() -> Self {
        let Some(p) = path() else {
            return Self::default();
        };
        match std::fs::read_to_string(&p) {
            Ok(s) => match Self::parse_with_migration(&s) {
                Some((c, migrated)) => {
                    if migrated {
                        c.save();
                    }
                    c
                }
                None => {
                    // Unreadable JSON: keep it aside so a subsequent save never silently
                    // replaces the user's `auth` (identity on servers) without a backup.
                    let aside = p.with_extension(format!("ilegivel-{}.json", unix_secs()));
                    let _ = std::fs::rename(&p, aside);
                    Self::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                // Transient I/O lock (e.g. antivirus or parallel instance): never rename/delete.
                eprintln!("[config] erro lendo {}: {e}", p.display());
                Self::default()
            }
        }
    }

    /// Old GitHub Pages address, any trailing slash, case, or surrounding whitespace.
    fn is_legacy_github_pages_viewer_url(url: &str) -> bool {
        let normalized = url.trim().trim_end_matches('/').to_ascii_lowercase();
        normalized
            .strip_prefix("https://")
            .or_else(|| normalized.strip_prefix("http://"))
            .is_some_and(|rest| rest == "eduardotai.github.io/instscreen")
    }

    /// Rewrites a stored GitHub Pages viewer URL to `DEFAULT_VIEWER_URL`. Custom and empty
    /// values stay as they are. Returns whether the field changed (caller should persist).
    fn migrate_legacy_viewer_url(url: &mut String) -> bool {
        if Self::is_legacy_github_pages_viewer_url(url) {
            *url = crate::relay::DEFAULT_VIEWER_URL.to_string();
            true
        } else {
            false
        }
    }

    /// Settings from JSON (a UTF-8 BOM, as old Notepad writes, is fine), values kept in range.
    #[cfg(test)]
    pub(crate) fn parse(s: &str) -> Option<Self> {
        Self::parse_with_migration(s).map(|(c, _)| c)
    }

    pub(crate) fn parse_with_migration(s: &str) -> Option<(Self, bool)> {
        let mut c: AppConfig = serde_json::from_str(s.trim_start_matches('\u{feff}')).ok()?;
        c.preset = c.preset.min(crate::pipeline::Preset::ALL.len() - 1);
        c.max_viewers = c.max_viewers.clamp(1, 10);
        c.stream_volume = if c.stream_volume.is_finite() {
            c.stream_volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        c.upload_mbps = if c.upload_mbps.is_finite() {
            c.upload_mbps.clamp(0.0, 10_000.0)
        } else {
            0.0
        };
        c.http_port = if c.http_port < 1024 {
            8787
        } else {
            c.http_port.min(65520)
        };
        c.custom_kbps = c.custom_kbps.min(50_000);
        c.replay_secs = c.replay_secs.min(120);
        c.brokers.retain(|b| !b.trim().is_empty());
        if c.brokers.is_empty() {
            c.brokers = crate::relay::DEFAULT_BROKERS
                .iter()
                .map(|s| s.to_string())
                .collect();
        }
        c.signal_url = c.signal_url.trim().to_string();
        if c.signal_url.is_empty() {
            c.signal_url = crate::relay::DEFAULT_SIGNAL_URL.into();
        }
        if let AudioChoice::App(a) = &c.audio {
            c.audio = AudioChoice::Apps(vec![a.clone()]);
        }
        let migrated = Self::migrate_legacy_viewer_url(&mut c.viewer_url);
        Some((c, migrated))
    }

    pub fn save(&self) {
        if cfg!(test) {
            return; // the UI tests click around: never into the settings of whoever runs them
        }
        let Some(p) = path() else { return };
        let Ok(json) = serde_json::to_string_pretty(self) else {
            return;
        };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Write-then-rename with PID-scoped temp file so a crash or parallel instance never truncates.
        let tmp = p.with_extension(format!("json.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follow_omarchy_theme_roundtrip_and_old_config() {
        let c = AppConfig {
            follow_omarchy_theme: !AppConfig::default().follow_omarchy_theme,
            ..Default::default()
        };
        let back = AppConfig::parse(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.follow_omarchy_theme, c.follow_omarchy_theme);
        // A config written before the field existed gets the platform default.
        let old = AppConfig::parse(r#"{"preset":1}"#).unwrap();
        assert_eq!(old.follow_omarchy_theme, cfg!(target_os = "linux"));
    }

    #[test]
    fn screencast_tokens_roundtrip_and_old_config() {
        let mut c = AppConfig::default();
        c.screencast_tokens.insert("DP-3".into(), "tok-a".into());
        c.screencast_window_token = Some("tok-w".into());
        let back = AppConfig::parse(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(
            back.screencast_tokens.get("DP-3").map(String::as_str),
            Some("tok-a")
        );
        assert_eq!(back.screencast_window_token.as_deref(), Some("tok-w"));
        // A config written before the fields existed loads with them empty.
        let old = AppConfig::parse(r#"{"preset":1,"cursor":false}"#).unwrap();
        assert!(old.screencast_tokens.is_empty());
        assert!(old.screencast_window_token.is_none());
    }

    #[test]
    fn roundtrip_and_defaults() {
        let c = AppConfig {
            source: SourceChoice::Window("Jogo".into()),
            audio: AudioChoice::App("game.exe".into()),
            ..Default::default()
        };
        let s = serde_json::to_string(&c).unwrap();
        let back: AppConfig = serde_json::from_str(&s).unwrap();
        assert_eq!(back.source, c.source);
        assert_eq!(back.audio, c.audio);
        // Old/partial files fill in defaults.
        let partial: AppConfig = serde_json::from_str(r#"{"preset":1}"#).unwrap();
        assert_eq!(partial.preset, 1);
        assert_eq!(partial.max_viewers, 5);
        // Saved by old Notepad (UTF-8 BOM): still read.
        let bom = format!("\u{feff}{s}");
        assert_eq!(AppConfig::parse(&bom).unwrap().preset, c.preset);
        assert_eq!(
            AppConfig::parse(r#"{"preset":99,"stream_volume":7}"#)
                .unwrap()
                .preset,
            3
        );
        assert!(
            AppConfig::parse("{quebrado").is_none(),
            "load() moves it aside"
        );
        let clamped = AppConfig::parse(
            r#"{"upload_mbps":999999,"http_port":80,"brokers":[],"stream_volume":5.0}"#,
        )
        .unwrap();
        assert_eq!(clamped.upload_mbps, 10_000.0);
        assert_eq!(clamped.http_port, 8787);
        assert!(!clamped.brokers.is_empty());
        assert_eq!(clamped.stream_volume, 1.0);
        // Servidor-only fields in an old config.json are ignored and dropped on save.
        let old = AppConfig::parse(
            r#"{"preset":2,"auth":"deadbeef","voice_code":"abc","saved_servers":[["x","y"]],"bio":"oi"}"#,
        )
        .unwrap();
        assert_eq!(old.preset, 2);
        let dumped = serde_json::to_string(&old).unwrap();
        assert!(!dumped.contains("auth"));
        assert!(!dumped.contains("voice_code"));
        assert!(!dumped.contains("saved_servers"));
    }

    #[test]
    fn migrates_old_github_pages_viewer_url() {
        let cases = [
            "https://eduardotai.github.io/instscreen/",
            "https://eduardotai.github.io/instscreen",
            " HTTPS://EduardoTai.GitHub.io/instScreen/ ",
            "http://eduardotai.github.io/instscreen/",
        ];
        for raw in cases {
            let json = format!(
                r#"{{"viewer_url":{}}}"#,
                serde_json::to_string(raw).unwrap()
            );
            let (c, migrated) = AppConfig::parse_with_migration(&json).unwrap();
            assert!(migrated, "raw={raw:?}");
            assert_eq!(
                c.viewer_url,
                crate::relay::DEFAULT_VIEWER_URL,
                "raw={raw:?}"
            );
        }
    }

    #[test]
    fn keeps_custom_viewer_url() {
        let (c, migrated) =
            AppConfig::parse_with_migration(r#"{"viewer_url":"https://cdn.example/viewer/"}"#)
                .unwrap();
        assert!(!migrated);
        assert_eq!(c.viewer_url, "https://cdn.example/viewer/");
    }

    #[test]
    fn empty_viewer_url_stays_empty() {
        let (c, migrated) = AppConfig::parse_with_migration(r#"{"viewer_url":""}"#).unwrap();
        assert!(!migrated);
        assert_eq!(c.viewer_url, "");
        // Missing field still fills today's default (the public viewer).
        let (c, migrated) = AppConfig::parse_with_migration("{}").unwrap();
        assert!(!migrated);
        assert_eq!(c.viewer_url, crate::relay::DEFAULT_VIEWER_URL);
    }

    #[test]
    fn signal_url_defaults_and_roundtrips() {
        let old = AppConfig::parse(r#"{"preset":1}"#).unwrap();
        assert_eq!(old.signal_url, crate::relay::DEFAULT_SIGNAL_URL);
        let custom = AppConfig::parse(r#"{"signal_url":"wss://sinal.example/"}"#).unwrap();
        assert_eq!(custom.signal_url, "wss://sinal.example/");
        let empty = AppConfig::parse(r#"{"signal_url":"  "}"#).unwrap();
        assert_eq!(empty.signal_url, crate::relay::DEFAULT_SIGNAL_URL);
    }
}
