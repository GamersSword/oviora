//! Input validation, identifier parsing, upstream log sanitization, and small pure helpers
//! matching `src/remoteplay/Validation.cpp`, `ChiakiBackend.cpp`, and `Discovery.cpp`.

use crate::types::{AccountId, VideoProfile};

const B64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn sextet(b: u8) -> Option<u32> {
    match b {
        b'A'..=b'Z' => Some(u32::from(b - b'A')),
        b'a'..=b'z' => Some(u32::from(b - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(b - b'0') + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn is_lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

impl VideoProfile {
    /// Mirrors `VideoProfile::validate()` in `Validation.cpp`.
    pub fn validate(&self) -> Option<&'static str> {
        let valid_res = (self.width == 1280 && self.height == 720)
            || (self.width == 1920 && self.height == 1080)
            || (self.width == 960 && self.height == 540);
        if !valid_res {
            return Some("Only 540p/720p/1080p are supported by this integration profile");
        }
        if self.fps != 30 && self.fps != 60 {
            return Some("Frame rate must be 30 or 60");
        }
        if !(1_000..=100_000).contains(&self.bitrate_kbps) {
            return Some("Bitrate must be 1000..100000 kbit/s");
        }
        None
    }
}

/// Parses a canonical 12-character Base64-encoded 8-byte PSN account id.
/// Mirrors `accountIdFromBase64` in `Validation.cpp` (rejects non-canonical padding bits).
pub fn account_id_from_base64(text: &str) -> Option<AccountId> {
    let bytes = text.as_bytes();
    if bytes.len() != 12 || bytes[11] != b'=' {
        return None;
    }
    let mut out = [0u8; 8];
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let mut n = 0usize;
    for &b in &bytes[..11] {
        let v = sextet(b)?;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            if n >= out.len() {
                return None;
            }
            out[n] = (acc >> bits) as u8;
            n += 1;
        }
    }
    if n != out.len() || bits != 2 || (acc & 3) != 0 {
        return None;
    }
    Some(out)
}

/// Parses an unsigned decimal PSN account id (1..=20 ASCII digits, `u64`) into little-endian bytes.
/// Mirrors `accountIdFromDecimal` in `Validation.cpp`.
pub fn account_id_from_decimal(text: &str) -> Option<AccountId> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes.len() > 20 || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let value: u64 = text.parse().ok()?;
    Some(value.to_le_bytes())
}

/// Encodes an 8-byte PSN account id into canonical 12-character Base64.
/// Mirrors `accountIdToBase64` in `Validation.cpp`.
pub fn account_id_to_base64(id: &AccountId) -> String {
    let mut out = String::with_capacity(12);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &b in id {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 6 {
            bits -= 6;
            out.push(B64_ALPHABET[((acc >> bits) & 63) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(B64_ALPHABET[((acc << (6 - bits)) & 63) as usize] as char);
    }
    while !out.len().is_multiple_of(4) {
        out.push('=');
    }
    out
}

/// Parses an 8-digit pairing PIN (`00000000..=99999999`).
/// Mirrors `parsePairingPin` in `Validation.cpp`.
pub fn parse_pairing_pin(text: &str) -> Option<u32> {
    let bytes = text.as_bytes();
    if bytes.len() != 8 || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut pin: u32 = 0;
    for &b in bytes {
        pin = pin * 10 + u32::from(b - b'0');
    }
    Some(pin)
}

/// Validates a PS5 login PIN (`1..=8` ASCII digits), matching `ChiakiBackend::submitLoginPin`.
pub fn valid_login_pin(pin: &str) -> bool {
    let bytes = pin.as_bytes();
    !bytes.is_empty() && bytes.len() <= 8 && bytes.iter().all(u8::is_ascii_digit)
}

/// Validates an IPv4 address or DNS hostname (no URL, userinfo, path, or port).
/// Mirrors `validHost` in `Validation.cpp`.
pub fn valid_host(host: &str) -> bool {
    let bytes = host.as_bytes();
    if bytes.is_empty() || bytes.len() > 253 || bytes[0] == b'.' || bytes[bytes.len() - 1] == b'.' {
        return false;
    }
    let mut numeric = true;
    for &b in bytes {
        if !b.is_ascii_digit() && b != b'.' {
            numeric = false;
        }
        if !(b.is_ascii_digit() || b.is_ascii_alphabetic() || b == b'.' || b == b'-') {
            return false;
        }
    }
    let mut labels = 0usize;
    for label in host.split('.') {
        let lb = label.as_bytes();
        if lb.is_empty() || lb.len() > 63 || lb[0] == b'-' || lb[lb.len() - 1] == b'-' {
            return false;
        }
        if numeric {
            if lb.len() > 3 || (lb.len() > 1 && lb[0] == b'0') {
                return false;
            }
            let mut value: u32 = 0;
            for &b in lb {
                value = value * 10 + u32::from(b - b'0');
            }
            if value > 255 {
                return false;
            }
        }
        labels += 1;
    }
    !numeric || labels == 4
}

/// Validates a 32-character lowercase hex profile id.
/// Mirrors `validProfileId` in `Validation.cpp`.
pub fn valid_profile_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 32 && bytes.iter().all(|&b| is_lower_hex(b))
}

/// Validates a normalized console id (empty or 12 lowercase hex characters),
/// matching `ProfileStore.cpp`.
pub fn valid_console_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.is_empty() || (bytes.len() == 12 && bytes.iter().all(|&b| is_lower_hex(b)))
}

/// Decodes an even-length non-empty ASCII hex string into bytes (`ChiakiBackend.cpp:63-69`).
pub fn hex_to_bytes(hex: &str) -> Option<Vec<u8>> {
    let bytes = hex.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = nibble(pair[0])?;
        let lo = nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

/// Parses the NUL-terminated hex registration credential used by `wakeLocalPs5`
/// (`Discovery.cpp:82-85`).
pub fn parse_wakeup_credential(registration_key: &[u8; 16]) -> Option<u64> {
    let end = registration_key
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(registration_key.len());
    let slice = std::str::from_utf8(&registration_key[..end]).ok()?;
    if slice.is_empty() || !slice.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(slice, 16).ok()
}

/// Converts a `[0.0, 1.0]` downstream loss share into integer permille (`0..=1000`),
/// matching `ChiakiBackend::setDownstreamLoss` (`std::lround(std::clamp(share, 0.0, 1.0) * 1000.0)`).
pub fn downstream_loss_permille(share: f64) -> i64 {
    if !share.is_finite() {
        return 0;
    }
    (share.clamp(0.0, 1.0) * 1000.0).round() as i64
}

/// Computes the directed broadcast IPv4 address (host byte order) for an interface unicast IPv4
/// and prefix length, filtering loopback (`127/8`), link-local (`169.254/16`), zero, and invalid
/// prefix lengths (`0` or `> 30`). Matches `Discovery.cpp:52-57`.
pub fn directed_broadcast_ipv4(host_order_ip: u32, prefix_len: u8) -> Option<u32> {
    if prefix_len == 0 || prefix_len > 30 {
        return None;
    }
    if (host_order_ip >> 24) == 127 || (host_order_ip >> 16) == 0xa9fe || host_order_ip == 0 {
        return None;
    }
    let mask = 0xffff_ffffu32 << (32 - u32::from(prefix_len));
    Some(host_order_ip | !mask)
}

/// Masks keys, account ids, byte dumps, and IPv4 addresses from upstream warning/error lines
/// and caps output at 160 bytes (`ChiakiBackend.cpp:100-126`).
pub fn sanitized_upstream(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut hex = 0usize;
    let mut other = 0usize;
    for &b in bytes {
        if b == b' ' {
            continue;
        }
        if is_hex(b) {
            hex += 1;
        } else {
            other += 1;
        }
    }
    if hex + other >= 16 && hex * 10 >= (hex + other) * 6 {
        return "[veri dökümü gizlendi]".to_string();
    }

    let mut out = Vec::with_capacity(bytes.len().min(200));
    let mut i = 0usize;
    while i < bytes.len() && out.len() < 160 {
        let b = bytes[i];
        if is_hex(b) {
            let mut j = i;
            let mut digits = true;
            while j < bytes.len() && is_hex(bytes[j]) {
                digits = digits && bytes[j].is_ascii_digit();
                j += 1;
            }
            let run = j - i;
            if run >= 16 || (digits && run >= 10) {
                out.extend_from_slice(b"[gizli]");
                i = j;
                continue;
            }
            if digits && run <= 3 && j < bytes.len() && bytes[j] == b'.' {
                let mut k = i;
                let mut parts = 0;
                while k < bytes.len() && parts < 4 {
                    let mut d = k;
                    while d < bytes.len() && bytes[d].is_ascii_digit() {
                        d += 1;
                    }
                    if d == k || d - k > 3 {
                        break;
                    }
                    parts += 1;
                    k = d;
                    if parts < 4 {
                        if k < bytes.len() && bytes[k] == b'.' {
                            k += 1;
                        } else {
                            break;
                        }
                    }
                }
                if parts == 4 {
                    out.extend_from_slice(b"[ip]");
                    i = k;
                    continue;
                }
            }
            out.extend_from_slice(&bytes[i..j]);
            i = j;
            continue;
        }
        out.push(if b < 0x20 { b' ' } else { b });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Quit-reason retry policy extracted from `ChiakiBackend::snapshot()` (`ChiakiBackend.cpp:656-657`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub automatic_retry_allowed: bool,
    pub startup_retry_allowed: bool,
}

/// Known `ChiakiQuitReason` numeric codes referenced by `ChiakiBackend::snapshot()`.
pub mod quit_reason {
    pub const NONE: i32 = 0;
    pub const STOPPED: i32 = 1;
    pub const SESSION_REQUEST_UNKNOWN: i32 = 2;
    pub const SESSION_REQUEST_CONNECTION_REFUSED: i32 = 3;
    pub const SESSION_REQUEST_RP_IN_USE: i32 = 4;
    pub const SESSION_REQUEST_RP_CRASH: i32 = 5;
    pub const SESSION_REQUEST_RP_VERSION_MISMATCH: i32 = 6;
    pub const CTRL_UNKNOWN: i32 = 7;
    pub const CTRL_CONNECT_FAILED: i32 = 8;
    pub const CTRL_CONNECTION_REFUSED: i32 = 9;
    pub const STREAM_CONNECTION_UNKNOWN: i32 = 10;
    pub const STREAM_CONNECTION_REMOTE_DISCONNECTED: i32 = 11;
    pub const STREAM_CONNECTION_REMOTE_SHUTDOWN: i32 = 12;
}

pub fn retry_policy_for_quit_reason(last_quit_reason: i32) -> RetryPolicy {
    let automatic_retry_allowed = matches!(
        last_quit_reason,
        quit_reason::NONE
            | quit_reason::CTRL_UNKNOWN
            | quit_reason::CTRL_CONNECT_FAILED
            | quit_reason::STREAM_CONNECTION_UNKNOWN
            | quit_reason::SESSION_REQUEST_RP_IN_USE
    );
    let startup_retry_allowed = last_quit_reason == quit_reason::SESSION_REQUEST_RP_IN_USE;
    RetryPolicy {
        automatic_retry_allowed,
        startup_retry_allowed,
    }
}
