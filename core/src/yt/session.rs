//! A signed-in YouTube Music session: the account's cookies, stored encrypted with Windows DPAPI
//! (readable only by this Windows user), and the `SAPISIDHASH` authorization derived from them.

use crate::paths::{config_dir, unix_now, write_atomic};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

pub const ORIGIN: &str = "https://music.youtube.com";

#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    /// name → value: the cookies the sign-in browser would send to `https://music.youtube.com`
    /// (set for `.youtube.com` or `music.youtube.com`; Google's own are left behind).
    pub cookies: Vec<(String, String)>,
    /// Unix seconds when signed in.
    pub created: u64,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print cookie values.
        write!(f, "Session({} cookies)", self.cookies.len())
    }
}

impl Session {
    pub fn new(cookies: Vec<(String, String)>) -> Result<Self> {
        let s = Session {
            cookies,
            created: unix_now(),
        };
        if s.sapisid().is_none() {
            return Err(Error::Unavailable(
                "not signed in (no SAPISID cookie)".into(),
            ));
        }
        Ok(s)
    }

    /// From a raw `Cookie:` header copied out of a browser (fallback sign-in).
    pub fn from_cookie_header(header: &str) -> Result<Self> {
        let header = header
            .trim()
            .trim_start_matches("Cookie:")
            .trim_start_matches("cookie:");
        let cookies = header
            .split(';')
            .filter_map(|kv| {
                let (k, v) = kv.trim().split_once('=')?;
                Some((k.trim().to_string(), v.trim().to_string()))
            })
            .collect();
        Self::new(cookies)
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.cookies
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn sapisid(&self) -> Option<&str> {
        self.get("__Secure-3PAPISID")
            .or_else(|| self.get("SAPISID"))
    }

    pub fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// `SAPISIDHASH <ts>_<sha1(ts + " " + SAPISID + " " + origin)>`.
    pub fn authorization(&self) -> String {
        let ts = unix_now();
        let sapisid = self.sapisid().unwrap_or_default();
        let digest = Sha1::digest(format!("{ts} {sapisid} {ORIGIN}").as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        format!("SAPISIDHASH {ts}_{hex}")
    }

    fn path() -> std::path::PathBuf {
        config_dir().join("session.bin")
    }

    /// The stored session, if there is one and it decrypts.
    pub fn load() -> Option<Session> {
        let blob = std::fs::read(Self::path()).ok()?;
        let plain = dpapi::unprotect(&blob).ok()?;
        serde_json::from_slice(&plain).ok()
    }

    pub fn save(&self) -> Result<()> {
        let plain = serde_json::to_vec(self).expect("json");
        let blob = dpapi::protect(&plain)?;
        write_atomic(&Self::path(), &blob).map_err(|e| Error::Unavailable(e.to_string()))
    }

    /// Sign out: forget the stored session.
    pub fn delete() {
        let _ = std::fs::remove_file(Self::path());
    }
}

#[cfg(windows)]
pub(crate) mod dpapi {
    use crate::{Error, Result};
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    fn run(data: &[u8], protect: bool) -> Result<Vec<u8>> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut out = CRYPT_INTEGER_BLOB::default();
        // SAFETY: input points at `data` for the duration of the call; the output buffer is
        // allocated by Windows and freed with LocalFree below.
        unsafe {
            if protect {
                CryptProtectData(
                    &input,
                    None,
                    None,
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            } else {
                CryptUnprotectData(
                    &input,
                    None,
                    None,
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            }
            .map_err(|e| Error::Unavailable(format!("DPAPI: {e}")))?;
            let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
            Ok(v)
        }
    }

    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        run(data, true)
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
        run(data, false)
    }

    #[cfg(test)]
    #[test]
    fn round_trip() {
        let blob = protect(b"secret").unwrap();
        assert_ne!(&blob[..], b"secret");
        assert_eq!(unprotect(&blob).unwrap(), b"secret");
    }
}

/// The same on a Mac, under the same name: the Keychain keeps a key for this user's Ember, and
/// what's written is sealed with it.
#[cfg(target_os = "macos")]
pub(crate) mod dpapi {
    use crate::{Error, Result};
    use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
    use std::sync::Mutex;

    const KEY: usize = 32;

    fn failed(e: impl std::fmt::Display) -> Error {
        Error::Unavailable(format!("Keychain: {e}"))
    }

    fn random<const N: usize>() -> Result<[u8; N]> {
        let mut b = [0; N];
        getrandom::fill(&mut b).map_err(failed)?;
        Ok(b)
    }

    /// Development builds keep theirs in a file: each build is another program to the Keychain,
    /// which would ask about it every time.
    #[cfg(debug_assertions)]
    fn stored(make: bool) -> Result<Vec<u8>> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let file = crate::paths::config_dir().join("dev-key");
        match std::fs::read(&file) {
            Ok(k) => return Ok(k),
            Err(e) if !make || e.kind() != std::io::ErrorKind::NotFound => return Err(failed(e)),
            Err(_) => {}
        }
        let key: [u8; KEY] = random()?;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)
            .and_then(|mut f| f.write_all(&key))
            .map_err(failed)?;
        Ok(key.to_vec())
    }

    #[cfg(not(debug_assertions))]
    fn stored(make: bool) -> Result<Vec<u8>> {
        use security_framework::passwords::{get_generic_password, set_generic_password};
        const NOT_FOUND: i32 = -25300;
        const SERVICE: &str = "Ember";
        const ACCOUNT: &str = "sign-ins";
        match get_generic_password(SERVICE, ACCOUNT) {
            Ok(k) => return Ok(k),
            // Refused, or locked: a new key would lose what the old one sealed.
            Err(e) if !make || e.code() != NOT_FOUND => return Err(failed(e)),
            Err(_) => {}
        }
        let key: [u8; KEY] = random()?;
        set_generic_password(SERVICE, ACCOUNT, &key).map_err(failed)?;
        Ok(key.to_vec())
    }

    /// `make`: there has to be one from now on.
    fn key(make: bool) -> Result<LessSafeKey> {
        static KNOWN: Mutex<Option<Vec<u8>>> = Mutex::new(None);
        let mut known = KNOWN.lock().unwrap();
        if known.is_none() {
            *known = Some(stored(make)?);
        }
        let k = known.as_deref().unwrap_or_default();
        Ok(LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, k).map_err(failed)?,
        ))
    }

    /// A nonce, then what's sealed with it.
    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        let nonce: [u8; NONCE_LEN] = random()?;
        let mut sealed = data.to_vec();
        key(true)?
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::empty(),
                &mut sealed,
            )
            .map_err(failed)?;
        Ok([&nonce[..], &sealed].concat())
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
        let (nonce, sealed) = data
            .split_first_chunk::<NONCE_LEN>()
            .ok_or_else(|| failed("too short"))?;
        let mut plain = sealed.to_vec();
        let n = key(false)?
            .open_in_place(
                Nonce::assume_unique_for_key(*nonce),
                Aad::empty(),
                &mut plain,
            )
            .map_err(failed)?
            .len();
        plain.truncate(n);
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::dpapi::{protect, unprotect};

    #[test]
    fn what_is_kept_is_sealed_and_comes_back() {
        let blob = protect(b"secret").unwrap();
        assert!(!blob.windows(6).any(|w| w == b"secret"));
        assert_eq!(unprotect(&blob).unwrap(), b"secret");
        let mut bad = blob.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(unprotect(&bad).is_err());
        assert!(unprotect(b"").is_err());
    }
}
