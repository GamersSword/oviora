//! Shared protocol types, error codes, sequence-number helpers, and encoding utilities.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use core::fmt;

/// Protocol target generation and version (numeric values match the wire/storage enum).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u32)]
pub enum Target {
    Ps4Unknown = 0,
    Ps4_8 = 800,
    Ps4_9 = 900,
    Ps4_10 = 1000,
    Ps5Unknown = 1_000_000,
    Ps5_1 = 1_000_100,
}

impl Target {
    /// Returns true if this target represents a PS5 console.
    #[inline]
    pub const fn is_ps5(self) -> bool {
        (self as u32) >= (Target::Ps5Unknown as u32)
    }

    /// Returns true if the protocol minor version is unknown.
    #[inline]
    pub const fn is_unknown(self) -> bool {
        matches!(self, Target::Ps4Unknown | Target::Ps5Unknown)
    }

    /// Returns the `RP-Version` HTTP header string for this target, if defined.
    pub const fn rp_version_string(self) -> Option<&'static str> {
        match self {
            Target::Ps4_8 => Some("8.0"),
            Target::Ps4_9 => Some("9.0"),
            Target::Ps4_10 => Some("10.0"),
            Target::Ps5_1 => Some("1.0"),
            Target::Ps4Unknown | Target::Ps5Unknown => None,
        }
    }

    /// Parses an `RP-Version` header value for either PS4 or PS5.
    pub fn from_rp_version(version: &str, is_ps5: bool) -> Self {
        if is_ps5 {
            if version == "1.0" {
                return Target::Ps5_1;
            }
            return Target::Ps5Unknown;
        }
        match version {
            "8.0" => Target::Ps4_8,
            "9.0" => Target::Ps4_9,
            "10.0" => Target::Ps4_10,
            _ => Target::Ps4Unknown,
        }
    }

    /// Converts a raw numeric discriminant into a `Target`.
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Target::Ps4Unknown),
            800 => Some(Target::Ps4_8),
            900 => Some(Target::Ps4_9),
            1000 => Some(Target::Ps4_10),
            1_000_000 => Some(Target::Ps5Unknown),
            1_000_100 => Some(Target::Ps5_1),
            _ => None,
        }
    }
}

/// Video codec selection matching the wire/config enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Codec {
    H264 = 0,
    H265 = 1,
    H265Hdr = 2,
}

impl Codec {
    /// Returns true if this codec uses H.265 / HEVC (SDR or HDR).
    #[inline]
    pub const fn is_h265(self) -> bool {
        matches!(self, Codec::H265 | Codec::H265Hdr)
    }

    /// Returns true if this codec uses HDR.
    #[inline]
    pub const fn is_hdr(self) -> bool {
        matches!(self, Codec::H265Hdr)
    }

    /// Human-readable codec name matching `chiaki_codec_name`.
    pub const fn name(self) -> &'static str {
        match self {
            Codec::H264 => "H264",
            Codec::H265 => "H265",
            Codec::H265Hdr => "H265/HDR",
        }
    }

    /// Converts a raw discriminant to a `Codec`.
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Codec::H264),
            1 => Some(Codec::H265),
            2 => Some(Codec::H265Hdr),
            _ => None,
        }
    }
}

/// Resolution presets matching `ChiakiVideoResolutionPreset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum VideoResolutionPreset {
    P360 = 1,
    P540 = 2,
    P720 = 3,
    P1080 = 4,
}

/// Frame-rate presets matching `ChiakiVideoFPSPreset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum VideoFpsPreset {
    Fps30 = 30,
    Fps60 = 60,
}

/// Video stream parameters negotiated during ctrl/launchspec setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoProfile {
    pub width: u32,
    pub height: u32,
    pub max_fps: u32,
    pub bitrate: u32,
    pub codec: Codec,
}

impl VideoProfile {
    /// Builds a preset profile matching `chiaki_connect_video_profile_preset`.
    pub const fn from_preset(resolution: VideoResolutionPreset, fps: VideoFpsPreset) -> Self {
        let (width, height, bitrate) = match resolution {
            VideoResolutionPreset::P360 => (640, 360, 2000),
            VideoResolutionPreset::P540 => (960, 540, 6000),
            VideoResolutionPreset::P720 => (1280, 720, 10000),
            VideoResolutionPreset::P1080 => (1920, 1080, 15000),
        };
        let max_fps = match fps {
            VideoFpsPreset::Fps30 => 30,
            VideoFpsPreset::Fps60 => 60,
        };
        Self {
            width,
            height,
            max_fps,
            bitrate,
            codec: Codec::H264,
        }
    }
}

/// Session termination reasons matching `ChiakiQuitReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum QuitReason {
    None = 0,
    Stopped = 1,
    SessionRequestUnknown = 2,
    SessionRequestConnectionRefused = 3,
    SessionRequestRpInUse = 4,
    SessionRequestRpCrash = 5,
    SessionRequestRpVersionMismatch = 6,
    CtrlUnknown = 7,
    CtrlConnectFailed = 8,
    CtrlConnectionRefused = 9,
    StreamConnectionUnknown = 10,
    StreamConnectionRemoteDisconnected = 11,
    StreamConnectionRemoteShutdown = 12,
    PsnRegistFailed = 13,
    PsnDataConnectionFailed = 14,
    PsnCtrlLoginRejected = 15,
}

impl QuitReason {
    /// Returns true if the quit reason indicates an error rather than a normal stop/shutdown.
    #[inline]
    pub const fn is_error(self) -> bool {
        !matches!(
            self,
            Self::Stopped | Self::StreamConnectionRemoteShutdown
        )
    }

    /// Reference description string matching `chiaki_quit_reason_string`.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Stopped => "Stopped",
            Self::SessionRequestUnknown => "Unknown Session Request Error",
            Self::SessionRequestConnectionRefused => "Connection Refused in Session Request",
            Self::SessionRequestRpInUse => "Remote Play on Console is already in use",
            Self::SessionRequestRpCrash => "Remote Play on Console has crashed",
            Self::SessionRequestRpVersionMismatch => "RP-Version mismatch",
            Self::CtrlUnknown => "Unknown Ctrl Error",
            Self::CtrlConnectionRefused => "Connection Refused in Ctrl",
            Self::CtrlConnectFailed => "Ctrl failed to connect",
            Self::StreamConnectionUnknown => "Unknown Error in Stream Connection",
            Self::StreamConnectionRemoteDisconnected => {
                "Remote has disconnected from Stream Connection"
            }
            Self::StreamConnectionRemoteShutdown => {
                "Remote has disconnected from Stream Connection the because Server shut down"
            }
            Self::PsnRegistFailed => "The Console Registration using PSN has failed",
            Self::PsnDataConnectionFailed => {
                "The console did not open the video connection over PSN"
            }
            Self::PsnCtrlLoginRejected => "The console refused the login over PSN",
            Self::None => "Unknown",
        }
    }
}

/// Application-level error codes returned in the `RP-Application-Reason` HTTP header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RpApplicationReason {
    /// `0x80108b09`: Registration failed (typically wrong or expired PIN).
    RegistFailed,
    /// `0x80108b02`: Invalid PSN online ID or account ID.
    InvalidPsnId,
    /// `0x80108b10`: Remote Play is already in use on the console.
    InUse,
    /// `0x80108b15`: Remote Play service on the console crashed.
    Crash,
    /// `0x80108b11`: Incompatible `RP-Version`.
    RpVersion,
    /// `0x80108bff`: Console reported an unspecified error.
    Unknown,
    /// Any other hex reason code returned by the console.
    Other(u32),
}

impl RpApplicationReason {
    pub const CODE_REGIST_FAILED: u32 = 0x8010_8b09;
    pub const CODE_INVALID_PSN_ID: u32 = 0x8010_8b02;
    pub const CODE_IN_USE: u32 = 0x8010_8b10;
    pub const CODE_CRASH: u32 = 0x8010_8b15;
    pub const CODE_RP_VERSION: u32 = 0x8010_8b11;
    pub const CODE_UNKNOWN: u32 = 0x8010_8bff;

    /// Maps a numeric `RP-Application-Reason` code to an enum variant.
    pub const fn from_code(code: u32) -> Self {
        match code {
            Self::CODE_REGIST_FAILED => Self::RegistFailed,
            Self::CODE_INVALID_PSN_ID => Self::InvalidPsnId,
            Self::CODE_IN_USE => Self::InUse,
            Self::CODE_CRASH => Self::Crash,
            Self::CODE_RP_VERSION => Self::RpVersion,
            Self::CODE_UNKNOWN => Self::Unknown,
            other => Self::Other(other),
        }
    }

    /// Returns the raw 32-bit hex error code.
    pub const fn code(self) -> u32 {
        match self {
            Self::RegistFailed => Self::CODE_REGIST_FAILED,
            Self::InvalidPsnId => Self::CODE_INVALID_PSN_ID,
            Self::InUse => Self::CODE_IN_USE,
            Self::Crash => Self::CODE_CRASH,
            Self::RpVersion => Self::CODE_RP_VERSION,
            Self::Unknown => Self::CODE_UNKNOWN,
            Self::Other(c) => c,
        }
    }

    /// Human-readable description matching the protocol reference strings.
    pub const fn description(self) -> &'static str {
        match self {
            Self::RegistFailed => "Regist failed, probably invalid PIN",
            Self::InvalidPsnId => "Invalid PSN ID",
            Self::InUse => "Remote is already in use",
            Self::Crash => "Remote Play on Console crashed",
            Self::RpVersion => "RP-Version mismatch",
            Self::Unknown | Self::Other(_) => "unknown",
        }
    }
}

impl fmt::Display for RpApplicationReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#x} ({})", self.code(), self.description())
    }
}

/// Errors produced by `oviora-proto` codecs and crypto primitives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoError {
    /// Input data was malformed or failed validation.
    InvalidData,
    /// Protocol response was syntactically or semantically invalid.
    InvalidResponse,
    /// Provided output buffer was too small.
    BufferTooSmall,
    /// Operation is not supported for the given console target.
    UnsupportedTarget(Target),
    /// Key table offset out of range (`>= 32`).
    InvalidKeyOffset(usize),
    /// Non-200 HTTP status returned by the console.
    HttpError {
        status_code: i32,
        application_reason: Option<RpApplicationReason>,
    },
    /// Required field was missing or invalid in a protocol response.
    MissingField(&'static str),
    /// Random number generator failure.
    RandomError,
    /// HMAC / cryptographic signature verification failed.
    InvalidSignature,
    /// Protocol frame exceeded maximum allowed buffer size.
    BufferOverflow,
    /// Protobuf wire encoding or decoding failed.
    ProtobufError,
    /// FEC erasure recovery failed (too many missing units or singular matrix).
    FecFailed,
    /// Packet GMAC verification failed.
    InvalidMac,
    /// Transport or stream session is disconnected.
    Disconnected,
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidData => f.write_str("invalid protocol data"),
            Self::InvalidResponse => f.write_str("invalid protocol response"),
            Self::BufferTooSmall => f.write_str("output buffer too small"),
            Self::UnsupportedTarget(t) => write!(f, "unsupported protocol target: {t:?}"),
            Self::InvalidKeyOffset(off) => write!(f, "key table offset out of range: {off}"),
            Self::HttpError {
                status_code,
                application_reason: Some(reason),
            } => write!(f, "HTTP error {status_code} (RP-Application-Reason: {reason})"),
            Self::HttpError {
                status_code,
                application_reason: None,
            } => write!(f, "HTTP error {status_code}"),
            Self::MissingField(name) => write!(f, "missing or invalid required field: {name}"),
            Self::RandomError => f.write_str("OS random source failed"),
            Self::InvalidSignature => f.write_str("invalid cryptographic signature"),
            Self::BufferOverflow => f.write_str("protocol receive buffer overflow"),
            Self::ProtobufError => f.write_str("protobuf encode/decode error"),
            Self::FecFailed => f.write_str("FEC decoding failed"),
            Self::InvalidMac => f.write_str("invalid packet GMAC"),
            Self::Disconnected => f.write_str("connection disconnected"),
        }
    }
}

impl std::error::Error for ProtoError {}

/// Fills a fixed-size byte array from the OS cryptographically secure RNG.
pub fn random_bytes<const N: usize>() -> Result<[u8; N], ProtoError> {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).map_err(|_| ProtoError::RandomError)?;
    Ok(out)
}

/// Standard padded Base64 encoding (RFC 4648).
pub fn base64_encode(input: &[u8]) -> String {
    BASE64_STANDARD.encode(input)
}

/// Base64 decoding compatible with `base64.c` (ignores LF whitespace, stops at `=`).
pub fn base64_decode(input: &str) -> Result<Vec<u8>, ProtoError> {
    let mut out = Vec::with_capacity((input.len() / 4 + 1) * 3);
    let mut buf: u32 = 0;
    let mut iter: u8 = 0;

    for b in input.bytes() {
        if b == b'\n' {
            continue;
        }
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(ProtoError::InvalidData),
        };
        buf = (buf << 6) | u32::from(val);
        iter += 1;
        if iter == 4 {
            out.push(((buf >> 16) & 0xff) as u8);
            out.push(((buf >> 8) & 0xff) as u8);
            out.push((buf & 0xff) as u8);
            buf = 0;
            iter = 0;
        }
    }

    match iter {
        3 => {
            out.push(((buf >> 10) & 0xff) as u8);
            out.push(((buf >> 2) & 0xff) as u8);
        }
        2 => {
            out.push(((buf >> 4) & 0xff) as u8);
        }
        0 | 1 => {}
        _ => unreachable!(),
    }

    Ok(out)
}

/// Parses an even-length ASCII hexadecimal string into bytes.
pub fn parse_hex(hex: &str) -> Result<Vec<u8>, ProtoError> {
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(ProtoError::InvalidData);
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = nibble_value(pair[0]).ok_or(ProtoError::InvalidData)?;
        let lo = nibble_value(pair[1]).ok_or(ProtoError::InvalidData)?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

/// Parses an even-length ASCII hexadecimal string into a fixed-size byte buffer,
/// returning the number of bytes written (zero-padding any remaining tail bytes).
pub fn parse_hex_into(hex: &str, out: &mut [u8]) -> Result<usize, ProtoError> {
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(ProtoError::InvalidData);
    }
    let count = bytes.len() / 2;
    if count > out.len() {
        return Err(ProtoError::BufferTooSmall);
    }
    out.fill(0);
    for (i, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = nibble_value(pair[0]).ok_or(ProtoError::InvalidData)?;
        let lo = nibble_value(pair[1]).ok_or(ProtoError::InvalidData)?;
        out[i] = (hi << 4) | lo;
    }
    Ok(count)
}

/// Formats bytes as lowercase hexadecimal.
pub fn format_hex(bytes: &[u8]) -> String {
    // Bit-exact with the C `nibble_char` (utils.h), which maps 10..15 to 'a' + v ('k'..'p') instead of 'a'..'f'.
    // Its only protocol use is the session's RP-Auth regist key, whose bytes are ASCII hex digits (every nibble
    // 0..9), so real traffic never hits the difference; mirroring it keeps any other input identical too.
    let nibble = |v: u8| if v < 10 { (b'0' + v) as char } else { (b'a' + v) as char };
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(nibble(b >> 4));
        out.push(nibble(b & 0x0f));
    }
    out
}

#[inline]
const fn nibble_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 0x0a),
        b'A'..=b'F' => Some(b - b'A' + 0x0a),
        _ => None,
    }
}

/// Parses an unsigned integer using C `strtoul(s, NULL, 0)` semantics
/// (leading ASCII whitespace, optional `+`/`-`, `0x`/`0X` hex, `0` octal, or decimal).
pub(crate) fn parse_c_ulong_base0(s: &str) -> u64 {
    let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (neg, s) = if let Some(rest) = s.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = s.strip_prefix('+') {
        (false, rest)
    } else {
        (false, s)
    };

    let (radix, digits) = if let Some(rest) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))
    {
        (16u32, rest)
    } else if s.starts_with('0') {
        (8u32, s)
    } else {
        (10u32, s)
    };

    let mut acc: u64 = 0;
    for ch in digits.chars() {
        let Some(d) = ch.to_digit(radix) else {
            break;
        };
        acc = acc.saturating_mul(u64::from(radix)).saturating_add(u64::from(d));
    }

    if neg { acc.wrapping_neg() } else { acc }
}

/// Parses an unsigned integer using C `strtoul(s, NULL, 16)` semantics
/// (leading ASCII whitespace, optional `+`/`-`, optional `0x`/`0X`, hex digits).
pub(crate) fn parse_c_ulong_base16(s: &str) -> u64 {
    let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (neg, s) = if let Some(rest) = s.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = s.strip_prefix('+') {
        (false, rest)
    } else {
        (false, s)
    };

    let digits = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);

    let mut acc: u64 = 0;
    for ch in digits.chars() {
        let Some(d) = ch.to_digit(16) else {
            break;
        };
        acc = acc.saturating_mul(16).saturating_add(u64::from(d));
    }

    if neg { acc.wrapping_neg() } else { acc }
}

/// Parses a signed 32-bit decimal integer with C `atoi` semantics.
pub(crate) fn parse_c_atoi(s: &str) -> i32 {
    let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (neg, s) = if let Some(rest) = s.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = s.strip_prefix('+') {
        (false, rest)
    } else {
        (false, s)
    };

    let mut acc: i64 = 0;
    for ch in s.chars() {
        let Some(d) = ch.to_digit(10) else {
            break;
        };
        acc = acc.wrapping_mul(10).wrapping_add(i64::from(d));
    }
    if neg { acc = acc.wrapping_neg(); }
    acc as i32
}

/// RFC 1982 serial number comparison (`a < b`) for 16-bit sequence numbers.
#[inline]
pub const fn seq_num_16_lt(a: u16, b: u16) -> bool {
    if a == b {
        return false;
    }
    let d = (b as i32) - (a as i32);
    (a < b && d < (1i32 << 15)) || (a > b && -d > (1i32 << 15))
}

/// RFC 1982 serial number comparison (`a > b`) for 16-bit sequence numbers.
#[inline]
pub const fn seq_num_16_gt(a: u16, b: u16) -> bool {
    if a == b {
        return false;
    }
    let d = (b as i32) - (a as i32);
    (a < b && d > (1i32 << 15)) || (a > b && -d < (1i32 << 15))
}

/// RFC 1982 serial number comparison (`a < b`) for 32-bit sequence numbers.
#[inline]
pub const fn seq_num_32_lt(a: u32, b: u32) -> bool {
    if a == b {
        return false;
    }
    let d = (b as i64) - (a as i64);
    (a < b && d < (1i64 << 31)) || (a > b && -d > (1i64 << 31))
}

/// RFC 1982 serial number comparison (`a > b`) for 32-bit sequence numbers.
#[inline]
pub const fn seq_num_32_gt(a: u32, b: u32) -> bool {
    if a == b {
        return false;
    }
    let d = (b as i64) - (a as i64);
    (a < b && d > (1i64 << 31)) || (a > b && -d < (1i64 << 31))
}
