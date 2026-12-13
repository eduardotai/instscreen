//! Self-update from GitHub Releases. One anonymous request at startup (no ids, generic agent);
//! a newer release only shows a button. On click: download the .exe over HTTPS, check its size
//! and the SHA-256 GitHub publishes, swap it in place of the running one, start it.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
#[cfg(any(windows, test))]
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

const LATEST: &str = "https://api.github.com/repos/eduardotai/instscreen/releases/latest";
const ASSET: &str = "instscreen.exe";
pub(crate) const MAX_EXE: usize = 64 * 1024 * 1024;
#[cfg(target_os = "linux")]
const RELEASES_PAGE: &str = "https://github.com/eduardotai/instscreen/releases";

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    url: String,
    size: usize,
    /// Mandatory hex SHA-256 from GitHub's asset `digest` ("sha256:…").
    sha256: String,
}

pub(crate) fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let mut it = v.trim_start_matches('v').split('.').map(|p| p.parse().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

pub(crate) fn allowed_github_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    matches!(
        h.as_str(),
        "api.github.com"
            | "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
    ) || h.ends_with(".githubusercontent.com")
}

/// Dedicated HTTPS-only download for GitHub Releases: checks domain on every redirect,
/// forbids HTTP downgrade, uses a real User-Agent, and propagates I/O errors cleanly.
fn download_https(url: &str, max: usize) -> Result<Vec<u8>> {
    let mut url = url.to_string();
    for _ in 0..6 {
        let (https, host, port, path) =
            crate::http::split_url(&url).context("URL de atualização inválida")?;
        if !https || !allowed_github_host(&host) {
            bail!("host de atualização não autorizado: {host}");
        }
        let addrs: Vec<_> = (host.as_str(), port)
            .to_socket_addrs()
            .context("sem conexão com o GitHub")?
            .collect();
        if addrs.is_empty() || addrs.iter().any(|a| !crate::http::is_public_ip(a.ip())) {
            bail!("endereço inválido para atualização");
        }
        let mut tcp = None;
        let mut last_err = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, Duration::from_secs(10)) {
                Ok(s) => {
                    tcp = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let tcp = tcp.ok_or_else(|| {
            last_err
                .map(anyhow::Error::from)
                .unwrap_or_else(|| anyhow!("sem conexão com o GitHub"))
        })?;
        tcp.set_read_timeout(Some(Duration::from_secs(30)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(10)))?;
        let mut tls = native_tls::TlsConnector::new()?.connect(&host, tcp)?;
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: instScreen/{}\r\n\
             Accept: application/vnd.github+json, application/octet-stream\r\n\
             Accept-Encoding: identity\r\nConnection: close\r\n\r\n",
            env!("CARGO_PKG_VERSION")
        );
        tls.write_all(req.as_bytes())?;
        let mut raw = Vec::new();
        if let Err(e) = tls.take((max + 64 * 1024) as u64).read_to_end(&mut raw)
            && raw.is_empty()
        {
            return Err(e.into());
        }
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .context("resposta HTTP inválida")?;
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let status: u16 = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if (300..400).contains(&status) {
            url = crate::http::join(
                &url,
                crate::http::header(&head, "location").context("redirecionamento sem destino")?,
            )
            .context("redirecionamento inválido")?;
            continue;
        }
        if status != 200 {
            bail!("GitHub respondeu {status}");
        }
        let (_, body) = crate::http::parse_http(&raw)?;
        if body.len() > max {
            bail!("arquivo de atualização grande demais");
        }
        return Ok(body);
    }
    bail!("redirecionamentos demais ao baixar atualização")
}

/// The latest release if it is newer than `current` and carries a valid SHA-256 digest.
pub(crate) fn newer(json: &Value, current: &str) -> Option<Release> {
    let tag = json["tag_name"].as_str()?;
    if parse_version(tag)? <= parse_version(current)? {
        return None;
    }
    let asset = json["assets"]
        .as_array()?
        .iter()
        .find(|a| a["name"] == ASSET)?;
    let url = asset["browser_download_url"].as_str()?;
    if !url.starts_with("https://github.com/eduardotai/instscreen/releases/download/") {
        return None; // only our own release files
    }
    let size = usize::try_from(asset["size"].as_u64()?).ok()?;
    if size == 0 || size > MAX_EXE {
        return None;
    }
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|h| h.to_ascii_lowercase())?;
    Some(Release {
        version: tag.trim_start_matches('v').to_string(),
        url: url.to_string(),
        size,
        sha256,
    })
}

/// A newer release, if any (None on any network trouble: it's only a hint).
pub fn check() -> Option<Release> {
    let body = download_https(LATEST, 256 * 1024).ok()?;
    newer(
        &serde_json::from_slice(&body).ok()?,
        env!("CARGO_PKG_VERSION"),
    )
}

/// The new .exe, only if its size and SHA-256 match what GitHub published.
#[cfg(any(windows, test))]
fn download(r: &Release) -> Result<Vec<u8>> {
    let exe = download_https(&r.url, MAX_EXE).context("não deu para baixar")?;
    if exe.len() != r.size {
        bail!("download incompleto ({} de {} bytes)", exe.len(), r.size);
    }
    if crate::http::hex(&Sha256::digest(&exe)) != r.sha256 {
        bail!("o arquivo baixado não confere com o publicado (SHA-256)");
    }
    Ok(exe)
}

/// Self-update replaces a Windows `.exe`; on Linux the user installs the new version themselves.
#[cfg(target_os = "linux")]
pub fn install(_r: &Release) -> Result<()> {
    bail!("Atualização automática indisponível no Linux; baixe a nova versão em {RELEASES_PAGE}")
}

/// Downloads, verifies and swaps in the new .exe, then starts it. The caller then exits.
#[cfg(windows)]
pub fn install(r: &Release) -> Result<()> {
    let exe = download(r)?;
    let me = std::env::current_exe()?;
    let new = me.with_extension("new.exe");
    let old = me.with_extension("old.exe");
    std::fs::write(&new, &exe).context("sem permissão para gravar ao lado do app")?;
    let _ = std::fs::remove_file(&old);
    // Windows lets a running .exe be renamed, not overwritten.
    if let Err(e) = std::fs::rename(&me, &old) {
        let _ = std::fs::remove_file(&new);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&new, &me) {
        let _ = std::fs::rename(&old, &me); // put the working version back
        let _ = std::fs::remove_file(&new);
        return Err(e.into());
    }
    std::process::Command::new(&me)
        .arg("--wait-pid")
        .arg(std::process::id().to_string())
        .spawn()?;
    Ok(())
}

/// Linux never leaves update leftovers.
#[cfg(target_os = "linux")]
pub fn cleanup() {}

/// Removes the previous version left by an update (it was still running then).
#[cfg(windows)]
pub fn cleanup() {
    if let Ok(me) = std::env::current_exe() {
        let _ = std::fs::remove_file(me.with_extension("old.exe"));
        let _ = std::fs::remove_file(me.with_extension("new.exe"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "rede: baixa a release publicada"]
    fn real_release_downloads_and_verifies() {
        let body = download_https(LATEST, 256 * 1024).unwrap();
        let r = newer(&serde_json::from_slice(&body).unwrap(), "0.0.1").unwrap();
        assert_eq!(r.sha256.len(), 64, "GitHub publishes the digest");
        assert_eq!(download(&r).unwrap().len(), r.size);
        let bad = Release {
            sha256: "00".into(),
            ..r
        };
        assert!(download(&bad).is_err(), "a mismatching file is refused");
    }

    #[test]
    fn picks_only_newer_own_release() {
        let j = |tag: &str, url: &str| {
            serde_json::json!({"tag_name": tag, "assets": [
                {"name": "outro.zip", "browser_download_url": "https://github.com/x", "size": 1},
                {"name": "instscreen.exe", "browser_download_url": url, "size": 15,
                 "digest": "sha256:ABCD"}
            ]})
        };
        let ok = "https://github.com/eduardotai/instscreen/releases/download/v0.5.0/instscreen.exe";
        let r = newer(&j("v0.5.0", ok), "0.4.1").unwrap();
        assert_eq!(
            (r.version.as_str(), r.size, r.sha256.as_str()),
            ("0.5.0", 15, "abcd")
        );
        assert!(newer(&j("v0.4.1", ok), "0.4.1").is_none(), "same version");
        assert!(newer(&j("v0.3.9", ok), "0.4.1").is_none(), "older");
        assert!(
            newer(&j("v0.10.0", ok), "0.9.9").is_some(),
            "numeric, not text order"
        );
        assert!(newer(&j("v9.0.0", "https://evil.example/instscreen.exe"), "0.4.1").is_none());
        assert!(newer(&j("lixo", ok), "0.4.1").is_none());
        // Missing SHA-256 digest must be rejected.
        let no_digest = serde_json::json!({"tag_name": "v9.0.0", "assets": [
            {"name": "instscreen.exe", "browser_download_url": ok, "size": 15}
        ]});
        assert!(newer(&no_digest, "0.4.1").is_none());
    }
}
