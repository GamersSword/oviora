//! `SecretStore` (`src/platform/SecretStore.cpp`): values kept DPAPI-encrypted for this Windows user
//! as `"dpapi1:<base64>"`, with the same entropy (`Oviora/settings/v1`) and flags, so a value written
//! by the C++ app opens here and the other way round. Off Windows, like the C++, values stay plain.
//!
//! This is the only module of the crate with `unsafe` code (the two DPAPI calls).

use zeroize::Zeroizing;

use crate::server::{SECRET_STORE_PREFIX, StoredSecret, format_dpapi_secret, parse_stored_secret};

/// `SecretStore::protect`: empty stays empty; on a DPAPI failure the value is kept plain (never lose a login).
pub fn protect(plain: &str) -> String {
    if plain.is_empty() {
        return String::new();
    }
    match dpapi::protect(plain.as_bytes()) {
        Some(ct) => format_dpapi_secret(&ct),
        None => plain.to_string(),
    }
}

/// `SecretStore::unprotect`: plain values pass through; a `dpapi1:` value that does not open is empty.
pub fn unprotect(stored: &str) -> Zeroizing<String> {
    match parse_stored_secret(stored) {
        StoredSecret::Empty => Zeroizing::new(String::new()),
        StoredSecret::Plain(p) => Zeroizing::new(p),
        StoredSecret::DpapiV1(ct) => match dpapi::unprotect(&ct) {
            Some(plain) => Zeroizing::new(String::from_utf8_lossy(&plain).into_owned()),
            None => Zeroizing::new(String::new()),
        },
    }
}

/// `SecretStore::needsUpgrade`: a plain value that Windows should encrypt on the next save.
pub fn needs_upgrade(stored: &str) -> bool {
    cfg!(windows) && !stored.is_empty() && !stored.starts_with(SECRET_STORE_PREFIX)
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod dpapi {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    use windows::core::w;
    use zeroize::{Zeroize, Zeroizing};

    use crate::server::SECRET_STORE_ENTROPY;

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr().cast_mut(),
        }
    }

    /// Copies the system-allocated output and frees it (wiping it first when it held plaintext).
    fn take_output(out: CRYPT_INTEGER_BLOB, wipe: bool) -> Vec<u8> {
        if out.pbData.is_null() {
            return Vec::new();
        }
        // SAFETY: DPAPI succeeded, so pbData points at cbData bytes it allocated with LocalAlloc.
        let slice = unsafe { std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize) };
        let copy = slice.to_vec();
        if wipe {
            slice.zeroize();
        }
        // SAFETY: the buffer came from DPAPI (LocalAlloc) and is not used after this.
        unsafe {
            LocalFree(Some(HLOCAL(out.pbData.cast())));
        }
        copy
    }

    pub fn protect(plain: &[u8]) -> Option<Vec<u8>> {
        let input = blob(plain);
        let entropy = blob(SECRET_STORE_ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        // SAFETY: input/entropy point at live slices for the call; out receives a LocalAlloc'd buffer.
        let ok = unsafe {
            CryptProtectData(&input, w!("Oviora"), Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        };
        ok.ok()?;
        Some(take_output(out, false))
    }

    pub fn unprotect(ct: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
        let input = blob(ct);
        let entropy = blob(SECRET_STORE_ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        // SAFETY: as in protect; the description out-parameter is not asked for.
        let ok = unsafe {
            CryptUnprotectData(&input, None, Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        };
        ok.ok()?;
        Some(Zeroizing::new(take_output(out, true)))
    }
}

#[cfg(not(windows))]
mod dpapi {
    use zeroize::Zeroizing;

    pub fn protect(_plain: &[u8]) -> Option<Vec<u8>> {
        None
    }

    pub fn unprotect(_ct: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        assert_eq!(protect(""), "");
        let sealed = protect("not-a-real-token-123");
        if cfg!(windows) {
            assert!(sealed.starts_with(SECRET_STORE_PREFIX));
            assert!(!needs_upgrade(&sealed));
            assert!(needs_upgrade("plain"));
        } else {
            assert_eq!(sealed, "not-a-real-token-123");
        }
        assert_eq!(unprotect(&sealed).as_str(), "not-a-real-token-123");
        assert_eq!(unprotect("plain").as_str(), "plain");
        assert_eq!(unprotect("dpapi1:AAAA").as_str(), "");
    }
}
