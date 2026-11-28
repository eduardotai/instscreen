//! Persistent settings in %APPDATA%\instScreen\config.json (M5.5).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SourceChoice {
    Monitor(usize),
    Window(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AudioChoice {
    /// System minus Discord when Discord runs, else whole system.
    Auto,
    System,
    App(String),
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
    pub http_port: u16,
    /// Native viewer: name shown to the host, and playback volume (0..1).
    pub viewer_name: String,
    pub volume: f32,
    /// Last voice room code joined.
    pub voice_code: String,
    /// This person's secret: their public id on servers derives from it. Only the host of a
    /// server receives it (encrypted); everyone else sees the derived id.
    pub auth: String,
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
            http_port: 8787,
            viewer_name: String::new(),
            volume: 1.0,
            voice_code: String::new(),
            auth: crate::session::random_id(32),
        }
    }
}

fn path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("instScreen").join("config.json"))
}

impl AppConfig {
    pub fn load() -> Self {
        path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .map(|mut c: AppConfig| {
                c.preset = c.preset.min(crate::pipeline::Preset::ALL.len() - 1);
                c.max_viewers = c.max_viewers.clamp(1, 10);
                c.volume = c.volume.clamp(0.0, 1.0);
                c
            })
            .unwrap_or_default()
    }

    pub fn save(&self) {
        if let Some(p) = path() {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            // Write-then-rename so a crash mid-write never leaves a truncated config.
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, serde_json::to_string_pretty(self).unwrap_or_default()).is_ok()
            {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    }
}
