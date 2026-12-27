#![cfg_attr(not(test), windows_subsystem = "windows")]

mod app;
mod companion;
mod config;
mod http;
mod loadgen;
mod media;
mod netcheck;
mod platform;
mod relay;
mod replay;
mod room;
mod rtc;
mod session;
mod sfu;
mod signal;
mod stats;
mod stun;
mod update;
mod video;
mod viewer;

// Platform-selected modules: the Windows implementation lives in `src/<name>.rs`, its Linux twin
// in `src/platform/linux/<name>.rs`. Both re-export the portable parts from `src/media/`, so
// every `crate::<name>::...` path resolves identically on both targets.
#[cfg(windows)]
mod audio;
#[cfg(target_os = "linux")]
#[path = "platform/linux/audio.rs"]
mod audio;
#[cfg(windows)]
mod capture;
#[cfg(target_os = "linux")]
#[path = "platform/linux/capture.rs"]
mod capture;
#[cfg(target_os = "linux")]
#[path = "platform/linux/ctl.rs"]
mod ctl;
#[cfg(windows)]
mod decoder;
#[cfg(target_os = "linux")]
#[path = "platform/linux/decoder.rs"]
mod decoder;
#[cfg(windows)]
mod encoder;
#[cfg(target_os = "linux")]
#[path = "platform/linux/encoder.rs"]
mod encoder;
#[cfg(windows)]
mod gpu;
#[cfg(target_os = "linux")]
#[path = "platform/linux/gpu.rs"]
mod gpu;
#[cfg(target_os = "linux")]
#[path = "platform/linux/gst.rs"]
mod gst;
#[cfg(windows)]
mod pipeline;
#[cfg(target_os = "linux")]
#[path = "platform/linux/pipeline.rs"]
mod pipeline;
#[cfg(windows)]
mod playback;
#[cfg(target_os = "linux")]
#[path = "platform/linux/playback.rs"]
mod playback;
#[cfg(target_os = "linux")]
#[path = "platform/linux/portal.rs"]
mod portal;
#[cfg(windows)]
mod prio;
#[cfg(target_os = "linux")]
#[path = "platform/linux/prio.rs"]
mod prio;
#[cfg(target_os = "linux")]
#[path = "platform/linux/pw.rs"]
mod pw;
#[cfg(windows)]
mod webcam;
#[cfg(target_os = "linux")]
#[path = "platform/linux/webcam.rs"]
mod webcam;

#[cfg(test)]
mod prop_tests;

use anyhow::{Context, Result, bail};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use capture::Source;
use pipeline::{Preset, VideoPipeline};

struct Args(Vec<String>);

impl Args {
    fn flag(&self, name: &str) -> bool {
        self.0.iter().any(|a| a == name)
    }
    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .position(|a| a == name)
            .and_then(|i| self.0.get(i + 1))
            .map(|s| s.as_str())
    }
    fn num(&self, name: &str, default: u32) -> Result<u32> {
        self.get(name)
            .map(|v| v.parse().with_context(|| format!("{name} inválido")))
            .unwrap_or(Ok(default))
    }
}

fn init_com() {
    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::System::WinRT::RoInitialize(
            windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
        );
    }
}

/// Every source asked for, in order: `--monitor 0 --window Bloco --webcam Logi`.
fn pick_sources(a: &Args) -> Result<Vec<Source>> {
    let mut out = Vec::new();
    for pair in a.0.windows(2) {
        if matches!(pair[0].as_str(), "--monitor" | "--window" | "--webcam") {
            out.push(pick_source(&Args(pair.to_vec()))?);
        }
    }
    if out.is_empty() {
        out.push(pick_source(a)?);
    }
    Ok(out)
}

fn pick_source(a: &Args) -> Result<Source> {
    if let Some(name) = a.get("--webcam") {
        return webcam::list()
            .into_iter()
            .find(|s| s.label().to_lowercase().contains(&name.to_lowercase()))
            .with_context(|| format!("nenhuma câmera contém \"{name}\""));
    }
    // Linux: windows are chosen in the portal picker, not by title.
    #[cfg(target_os = "linux")]
    if a.get("--window").is_some() {
        return Ok(capture::portal_window_source());
    }
    if let Some(title) = a.get("--window") {
        return capture::windows_list()
            .into_iter()
            .find(|s| matches!(s, Source::Window { title: t, .. } if t.to_lowercase().contains(&title.to_lowercase())))
            .with_context(|| format!("nenhuma janela contém \"{title}\""));
    }
    let idx = a.num("--monitor", 0)? as usize;
    capture::monitors()
        .into_iter()
        .nth(idx)
        .with_context(|| format!("monitor {idx} não existe"))
}

pub(crate) fn validate_preset(height: u32, fps: u32, kbps: u32) -> Result<Preset> {
    if !(144..=4320).contains(&height) {
        bail!("--height deve estar entre 144 e 4320");
    }
    if !(1..=240).contains(&fps) {
        bail!("--fps deve estar entre 1 e 240");
    }
    if !(200..=50_000).contains(&kbps) {
        bail!("--kbps deve estar entre 200 e 50000");
    }
    Ok(Preset { height, fps, kbps })
}

fn preset(a: &Args) -> Result<Preset> {
    let height = a.num("--height", 1080)?;
    let fps = a.num("--fps", 60)?;
    let kbps = a.num("--kbps", 6000)?;
    validate_preset(height, fps, kbps)
}

#[cfg(target_os = "linux")]
fn wait_for_pid(pid: u32) {
    // Same budget as the Windows `WaitForSingleObject(h, 5_000)`: poll until the process is gone.
    let deadline = Instant::now() + Duration::from_secs(5);
    // SAFETY: signal 0 only checks that the pid exists; nothing is delivered.
    while unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn wait_for_pid(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            let _ = WaitForSingleObject(h, 5_000);
            let _ = CloseHandle(h);
        }
    }
}

/// CP0: capture + encode to an .h264 file, with per-second stats.
fn bench(a: &Args) -> Result<()> {
    let src = pick_source(a)?;
    let p = preset(a)?;
    let secs = a.num("--seconds", 30)?;
    let out = a.get("--out").unwrap_or("teste.h264").to_string();
    let _timer = prio::HighResTimer::acquire();
    let gpu = Arc::new(gpu::Gpu::new()?);
    let mut file = std::io::BufWriter::new(std::fs::File::create(&out)?);
    let (tx, rx) = std::sync::mpsc::channel::<Arc<[u8]>>();
    let pipe = VideoPipeline::start(gpu, &src, p, true, move |f| {
        let _ = tx.send(f.data.clone());
    })?;
    println!(
        "bench: {} -> {}x{}@{} {} kbps, encoder: {}, {}s -> {out}",
        src.label(),
        pipe.out_w,
        pipe.out_h,
        p.fps,
        p.kbps,
        pipe.encoder.name,
        secs
    );
    let mut sampler = stats::Sampler::new(a.get("--stats-csv"))?;
    let end = Instant::now() + Duration::from_secs(secs as u64);
    let mut next = Instant::now() + Duration::from_secs(1);
    while Instant::now() < end {
        while let Ok(d) = rx.try_recv() {
            file.write_all(&d)?;
        }
        if Instant::now() >= next {
            next += Duration::from_secs(1);
            let s = sampler.sample(&pipe.stats, pipe.dropped(), 0, p.kbps);
            println!(
                "{:5.0}s cap {:5.1} enc {:5.1} fps | encode p50 {:.2} p99 {:.2} ms | {:6.0} kbps | cpu {:.2}% | ram {:.0} MB | drop {}",
                s.t,
                s.fps_captured,
                s.fps_encoded,
                s.encode_p50,
                s.encode_p99,
                s.kbps,
                s.cpu_pct,
                s.ram_mb,
                s.dropped
            );
        }
        if pipe.source_closed() {
            println!("fonte fechada");
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(pipe);
    while let Ok(d) = rx.try_recv() {
        file.write_all(&d)?;
    }
    file.flush()?;
    Ok(())
}

/// Headless share: prints the links and runs until Ctrl+C / the source closes.
fn serve(a: &Args) -> Result<()> {
    let app_cfg = config::AppConfig::load();
    stun::set_servers(app_cfg.stun_servers.clone());
    let sources = pick_sources(a)?;
    let p = preset(a)?;
    let http_port = a.num("--port", app_cfg.http_port as u32)?;
    if !(1024..=65520).contains(&http_port) {
        bail!("--port deve estar entre 1024 e 65520");
    }
    let gpu = Arc::new(gpu::Gpu::new()?);
    let cfg = session::SessionConfig {
        source: sources[0].clone(),
        preset: p,
        audio: if a.flag("--no-audio") {
            audio::AudioMode::Off
        } else if let Some(exe) = a.get("--audio-app") {
            let pid =
                audio::root_pid(exe).with_context(|| format!("processo {exe} não encontrado"))?;
            let fake = audio::adopted(pid);
            if !fake.is_empty() {
                anyhow::bail!(
                    "{exe} reaproveitou o pid do pai de {fake:?}: o áudio deles vazaria; reabra o {exe}"
                );
            }
            audio::AudioMode::App {
                pid,
                name: exe.to_string(),
            }
        } else if a.flag("--audio-system") {
            audio::AudioMode::System
        } else {
            audio::AudioMode::default_auto()
        },
        upload_kbps: a.num("--upload-kbps", (app_cfg.upload_mbps * 1000.0) as u32)?,
        max_peers: a
            .num("--max-viewers", app_cfg.max_viewers as u32)?
            .clamp(1, 10) as usize,
        http_port: http_port as u16,
        relay: if a.flag("--no-internet") {
            None
        } else {
            Some(relay::RelayConfig {
                brokers: app_cfg.brokers,
                viewer_url: a
                    .get("--viewer-url")
                    .unwrap_or(&app_cfg.viewer_url)
                    .to_string(),
                signal_url: app_cfg.signal_url,
            })
        },
        stats_csv: a.get("--stats-csv").map(String::from),
        cursor: app_cfg.cursor,
        replay_secs: app_cfg.replay_secs,
        cancel: Arc::default(),
        room: None,
    };
    println!("áudio: {}", cfg.audio.label());
    let started = Instant::now();
    let mut live: Vec<session::Session> = Vec::new();
    // One more screen in the same link, or the first one of a new link.
    let add = |live: &mut Vec<session::Session>, source: &Source| -> Result<()> {
        let s = session::Session::start(
            gpu.clone(),
            session::SessionConfig {
                source: source.clone(),
                room: live.first().map(|s| s.room.clone()),
                upload_kbps: cfg.upload_kbps / (live.len() as u32 + 1).max(sources.len() as u32),
                ..cfg.clone()
            },
        )?;
        println!(
            "AO VIVO: {} [{}] {} -> {}x{} via {}",
            s.label(),
            s.screen,
            source.label(),
            s.out_size.0,
            s.out_size.1,
            s.encoder_name
        );
        live.push(s);
        Ok(())
    };
    let links = |s: &session::Session| {
        for l in s.lan_links() {
            println!("  rede local: {l}");
        }
        if let Some(l) = s.internet_link() {
            println!("  internet:   {l}");
        }
    };
    for src in &sources {
        add(&mut live, src)?;
    }
    if a.flag("--private") || app_cfg.private_stream {
        live[0].hub.set_private(true);
        println!("modo privado ativo (use 'accept NOME' ou 'refuse NOME')");
    }
    links(&live[0]);
    // stdin commands for headless use: "kick NAME", "accept NAME", "refuse NAME", "stop",
    // "stop N" (1 = first screen), "add --monitor N | --window TITLE | --webcam NAME", "newlink".
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            let _ = cmd_tx.send(line.trim_start_matches('\u{feff}').to_string()); // .NET pipes start with a BOM
        }
    });
    let secs = a.num("--seconds", 0)?;
    while !live.is_empty() && (secs == 0 || started.elapsed().as_secs() < secs as u64) {
        std::thread::sleep(Duration::from_secs(1));
        while let Ok(cmd) = cmd_rx.try_recv() {
            let cmd = cmd.trim();
            if cmd == "stop" {
                return Ok(());
            }
            let Some(s) = live.first() else { break };
            if let Some(name) = cmd.strip_prefix("kick ").map(str::trim) {
                for (p, _) in s.hub.people() {
                    if p.name.eq_ignore_ascii_case(name) {
                        s.hub.kick(p.id);
                        println!("expulso: {}", p.name);
                    }
                }
            } else if let Some(name) = cmd.strip_prefix("accept ").map(str::trim) {
                s.hub.answer(name, true);
                println!("aceito: {name}");
            } else if let Some(name) = cmd.strip_prefix("refuse ").map(str::trim) {
                s.hub.answer(name, false);
                println!("recusado: {name}");
            } else if cmd == "newlink" {
                s.room.renew();
                println!("link novo");
                links(s);
            } else if let Some(n) = cmd
                .strip_prefix("stop ")
                .and_then(|n| n.trim().parse().ok())
            {
                let n: usize = n;
                if (1..=live.len()).contains(&n) {
                    println!("parou: {}", live[n - 1].label());
                    live.remove(n - 1);
                }
            } else if let Some(what) = cmd.strip_prefix("add ") {
                // The rest of the line is the value, spaces included.
                let (flag, value) = what.trim().split_once(' ').unwrap_or((what.trim(), ""));
                let source = pick_source(&Args(vec![flag.into(), value.trim().into()]));
                if let Err(e) = source.and_then(|src| add(&mut live, &src)) {
                    println!("não deu para adicionar: {e:#}");
                }
            }
        }
        for s in &live {
            let st = s.last.lock().unwrap().clone();
            println!(
                "{:5.0}s {}: enc {:4.1} fps {:5.0} kbps (alvo {}) p99 {:.1} ms cpu {:.1}% | {}",
                st.t,
                s.label(),
                st.fps_encoded,
                st.kbps,
                st.target_kbps,
                st.encode_p99,
                st.cpu_pct,
                s.hub
                    .peers()
                    .iter()
                    .map(|p| format!(
                        "{}[{}{} rtt {:?} bwe {:?}]",
                        p.name,
                        if p.connected { "" } else { "conectando " },
                        p.route,
                        p.rtt_ms,
                        p.bwe_kbps
                    ))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
        live.retain(|s| {
            if let Some(r) = s.end_reason.lock().unwrap().as_ref() {
                println!("{}: {r}", s.label());
            }
            !s.is_stopped()
        });
    }
    Ok(())
}

/// Headless native viewer: connects with a share link and prints what arrives each second.
fn watch_test(a: &Args) -> Result<()> {
    let link =
        a.0.get(1)
            .context("uso: watch-test <link> [--name NOME] [--seconds N]")?;
    let cfg = config::AppConfig::load();
    let mut room = viewer::LinkWatch::new(
        link,
        a.get("--name").unwrap_or("watch-cli"),
        cfg.brokers,
        cfg.signal_url,
        Arc::new(|| {}),
    )?;
    let mut open = vec![room.open(None, 1.0)?];
    let secs = a.num("--seconds", 0)?;
    let t0 = Instant::now();
    while secs == 0 || t0.elapsed().as_secs() < secs as u64 {
        std::thread::sleep(Duration::from_secs(1));
        for s in room.fresh(&open) {
            println!("nova tela no link: {}", s.label);
            open.push(room.open(Some(&s), 1.0)?);
        }
        let mut over = None;
        open.retain(|w| match w.phase() {
            viewer::Phase::Ended { title, text } => {
                println!("{}: {title}", w.info().label);
                over = Some(format!("{title}: {text}"));
                false
            }
            _ => true,
        });
        if open.is_empty() {
            bail!(over.unwrap_or_default());
        }
        for w in &open {
            let st = w.stats.lock().unwrap().clone();
            println!(
                "{:4.0}s {} {:?} | {}x{} {:4.1} fps {:5} kbps rtt {:?} {} freezes {}",
                t0.elapsed().as_secs_f32(),
                w.info().label,
                w.phase(),
                st.w,
                st.h,
                st.fps,
                st.kbps,
                st.rtt_ms,
                st.route,
                st.freezes
            );
        }
    }
    Ok(())
}

fn list() {
    println!("Monitores:");
    for (i, s) in capture::monitors().iter().enumerate() {
        println!("  --monitor {i}   {}", s.label());
    }
    println!("Janelas:");
    for s in capture::windows_list() {
        println!("  --window \"{}\"", s.label());
    }
    #[cfg(target_os = "linux")]
    {
        println!("Webcams:");
        for s in webcam::list() {
            if let capture::Source::Webcam { name, link } = &s {
                println!("  {link}   {name}");
            }
        }
        println!("Microfones:");
        for (id, name) in audio::endpoints(false) {
            println!("  {id}   {name}");
        }
        println!("Saídas de áudio:");
        for (id, name) in audio::endpoints(true) {
            println!("  {id}   {name}");
        }
        println!("Apps com áudio:");
        for app in audio::audio_apps() {
            println!("  {app}");
        }
    }
    #[cfg(windows)]
    {
        println!("Apps com áudio:");
        for app in audio::audio_apps() {
            println!("  {app}");
        }
    }
}

/// `instscreen ctl <cmd...>`: talks to the running instance through its control socket.
#[cfg(target_os = "linux")]
fn ctl_main(args: &[String]) -> Result<()> {
    std::process::exit(ctl::run_cli(args));
}

#[cfg(not(target_os = "linux"))]
fn ctl_main(_args: &[String]) -> Result<()> {
    eprintln!("instscreen ctl só está disponível no Linux");
    std::process::exit(1);
}

fn main() -> Result<()> {
    let mut raw_args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(i) = raw_args.iter().position(|a| a == "--wait-pid") {
        if let Some(pid) = raw_args.get(i + 1).and_then(|s| s.parse::<u32>().ok()) {
            wait_for_pid(pid);
            raw_args.drain(i..=(i + 1).min(raw_args.len() - 1));
        } else {
            raw_args.remove(i);
        }
    }
    let args = Args(raw_args);
    if args.0.first().map(|s| s.as_str()) == Some("loadgen") {
        #[cfg(windows)]
        unsafe {
            use windows::Win32::System::Console::*;
            if GetStdHandle(STD_OUTPUT_HANDLE)
                .map(|h| h.is_invalid() || h.0.is_null())
                .unwrap_or(true)
            {
                let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
        return loadgen::run(args.num("--seconds", 30)? as u64);
    }
    if args.0.first().map(|s| s.as_str()) == Some("ctl") {
        return ctl_main(&args.0[1..]);
    }
    if args.0.is_empty() || args.flag("--gui") {
        #[cfg(target_os = "linux")]
        if ctl::forward_to_running(None) {
            return Ok(());
        }
        // winit initializes OLE (STA) on this thread itself; capture/encoder threads init their own COM.
        return app::run(None);
    }
    // `instscreen watch <link>` (or just a link): open the app on the matching tab.
    let first = args.0[0].as_str();
    if first == "watch" || first.starts_with("http://") || first.starts_with("https://") {
        let link = if first == "watch" {
            args.0.get(1).cloned()
        } else {
            Some(first.to_string())
        };
        #[cfg(target_os = "linux")]
        if ctl::forward_to_running(link.as_deref()) {
            return Ok(());
        }
        return app::run(link);
    }
    init_com();
    // GUI-subsystem exe: reattach to the terminal for CLI commands, unless our std handles are
    // already redirected (pipes/files) — attaching would hide them.
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Console::*;
        let redirected = GetStdHandle(STD_OUTPUT_HANDLE)
            .map(|h| !h.is_invalid() && !h.0.is_null())
            .unwrap_or(false);
        if !redirected {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
    match args.0.first().map(|s| s.as_str()) {
        Some("bench") => bench(&args),
        Some("serve") => serve(&args),
        Some("upload-test") => {
            println!("upload: {:.1} Mbps", netcheck::measure_upload_mbps()?);
            Ok(())
        }
        Some("relay-test") => {
            // relay-test <internet link>: acts as a viewer through each broker, prints the host reply.
            let cfg = config::AppConfig::load();
            let link = args.0.get(1).context("uso: relay-test <link>")?;
            let frag = link.split('#').nth(1).context("link sem #")?;
            let kv = |k: &str| {
                frag.split('&')
                    .find_map(|p| p.strip_prefix(&format!("{k}=")))
                    .map(String::from)
            };
            let (room, token) = (
                kv("s").context("sem s=")?,
                kv("k")
                    .or_else(|| kv("t"))
                    .context("sem k= (nem t= legado)")?,
            );
            if !cfg.signal_url.trim().is_empty() {
                let t = Instant::now();
                let body = serde_json::json!({"sdp": {"type": "offer", "sdp": "v=0"}, "name": "relay-test", "t": token});
                // A real id and time: the host drops old timestamps and repeated ids.
                let (vid, ts) = relay::new_viewer_id();
                match relay::viewer_request_worker(
                    &cfg.signal_url,
                    &room,
                    &token,
                    &vid,
                    ts,
                    body,
                    Duration::from_secs(8),
                    None,
                ) {
                    Ok(v) => println!(
                        "{}: resposta em {:?}: status {}",
                        cfg.signal_url,
                        t.elapsed(),
                        v["status"]
                    ),
                    Err(e) => println!("{}: FALHOU {e:#}", cfg.signal_url),
                }
            }
            for b in &cfg.brokers {
                let t = Instant::now();
                let body = serde_json::json!({"sdp": {"type": "offer", "sdp": "v=0"}, "name": "relay-test", "t": token});
                match relay::viewer_request(b, &room, &token, body, Duration::from_secs(8)) {
                    Ok(v) => println!("{b}: resposta em {:?}: status {}", t.elapsed(), v["status"]),
                    Err(e) => println!("{b}: FALHOU {e:#}"),
                }
            }
            Ok(())
        }
        Some("watch-test") => watch_test(&args),
        Some("list") => {
            list();
            Ok(())
        }
        Some("help") | Some("--help") | Some("-h") => {
            println!(
                "instscreen [--gui] [<link>]\n\
                 instscreen serve [--monitor N | --window TITULO | --webcam NOME]... [--height 1080] [--fps 60] [--kbps 6000] [--port 8787] [--private] [--no-audio | --audio-system | --audio-app EXE] [--no-internet] [--seconds N]\n\
                 instscreen watch <link> | watch-test <link> [--name NOME] [--seconds N]\n\
                 instscreen bench [--seconds 30] [--out f.h264] [--stats-csv f.csv] | loadgen [--seconds 30]\n\
                 instscreen list | upload-test | relay-test <link>"
            );
            Ok(())
        }
        Some(other) => bail!("comando desconhecido: {other}"),
        None => Ok(()),
    }
}
