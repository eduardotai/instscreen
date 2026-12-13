//! `file://` URI helpers shared by the portal file chooser, the FileManager1 reveal call and the
//! Wayland clipboard (`text/uri-list`). All pure and byte-exact: Unix paths need not be UTF-8.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

/// Builds a `file://` URI for an absolute path: every byte outside the unreserved set and `/`
/// is percent-encoded (spaces, non-ASCII, `%`, `#`, `?`, ...).
pub fn path_to_file_uri(path: &Path) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if is_unreserved(b) || b == b'/' {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char);
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decodes bytes; malformed escapes are kept literally.
fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex_val(b[i + 1]), hex_val(b[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// Converts a local `file://` URI (empty or `localhost` authority) to an absolute path.
pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.trim().strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let bytes = percent_decode(rest);
    if bytes.contains(&0) {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

/// Parses a `text/uri-list` body (RFC 2483): comments and blank lines skipped, only `file://`.
#[allow(dead_code)]
pub fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(file_uri_to_path)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn encodes_spaces_unicode_and_percent() {
        assert_eq!(
            path_to_file_uri(Path::new("/home/a b/ação 100%.png")),
            "file:///home/a%20b/a%C3%A7%C3%A3o%20100%25.png"
        );
        assert_eq!(
            path_to_file_uri(Path::new("/tmp/x#y?z")),
            "file:///tmp/x%23y%3Fz"
        );
    }

    #[test]
    fn decodes_uris() {
        assert_eq!(
            file_uri_to_path("file:///a%20b/c"),
            Some(PathBuf::from("/a b/c"))
        );
        assert_eq!(
            file_uri_to_path("file://localhost/x"),
            Some(PathBuf::from("/x"))
        );
        assert_eq!(file_uri_to_path("http://x/y"), None);
        assert_eq!(file_uri_to_path("file://host/x"), None);
        assert_eq!(file_uri_to_path("file:///a%00b"), None);
        assert_eq!(
            file_uri_to_path("file:///100%"),
            Some(PathBuf::from("/100%"))
        );
    }

    #[test]
    fn uri_list_skips_comments_blanks_and_foreign_schemes() {
        let t = "# comment\r\nfile:///a%20b\r\n\r\nhttp://x/y\r\nfile:///c\n";
        assert_eq!(
            parse_uri_list(t),
            vec![PathBuf::from("/a b"), PathBuf::from("/c")]
        );
    }

    proptest! {
        #[test]
        fn uri_roundtrip_for_arbitrary_bytes(bytes in prop::collection::vec(1u8..=255, 0..64)) {
            let mut v = vec![b'/'];
            v.extend(bytes);
            let p = PathBuf::from(OsString::from_vec(v));
            let uri = path_to_file_uri(&p);
            prop_assert!(uri.is_ascii());
            prop_assert_eq!(file_uri_to_path(&uri), Some(p));
        }

        #[test]
        fn parse_never_panics(s in ".{0,200}") {
            let _ = parse_uri_list(&s);
            let _ = file_uri_to_path(&s);
        }

        #[test]
        fn comments_are_ignored(body in "[a-z0-9 /]{0,30}") {
            let t = format!("#{body}\nfile:///ok\n#file:///no");
            prop_assert_eq!(parse_uri_list(&t), vec![PathBuf::from("/ok")]);
        }

        #[test]
        fn list_roundtrips_paths(names in prop::collection::vec("[a-zA-Z0-9 ._%#-]{1,12}", 0..6)) {
            let paths: Vec<PathBuf> = names.iter().map(|n| PathBuf::from(format!("/t/{n}"))).collect();
            let body: String = paths.iter().map(|p| path_to_file_uri(p) + "\r\n").collect();
            prop_assert_eq!(parse_uri_list(&body), paths);
        }
    }
}
