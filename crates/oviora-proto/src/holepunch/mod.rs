//! Sans-IO pieces of chiaki-ng's PSN UDP hole punching (`lib/src/remote/holepunch.c` + `stun.h`, Oviora fork),
//! bit-compatible with the C code: no sockets, threads, clocks or randomness inside; those are parameters.
//!
//! - [`jsonc`]: json-c 0.19 compatible tokener and accessors (the PSN JSON goes through json-c in C).
//! - [`message`]: session messages (OFFER / ACCEPT / RESULT / TERMINATE), candidate lists, serialization
//!   with the console's broken JSON, parsing, `customData1`, push notifications.
//! - [`psn`]: PSN HTTP request bodies / headers / URLs, response parsing, Oviora relay requests.
//! - [`punch`]: 88-byte hole punching request / response packets, candidate selection helpers and the
//!   offer candidate list (`holepunch_session_create_offer`).
//! - [`stun`]: STUN binding request / response, server order, NAT port allocation analysis, server lists.
//! - helpers here: hex, UUIDv4, client DUID, session identity.

pub mod jsonc;
pub mod message;
pub mod psn;
pub mod punch;
pub mod stun;

/// `ChiakiErrorCode` values the holepunch C code returns (numeric value = C enum value).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum HpError {
    /// CHIAKI_ERR_UNKNOWN
    Unknown = 1,
    /// CHIAKI_ERR_MEMORY
    Memory = 4,
    /// CHIAKI_ERR_NETWORK
    Network = 6,
    /// CHIAKI_ERR_HOST_DOWN
    HostDown = 8,
    /// CHIAKI_ERR_HOST_UNREACH
    HostUnreach = 9,
    /// CHIAKI_ERR_INVALID_DATA
    InvalidData = 11,
    /// CHIAKI_ERR_BUF_TOO_SMALL
    BufTooSmall = 12,
    /// CHIAKI_ERR_CANCELED
    Canceled = 14,
    /// CHIAKI_ERR_TIMEOUT
    Timeout = 15,
    /// CHIAKI_ERR_HTTP_NONOK
    HttpNonOk = 21,
}

impl HpError {
    /// The C `ChiakiErrorCode` value.
    pub fn code(self) -> i32 {
        self as i32
    }
}

/// `DUID_PREFIX` of holepunch.h.
pub const DUID_PREFIX: &str = "0000000700410080";
/// `CHIAKI_DUID_STR_SIZE`.
pub const DUID_STR_SIZE: usize = 49;

/// `chiaki_base64_decode` with an output capacity (`*out_size`): skips `\n`, stops at `=`,
/// `BufTooSmall` when the output would exceed `cap`, `InvalidData` on other characters
/// (bytes >= 0x80 are undefined behaviour in C and rejected here).
pub fn chiaki_base64_decode(input: &[u8], cap: usize) -> Result<Vec<u8>, HpError> {
    let mut out = Vec::new();
    let mut buf: u32 = 0;
    let mut iter = 0;
    for &ch in input {
        let v = match ch {
            b'\n' => continue,
            b'=' => break,
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(HpError::InvalidData),
        };
        buf = buf << 6 | v as u32;
        iter += 1;
        if iter == 4 {
            if out.len() + 3 > cap {
                return Err(HpError::BufTooSmall);
            }
            out.extend_from_slice(&[(buf >> 16) as u8, (buf >> 8) as u8, buf as u8]);
            buf = 0;
            iter = 0;
        }
    }
    if iter == 3 {
        if out.len() + 2 > cap {
            return Err(HpError::BufTooSmall);
        }
        out.extend_from_slice(&[(buf >> 10) as u8, (buf >> 2) as u8]);
    } else if iter == 2 {
        if out.len() + 1 > cap {
            return Err(HpError::BufTooSmall);
        }
        out.push((buf >> 4) as u8);
    }
    Ok(out)
}

/// `chiaki_base64_encode` (standard padded Base64).
pub fn base64(input: &[u8]) -> String {
    crate::types::base64_encode(input)
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// One `sscanf(s, "%2hhx", ..)` (MSVC): skips leading white space, optional sign and `0x` within the
/// width of 2. `None` when nothing was converted.
fn scan_2hhx(s: &[u8]) -> Option<u8> {
    let mut i = 0;
    while i < s.len() && matches!(s[i], b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r') {
        i += 1;
    }
    let mut width = 2;
    let mut neg = false;
    if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
        neg = s[i] == b'-';
        i += 1;
        width -= 1;
    }
    let mut v: u32 = 0;
    let mut digits = 0;
    let mut consumed_zero_x = false;
    if width == 2 && i + 1 < s.len() && s[i] == b'0' && (s[i + 1] == b'x' || s[i + 1] == b'X') {
        // "0x" uses the whole width: the '0' counts as the converted digit
        consumed_zero_x = true;
    }
    if consumed_zero_x {
        // MSVC: the "0x" prefix uses the whole width, nothing is converted
        return None;
    }
    while width > 0 && i < s.len() {
        match hex_val(s[i]) {
            Some(h) => {
                v = v * 16 + h as u32;
                digits += 1;
                i += 1;
                width -= 1;
            }
            None => break,
        }
    }
    if digits == 0 {
        return None;
    }
    let v = if neg { (v as u8).wrapping_neg() } else { v as u8 };
    Some(v)
}

/// `hex_to_bytes(hex_str, bytes, max_len)` writing into `out` (`max_len = out.len()`) like the C code:
/// pairs are converted with `sscanf("%2hhx")`, bytes past the input are left untouched, the first
/// failed conversion returns `InvalidData` (earlier bytes stay written).
pub fn hex_to_bytes(hex: &[u8], out: &mut [u8]) -> Result<(), HpError> {
    let hex = jsonc::cstr(hex);
    let len = hex.len().min(out.len() * 2);
    let mut i = 0;
    while i < len {
        match scan_2hhx(&hex[i..]) {
            Some(v) => out[i / 2] = v,
            None => return Err(HpError::InvalidData),
        }
        i += 2;
    }
    Ok(())
}

/// `bytes_to_hex`: lowercase hex.
pub fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// `random_uuidv4`: `rand` yields the successive C `rand()` values (after `srand(time(NULL))`;
/// C uses each value `% 16` or `% 4`).
pub fn random_uuidv4(mut rand: impl FnMut() -> u32) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(36);
    for i in 0..36 {
        let ch = if i == 8 || i == 13 || i == 18 || i == 23 {
            '-'
        } else if i == 14 {
            '4'
        } else if i == 19 {
            HEX[(rand() % 4 + 8) as usize] as char
        } else {
            HEX[(rand() % 16) as usize] as char
        };
        out.push(ch);
    }
    out
}

/// MSVC `srand(seed)` / `rand()` sequence (what `random_uuidv4` sees on Windows).
pub fn msvc_rand(seed: u32) -> impl FnMut() -> u32 {
    let mut state = seed;
    move || {
        state = state.wrapping_mul(214013).wrapping_add(2531011);
        (state >> 16) & 0x7fff
    }
}

/// `chiaki_holepunch_generate_client_device_uid`: `DUID_PREFIX` + 16 random bytes in hex (48 chars).
/// `buf_size` is the C `*out_size` on entry (`BufTooSmall` below `DUID_STR_SIZE`). The second value is
/// the C `*out_size` afterwards (the C code adds the written length to the incoming size).
pub fn generate_client_device_uid(random: &[u8; 16], buf_size: usize) -> Result<(String, usize), HpError> {
    if buf_size < DUID_STR_SIZE {
        return Err(HpError::BufTooSmall);
    }
    let s = format!("{DUID_PREFIX}{}", bytes_to_hex(random));
    Ok((s, buf_size + DUID_PREFIX.len() + 32))
}

/// `remove_substring`: removes the first occurrence of `sub` (an empty `sub` removes nothing).
pub fn remove_substring(s: &[u8], sub: &[u8]) -> Vec<u8> {
    if sub.is_empty() {
        return s.to_vec();
    }
    match s.windows(sub.len()).position(|w| w == sub) {
        Some(p) => [&s[..p], &s[p + sub.len()..]].concat(),
        None => s.to_vec(),
    }
}

/// `make_oauth2_header`.
pub fn make_oauth2_header(token: &str) -> String {
    format!("Authorization: Bearer {token}")
}

/// `make_session_id_header`.
pub fn make_session_id_header(session_id: &str) -> String {
    format!("X-PSN-SESSION-MANAGER-SESSION-IDS: {session_id}")
}

/// The random values `chiaki_holepunch_session_init` draws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionIdentity {
    /// Push context id (UUIDv4 from `rand()`).
    pub pushctx_id: String,
    /// `sid_local` (`chiaki_random_32()` truncated to 16 bits).
    pub sid_local: u16,
    /// `hashed_id_local`.
    pub hashed_id_local: [u8; 20],
    /// `data1` (PS5 start / PS4 wakeup, regist).
    pub data1: [u8; 16],
    /// `data2`.
    pub data2: [u8; 16],
}

impl SessionIdentity {
    /// Same order as the C code: pushctx (rand), random_32, 20 + 16 + 16 crypto random bytes.
    pub fn new(rand: impl FnMut() -> u32, random_32: u32, crypt: &[u8; 52]) -> Self {
        let mut h = [0u8; 20];
        let mut d1 = [0u8; 16];
        let mut d2 = [0u8; 16];
        h.copy_from_slice(&crypt[..20]);
        d1.copy_from_slice(&crypt[20..36]);
        d2.copy_from_slice(&crypt[36..52]);
        SessionIdentity {
            pushctx_id: random_uuidv4(rand),
            sid_local: random_32 as u16,
            hashed_id_local: h,
            data1: d1,
            data2: d2,
        }
    }
}
