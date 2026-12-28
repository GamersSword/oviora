//! The PS5 pairings Oviora saved (`ProfileStore.cpp`): one DPAPI-protected VRP file per console in
//! `%LOCALAPPDATA%\Oviora\remoteplay\<32 hex>.dat`. Read only: a session started from here never
//! changes the app's files.

use std::fmt;
use std::path::{Path, PathBuf};

use oviora_remoteplay::types::{AccountId, VideoProfile};
use oviora_remoteplay::{MAX_PROFILE_FILE_BYTES, ProfileLoadError, decode_profile};
use zeroize::Zeroizing;

use crate::{LanTarget, RpPorts};

/// A console Oviora registered.
#[derive(Clone)]
pub struct SavedConsole {
    /// File name without `.dat` (the profile id).
    pub id: String,
    pub host: String,
    pub console_id: String,
    /// The PSN account it was registered with (all zero: not known). One PS5 can be registered with several.
    pub account: AccountId,
    /// The stream settings saved with the pairing.
    pub video: VideoProfile,
    pub view_only: bool,
    regist_key: [u8; 16],
    morning: [u8; 16],
}

impl fmt::Debug for SavedConsole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedConsole")
            .field("id", &self.id)
            .field("host", &self.host)
            .field("console_id", &self.console_id)
            .field("video", &self.video)
            .field("view_only", &self.view_only)
            .finish_non_exhaustive()
    }
}

impl Drop for SavedConsole {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.regist_key.zeroize();
        self.morning.zeroize();
    }
}

impl SavedConsole {
    /// The LAN session target for this pairing (Oviora pairs PS5 consoles only).
    pub fn lan_target(&self) -> LanTarget {
        LanTarget {
            host: self.host.clone(),
            ps5: true,
            regist_key: self.regist_key,
            morning: self.morning,
            ports: RpPorts::default(),
        }
    }
}

/// `%LOCALAPPDATA%\Oviora\remoteplay` (the installed app's pairings).
pub fn default_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Oviora").join("remoteplay"))
}

/// Every readable pairing in `dir`; files that fail to read or decrypt are skipped.
pub fn load_all(dir: &Path) -> Vec<SavedConsole> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<SavedConsole> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|x| x == "dat")
                && p.file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .take(256)
        .filter_map(|p| load(&p).ok())
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// One pairing file (`loadProfile`).
pub fn load(path: &Path) -> Result<SavedConsole, ProfileLoadError> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ProfileLoadError::Missing),
        Err(_) => return Err(ProfileLoadError::Read),
    };
    if bytes.is_empty() || bytes.len() > MAX_PROFILE_FILE_BYTES {
        return Err(ProfileLoadError::Format);
    }
    let plain = unprotect(&bytes).ok_or(ProfileLoadError::Decrypt)?;
    let record = decode_profile(&plain)?;
    let id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_owned();
    Ok(SavedConsole {
        id,
        host: record.host.clone(),
        console_id: record.console_id.clone(),
        account: record.credentials.account_id,
        video: record.video,
        view_only: record.view_only,
        regist_key: record.credentials.registration_key,
        morning: record.credentials.session_key,
    })
}

/// `CryptUnprotectData` for the current user, no UI.
#[cfg(windows)]
fn unprotect(data: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(data.len()).ok()?,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: `input` points at `data` for the call; on success `output` is a LocalAlloc'd buffer
    // of `cbData` bytes that is copied, wiped and freed here.
    unsafe {
        if CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        ) == 0
            || output.pbData.is_null()
        {
            return None;
        }
        let plain = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let copy = Zeroizing::new(plain.to_vec());
        plain.fill(0);
        LocalFree(output.pbData.cast());
        Some(copy)
    }
}

/// The desktop pairing store is Windows-only (Android keeps its own).
#[cfg(not(windows))]
fn unprotect(_data: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    None
}
