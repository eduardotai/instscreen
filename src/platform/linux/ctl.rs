//! Control socket for `instscreen ctl <cmd>`, Hyprland binds and the single-instance check.
//!
//! Protocol: one UTF-8 line request, one line response (`ok`, `ok <status-json>` or
//! `err <msg>`), then the connection closes. The server lives on its own thread and never
//! touches the UI thread except through a channel; `status` is answered from a shared snapshot.

use std::ffi::OsStr;
use std::io::{BufRead, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_LINE: u64 = 4096;
const READ_TIMEOUT: Duration = Duration::from_millis(500);
const CLIENT_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CtlCommand {
    ToggleLive,
    GameShare,
    Replay,
    ToggleMute,
    ToggleDeafen,
    PttDown,
    PttUp,
    Show,
    Status,
    Quit,
    Watch(String),
}

impl CtlCommand {
    /// Canonical request line (without the newline); `parse_command` inverts it.
    #[cfg(test)]
    pub fn to_line(&self) -> String {
        match self {
            Self::ToggleLive => "toggle-live".into(),
            Self::GameShare => "game-share".into(),
            Self::Replay => "replay".into(),
            Self::ToggleMute => "toggle-mute".into(),
            Self::ToggleDeafen => "toggle-deafen".into(),
            Self::PttDown => "ptt-down".into(),
            Self::PttUp => "ptt-up".into(),
            Self::Show => "show".into(),
            Self::Status => "status".into(),
            Self::Quit => "quit".into(),
            Self::Watch(l) => format!("watch {l}"),
        }
    }
}

/// Parses one request line. Never panics; the error text is shown to the user.
pub fn parse_command(line: &str) -> Result<CtlCommand, String> {
    let line = line.trim();
    let (head, rest) = match line.split_once(char::is_whitespace) {
        Some((h, r)) => (h, r.trim()),
        None => (line, ""),
    };
    let no_args = |c: CtlCommand| {
        if rest.is_empty() {
            Ok(c)
        } else {
            Err(format!("o comando \"{head}\" não aceita argumentos"))
        }
    };
    match head {
        "toggle-live" => no_args(CtlCommand::ToggleLive),
        "game-share" => no_args(CtlCommand::GameShare),
        "replay" => no_args(CtlCommand::Replay),
        "toggle-mute" => no_args(CtlCommand::ToggleMute),
        "toggle-deafen" => no_args(CtlCommand::ToggleDeafen),
        "ptt-down" => no_args(CtlCommand::PttDown),
        "ptt-up" => no_args(CtlCommand::PttUp),
        "show" => no_args(CtlCommand::Show),
        "status" => no_args(CtlCommand::Status),
        "quit" => no_args(CtlCommand::Quit),
        "ptt" => match rest {
            "down" => Ok(CtlCommand::PttDown),
            "up" => Ok(CtlCommand::PttUp),
            _ => Err("uso: ptt down|up".into()),
        },
        "watch" => {
            if rest.is_empty() {
                Err("uso: watch <link>".into())
            } else if rest.chars().any(char::is_control) {
                Err("link inválido".into())
            } else {
                Ok(CtlCommand::Watch(rest.to_string()))
            }
        }
        "" => Err("comando vazio".into()),
        other => Err(format!("comando desconhecido: {other}")),
    }
}

/// `$XDG_RUNTIME_DIR/instscreen.sock`, falling back to `/tmp/instscreen-<uid>.sock`.
pub fn socket_path(runtime_dir: Option<&OsStr>, uid: u32) -> PathBuf {
    match runtime_dir.filter(|d| !d.is_empty()) {
        Some(d) => Path::new(d).join("instscreen.sock"),
        None => PathBuf::from(format!("/tmp/instscreen-{uid}.sock")),
    }
}

/// The socket path for this process's environment.
pub fn default_socket_path() -> PathBuf {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    socket_path(std::env::var_os("XDG_RUNTIME_DIR").as_deref(), uid)
}

/// What `status` reports; refreshed by the App so the ctl thread can answer on its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatusSnapshot {
    pub live: bool,
    pub viewers: usize,
    pub muted: bool,
    pub deafened: bool,
}

impl StatusSnapshot {
    pub fn to_json(self) -> String {
        format!(
            "{{\"live\":{},\"viewers\":{},\"muted\":{},\"deafened\":{}}}",
            self.live, self.viewers, self.muted, self.deafened
        )
    }
}

pub type SharedStatus = Arc<Mutex<StatusSnapshot>>;

#[derive(Debug)]
pub enum BindError {
    /// Another instance answers on the socket.
    AlreadyRunning,
    Io(std::io::Error),
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("já existe uma instância em execução"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

/// Binds the socket, recovering from a stale file left by a crashed instance.
fn bind_with_recovery(path: &Path) -> Result<UnixListener, BindError> {
    match bind_private(path) {
        Ok(l) => return Ok(l),
        Err(e) if e.kind() != std::io::ErrorKind::AddrInUse => return Err(BindError::Io(e)),
        Err(_) => {}
    }
    match UnixStream::connect(path) {
        Ok(_) => Err(BindError::AlreadyRunning),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) =>
        {
            let _ = std::fs::remove_file(path);
            bind_private(path).map_err(BindError::Io)
        }
        Err(e) => Err(BindError::Io(e)),
    }
}

/// Binds with umask 0o177 so the socket is born 0600: no window where another local user could
/// connect before the explicit chmod (matters for the shared `/tmp` fallback path).
fn bind_private(path: &Path) -> std::io::Result<UnixListener> {
    // SAFETY: umask only swaps the process file-mode mask; it is restored right after the bind.
    let old = unsafe { libc::umask(0o177) };
    let r = UnixListener::bind(path);
    unsafe { libc::umask(old) };
    r
}

/// Running control server; dropping it removes the socket file and releases a held PTT.
pub struct Server {
    path: PathBuf,
    stop: Arc<AtomicBool>,
}

impl Server {
    /// Binds `path` and starts the `instscreen-ctl` thread. Commands other than `status` go to
    /// `tx`; `wake` is called after each send so the UI repaints.
    pub fn start(
        path: PathBuf,
        tx: Sender<CtlCommand>,
        wake: Arc<dyn Fn() + Send + Sync>,
        status: SharedStatus,
    ) -> Result<Server, BindError> {
        let listener = bind_with_recovery(&path)?;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let spawned = std::thread::Builder::new()
            .name("instscreen-ctl".into())
            .spawn(move || {
                for conn in listener.incoming() {
                    if stop2.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(conn) = conn else { continue };
                    serve_one(conn, &tx, &*wake, &status);
                }
            });
        if let Err(e) = spawned {
            let _ = std::fs::remove_file(&path);
            return Err(BindError::Io(e));
        }
        Ok(Server { path, stop })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Voice PTT was removed with Servidor; keep the socket teardown.
        // Wake the accept loop (it checks `stop` first) so the thread exits, then unlink.
        let _ = UnixStream::connect(&self.path);
        let _ = std::fs::remove_file(&self.path);
    }
}

fn read_request(conn: &UnixStream) -> Result<String, String> {
    let _ = conn.set_read_timeout(Some(READ_TIMEOUT));
    let mut buf = Vec::new();
    let mut r = std::io::BufReader::new(conn.take(MAX_LINE));
    r.read_until(b'\n', &mut buf)
        .map_err(|_| "tempo esgotado lendo o pedido".to_string())?;
    if buf.len() as u64 >= MAX_LINE && !buf.ends_with(b"\n") {
        return Err("pedido grande demais".into());
    }
    String::from_utf8(buf).map_err(|_| "pedido não é UTF-8".to_string())
}

fn serve_one(
    mut conn: UnixStream,
    tx: &Sender<CtlCommand>,
    wake: &(dyn Fn() + Send + Sync),
    status: &SharedStatus,
) {
    let _ = conn.set_write_timeout(Some(READ_TIMEOUT));
    let reply = match read_request(&conn).and_then(|l| parse_command(&l)) {
        Err(e) => format!("err {e}"),
        Ok(CtlCommand::Status) => {
            let s = status.lock().map(|g| *g).unwrap_or_default();
            format!("ok {}", s.to_json())
        }
        Ok(cmd) => {
            match cmd {
                CtlCommand::PttDown | CtlCommand::PttUp => {}
                _ => {}
            }
            if tx.send(cmd).is_ok() {
                wake();
                "ok".to_string()
            } else {
                "err o app está encerrando".to_string()
            }
        }
    };
    let _ = conn.write_all(format!("{reply}\n").as_bytes());
}

#[derive(Debug)]
pub enum ClientError {
    /// Nobody listens on the socket.
    NotRunning,
    Io(String),
}

/// Sends one request line and returns the response line (without the newline).
pub fn request(path: &Path, line: &str) -> Result<String, ClientError> {
    let mut conn = UnixStream::connect(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound => {
            ClientError::NotRunning
        }
        _ => ClientError::Io(e.to_string()),
    })?;
    let _ = conn.set_read_timeout(Some(CLIENT_TIMEOUT));
    let _ = conn.set_write_timeout(Some(CLIENT_TIMEOUT));
    conn.write_all(format!("{line}\n").as_bytes())
        .map_err(|e| ClientError::Io(e.to_string()))?;
    let mut resp = String::new();
    std::io::BufReader::new(conn.take(64 * 1024))
        .read_line(&mut resp)
        .map_err(|e| ClientError::Io(e.to_string()))?;
    Ok(resp.trim_end().to_string())
}

/// `instscreen ctl <args...>`: prints the response and returns the process exit code.
pub fn run_cli(args: &[String]) -> i32 {
    let line = args.join(" ");
    if let Err(e) = parse_command(&line) {
        eprintln!("instscreen ctl: {e}");
        return 2;
    }
    match request(&default_socket_path(), &line) {
        Ok(r) if r == "ok" || r.starts_with("ok ") => {
            println!("{r}");
            0
        }
        Ok(r) => {
            eprintln!("{r}");
            1
        }
        Err(ClientError::NotRunning) => {
            eprintln!("instScreen não está aberto");
            1
        }
        Err(ClientError::Io(e)) => {
            eprintln!("instscreen ctl: {e}");
            1
        }
    }
}

/// Single-instance check: when another instance is alive, asks it to show itself (or to open
/// `link`) and returns true, meaning this process should exit without opening a window.
pub fn forward_to_running(link: Option<&str>) -> bool {
    let line = match link {
        Some(l) => format!("watch {l}"),
        None => "show".to_string(),
    };
    if parse_command(&line).is_err() {
        return false;
    }
    matches!(request(&default_socket_path(), &line), Ok(r) if r == "ok")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::sync::mpsc::channel;

    fn tmp_sock(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("instscreen-ctl-test-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d.join("t.sock")
    }

    #[test]
    fn socket_path_prefers_runtime_dir() {
        assert_eq!(
            socket_path(Some(OsStr::new("/run/user/1000")), 1000),
            PathBuf::from("/run/user/1000/instscreen.sock")
        );
        assert_eq!(
            socket_path(None, 42),
            PathBuf::from("/tmp/instscreen-42.sock")
        );
        assert_eq!(
            socket_path(Some(OsStr::new("")), 7),
            PathBuf::from("/tmp/instscreen-7.sock")
        );
    }

    #[test]
    fn parses_commands_and_aliases() {
        assert_eq!(parse_command("toggle-live\n"), Ok(CtlCommand::ToggleLive));
        assert_eq!(parse_command("ptt down"), Ok(CtlCommand::PttDown));
        assert_eq!(parse_command("ptt up"), Ok(CtlCommand::PttUp));
        assert_eq!(
            parse_command("watch  https://x/#s=1 "),
            Ok(CtlCommand::Watch("https://x/#s=1".into()))
        );
        assert!(parse_command("watch").is_err());
        assert!(parse_command("quit now").is_err());
        assert!(parse_command("").is_err());
        assert!(parse_command("frobnicate").is_err());
    }

    proptest! {
        #[test]
        fn parse_never_panics(s in ".{0,300}") {
            let _ = parse_command(&s);
        }

        #[test]
        fn watch_roundtrips(link in "[a-zA-Z0-9:/.#&=_-]{1,60}") {
            let c = CtlCommand::Watch(link);
            prop_assert_eq!(parse_command(&c.to_line()), Ok(c));
        }
    }

    #[test]
    fn simple_commands_roundtrip() {
        for c in [
            CtlCommand::ToggleLive,
            CtlCommand::GameShare,
            CtlCommand::Replay,
            CtlCommand::ToggleMute,
            CtlCommand::ToggleDeafen,
            CtlCommand::PttDown,
            CtlCommand::PttUp,
            CtlCommand::Show,
            CtlCommand::Status,
            CtlCommand::Quit,
        ] {
            assert_eq!(parse_command(&c.to_line()), Ok(c));
        }
    }

    #[test]
    fn server_roundtrip_stale_recovery_and_single_instance() {
        let path = tmp_sock("srv");
        // A stale socket file from a dead listener must be recovered.
        drop(UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        let (tx, rx) = channel();
        let status: SharedStatus = Arc::default();
        let srv = Server::start(path.clone(), tx.clone(), Arc::new(|| {}), status.clone()).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(request(&path, "toggle-live").unwrap(), "ok");
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            CtlCommand::ToggleLive
        );
        assert!(request(&path, "bogus").unwrap().starts_with("err "));
        *status.lock().unwrap() = StatusSnapshot {
            live: true,
            viewers: 2,
            muted: false,
            deafened: true,
        };
        assert_eq!(
            request(&path, "status").unwrap(),
            "ok {\"live\":true,\"viewers\":2,\"muted\":false,\"deafened\":true}"
        );
        // A second server must see the first one alive.
        let second = Server::start(path.clone(), tx, Arc::new(|| {}), status);
        assert!(matches!(second, Err(BindError::AlreadyRunning)));
        drop(srv);
        assert!(!path.exists());
        assert!(matches!(
            request(&path, "show"),
            Err(ClientError::NotRunning)
        ));
    }

    #[test]
    fn oversized_request_is_rejected() {
        let path = tmp_sock("big");
        let (tx, _rx) = channel();
        let _srv = Server::start(path.clone(), tx, Arc::new(|| {}), Arc::default()).unwrap();
        let r = request(&path, &"x".repeat(10_000)).unwrap();
        assert!(r.starts_with("err "), "{r}");
    }
}
