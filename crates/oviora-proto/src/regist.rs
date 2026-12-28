//! PS4/PS5 Remote Play registration (pairing) request builder and response parser.
//!
//! Pure protocol codec mirroring `regist.c` without performing any network I/O.

use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::http::{find_http_header_end, parse_http_headers, parse_http_response};
use crate::rpcrypt::{
    RPCRYPT_KEY_SIZE, RpCrypt, aeropause, aeropause_ps4_pre10, aeropause_psn,
};
use crate::types::{
    ProtoError, RpApplicationReason, Target, base64_encode, parse_c_ulong_base0, parse_hex_into,
};

/// TCP/UDP registration port on PS4 and PS5.
pub const REGIST_PORT: u16 = 9295;

/// Binary PSN Account ID size in bytes.
pub const PSN_ACCOUNT_ID_SIZE: usize = 8;

/// `rp_regist_key` / session auth buffer size in bytes.
pub const SESSION_AUTH_SIZE: usize = 0x10;

/// Byte offset inside the registration POST body where the encrypted inner headers begin.
pub const INNER_HEADER_OFFSET: usize = 0x1e0;

/// Default delay (ms) between UDP `SRC`/`RES` search and TCP POST connect.
pub const SEARCH_REQUEST_SLEEP_MS: u64 = 100;

/// Default timeout (ms) waiting for UDP `RES2`/`RES3`.
pub const REGIST_SEARCH_TIMEOUT_MS: u64 = 3000;

/// Default timeout (ms) waiting for the TCP/RUDP registration response.
pub const REGIST_RESPONSE_TIMEOUT_MS: u64 = 3000;

/// Client-Type header value for PS4 >= 10.0 and PS5 registration.
pub const CLIENT_TYPE: &str = "dabfa2ec873de5839bee8d3f4c0239c4282c07c25c6077a2931afcf0adc0d34f";

/// Client-Type header value for legacy PS4 (< 10.0) registration.
pub const CLIENT_TYPE_PS4_PRE10: &str = "Windows";

/// Fallback local IP placed in the HTTP `HOST:` header when no local IP is supplied.
pub const DEFAULT_LOCAL_ADDR: &str = "10.0.2.15";

const REQUEST_PATH_PS5: &str = "/sie/ps5/rp/sess/rgst";
const REQUEST_PATH_PS4: &str = "/sie/ps4/rp/sess/rgst";
const REQUEST_PATH_PS4_PRE10: &str = "/sce/rp/regist";

const MAX_AP_SSID_LEN: usize = 0x2f;
const MAX_AP_BSSID_LEN: usize = 0x1f;
const MAX_AP_KEY_LEN: usize = 0x4f;
const MAX_AP_NAME_LEN: usize = 0x1f;
const MAX_SERVER_NICKNAME_LEN: usize = 0x1f;

/// Holepunch cryptographic parameters used for PSN remote registration (`ChiakiHolepunchRegistInfo`).
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct PsnRegistCrypto {
    pub data1: [u8; RPCRYPT_KEY_SIZE],
    pub data2: [u8; RPCRYPT_KEY_SIZE],
    pub custom_data1: [u8; RPCRYPT_KEY_SIZE],
    #[zeroize(skip)]
    pub regist_local_ip: String,
}

impl core::fmt::Debug for PsnRegistCrypto {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PsnRegistCrypto")
            .field("regist_local_ip", &self.regist_local_ip)
            .finish_non_exhaustive()
    }
}

/// Complete formatted registration request (HTTP header + binary payload + cipher state for the reply).
#[derive(Debug, Clone)]
pub struct RegistRequest {
    pub header: Vec<u8>,
    pub payload: Vec<u8>,
    pub rpcrypt: RpCrypt,
}

impl RegistRequest {
    /// Concatenates the HTTP header and body into a single wire buffer (as sent over RUDP or TCP).
    pub fn to_wire_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.header.len() + self.payload.len());
        out.extend_from_slice(&self.header);
        out.extend_from_slice(&self.payload);
        out
    }
}

/// Credentials and metadata returned by the console on successful registration (`ChiakiRegisteredHost`).
///
/// Key material (`ap_key`, `rp_regist_key`, `rp_key`) is zeroized on drop.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct RegisteredHost {
    #[zeroize(skip)]
    pub target: Target,
    #[zeroize(skip)]
    pub ap_ssid: String,
    #[zeroize(skip)]
    pub ap_bssid: String,
    pub ap_key: String,
    #[zeroize(skip)]
    pub ap_name: String,
    #[zeroize(skip)]
    pub server_mac: [u8; 6],
    #[zeroize(skip)]
    pub server_nickname: String,
    /// ASCII registration key bytes, right-padded with NULs (`PS5-RegistKey` / `PS4-RegistKey`).
    pub rp_regist_key: [u8; SESSION_AUTH_SIZE],
    #[zeroize(skip)]
    pub rp_key_type: u32,
    /// Paired 16-byte `RP-Key` (used as `morning` in future session auth).
    pub rp_key: [u8; RPCRYPT_KEY_SIZE],
    #[zeroize(skip)]
    pub rp_support_cmd: Option<u32>,
    #[zeroize(skip)]
    pub console_pin: u32,
}

impl core::fmt::Debug for RegisteredHost {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RegisteredHost")
            .field("target", &self.target)
            .field("server_mac", &self.server_mac)
            .field("server_nickname", &self.server_nickname)
            .field("rp_key_type", &self.rp_key_type)
            .field("rp_support_cmd", &self.rp_support_cmd)
            .field("rp_regist_key", &"[REDACTED]")
            .field("rp_key", &"[REDACTED]")
            .finish()
    }
}

/// Returns the UDP registration search probe payload (`b"SRC3\0"` for PS5, `b"SRC2\0"` for PS4).
pub const fn search_request_bytes(target: Target) -> &'static [u8] {
    if target.is_ps5() {
        b"SRC3\0"
    } else {
        b"SRC2\0"
    }
}

/// Checks whether a UDP search reply matches the expected registration response (`RES3` / `RES2`).
pub fn is_search_response(target: Target, data: &[u8]) -> bool {
    let expected: &[u8] = if target.is_ps5() { b"RES3" } else { b"RES2" };
    data.starts_with(expected)
}

/// Returns the HTTP POST path for registration on `target`.
pub const fn request_path(target: Target) -> &'static str {
    match target {
        Target::Ps5Unknown | Target::Ps5_1 => REQUEST_PATH_PS5,
        Target::Ps4_8 | Target::Ps4_9 => REQUEST_PATH_PS4_PRE10,
        Target::Ps4Unknown | Target::Ps4_10 => REQUEST_PATH_PS4,
    }
}

/// Formats the HTTP/1.1 registration request header matching `request_header_format` in `regist.c`.
///
/// Note: Sony's Remote Play daemon expects the duplicate ` HTTP/1.1\r\n` on the request line.
pub fn format_request_header(
    target: Target,
    payload_size: usize,
    local_addr: &str,
) -> Result<String, ProtoError> {
    let mut header = format!(
        "POST {} HTTP/1.1\r\n HTTP/1.1\r\n\
         HOST: {}\r\n\
         User-Agent: remoteplay Windows\r\n\
         Connection: close\r\n\
         Content-Length: {}\r\n",
        request_path(target),
        local_addr,
        payload_size
    );

    if target >= Target::Ps4_9 {
        let rp_version = target
            .rp_version_string()
            .ok_or(ProtoError::UnsupportedTarget(target))?;
        header.push_str("RP-Version: ");
        header.push_str(rp_version);
        header.push_str("\r\n");
    }

    header.push_str("\r\n");
    Ok(header)
}

/// Formats the binary registration request body using the standard `'A'`-filled 480-byte prefix,
/// matching `chiaki_regist_request_payload_format` bit-for-bit.
pub fn format_request_payload(
    target: Target,
    ambassador: &[u8; RPCRYPT_KEY_SIZE],
    psn_online_id: Option<&str>,
    psn_account_id: Option<&[u8; PSN_ACCOUNT_ID_SIZE]>,
    pin: u32,
    psn_crypto: Option<&PsnRegistCrypto>,
) -> Result<(Vec<u8>, RpCrypt), ProtoError> {
    let prefix = [b'A'; INNER_HEADER_OFFSET];
    format_request_payload_with_prefix(
        target,
        ambassador,
        &prefix,
        psn_online_id,
        psn_account_id,
        pin,
        psn_crypto,
    )
}

/// Formats the binary registration request body with a caller-supplied 480-byte prefix
/// (which selects `key_0_off = prefix[0x18d] & 0x1f` and `key_1_off = prefix[0] >> 3` on PS4 >= 10 / PS5).
pub fn format_request_payload_with_prefix(
    target: Target,
    ambassador: &[u8; RPCRYPT_KEY_SIZE],
    prefix: &[u8; INNER_HEADER_OFFSET],
    psn_online_id: Option<&str>,
    psn_account_id: Option<&[u8; PSN_ACCOUNT_ID_SIZE]>,
    pin: u32,
    psn_crypto: Option<&PsnRegistCrypto>,
) -> Result<(Vec<u8>, RpCrypt), ProtoError> {
    let mut buf = Vec::with_capacity(INNER_HEADER_OFFSET + 160);
    buf.extend_from_slice(prefix);

    let (crypt, effective_online_id) = if target < Target::Ps4_10 {
        let crypt = RpCrypt::init_regist_ps4_pre10(ambassador, pin);
        let ap = aeropause_ps4_pre10(crypt.ambassador());
        buf[0x11c..0x11c + RPCRYPT_KEY_SIZE].copy_from_slice(&ap);
        (crypt, psn_online_id)
    } else {
        let key_0_off = usize::from(buf[0x18d] & 0x1f);
        let key_1_off = usize::from(buf[0] >> 3);

        let (crypt, ap) = if let Some(psn) = psn_crypto {
            let crypt = RpCrypt::init_regist_psn(
                target,
                ambassador,
                key_0_off,
                &psn.custom_data1,
                &psn.data1,
                &psn.data2,
            )?;
            let ap = aeropause_psn(target, key_1_off, crypt.ambassador())?;
            (crypt, ap)
        } else {
            let crypt = RpCrypt::init_regist(target, ambassador, key_0_off, pin)?;
            let ap = aeropause(target, key_1_off, crypt.ambassador())?;
            (crypt, ap)
        };

        buf[0xc7..0xc7 + 8].copy_from_slice(&ap[8..16]);
        buf[0x191..0x191 + 8].copy_from_slice(&ap[0..8]);
        (crypt, None)
    };

    let inner = if let Some(online_id) = effective_online_id {
        format!("Client-Type: Windows\r\nNp-Online-Id: {online_id}\r\n")
    } else if let Some(account_id) = psn_account_id {
        let account_b64 = base64_encode(account_id);
        let ct = if target < Target::Ps4_10 {
            CLIENT_TYPE_PS4_PRE10
        } else {
            CLIENT_TYPE
        };
        format!("Client-Type: {ct}\r\nNp-AccountId: {account_b64}\r\n")
    } else {
        return Err(ProtoError::InvalidData);
    };

    buf.extend_from_slice(inner.as_bytes());
    crypt.encrypt_in_place(0, &mut buf[INNER_HEADER_OFFSET..]);

    Ok((buf, crypt))
}

/// Builds a complete registration HTTP request (header, encrypted payload, and response cipher).
pub fn build_regist_request(
    target: Target,
    ambassador: &[u8; RPCRYPT_KEY_SIZE],
    psn_online_id: Option<&str>,
    psn_account_id: Option<&[u8; PSN_ACCOUNT_ID_SIZE]>,
    pin: u32,
    psn_crypto: Option<&PsnRegistCrypto>,
) -> Result<RegistRequest, ProtoError> {
    let (payload, rpcrypt) = format_request_payload(
        target,
        ambassador,
        psn_online_id,
        psn_account_id,
        pin,
        psn_crypto,
    )?;
    let local_addr = psn_crypto
        .map(|p| p.regist_local_ip.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_LOCAL_ADDR);
    let header = format_request_header(target, payload.len(), local_addr)?.into_bytes();
    Ok(RegistRequest {
        header,
        payload,
        rpcrypt,
    })
}

/// Parses the HTTP response header returned by the console for a registration request.
///
/// On HTTP `200`, returns the required `Content-Length` (> 0).
/// On any non-200 status, extracts `RP-Application-Reason` (if present) and returns
/// [`ProtoError::HttpError`].
pub fn parse_response_header(header_bytes: &[u8]) -> Result<usize, ProtoError> {
    let http_resp = parse_http_response(header_bytes)?;

    if http_resp.code != 200 {
        let reason = http_resp
            .last_header("RP-Application-Reason")
            .map(parse_hex_u32_strtoul)
            .map(RpApplicationReason::from_code);
        return Err(ProtoError::HttpError {
            status_code: http_resp.code,
            application_reason: reason,
        });
    }

    let mut content_length: usize = 0;
    // Reverse wire order matches C's prepended linked list.
    for header in http_resp.headers.iter().rev() {
        if header.key == "Content-Length" {
            content_length = parse_c_ulong_base0(&header.value) as usize;
        }
    }

    if content_length == 0 {
        return Err(ProtoError::InvalidResponse);
    }

    Ok(content_length)
}

/// Parses the decrypted registration response body into a [`RegisteredHost`].
///
/// Mirrors `regist_parse_response_payload` in `regist.c`.
pub fn parse_response_payload(
    target: Target,
    decrypted_body: &[u8],
) -> Result<RegisteredHost, ProtoError> {
    let headers = parse_http_headers(decrypted_body)?;

    let ps5 = target.is_ps5();
    let nickname_key = if ps5 { "PS5-Nickname" } else { "PS4-Nickname" };
    let regist_key_name = if ps5 {
        "PS5-RegistKey"
    } else {
        "PS4-RegistKey"
    };
    let mac_key = if ps5 { "PS5-Mac" } else { "PS4-Mac" };

    let mut host = RegisteredHost {
        target,
        ap_ssid: String::new(),
        ap_bssid: String::new(),
        ap_key: String::new(),
        ap_name: String::new(),
        server_mac: [0u8; 6],
        server_nickname: String::new(),
        rp_regist_key: [0u8; SESSION_AUTH_SIZE],
        rp_key_type: 0,
        rp_key: [0u8; RPCRYPT_KEY_SIZE],
        rp_support_cmd: None,
        console_pin: 0,
    };

    let mut mac_found = false;
    let mut regist_key_found = false;
    let mut key_found = false;

    // Reverse wire order matches C's linked-list traversal.
    for header in headers.iter().rev() {
        let key = header.key.as_str();
        let val = header.value.as_str();

        if key == "AP-Ssid" {
            if val.len() <= MAX_AP_SSID_LEN {
                host.ap_ssid = val.to_owned();
            }
        } else if key == "AP-Bssid" {
            if val.len() <= MAX_AP_BSSID_LEN {
                host.ap_bssid = val.to_owned();
            }
        } else if key == "AP-Key" {
            if val.len() <= MAX_AP_KEY_LEN {
                host.ap_key = val.to_owned();
            }
        } else if key == "AP-Name" {
            if val.len() <= MAX_AP_NAME_LEN {
                host.ap_name = val.to_owned();
            }
        } else if key == nickname_key {
            if val.len() <= MAX_SERVER_NICKNAME_LEN {
                host.server_nickname = val.to_owned();
            }
        } else if key == regist_key_name {
            match parse_hex_into(val, &mut host.rp_regist_key) {
                Ok(_) => regist_key_found = true,
                Err(_) => host.rp_regist_key.fill(0),
            }
        } else if key == "RP-KeyType" {
            host.rp_key_type = parse_c_ulong_base0(val) as u32;
        } else if key == "RP-Key" {
            match parse_hex_into(val, &mut host.rp_key) {
                Ok(n) if n == RPCRYPT_KEY_SIZE => key_found = true,
                _ => host.rp_key.fill(0),
            }
        } else if key == mac_key {
            match parse_hex_into(val, &mut host.server_mac) {
                Ok(6) => mac_found = true,
                _ => host.server_mac.fill(0),
            }
        } else if key == "RP-SupportCmd" {
            host.rp_support_cmd = Some(parse_c_ulong_base0(val) as u32);
        }
    }

    if !regist_key_found {
        return Err(ProtoError::MissingField(regist_key_name));
    }
    if !key_found {
        return Err(ProtoError::MissingField("RP-Key"));
    }
    if !mac_found {
        return Err(ProtoError::MissingField(mac_key));
    }

    Ok(host)
}

/// Parses a complete raw HTTP registration response (headers + `\r\n\r\n` + encrypted body).
pub fn parse_response(
    target: Target,
    rpcrypt: &RpCrypt,
    raw_response: &[u8],
) -> Result<RegisteredHost, ProtoError> {
    let header_end = find_http_header_end(raw_response).ok_or(ProtoError::InvalidResponse)?;
    let content_length = parse_response_header(&raw_response[..header_end])?;

    let body = &raw_response[header_end..];
    if body.len() < content_length {
        return Err(ProtoError::InvalidResponse);
    }

    let decrypted = rpcrypt.decrypt(0, &body[..content_length]);
    parse_response_payload(target, &decrypted)
}

/// Parses a hexadecimal `u32` matching C `strtoul(s, NULL, 16)`.
fn parse_hex_u32_strtoul(s: &str) -> u32 {
    let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (neg, s) = if let Some(rest) = s.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = s.strip_prefix('+') {
        (false, rest)
    } else {
        (false, s)
    };
    let s = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);

    let mut acc: u64 = 0;
    for ch in s.chars() {
        let Some(d) = ch.to_digit(16) else {
            break;
        };
        acc = acc.saturating_mul(16).saturating_add(u64::from(d));
    }
    if neg {
        acc.wrapping_neg() as u32
    } else {
        acc as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_probe_and_response_match() {
        assert_eq!(search_request_bytes(Target::Ps5_1), b"SRC3\0");
        assert_eq!(search_request_bytes(Target::Ps4_10), b"SRC2\0");
        assert!(is_search_response(Target::Ps5_1, b"RES3\0"));
        assert!(!is_search_response(Target::Ps5_1, b"RES2\0"));
        assert!(is_search_response(Target::Ps4_9, b"RES2extra"));
    }

    #[test]
    fn full_ps5_regist_roundtrip() {
        let ambassador = [0x42u8; RPCRYPT_KEY_SIZE];
        let account_id = [1, 2, 3, 4, 5, 6, 7, 8];
        let req = build_regist_request(
            Target::Ps5_1,
            &ambassador,
            None,
            Some(&account_id),
            1234_5678,
            None,
        )
        .unwrap();

        let header_str = std::str::from_utf8(&req.header).unwrap();
        assert!(header_str.starts_with("POST /sie/ps5/rp/sess/rgst HTTP/1.1\r\n HTTP/1.1\r\n"));
        assert!(header_str.contains("RP-Version: 1.0\r\n"));

        // Decrypt inner payload to confirm plaintext matches expected format.
        let inner = req.rpcrypt.decrypt(0, &req.payload[INNER_HEADER_OFFSET..]);
        assert_eq!(
            std::str::from_utf8(&inner).unwrap(),
            "Client-Type: dabfa2ec873de5839bee8d3f4c0239c4282c07c25c6077a2931afcf0adc0d34f\r\n\
             Np-AccountId: AQIDBAUGBwg=\r\n"
        );

        // Simulate console encrypted reply.
        let reply_plain = b"PS5-Nickname: MyPS5\r\n\
            PS5-Mac: 112233445566\r\n\
            PS5-RegistKey: 3031323334353637\r\n\
            RP-KeyType: 2\r\n\
            RP-Key: 00112233445566778899aabbccddeeff\r\n\
            AP-Ssid: PS5-AP\r\n\
            RP-SupportCmd: 1\r\n";
        let reply_enc = req.rpcrypt.encrypt(0, reply_plain);
        let mut raw_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            reply_enc.len()
        )
        .into_bytes();
        raw_resp.extend_from_slice(&reply_enc);

        let host = parse_response(Target::Ps5_1, &req.rpcrypt, &raw_resp).unwrap();
        assert_eq!(host.server_nickname, "MyPS5");
        assert_eq!(host.server_mac, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
        assert_eq!(&host.rp_regist_key[..8], b"01234567");
        assert_eq!(&host.rp_regist_key[8..], &[0u8; 8]);
        assert_eq!(host.rp_key_type, 2);
        assert_eq!(
            host.rp_key,
            [
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc,
                0xdd, 0xee, 0xff
            ]
        );
        assert_eq!(host.ap_ssid, "PS5-AP");
        assert_eq!(host.rp_support_cmd, Some(1));
    }

    #[test]
    fn regist_http_error_extracts_application_reason() {
        let raw = b"HTTP/1.1 403 Forbidden\r\nRP-Application-Reason: 80108b09\r\n\r\n";
        let err = parse_response_header(raw).unwrap_err();
        assert_eq!(
            err,
            ProtoError::HttpError {
                status_code: 403,
                application_reason: Some(RpApplicationReason::RegistFailed),
            }
        );
    }
}
