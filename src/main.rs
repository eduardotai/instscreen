#![cfg_attr(not(test), windows_subsystem = "windows")]

mod app;
mod audio;
mod capture;
mod community;
mod config;
mod decoder;
mod discord;
mod encoder;
mod gpu;
mod loadgen;
mod netcheck;
mod pipeline;
mod playback;
mod prio;
mod relay;
mod rtc;
mod session;
mod signal;
mod stats;
mod stun;
mod video;
mod viewer;
mod voice;
mod voice_host;
mod web_bridge;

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
    unsafe {
        let _ = windows::Win32::System::WinRT::RoInitialize(
            windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
        );
    }
}

fn pick_source(a: &Args) -> Result<Source> {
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
        .map(|(_, s)| s)
        .with_context(|| format!("monitor {idx} não existe"))
}

fn preset(a: &Args) -> Result<Preset> {
    Ok(Preset {
        height: a.num("--height", 1080)?,
        fps: a.num("--fps", 60)?,
        kbps: a.num("--kbps", 6000)?,
    })
}

/// CP0: capture + encode to an .h264 file, with per-second stats.
fn bench(a: &Args) -> Result<()> {
    let src = pick_source(a)?;
    let p = preset(a)?;
    let secs = a.num("--seconds", 30)?;
    let out = a.get("--out").unwrap_or("teste.h264").to_string();
    let gpu = Arc::new(gpu::Gpu::new()?);
    let mut file = std::io::BufWriter::new(std::fs::File::create(&out)?);
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let pipe = VideoPipeline::start(gpu, &src, p, move |f| {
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
    let src = pick_source(a)?;
    let p = preset(a)?;
    let gpu = Arc::new(gpu::Gpu::new()?);
    let cfg = session::SessionConfig {
        source: src.clone(),
        preset: p,
        audio: if a.flag("--no-audio") {
            audio::AudioMode::Off
        } else if let Some(exe) = a.get("--audio-app") {
            let pid =
                audio::root_pid(exe).with_context(|| format!("processo {exe} não encontrado"))?;
            audio::AudioMode::App {
                pid,
                name: exe.to_string(),
            }
        } else if a.flag("--audio-system") {
            audio::AudioMode::System
        } else {
            audio::AudioMode::default_auto()
        },
        upload_kbps: a.num("--upload-kbps", 0)?,
        max_peers: a.num("--max-viewers", 5)? as usize,
        http_port: a.num("--port", 8787)? as u16,
        relay: if a.flag("--no-internet") {
            None
        } else {
            Some(relay::RelayConfig {
                viewer_url: a
                    .get("--viewer-url")
                    .unwrap_or(relay::DEFAULT_VIEWER_URL)
                    .to_string(),
                ..Default::default()
            })
        },
        stats_csv: a.get("--stats-csv").map(String::from),
    };
    println!("áudio: {}", cfg.audio.label());
    let s = session::Session::start(gpu, cfg)?;
    println!(
        "AO VIVO: {} -> {}x{} via {}",
        src.label(),
        s.out_size.0,
        s.out_size.1,
        s.encoder_name
    );
    for l in &s.lan_links {
        println!("  rede local: {l}");
    }
    if let Some(l) = &s.internet_link {
        println!("  internet:   {l}");
    }
    // stdin commands for headless use: "kick NAME", "stop".
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            let _ = cmd_tx.send(line.trim_start_matches('\u{feff}').to_string()); // .NET pipes start with a BOM
        }
    });
    let secs = a.num("--seconds", 0)?;
    while !s.is_stopped() && (secs == 0 || s.started.elapsed().as_secs() < secs as u64) {
        std::thread::sleep(Duration::from_secs(1));
        while let Ok(cmd) = cmd_rx.try_recv() {
            if cmd.trim() == "stop" {
                return Ok(());
            }
            if let Some(name) = cmd.trim().strip_prefix("kick ") {
                for p in s.hub.peers().iter().filter(|p| p.name == name) {
                    s.hub.kick(p.id);
                    println!("expulso: {name}");
                }
            }
        }
        let st = s.last.lock().unwrap().clone();
        let peers = s.hub.peers();
        println!(
            "{:5.0}s enc {:4.1} fps {:5.0} kbps (alvo {}) p99 {:.1} ms cpu {:.1}% | {}",
            st.t,
            st.fps_encoded,
            st.kbps,
            st.target_kbps,
            st.encode_p99,
            st.cpu_pct,
            peers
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
    if let Some(r) = s.end_reason.lock().unwrap().as_ref() {
        println!("{r}");
    }
    Ok(())
}

/// Headless native viewer: connects with a share link and prints what arrives each second.
fn watch_test(a: &Args) -> Result<()> {
    let link =
        a.0.get(1)
            .context("uso: watch-test <link> [--name NOME] [--seconds N]")?;
    let cfg = config::AppConfig::load();
    let w = viewer::Watch::start(
        link,
        a.get("--name").unwrap_or("watch-cli"),
        cfg.brokers,
        1.0,
        Arc::new(|| {}),
    )?;
    let secs = a.num("--seconds", 0)?;
    let t0 = Instant::now();
    while secs == 0 || t0.elapsed().as_secs() < secs as u64 {
        std::thread::sleep(Duration::from_secs(1));
        let st = w.stats.lock().unwrap().clone();
        match w.phase() {
            viewer::Phase::Ended { title, text } => bail!("{title}: {text}"),
            p => println!(
                "{:4.0}s {:?} | {}x{} {:4.1} fps {:5} kbps rtt {:?} {} freezes {}",
                t0.elapsed().as_secs_f32(),
                p,
                st.w,
                st.h,
                st.fps,
                st.kbps,
                st.rtt_ms,
                st.route,
                st.freezes
            ),
        }
    }
    Ok(())
}

/// Headless server: `voz-host` hosts the saved server (and joins it), `voz <code>` joins one.
/// Joins the first voice channel; `--say TEXT` posts in the first text channel.
/// Prints who is online, who is speaking, the ping and the message count every second.
fn voice_cli(a: &Args, host: bool) -> Result<()> {
    let cfg = config::AppConfig::load();
    let mic = if a.flag("--tone") {
        voice::Mic::Tone
    } else {
        voice::Mic::Device
    };
    let name = a
        .get("--name")
        .unwrap_or(if host { "host-cli" } else { "voz-cli" });
    let hosted = if host {
        let h = voice_host::VoiceHost::start(
            a.num("--port", voice_host::DEFAULT_PORT as u32)? as u16,
            cfg.brokers.clone(),
            Arc::new(std::sync::Mutex::new(community::Community::load())),
        )?;
        println!(
            "servidor aberto na porta UDP {}. Código:\n{}",
            h.port,
            h.code()
        );
        Some(h)
    } else {
        None
    };
    let code = match &hosted {
        Some(h) => h.code(),
        None => {
            a.0.get(1)
                .context("uso: voz <código> [--name N] [--tone] [--say TEXTO] [--seconds N]")?
                .clone()
        }
    };
    let v = voice::Voice::join(
        &code,
        name,
        &session::random_id(32), // a fresh identity per CLI run
        cfg.brokers,
        hosted.as_ref().map(|h| h.local_addr()),
        mic,
        1.0,
        Arc::new(|| {}),
        None,
    )?;
    let mut say = a.get("--say").map(String::from);
    let mut in_voice = false;
    let secs = a.num("--seconds", 0)?;
    let t0 = Instant::now();
    while secs == 0 || t0.elapsed().as_secs() < secs as u64 {
        std::thread::sleep(Duration::from_secs(1));
        let s = v.state();
        if let voice::Phase::Ended(e) = &s.phase {
            bail!("{e}");
        }
        if let Some(info) = &s.server {
            if !in_voice {
                in_voice = true;
                v.set_voice(info.channels.iter().find(|c| c.voice).map(|c| c.id));
            }
            if let (Some(text), Some(ch)) = (&say, info.channels.iter().find(|c| !c.voice)) {
                v.post(ch.id, text);
                say = None;
            }
        }
        println!(
            "{:4.0}s {:?} {} ping {:?} ms | eu {} | {} | {} msgs{}",
            t0.elapsed().as_secs_f32(),
            s.phase,
            s.route,
            s.ping_ms,
            if s.me_speaking { "falando" } else { "quieto" },
            s.members
                .iter()
                .map(|m| format!("{}{}", m.name, if m.speaking() { " (falando)" } else { "" }))
                .collect::<Vec<_>>()
                .join(", "),
            s.msgs.len(),
            s.msgs
                .last()
                .map(|m| format!(" | última: {}: {}", m.name, m.text))
                .unwrap_or_default()
        );
    }
    Ok(())
}

fn list() {
    println!("Monitores:");
    for (i, (_, s)) in capture::monitors().iter().enumerate() {
        println!("  --monitor {i}   {}", s.label());
    }
    println!("Janelas:");
    for s in capture::windows_list() {
        println!("  --window \"{}\"", s.label());
    }
}

fn main() -> Result<()> {
    let args = Args(std::env::args().skip(1).collect());
    if args.0.first().map(|s| s.as_str()) == Some("loadgen") {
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
    if args.0.is_empty() || args.flag("--gui") {
        // winit initializes OLE (STA) on this thread itself; capture/encoder threads init their own COM.
        return app::run(None);
    }
    // `instscreen watch <link>` (or just a link): open the app on the "Assistir" tab.
    let first = args.0[0].as_str();
    if first == "watch" || first.starts_with("http://") || first.starts_with("https://") {
        let link = if first == "watch" {
            args.0.get(1).cloned()
        } else {
            Some(first.to_string())
        };
        return app::run(link);
    }
    init_com();
    // GUI-subsystem exe: reattach to the terminal for CLI commands, unless our std handles are
    // already redirected (pipes/files) — attaching would hide them.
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
            let link = args.0.get(1).context("uso: relay-test <link>")?;
            let frag = link.split('#').nth(1).context("link sem #")?;
            let kv = |k: &str| {
                frag.split('&')
                    .find_map(|p| p.strip_prefix(&format!("{k}=")))
                    .map(String::from)
            };
            let (room, token) = (kv("s").context("sem s=")?, kv("t").context("sem t=")?);
            for b in relay::DEFAULT_BROKERS {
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
        Some("voz-host") => voice_cli(&args, true),
        Some("voz") => voice_cli(&args, false),
        Some("list") => {
            list();
            Ok(())
        }
        Some("help") | Some("--help") => {
            println!(
                "instscreen [bench|list] [--monitor N | --window TITULO] [--height 1080] [--fps 60] [--kbps 6000] [--seconds 30] [--out f.h264] [--stats-csv f.csv]"
            );
            Ok(())
        }
        Some(other) => bail!("comando desconhecido: {other}"),
        None => Ok(()),
    }
}
