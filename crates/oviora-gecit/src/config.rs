// SPDX-License-Identifier: GPL-3.0-only

//! Gateway configuration (`gecit.ini`, key file loading, and process environment tunables).
//!
//! Pure port of `apps/oviora-gecit/GatewayConfig.cpp/.h` plus the process-wide environment
//! tunables from `WebRtcGatewaySession.cpp` and `main.cpp`.

use std::fmt;
use std::path::{Component, Path, PathBuf};
use zeroize::Zeroize;

/// Configuration parsed from `gecit.ini` and the gateway key file.
pub struct GatewayConfig {
    pub api_url: String,
    pub key_file_path: PathBuf,
    pub udp_begin: u16,
    pub udp_end: u16,
    pub stun_servers: Vec<String>,
    /// Safety ceiling of sessions (CPU, ports); the real limit is the kbps budget.
    pub max_sessions: usize,
    /// Server's outbound port speed (`gecit.ini uplink_kbps`): budget = min(this, measured clean output) * 0.7.
    pub uplink_kbps: u64,
    /// Gateway node name (`gecit.ini dugum`; `"ana"` = main server's own gateway over 127.0.0.1).
    pub node_name: String,
    /// Optional public IP shown on the admin page (`gecit.ini genel_adres`).
    pub public_address: String,
    /// Gateway shared secret key read from `key_file_path`; zeroized on drop.
    pub gateway_key: String,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            api_url: "http://127.0.0.1:8080/api.php".to_string(),
            key_file_path: PathBuf::new(),
            udp_begin: 50000,
            udp_end: 50100,
            stun_servers: vec!["stun:stun.l.google.com:19302".to_string()],
            max_sessions: 40,
            uplink_kbps: 1_000_000,
            node_name: "ana".to_string(),
            public_address: String::new(),
            gateway_key: String::new(),
        }
    }
}

impl GatewayConfig {
    pub fn api_uses_tls(&self) -> bool {
        self.api_url.starts_with("https://")
    }

    pub fn wipe_key(&mut self) {
        self.gateway_key.zeroize();
    }
}

impl Drop for GatewayConfig {
    fn drop(&mut self) {
        self.wipe_key();
    }
}

impl fmt::Debug for GatewayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatewayConfig")
            .field("api_url", &self.api_url)
            .field("key_file_path", &self.key_file_path)
            .field("udp_begin", &self.udp_begin)
            .field("udp_end", &self.udp_end)
            .field("stun_servers", &self.stun_servers)
            .field("max_sessions", &self.max_sessions)
            .field("uplink_kbps", &self.uplink_kbps)
            .field("node_name", &self.node_name)
            .field("public_address", &self.public_address)
            .field(
                "gateway_key",
                if self.gateway_key.is_empty() {
                    &""
                } else {
                    &"[REDACTED]"
                },
            )
            .finish()
    }
}

/// Process-wide environment tunables (`OVIORA_GECIT_*`). All default to production behaviour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayEnv {
    pub pacing: bool,
    pub playout_delay: bool,
    /// Minimum playout delay in 10 ms units (RTP header extension semantics).
    pub playout_min: u16,
    /// Maximum playout delay in 10 ms units.
    pub playout_max: u16,
    pub congestion_hook: bool,
    pub test_loss_permille: i32,
    pub test_drop_frame_every: i32,
    pub rtc_debug: bool,
    pub test_crash: bool,
}

impl Default for GatewayEnv {
    fn default() -> Self {
        Self {
            pacing: true,
            playout_delay: true,
            playout_min: 0,
            playout_max: 0,
            congestion_hook: false,
            test_loss_permille: 0,
            test_drop_frame_every: 0,
            rtc_debug: false,
            test_crash: false,
        }
    }
}

impl GatewayEnv {
    /// Parses environment tunables using an arbitrary lookup function (pure and unit-testable).
    pub fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut e = Self {
            pacing: parse_c_env_int(lookup("OVIORA_GECIT_PACING").as_deref(), 1) != 0,
            ..Self::default()
        };

        // "min,max" in 10 ms units; "kapali" / "off" disables the extension.
        // min=max=0 asks the browser to render as soon as a frame is decodable.
        if let Some(pd) = lookup("OVIORA_GECIT_PLAYOUT_DELAY")
            && !pd.is_empty()
            && pd.len() < 64
        {
            if pd == "kapali" || pd == "off" {
                e.playout_delay = false;
            } else if let Some((lo_s, hi_s)) = pd.split_once(',') {
                let lo = parse_c_atoi(lo_s).clamp(0, 4095) as u16;
                let hi = parse_c_atoi(hi_s).clamp(0, 4095) as u16;
                e.playout_min = lo;
                e.playout_max = hi.max(lo);
            }
        }

        e.congestion_hook =
            parse_c_env_int(lookup("OVIORA_GECIT_PS5_KAYIP_KANCASI").as_deref(), 0) == 1;
        e.test_loss_permille =
            parse_c_env_int(lookup("OVIORA_GECIT_TEST_KAYIP").as_deref(), 0).clamp(0, 500);
        let mut drop_every =
            parse_c_env_int(lookup("OVIORA_GECIT_TEST_KARE_ATLA").as_deref(), 0).clamp(0, 100_000);
        if drop_every == 1 {
            drop_every = 2;
        }
        e.test_drop_frame_every = drop_every;

        e.rtc_debug = lookup("OVIORA_GECIT_RTC_DEBUG").is_some_and(|v| !v.is_empty());
        e.test_crash = lookup("OVIORA_GECIT_TEST_COKME").is_some_and(|v| v.starts_with('1'));
        e
    }

    /// Reads tunables from the current process environment.
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }
}

/// Errors produced while parsing or loading gateway configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    InvalidLine(usize),
    EmptyApi,
    InvalidApiScheme,
    InvalidNodeName,
    InvalidPublicAddress,
    EmptyKeyFilePath,
    InvalidUdpRange,
    InvalidMaxSessions,
    InvalidUplinkKbps,
    IniOpenFailed,
    KeyFileOpenFailed,
    KeyFileEmpty,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLine(line_no) => write!(f, "gecit.ini gecersiz satir #{line_no}"),
            Self::EmptyApi => f.write_str("gecit.ini api bos olamaz"),
            Self::InvalidApiScheme => {
                f.write_str("gecit.ini api http:// ya da https:// ile baslamali")
            }
            Self::InvalidNodeName => {
                f.write_str("gecit.ini dugum gecersiz (kucuk harf, rakam, tire; en cok 32)")
            }
            Self::InvalidPublicAddress => f.write_str("gecit.ini genel_adres bir IP adresi olmali"),
            Self::EmptyKeyFilePath => f.write_str("gecit.ini anahtar_dosyasi bos olamaz"),
            Self::InvalidUdpRange => {
                f.write_str("gecit.ini udp araligi gecersiz (ornek: 50000-50100)")
            }
            Self::InvalidMaxSessions => f.write_str("gecit.ini en_cok_oturum 1..200 olmali"),
            Self::InvalidUplinkKbps => f.write_str("gecit.ini uplink_kbps 1000..100000000 olmali"),
            Self::IniOpenFailed => f.write_str("gecit.ini acilamadi"),
            Self::KeyFileOpenFailed => f.write_str("anahtar dosyasi okunamadi"),
            Self::KeyFileEmpty => f.write_str("anahtar dosyasi bos"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Matches C++ `trimView`: strips ASCII space, tab, CR, and LF from both ends.
fn trim_ascii_ws(s: &str) -> &str {
    s.trim_matches([' ', '\t', '\r', '\n'])
}

/// Parses an unsigned decimal integer (matches `std::from_chars`: rejects signs and non-digits).
fn parse_u16_decimal(s: &str) -> Option<u16> {
    let s = trim_ascii_ws(s);
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u16>().ok()
}

fn parse_usize_decimal(s: &str) -> Option<usize> {
    let s = trim_ascii_ws(s);
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<usize>().ok()
}

fn parse_u64_decimal(s: &str) -> Option<u64> {
    let s = trim_ascii_ws(s);
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

/// Matches C `strtol(..., 10)` on a 64-byte env buffer (`envInt` in `WebRtcGatewaySession.cpp`).
fn parse_c_env_int(val: Option<&str>, fallback: i32) -> i32 {
    let Some(s) = val else {
        return fallback;
    };
    if s.is_empty() || s.len() >= 64 {
        return fallback;
    }
    parse_c_int_prefix(s).unwrap_or(fallback)
}

/// Matches C `atoi`: leading ASCII whitespace, optional sign, base-10 digits, 0 on failure.
fn parse_c_atoi(s: &str) -> i32 {
    parse_c_int_prefix(s).unwrap_or(0)
}

fn parse_c_int_prefix(s: &str) -> Option<i32> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let neg = match bytes[i] {
        b'-' => {
            i += 1;
            true
        }
        b'+' => {
            i += 1;
            false
        }
        _ => false,
    };
    let start = i;
    let mut acc: i64 = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        let d = i64::from(bytes[i] - b'0');
        acc = acc.saturating_mul(10).saturating_add(d);
        i += 1;
    }
    if i == start {
        return None;
    }
    let signed = if neg { -acc } else { acc };
    Some(signed.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32)
}

/// Lexical path normalization matching `std::filesystem::path::lexically_normal()` without disk I/O.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir) => {
                    // Cannot ascend past root.
                }
                _ => stack.push(comp),
            },
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        return PathBuf::from(".");
    }
    let mut out = PathBuf::new();
    for comp in stack {
        out.push(comp.as_os_str());
    }
    out
}

fn resolve_path_relative_to(base_dir: &Path, utf8_path: &str) -> PathBuf {
    let p = Path::new(utf8_path);
    if p.is_relative() {
        normalize_lexical(&base_dir.join(p))
    } else {
        normalize_lexical(p)
    }
}

/// A node name `gecit.ini` / PHP accept: `[a-z0-9][a-z0-9-]{0,31}`.
pub fn is_valid_node_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 32 {
        return false;
    }
    for (i, b) in name.bytes().enumerate() {
        let alnum = b.is_ascii_lowercase() || b.is_ascii_digit();
        if !alnum && !(i > 0 && b == b'-') {
            return false;
        }
    }
    true
}

/// An IPv4 (dotted quad, no leading zeros) or IPv6 address, for `genel_adres`.
pub fn is_valid_ip_address(text: &str) -> bool {
    if text.is_empty() || text.len() > 45 {
        return false;
    }
    if !text.contains(':') {
        // IPv4: four decimal parts 0..255, no leading zeros.
        let mut parts = 0u32;
        for part in text.split('.') {
            if part.is_empty() || part.len() > 3 || (part.len() > 1 && part.starts_with('0')) {
                return false;
            }
            let mut v: u32 = 0;
            for b in part.bytes() {
                if !b.is_ascii_digit() {
                    return false;
                }
                v = v * 10 + u32::from(b - b'0');
            }
            if v > 255 {
                return false;
            }
            parts += 1;
        }
        return parts == 4;
    }
    // IPv6: hex groups and colons (an embedded IPv4 tail allowed), at most one "::".
    let mut colons = 0u32;
    for b in text.bytes() {
        let hex = b.is_ascii_hexdigit();
        if !hex && b != b':' && b != b'.' {
            return false;
        }
        if b == b':' {
            colons += 1;
        }
    }
    // Checking from `dbl + 1` also rejects ":::" (matches C++ `text.find("::", dbl + 1)`).
    if let Some(dbl) = text.find("::")
        && text[dbl + 1..].contains("::")
    {
        return false;
    }
    (2..=7).contains(&colons)
}

/// Pure parser for `gecit.ini` text (unit-testable without disk I/O).
pub fn parse_gateway_ini_text(
    text: &str,
    exe_dir: &Path,
    out: &mut GatewayConfig,
) -> Result<(), ConfigError> {
    out.key_file_path = resolve_path_relative_to(exe_dir, "..\\gizli\\gecit.key");

    // Strip UTF-8 BOM if present.
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

    for (idx, raw_line) in text.split('\n').enumerate() {
        let line_no = idx + 1;
        let line = trim_ascii_ws(raw_line);
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once('=') else {
            return Err(ConfigError::InvalidLine(line_no));
        };
        let key = trim_ascii_ws(raw_key);
        let val = trim_ascii_ws(raw_val);

        match key {
            "api" => {
                if val.is_empty() {
                    return Err(ConfigError::EmptyApi);
                }
                if !val.starts_with("http://") && !val.starts_with("https://") {
                    return Err(ConfigError::InvalidApiScheme);
                }
                out.api_url = val.to_string();
            }
            "dugum" => {
                if !is_valid_node_name(val) {
                    return Err(ConfigError::InvalidNodeName);
                }
                out.node_name = val.to_string();
            }
            "genel_adres" => {
                if !val.is_empty() && !is_valid_ip_address(val) {
                    return Err(ConfigError::InvalidPublicAddress);
                }
                out.public_address = val.to_string();
            }
            "anahtar_dosyasi" => {
                if val.is_empty() {
                    return Err(ConfigError::EmptyKeyFilePath);
                }
                out.key_file_path = resolve_path_relative_to(exe_dir, val);
            }
            "udp" => {
                let Some((b_str, e_str)) = val.split_once('-') else {
                    return Err(ConfigError::InvalidUdpRange);
                };
                let (Some(b), Some(e)) = (parse_u16_decimal(b_str), parse_u16_decimal(e_str))
                else {
                    return Err(ConfigError::InvalidUdpRange);
                };
                if b < 1024 || b > e {
                    return Err(ConfigError::InvalidUdpRange);
                }
                out.udp_begin = b;
                out.udp_end = e;
            }
            "stun" => {
                out.stun_servers.clear();
                if !val.is_empty() {
                    for part in val.split(',') {
                        let item = trim_ascii_ws(part);
                        if !item.is_empty() {
                            out.stun_servers.push(item.to_string());
                        }
                    }
                }
            }
            "en_cok_oturum" => {
                let Some(n) = parse_usize_decimal(val) else {
                    return Err(ConfigError::InvalidMaxSessions);
                };
                if n == 0 || n > 200 {
                    return Err(ConfigError::InvalidMaxSessions);
                }
                out.max_sessions = n;
            }
            "uplink_kbps" => {
                let Some(kbps) = parse_u64_decimal(val) else {
                    return Err(ConfigError::InvalidUplinkKbps);
                };
                if !(1_000..=100_000_000).contains(&kbps) {
                    return Err(ConfigError::InvalidUplinkKbps);
                }
                out.uplink_kbps = kbps;
            }
            _ => {
                // Unknown keys (such as legacy removed keys) are ignored.
            }
        }
    }
    Ok(())
}

/// Loads `gecit.ini` (using defaults if missing) and optionally reads the gateway shared key
/// from `anahtar_dosyasi`.
pub fn load_gateway_config(
    ini_path: &Path,
    exe_dir: &Path,
    require_key_file: bool,
) -> Result<GatewayConfig, ConfigError> {
    let mut out = GatewayConfig::default();
    out.key_file_path = resolve_path_relative_to(exe_dir, "..\\gizli\\gecit.key");

    if ini_path.try_exists().unwrap_or(false) {
        let bytes = std::fs::read(ini_path).map_err(|_| ConfigError::IniOpenFailed)?;
        let text = String::from_utf8_lossy(&bytes);
        parse_gateway_ini_text(&text, exe_dir, &mut out)?;
    }

    if require_key_file {
        let mut raw_bytes =
            std::fs::read(&out.key_file_path).map_err(|_| ConfigError::KeyFileOpenFailed)?;
        let mut raw = String::from_utf8_lossy(&raw_bytes).into_owned();
        raw_bytes.zeroize();

        let trimmed = trim_ascii_ws(&raw);
        if trimmed.is_empty() {
            raw.zeroize();
            return Err(ConfigError::KeyFileEmpty);
        }
        out.gateway_key = trimmed.to_string();
        raw.zeroize();
    }

    Ok(out)
}
