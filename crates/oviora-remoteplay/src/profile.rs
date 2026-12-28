//! Binary plaintext format (`VRP` v1/v2) for saved PS5 Remote Play profiles.
//! Mirrors `saveProfile` and `loadProfile` in `src/remoteplay/ProfileStore.cpp`,
//! excluding Windows DPAPI encryption (`CryptProtectData`/`CryptUnprotectData`) and filesystem I/O.

use std::fmt;
use zeroize::Zeroizing;

use crate::types::{Codec, PairingCredentials, VideoProfile};
use crate::validation::{valid_console_id, valid_host, valid_profile_id};

const MAGIC: &[u8; 3] = b"VRP";
const HEADER_LEN: usize = 28;
const CREDENTIALS_LEN: usize = 40;
/// Maximum encrypted/stored profile file size accepted by `loadProfile` (8 KiB).
pub const MAX_PROFILE_FILE_BYTES: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ProfileLoadError {
    None = 0,
    Missing = 1,
    Read = 2,
    Decrypt = 3,
    Format = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileEncodeError {
    InvalidHost,
    InvalidVideoProfile,
    InvalidConsoleId,
}

impl fmt::Display for ProfileEncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHost => write!(f, "Invalid profile host"),
            Self::InvalidVideoProfile => write!(f, "Invalid video profile"),
            Self::InvalidConsoleId => write!(f, "Invalid console id"),
        }
    }
}

impl std::error::Error for ProfileEncodeError {}

/// Decoded or encodable contents of a VRP profile file (mirrors the persisted subset of `NativeConnectRequest`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProfileRecord {
    pub host: String,
    pub console_id: String,
    pub video: VideoProfile,
    pub view_only: bool,
    pub credentials: PairingCredentials,
}

fn read_u32_le(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// Encodes a `ProfileRecord` into the VRP v2 binary plaintext ready for DPAPI/keystore encryption.
/// The returned `Zeroizing<Vec<u8>>` wipes plaintext credentials on drop.
pub fn encode_profile(record: &ProfileRecord) -> Result<Zeroizing<Vec<u8>>, ProfileEncodeError> {
    if !valid_host(&record.host) {
        return Err(ProfileEncodeError::InvalidHost);
    }
    if record.video.validate().is_some() {
        return Err(ProfileEncodeError::InvalidVideoProfile);
    }
    if !valid_console_id(&record.console_id) {
        return Err(ProfileEncodeError::InvalidConsoleId);
    }

    let total = HEADER_LEN + CREDENTIALS_LEN + record.host.len() + 2 + record.console_id.len();
    let mut b = Zeroizing::new(Vec::with_capacity(total));
    b.extend_from_slice(MAGIC);
    b.push(2);
    b.extend_from_slice(&(record.host.len() as u32).to_le_bytes());
    b.extend_from_slice(&record.video.width.to_le_bytes());
    b.extend_from_slice(&record.video.height.to_le_bytes());
    b.extend_from_slice(&record.video.fps.to_le_bytes());
    b.extend_from_slice(&record.video.bitrate_kbps.to_le_bytes());
    b.extend_from_slice(&(record.video.codec as u32).to_le_bytes());
    b.extend_from_slice(&record.credentials.account_id);
    b.extend_from_slice(&record.credentials.registration_key);
    b.extend_from_slice(&record.credentials.session_key);
    b.extend_from_slice(record.host.as_bytes());
    b.push(u8::from(record.view_only));
    b.push(record.console_id.len() as u8);
    b.extend_from_slice(record.console_id.as_bytes());
    Ok(b)
}

/// Decodes a VRP v1 or v2 binary plaintext buffer into a `ProfileRecord`.
/// Mirrors `loadProfile` lines 145-163 in `ProfileStore.cpp`.
pub fn decode_profile(plain: &[u8]) -> Result<ProfileRecord, ProfileLoadError> {
    let n = plain.len();
    if n < HEADER_LEN + CREDENTIALS_LEN
        || &plain[..3] != MAGIC
        || (plain[3] != 1 && plain[3] != 2)
    {
        return Err(ProfileLoadError::Format);
    }
    let version = plain[3];
    let host_size = read_u32_le(plain, 4) as usize;
    let base = HEADER_LEN + CREDENTIALS_LEN + host_size;
    let codec_raw = read_u32_le(plain, 24);
    let Some(codec) = Codec::from_u32(codec_raw) else {
        return Err(ProfileLoadError::Format);
    };
    if host_size > 253 || n < base {
        return Err(ProfileLoadError::Format);
    }
    if version == 1 && n != base {
        return Err(ProfileLoadError::Format);
    }
    if version == 2 {
        if n < base + 2 {
            return Err(ProfileLoadError::Format);
        }
        let view_flag = plain[base];
        let console_len = plain[base + 1] as usize;
        if view_flag > 1 || (console_len != 0 && console_len != 12) || n != base + 2 + console_len {
            return Err(ProfileLoadError::Format);
        }
    }

    let video = VideoProfile {
        width: read_u32_le(plain, 8),
        height: read_u32_le(plain, 12),
        fps: read_u32_le(plain, 16),
        bitrate_kbps: read_u32_le(plain, 20),
        codec,
    };

    let mut credentials = PairingCredentials::default();
    credentials
        .account_id
        .copy_from_slice(&plain[HEADER_LEN..HEADER_LEN + 8]);
    credentials
        .registration_key
        .copy_from_slice(&plain[HEADER_LEN + 8..HEADER_LEN + 24]);
    credentials
        .session_key
        .copy_from_slice(&plain[HEADER_LEN + 24..HEADER_LEN + 40]);

    let host = std::str::from_utf8(&plain[HEADER_LEN + CREDENTIALS_LEN..base])
        .map_err(|_| ProfileLoadError::Format)?
        .to_string();

    let (view_only, console_id) = if version == 2 {
        let cid_len = plain[base + 1] as usize;
        let cid = std::str::from_utf8(&plain[base + 2..base + 2 + cid_len])
            .map_err(|_| ProfileLoadError::Format)?
            .to_string();
        if !valid_console_id(&cid) {
            return Err(ProfileLoadError::Format);
        }
        (plain[base] != 0, cid)
    } else {
        (false, String::new())
    };

    if !valid_host(&host) || video.validate().is_some() {
        return Err(ProfileLoadError::Format);
    }

    Ok(ProfileRecord {
        host,
        console_id,
        video,
        view_only,
        credentials,
    })
}

/// Checks whether a filename inside legacy `remoteplay/` matches `<32-lower-hex>.dat`
/// (`ProfileStore.cpp:101-102`).
pub fn is_migratable_profile_filename(file_name: &str) -> bool {
    file_name
        .strip_suffix(".dat")
        .is_some_and(valid_profile_id)
}
