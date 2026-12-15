//! Shared Qt-compatible helpers (base64, UTF-16 truncation, JSON value coercions, hex, CRC-32).

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Standard Base64 encoding matching `QByteArray::toBase64()`.
pub fn to_base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// Lenient Base64 decoder matching Qt's `QByteArray::fromBase64(data, QByteArray::Base64Encoding)`
/// (ignores whitespace/invalid bytes and tolerates missing `=` padding).
pub fn from_base64(input: &str) -> Vec<u8> {
    decode_base64_impl(input.as_bytes(), false)
}

/// Lenient Base64Url decoder matching Qt's `QByteArray::fromBase64(data, QByteArray::Base64UrlEncoding)`.
pub fn from_base64_url(input: &str) -> Vec<u8> {
    decode_base64_impl(input.as_bytes(), true)
}

fn decode_base64_impl(input: &[u8], url_safe: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &b in input {
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' if !url_safe => 62,
            b'/' if !url_safe => 63,
            b'-' if url_safe => 62,
            b'_' if url_safe => 63,
            _ => continue,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    out
}

/// Matches `QString::simplified()`: trims outer whitespace and collapses internal runs to a single space.
pub fn simplified(text: &str) -> String {
    let mut out = String::new();
    for (i, part) in text.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

/// Truncates `text` to at most `max_units` UTF-16 code units, matching `QString::truncate(max_units)`
/// followed by dropping a trailing high surrogate (`if (text.back().isHighSurrogate()) text.chop(1)`).
pub fn truncate_utf16_no_split(text: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let len16 = ch.len_utf16();
        if units + len16 > max_units {
            break;
        }
        units += len16;
        end = idx + ch.len_utf8();
    }
    &text[..end]
}

/// Counts UTF-16 code units (matching `QString::size()`).
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Lowercase hexadecimal encoding matching `QByteArray::toHex()`.
pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Lowercase SHA-256 hex digest matching `QCryptographicHash::hash(data, Sha256).toHex()`.
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex_lower(&digest)
}

/// Standard IEEE 802.3 CRC-32 matching `crc32Of` in `OvioraServer.cpp`.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}

/// Qt's `QJsonValue::toString()` — returns `""` for non-string values.
pub fn val_str(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").to_string()
}

/// Qt's `QJsonValue::toBool(default)` — returns `default` if missing or not a boolean.
pub fn val_bool(v: Option<&Value>, default: bool) -> bool {
    v.and_then(Value::as_bool).unwrap_or(default)
}

/// Qt's `QJsonValue::toDouble(0.0)` cast to `i64`.
pub fn val_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                u as i64
            } else {
                n.as_f64().unwrap_or(0.0) as i64
            }
        }
        _ => 0,
    }
}

/// Qt's `QJsonValue::toInt(default)` — returns `default` if missing, not a number, or fractional.
pub fn val_i32(v: Option<&Value>, default: i32) -> i32 {
    match v {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i as i32
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f >= f64::from(i32::MIN) && f <= f64::from(i32::MAX) {
                    f as i32
                } else {
                    default
                }
            } else {
                default
            }
        }
        _ => default,
    }
}

/// Qt's `QJsonValue::toVariant().toString()` used by `eventField` and `reportDone`.
pub fn val_variant_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "true" } else { "false" }.to_string(),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 {
                    (f as i64).to_string()
                } else {
                    f.to_string()
                }
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

/// Matches Qt's `qRound(double)` (round half away from zero for non-negative numbers).
pub fn qround(d: f64) -> i32 {
    if d >= 0.0 {
        (d + 0.5).floor() as i32
    } else {
        (d - 0.5).ceil() as i32
    }
}
