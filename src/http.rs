//! Small HTTPS helpers used by the GitHub self-updater: URL parse, SSRF IP checks, HTTP framing.

use anyhow::{Context, Result, bail};
use std::net::IpAddr;

pub(crate) fn hex(b: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(b.len() * 2);
    for &x in b {
        out.push(HEX[(x >> 4) as usize] as char);
        out.push(HEX[(x & 0xf) as usize] as char);
    }
    out
}

pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            let cgnat = o[0] == 100 && (64..128).contains(&o[1]);
            let this_net = o[0] == 0;
            let ietf_proto = o[0] == 192 && o[1] == 0 && o[2] == 0;
            let benchmark = o[0] == 198 && (o[1] == 18 || o[1] == 19);
            let reserved = o[0] >= 240;
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_broadcast()
                || v.is_documentation()
                || v.is_unspecified()
                || v.is_multicast()
                || cgnat
                || this_net
                || ietf_proto
                || benchmark
                || reserved)
        }
        IpAddr::V6(v) => {
            if let Some(v4) = v.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let seg = v.segments();
            let global_unicast = (seg[0] & 0xe000) == 0x2000;
            let doc = seg[0] == 0x2001 && seg[1] == 0x0db8;
            global_unicast && !doc
        }
    }
}

/// (scheme is https, host, port, path)
pub(crate) fn split_url(url: &str) -> Option<(bool, String, u16, String)> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else {
        (false, url.strip_prefix("http://")?)
    };
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let path = path.split('#').next().unwrap_or("/");
    if path.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let path = if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_string()
    };
    let hostport = authority.rsplit('@').next()?;
    let default_port = if https { 443 } else { 80 };
    let (host, port) = if let Some(rest) = hostport.strip_prefix('[') {
        let (addr, tail) = rest.split_once(']')?;
        let port = if let Some(p) = tail.strip_prefix(':') {
            p.parse().ok()?
        } else if tail.is_empty() {
            default_port
        } else {
            return None;
        };
        (format!("[{addr}]"), port)
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        (h.to_string(), p.parse().ok()?)
    } else {
        (hostport.to_string(), default_port)
    };
    let ok = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']' | ':'));
    ok.then_some((https, host, port, path))
}

pub(crate) fn join(base: &str, link: &str) -> Option<String> {
    let link = link.trim();
    if link.starts_with("https://") || link.starts_with("http://") {
        return Some(link.to_string());
    }
    let (https, host, port, path) = split_url(base)?;
    let origin = format!(
        "{}://{host}{}",
        if https { "https" } else { "http" },
        if (https && port == 443) || (!https && port == 80) {
            String::new()
        } else {
            format!(":{port}")
        }
    );
    Some(if let Some(rest) = link.strip_prefix("//") {
        format!("{}://{rest}", if https { "https" } else { "http" })
    } else if link.starts_with('/') {
        format!("{origin}{link}")
    } else {
        let dir = path.split('?').next().unwrap_or("/");
        let dir = &dir[..dir.rfind('/').map(|i| i + 1).unwrap_or(1)];
        format!("{origin}{dir}{link}")
    })
}

pub(crate) fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

pub(crate) fn parse_http(raw: &[u8]) -> Result<(u16, Vec<u8>)> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("resposta HTTP inválida")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .context("resposta HTTP sem status")?;
    let mut body = &raw[split + 4..];
    let is_chunked = head.lines().any(|l| {
        l.split_once(':').is_some_and(|(k, v)| {
            k.trim() == "transfer-encoding" && v.split(',').any(|t| t.trim() == "chunked")
        })
    });
    if !is_chunked {
        return Ok((status, body.to_vec()));
    }
    let mut out = vec![];
    loop {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .context("chunk inválido")?;
        let size_hex = String::from_utf8_lossy(&body[..line_end]);
        let size = usize::from_str_radix(size_hex.split(';').next().unwrap_or("").trim(), 16)
            .context("chunk inválido")?;
        if size == 0 {
            return Ok((status, out));
        }
        let start = line_end.checked_add(2).context("chunk inválido")?;
        let end = start.checked_add(size).context("chunk inválido")?;
        let next = end.checked_add(2).context("chunk inválido")?;
        let chunk = body.get(start..end).context("chunk cortado")?;
        out.extend_from_slice(chunk);
        body = body.get(next..).unwrap_or(&[]);
        if out.len() > 64 * 1024 * 1024 {
            bail!("resposta HTTP grande demais");
        }
    }
}
