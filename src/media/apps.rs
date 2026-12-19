//! Which processes belong in the per-app audio picker, and how a captured window maps onto them.
//! Pure helpers: the OS twins collect window owners and audio sessions; this module filters,
//! deduplicates and matches.

use crate::config::AudioChoice;

/// One entry in the "Só alguns apps" picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioApp {
    /// Identity stored in [`AudioChoice`] (exe basename / PipeWire binary).
    pub id: String,
    /// Label shown in the combo (window title, else a friendly exe name).
    pub label: String,
}

impl AudioApp {
    pub fn display(&self) -> &str {
        if self.label.trim().is_empty() {
            &self.id
        } else {
            &self.label
        }
    }
}

/// A window or audio-session candidate that can seed the picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppCandidate {
    pub pid: u32,
    pub exe: String,
    pub title: Option<String>,
    pub has_window: bool,
    pub has_audio: bool,
}

/// What to do with a window→audio match given the current audio choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoAudioAction {
    /// Switch audio to this app (still on Auto/System, or on the last auto-match).
    Apply,
    /// Already capturing this app.
    Keep,
    /// The user picked something else (or turned audio off): show a one-click offer.
    Offer,
}

/// Lowercases, strips directories and a trailing `.exe`, so Windows and Linux names compare equal.
pub fn normalize_app_id(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    let lower = base.to_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

pub fn ids_equal(a: &str, b: &str) -> bool {
    let a = normalize_app_id(a);
    let b = normalize_app_id(b);
    !a.is_empty() && a == b
}

pub fn is_self_process(name: &str) -> bool {
    normalize_app_id(name) == "instscreen"
}

/// Shell, service and compositor processes that are never a useful per-app audio source.
pub fn is_system_process(name: &str) -> bool {
    let n = normalize_app_id(name);
    if n.is_empty() || is_self_process(&n) {
        return true;
    }
    SYSTEM.contains(&n.as_str())
        || n.starts_with("systemd")
        || n.starts_with("dbus-")
        || n.starts_with("xdg-desktop-portal")
        || n.starts_with("xdg-document-portal")
}

/// Crash handlers, GPU/renderer helpers, Electron/browser workers, frame hosts.
pub fn is_helper_process(name: &str) -> bool {
    let n = normalize_app_id(name);
    HELPERS.contains(&n.as_str())
        || n.contains("crashpad")
        || n.contains("crashhandler")
        || n.contains("crashreporter")
        || n.ends_with("-gpu")
        || n.ends_with("-renderer")
        || n.ends_with("webhelper")
        || n.ends_with("_helper")
        || n.ends_with("-helper")
        || n.ends_with("helper") && n.contains("chrome")
}

/// Exe basename as a short label ("chrome.exe" → "chrome").
pub fn friendly_label(exe: &str) -> String {
    let base = exe.rsplit(['/', '\\']).next().unwrap_or(exe).trim();
    let stripped = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(base);
    stripped.trim().to_string()
}

/// Turns `(pid, exe, title)` window owners and audio sessions into candidates.
pub fn candidates_from_pairs(
    windows: Vec<(u32, String, String)>,
    sessions: Vec<(u32, String, String)>,
) -> Vec<AppCandidate> {
    let nonempty = |s: String| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    let mut out = Vec::with_capacity(windows.len() + sessions.len());
    for (pid, exe, title) in windows {
        out.push(AppCandidate {
            pid,
            exe,
            title: nonempty(title),
            has_window: true,
            has_audio: false,
        });
    }
    for (pid, exe, title) in sessions {
        out.push(AppCandidate {
            pid,
            exe,
            title: nonempty(title),
            has_window: false,
            has_audio: true,
        });
    }
    out
}

/// Distinct user apps/games from window owners ∪ audio sessions. Own process, system daemons
/// and helper/worker processes are dropped; several PIDs of the same exe collapse to one row
/// whose label prefers a real window title.
pub fn build_audio_apps(candidates: &[AppCandidate], own_pid: u32) -> Vec<AudioApp> {
    #[derive(Default)]
    struct Acc {
        id: String,
        titles: Vec<String>,
        has_window: bool,
        has_audio: bool,
    }
    let mut by_id: Vec<(String, Acc)> = Vec::new();
    for c in candidates {
        if c.pid == own_pid && own_pid != 0 {
            continue;
        }
        if is_system_process(&c.exe) || is_self_process(&c.exe) {
            continue;
        }
        if is_helper_process(&c.exe) {
            continue;
        }
        if !c.has_window && !c.has_audio {
            continue;
        }
        let key = normalize_app_id(&c.exe);
        if key.is_empty() {
            continue;
        }
        let title = c
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("Program Manager"));
        if let Some((_, acc)) = by_id.iter_mut().find(|(k, _)| *k == key) {
            acc.has_window |= c.has_window;
            acc.has_audio |= c.has_audio;
            if let Some(t) = title {
                acc.titles.push(t.to_string());
            }
        } else {
            by_id.push((
                key,
                Acc {
                    id: basename(&c.exe),
                    titles: title.map(|t| vec![t.to_string()]).unwrap_or_default(),
                    has_window: c.has_window,
                    has_audio: c.has_audio,
                },
            ));
        }
    }
    let mut out: Vec<AudioApp> = by_id
        .into_iter()
        .filter(|(_, acc)| acc.has_window || acc.has_audio)
        .map(|(_, acc)| AudioApp {
            label: pick_label(&acc.id, &acc.titles),
            id: acc.id,
        })
        .collect();
    out.sort_by(|a, b| {
        a.display()
            .to_lowercase()
            .cmp(&b.display().to_lowercase())
            .then_with(|| a.id.to_lowercase().cmp(&b.id.to_lowercase()))
    });
    out.dedup_by(|a, b| ids_equal(&a.id, &b.id));
    out
}

/// Best audio-picker entry for a captured window (PID, then exe, then title).
pub fn match_window_to_app(
    window_title: &str,
    window_exe: Option<&str>,
    window_pid: Option<u32>,
    candidates: &[AppCandidate],
    apps: &[AudioApp],
) -> Option<AudioApp> {
    if apps.is_empty() {
        return None;
    }
    if let Some(pid) = window_pid.filter(|p| *p != 0)
        && let Some(c) = candidates.iter().find(|c| c.pid == pid)
        && let Some(app) = find_app(apps, &c.exe)
    {
        return Some(app);
    }
    if let Some(exe) = window_exe.map(str::trim).filter(|s| !s.is_empty())
        && let Some(app) = find_app(apps, exe)
    {
        return Some(app);
    }
    let title = window_title.trim();
    if title.is_empty() || is_placeholder_title(title) {
        return None;
    }
    apps.iter()
        .find(|a| titles_overlap(title, a.display()) || titles_overlap(title, &a.id))
        .cloned()
}

/// Titles the source picker uses as "a window, chosen later" rather than a specific app.
pub fn is_placeholder_title(title: &str) -> bool {
    let t = title.trim();
    t.is_empty() || t.eq_ignore_ascii_case("portal") || t.starts_with("Uma janela")
}

pub fn auto_audio_action(
    current: &AudioChoice,
    last_auto: Option<&str>,
    suggested: &str,
) -> AutoAudioAction {
    let suggested_n = normalize_app_id(suggested);
    if suggested_n.is_empty() {
        return AutoAudioAction::Offer;
    }
    let single = |list: &[String]| list.len() == 1 && ids_equal(&list[0], suggested);
    let is_last = |name: &str| last_auto.is_some_and(|x| ids_equal(x, name));
    match current {
        AudioChoice::Auto | AudioChoice::System => AutoAudioAction::Apply,
        AudioChoice::Off => AutoAudioAction::Offer,
        AudioChoice::App(a) if ids_equal(a, suggested) => AutoAudioAction::Keep,
        AudioChoice::Apps(list) if single(list) => AutoAudioAction::Keep,
        AudioChoice::App(a) if is_last(a) => AutoAudioAction::Apply,
        AudioChoice::Apps(list) if list.len() == 1 && is_last(&list[0]) => AutoAudioAction::Apply,
        _ => AutoAudioAction::Offer,
    }
}

pub fn choice_is_single_app(choice: &AudioChoice, id: &str) -> bool {
    match choice {
        AudioChoice::App(a) => ids_equal(a, id),
        AudioChoice::Apps(list) => list.len() == 1 && ids_equal(&list[0], id),
        _ => false,
    }
}

fn find_app(apps: &[AudioApp], exe: &str) -> Option<AudioApp> {
    apps.iter().find(|a| ids_equal(&a.id, exe)).cloned()
}

fn basename(path: &str) -> String {
    path.rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .trim()
        .to_string()
}

fn pick_label(id: &str, titles: &[String]) -> String {
    let friendly = friendly_label(id);
    let mut titles: Vec<&str> = titles
        .iter()
        .map(String::as_str)
        .filter(|t| !t.is_empty() && !ids_equal(t, id) && !t.eq_ignore_ascii_case(&friendly))
        .collect();
    titles.sort_by_key(|t| std::cmp::Reverse(t.len()));
    titles
        .first()
        .map(|t| (*t).to_string())
        .filter(|t| t.len() >= 2)
        .unwrap_or(friendly)
}

fn titles_overlap(window: &str, app: &str) -> bool {
    let w = window.trim().to_lowercase();
    let a = normalize_app_id(app);
    if w.len() < 3 || a.len() < 3 {
        return false;
    }
    w == a || w.contains(&a) || a.contains(&w)
}

const SYSTEM: &[&str] = &[
    "svchost",
    "csrss",
    "conhost",
    "dllhost",
    "runtimebroker",
    "searchhost",
    "searchapp",
    "sihost",
    "smss",
    "wininit",
    "winlogon",
    "services",
    "lsass",
    "fontdrvhost",
    "dwm",
    "explorer",
    "taskhostw",
    "ctfmon",
    "audiodg",
    "wmiprvse",
    "unsecapp",
    "smartscreen",
    "securityhealthservice",
    "securityhealthsystray",
    "applicationframehost",
    "textinputhost",
    "shellexperiencehost",
    "startmenuexperiencehost",
    "widgetservice",
    "gamebar",
    "xboxgamebar",
    "crossdeviceresume",
    "phoneexperiencehost",
    "systemsettings",
    "pipewire",
    "pipewire-pulse",
    "wireplumber",
    "pulseaudio",
    "systemd",
    "dbus-daemon",
    "dbus-broker",
    "hyprland",
    "hypridle",
    "hyprpaper",
    "xdg-permission-store",
];

const HELPERS: &[&str] = &[
    "steamwebhelper",
    "chrome_crashpad_handler",
    "firefox-crashreporter",
    "godot_server",
    "electron-nacl",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(pid: u32, exe: &str, title: &str, window: bool, audio: bool) -> AppCandidate {
        AppCandidate {
            pid,
            exe: exe.into(),
            title: (!title.is_empty()).then(|| title.into()),
            has_window: window,
            has_audio: audio,
        }
    }

    #[test]
    fn normalize_strips_path_and_exe() {
        assert_eq!(normalize_app_id(r"C:\Games\Hades II.exe"), "hades ii");
        assert_eq!(normalize_app_id("/usr/bin/firefox"), "firefox");
        assert_eq!(normalize_app_id("Chrome.EXE"), "chrome");
        assert_eq!(normalize_app_id("  "), "");
        assert!(ids_equal("Discord.exe", "discord"));
        assert!(!ids_equal("", "x"));
    }

    #[test]
    fn system_and_helper_filters() {
        for n in [
            "svchost.exe",
            "csrss.exe",
            "explorer.exe",
            "pipewire",
            "wireplumber",
            "systemd-logind",
            "dbus-daemon",
            "xdg-desktop-portal-hyprland",
            "instscreen.exe",
            "instScreen",
            "dwm.exe",
            "ApplicationFrameHost.exe",
        ] {
            assert!(is_system_process(n), "{n}");
        }
        for n in [
            "steamwebhelper.exe",
            "chrome_crashpad_handler",
            "Game-gpu.exe",
            "Foo_helper",
            "electron-helper",
        ] {
            assert!(is_helper_process(n), "{n}");
        }
        for n in ["cs2.exe", "firefox", "Hades II.exe", "discord", "mpv"] {
            assert!(!is_system_process(n), "{n}");
            assert!(!is_helper_process(n), "{n}");
        }
    }

    #[test]
    fn build_keeps_windows_and_audio_drops_system_helpers_self() {
        let own = 7u32;
        let apps = build_audio_apps(
            &[
                cand(own, "instscreen", "instScreen", true, false),
                cand(1, "svchost.exe", "", false, true),
                cand(2, "steamwebhelper.exe", "Steam", true, true),
                cand(3, "cs2.exe", "Counter-Strike 2", true, true),
                cand(4, "cs2.exe", "Counter-Strike 2 - Direct3D 11", true, false),
                cand(5, "spotify.exe", "", false, true),
                cand(6, "notepad.exe", "notas.txt - Bloco de notas", true, false),
                cand(8, "chrome.exe", "Grok on X - Google Chrome", true, true),
                cand(9, "chrome.exe", "Inbox - Gmail", true, false),
                cand(10, "orphan.exe", "", false, false),
            ],
            own,
        );
        let ids: Vec<&str> = apps.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["cs2.exe", "chrome.exe", "notepad.exe", "spotify.exe"]);
        let labels: Vec<String> = apps.iter().map(|a| a.display().to_lowercase()).collect();
        let mut sorted = labels.clone();
        sorted.sort();
        assert_eq!(labels, sorted);
        let cs = apps.iter().find(|a| a.id == "cs2.exe").unwrap();
        assert!(cs.label.contains("Counter-Strike"));
        let chrome = apps.iter().find(|a| a.id == "chrome.exe").unwrap();
        assert!(chrome.label.contains("Google Chrome") || chrome.label.contains("Gmail"));
        let spotify = apps.iter().find(|a| a.id == "spotify.exe").unwrap();
        assert_eq!(spotify.display(), "spotify");
    }

    #[test]
    fn match_prefers_pid_then_exe_then_title() {
        let cands = [
            cand(42, "cs2.exe", "Counter-Strike 2", true, true),
            cand(7, "spotify.exe", "Spotify", true, true),
            cand(9, "firefox.exe", "Mozilla Firefox", true, false),
        ];
        let apps = build_audio_apps(&cands, 1);
        assert_eq!(
            match_window_to_app("other", Some("nope.exe"), Some(42), &cands, &apps)
                .unwrap()
                .id,
            "cs2.exe"
        );
        assert_eq!(
            match_window_to_app("x", Some("Spotify.exe"), None, &cands, &apps)
                .unwrap()
                .id,
            "spotify.exe"
        );
        assert_eq!(
            match_window_to_app("Mozilla Firefox", None, None, &cands, &apps)
                .unwrap()
                .id,
            "firefox.exe"
        );
        assert!(
            match_window_to_app(
                "Uma janela (escolher no seletor)",
                None,
                None,
                &cands,
                &apps
            )
            .is_none()
        );
        assert!(match_window_to_app("portal", None, None, &cands, &apps).is_none());
        assert!(match_window_to_app("zzz", None, None, &cands, &apps).is_none());
        assert!(match_window_to_app("cs2", None, None, &[], &[]).is_none());
    }

    #[test]
    fn auto_apply_respects_manual_choice_and_off() {
        use AutoAudioAction::*;
        assert_eq!(
            auto_audio_action(&AudioChoice::Auto, None, "cs2.exe"),
            Apply
        );
        assert_eq!(
            auto_audio_action(&AudioChoice::System, None, "cs2.exe"),
            Apply
        );
        assert_eq!(auto_audio_action(&AudioChoice::Off, None, "cs2.exe"), Offer);
        assert_eq!(
            auto_audio_action(&AudioChoice::Apps(vec!["cs2.exe".into()]), None, "cs2"),
            Keep
        );
        assert_eq!(
            auto_audio_action(
                &AudioChoice::Apps(vec!["game.exe".into()]),
                Some("game.exe"),
                "cs2.exe"
            ),
            Apply
        );
        assert_eq!(
            auto_audio_action(
                &AudioChoice::Apps(vec!["spotify.exe".into()]),
                None,
                "cs2.exe"
            ),
            Offer
        );
        assert_eq!(
            auto_audio_action(
                &AudioChoice::Apps(vec!["a.exe".into(), "b.exe".into()]),
                Some("a.exe"),
                "cs2.exe"
            ),
            Offer
        );
        assert!(choice_is_single_app(
            &AudioChoice::Apps(vec!["Discord.exe".into()]),
            "discord"
        ));
        assert!(!choice_is_single_app(&AudioChoice::Auto, "discord"));
    }

    #[test]
    fn candidates_from_pairs_marks_window_vs_audio() {
        let c = candidates_from_pairs(
            vec![(1, "game.exe".into(), "Hades II".into())],
            vec![(2, "spotify.exe".into(), " ".into())],
        );
        assert_eq!(c.len(), 2);
        assert!(c[0].has_window && !c[0].has_audio);
        assert_eq!(c[0].title.as_deref(), Some("Hades II"));
        assert!(c[1].has_audio && !c[1].has_window);
        assert!(c[1].title.is_none());
    }

    #[test]
    fn placeholder_titles() {
        assert!(is_placeholder_title(""));
        assert!(is_placeholder_title("portal"));
        assert!(is_placeholder_title("Uma janela (escolher no seletor)"));
        assert!(!is_placeholder_title("Counter-Strike 2"));
    }
}
