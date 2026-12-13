//! Local secret protection for values stored on disk (the server room token).

#![allow(dead_code)]

/// Encrypts `data` for the current user. Windows: DPAPI (key bound to the Windows account).
///
/// Linux: envelope encryption. A random master key lives in the Secret Service (the desktop
/// keyring); the output is `ss1:` + AES-256-GCM sealed data. When no keyring is reachable the
/// data is returned unchanged: the caller stores it in a 0600 file, so only the owning user can
/// read it (the Wave 0 behaviour).
pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
    imp(data, true)
}

/// Inverse of [`protect`]. Linux: blobs without the `ss1:` prefix are legacy plain data and
/// pass through; an `ss1:` blob whose key is unavailable or that fails authentication is `None`.
pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    imp(data, false)
}

#[cfg(target_os = "linux")]
fn imp(data: &[u8], protect: bool) -> Option<Vec<u8>> {
    if protect {
        protect_with(linux::master_key(), data)
    } else if data.starts_with(linux::PREFIX) {
        unprotect_with(linux::master_key(), data)
    } else {
        Some(data.to_vec())
    }
}

/// Envelope logic with an injected key provider result (tests never touch D-Bus).
#[cfg(target_os = "linux")]
fn protect_with(key: Option<[u8; 32]>, data: &[u8]) -> Option<Vec<u8>> {
    let Some(key) = key else {
        return Some(data.to_vec());
    };
    let mut out = linux::PREFIX.to_vec();
    out.extend(crate::relay::Cipher::new(&key).seal(data));
    Some(out)
}

#[cfg(target_os = "linux")]
fn unprotect_with(key: Option<[u8; 32]>, data: &[u8]) -> Option<Vec<u8>> {
    let Some(sealed) = data.strip_prefix(linux::PREFIX) else {
        return Some(data.to_vec());
    };
    crate::relay::Cipher::new(&key?).open(sealed)
}

#[cfg(target_os = "linux")]
mod linux {
    #[cfg(not(test))]
    use anyhow::{Result, anyhow};
    use std::sync::OnceLock;
    #[cfg(not(test))]
    use std::time::Duration;

    pub(super) const PREFIX: &[u8] = b"ss1:";
    #[cfg(not(test))]
    const ATTRS: [(&str, &str); 2] = [("application", "instscreen"), ("purpose", "secret-key")];
    #[cfg(not(test))]
    const TIMEOUT: Duration = Duration::from_secs(2);

    /// The master key from the Secret Service, looked up (or created) once per process.
    /// `None` when there is no keyring, it is locked, or it did not answer within 2 s.
    pub(super) fn master_key() -> Option<[u8; 32]> {
        static KEY: OnceLock<Option<[u8; 32]>> = OnceLock::new();
        *KEY.get_or_init(fetch)
    }

    /// Unit tests must never reach the user's real keyring.
    #[cfg(test)]
    fn fetch() -> Option<[u8; 32]> {
        None
    }

    #[cfg(not(test))]
    fn fetch() -> Option<[u8; 32]> {
        if !session_bus_present() {
            return None;
        }
        let timeout = async {
            async_io::Timer::after(TIMEOUT).await;
            Err(anyhow!("secret service timed out"))
        };
        match async_io::block_on(futures_lite::future::or(lookup(), timeout)) {
            Ok(k) => Some(k),
            Err(e) => {
                eprintln!("[secret] keyring unavailable, using the 0600 file only: {e:#}");
                None
            }
        }
    }

    /// Avoids a D-Bus connection attempt (and activation) when there is clearly no session bus.
    #[cfg(not(test))]
    fn session_bus_present() -> bool {
        std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
            || std::env::var_os("XDG_RUNTIME_DIR")
                .is_some_and(|d| std::path::Path::new(&d).join("bus").exists())
    }

    #[cfg(not(test))]
    async fn lookup() -> Result<[u8; 32]> {
        let service = oo7::dbus::Service::new().await?;
        let collection = service.default_collection().await?;
        if collection.is_locked().await? {
            collection.unlock(None).await?;
        }
        for item in collection.search_items(&ATTRS).await? {
            if let Ok(secret) = item.secret().await
                && let Some(key) = from_hex(secret.as_bytes())
            {
                return Ok(key);
            }
        }
        let key: [u8; 32] = rand::random();
        collection
            .create_item(
                "instScreen",
                &ATTRS,
                oo7::Secret::text(to_hex(&key)),
                true,
                None,
            )
            .await?;
        Ok(key)
    }

    #[cfg(not(test))]
    fn to_hex(key: &[u8; 32]) -> String {
        key.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[cfg(not(test))]
    fn from_hex(s: &[u8]) -> Option<[u8; 32]> {
        let s = std::str::from_utf8(s).ok()?.trim();
        if s.len() != 64 || !s.is_ascii() {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
        }
        Some(out)
    }
}

#[cfg(windows)]
fn imp(data: &[u8], protect: bool) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CryptProtectData, CryptUnprotectData,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        let r = if protect {
            CryptProtectData(&input, None, None, None, None, 0, &mut out)
        } else {
            CryptUnprotectData(&input, None, None, None, None, 0, &mut out)
        };
        r.ok()?;
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        Some(v)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn protect_roundtrip() {
        let p = super::protect(b"segredo").unwrap();
        assert_eq!(super::unprotect(&p).unwrap(), b"segredo");
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::super::{protect, protect_with, unprotect, unprotect_with};

        #[test]
        fn protect_entry_points_exist() {
            let _p: fn(&[u8]) -> Option<Vec<u8>> = protect;
            let _u: fn(&[u8]) -> Option<Vec<u8>> = unprotect;
        }

        const KEY: Option<[u8; 32]> = Some([7; 32]);

        #[test]
        fn envelope_roundtrip() {
            let p = protect_with(KEY, b"segredo").unwrap();
            assert!(p.starts_with(b"ss1:"));
            assert!(!p.windows(7).any(|w| w == b"segredo"));
            assert_eq!(unprotect_with(KEY, &p).unwrap(), b"segredo");
        }

        #[test]
        fn legacy_plain_blob_passes_through() {
            assert_eq!(unprotect_with(KEY, b"plain").unwrap(), b"plain");
            assert_eq!(unprotect_with(None, b"plain").unwrap(), b"plain");
        }

        #[test]
        fn sealed_blob_without_key_is_missing() {
            let p = protect_with(KEY, b"x").unwrap();
            assert!(unprotect_with(None, &p).is_none());
        }

        #[test]
        fn tampered_or_wrong_key_is_rejected() {
            let mut p = protect_with(KEY, b"segredo").unwrap();
            let last = p.len() - 1;
            p[last] ^= 1;
            assert!(unprotect_with(KEY, &p).is_none());
            let q = protect_with(KEY, b"segredo").unwrap();
            assert!(unprotect_with(Some([8; 32]), &q).is_none());
        }

        #[test]
        fn protect_without_key_is_identity() {
            assert_eq!(protect_with(None, b"abc").unwrap(), b"abc");
        }
    }
}
