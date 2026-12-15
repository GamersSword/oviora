//! Sans-IO session HTTP initialization handshake (`/sie/ps4|ps5/rp/sess/init`, `/sce/rp/session`),
//! DID generation, nonce extraction, `RpCrypt::init_auth` key derivation, and error mapping
//! matching `session.c`.

use crate::http::{HttpResponse, find_http_header_end, parse_http_response};
use crate::rpcrypt::{RPCRYPT_KEY_SIZE, RpCrypt};
use crate::types::{
    ProtoError, QuitReason, RpApplicationReason, Target, base64_decode, format_hex,
    parse_c_ulong_base16, random_bytes,
};
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Default TCP port for session init and ctrl HTTP requests.
pub const SESSION_PORT: u16 = 9295;

/// Length of the `RP-Did` device identifier in bytes.
pub const RP_DID_SIZE: usize = 32;

/// Maximum length of a session ID buffer (including NUL terminator in C).
pub const SESSION_ID_SIZE_MAX: usize = 80;

/// Console end-notice code (`0x80fc105a`) sent via ctrl type `0x3` shortly before an automatic
/// "Server shutting down" disconnect that clients reconnect once after.
pub const CONSOLE_END_NOTICE_RECONNECT: u32 = 0x80fc_105a;

/// Fixed 10-byte prefix of `RP-Did` (`session.c`).
pub const DID_PREFIX: [u8; 10] = [0x00, 0x18, 0x00, 0x00, 0x00, 0x07, 0x00, 0x40, 0x00, 0x80];

/// Fixed 6-byte suffix of `RP-Did` (`session.c`).
pub const DID_SUFFIX: [u8; 6] = [0x00, 0x00, 0x00, 0x00, 0x00, 0x00];

/// Maximum number of `RP-Version` retries performed by `session.c` (initial + 2 retries = 3 tries).
pub const SESSION_MAX_VERSION_RETRIES: u8 = 2;

/// Builds a 32-byte `RP-Did` from a caller-supplied 16-byte random middle block.
pub fn build_did(random_middle: &[u8; 16]) -> [u8; RP_DID_SIZE] {
    let mut did = [0u8; RP_DID_SIZE];
    did[..10].copy_from_slice(&DID_PREFIX);
    did[10..26].copy_from_slice(random_middle);
    did[26..].copy_from_slice(&DID_SUFFIX);
    did
}

/// Generates a fresh 32-byte `RP-Did` using the OS cryptographic RNG.
pub fn generate_did() -> Result<[u8; RP_DID_SIZE], ProtoError> {
    let mid = random_bytes::<16>()?;
    Ok(build_did(&mid))
}

/// Returns the HTTP request path for session initialization for `target`.
pub const fn session_request_path(target: Target) -> &'static str {
    match target {
        Target::Ps4_8 | Target::Ps4_9 => "/sce/rp/session",
        Target::Ps5Unknown | Target::Ps5_1 => "/sie/ps5/rp/sess/init",
        Target::Ps4Unknown | Target::Ps4_10 => "/sie/ps4/rp/sess/init",
    }
}

/// Formats the HTTP/1.1 `GET` request for session initialization, matching `session.c:993-1058`.
///
/// `regist_key` is truncated at the first NUL byte (up to 16 bytes) and hex-encoded in lowercase,
/// exactly matching the loop in `session_thread_request_session`.
pub fn format_session_request(
    target: Target,
    host: &str,
    port: u16,
    regist_key: &[u8],
) -> Result<Vec<u8>, ProtoError> {
    let rp_version = target
        .rp_version_string()
        .ok_or(ProtoError::UnsupportedTarget(target))?;
    let path = session_request_path(target);

    let max_len = regist_key.len().min(RPCRYPT_KEY_SIZE);
    let key_len = regist_key[..max_len]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(max_len);
    let regist_key_hex = format_hex(&regist_key[..key_len]);

    let req = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: {host}:{port}\r\n\
         User-Agent: remoteplay Windows\r\n\
         Connection: close\r\n\
         Content-Length: 0\r\n\
         RP-Registkey: {regist_key_hex}\r\n\
         Rp-Version: {rp_version}\r\n\
         \r\n"
    );
    Ok(req.into_bytes())
}

/// Parsed fields extracted from the session init HTTP response (`SessionResponse` in `session.c`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInitResponse {
    pub success: bool,
    pub status_code: i32,
    pub error_code: u32,
    pub application_reason: Option<RpApplicationReason>,
    pub nonce_b64: Option<String>,
    pub rp_version: Option<String>,
}

/// Parses a session initialization HTTP response identically to `parse_session_response` in
/// `session.c:827-845`.
pub fn parse_session_response(http_response: &HttpResponse) -> SessionInitResponse {
    let mut nonce_b64: Option<String> = None;
    let mut rp_version: Option<String> = None;
    let mut error_code: u32 = 0;
    let mut has_error_code = false;

    // C prepends parsed headers into a linked list so iterating head->tail visits wire order in
    // reverse, meaning the first occurrence on the wire wins.
    for header in http_response.headers.iter().rev() {
        if header.key == "RP-Nonce" {
            nonce_b64 = Some(header.value.clone());
        } else if header.key.eq_ignore_ascii_case("RP-Version") {
            rp_version = Some(header.value.clone());
        } else if header.key == "RP-Application-Reason" {
            error_code = parse_c_ulong_base16(&header.value) as u32;
            has_error_code = true;
        }
    }

    let success = http_response.code == 200 && nonce_b64.is_some();
    let application_reason = if has_error_code {
        Some(RpApplicationReason::from_code(error_code))
    } else {
        None
    };

    SessionInitResponse {
        success,
        status_code: http_response.code,
        error_code,
        application_reason,
        nonce_b64,
        rp_version,
    }
}

/// Decodes the 16-byte session nonce from the Base64 `RP-Nonce` header value.
pub fn decode_session_nonce(nonce_b64: &str) -> Result<[u8; RPCRYPT_KEY_SIZE], ProtoError> {
    let decoded = base64_decode(nonce_b64)?;
    if decoded.len() != RPCRYPT_KEY_SIZE {
        return Err(ProtoError::InvalidResponse);
    }
    let mut out = [0u8; RPCRYPT_KEY_SIZE];
    out.copy_from_slice(&decoded);
    Ok(out)
}

/// Maps a session init `RP-Application-Reason` code to its `QuitReason` (`session.c:1181-1196`).
pub const fn map_application_reason_to_quit_reason(error_code: u32) -> QuitReason {
    match error_code {
        RpApplicationReason::CODE_IN_USE => QuitReason::SessionRequestRpInUse,
        RpApplicationReason::CODE_CRASH => QuitReason::SessionRequestRpCrash,
        RpApplicationReason::CODE_RP_VERSION => QuitReason::SessionRequestRpVersionMismatch,
        _ => QuitReason::SessionRequestUnknown,
    }
}

/// Outcome of a successful session HTTP initialization handshake.
#[derive(Debug, Clone, Zeroize, ZeroizeOnDrop)]
pub struct SessionEstablished {
    #[zeroize(skip)]
    pub target: Target,
    pub nonce: [u8; RPCRYPT_KEY_SIZE],
    pub rpcrypt: RpCrypt,
}

/// Result of feeding a complete or partial HTTP response into [`SessionHandshake`].
#[derive(Debug)]
pub enum SessionHandshakeStep {
    /// Header terminator `\r\n\r\n` has not been received yet.
    NeedMoreData,
    /// Server reported a different `RP-Version`; open a fresh connection and send the next request
    /// from [`SessionHandshake::next_request`].
    RetryWithTarget(Target),
    /// Handshake succeeded; `rpcrypt` is initialized with `(target, nonce, morning)`.
    Established(Box<SessionEstablished>),
}

/// Terminal failure during [`SessionHandshake`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHandshakeError {
    pub quit_reason: QuitReason,
    pub status_code: Option<i32>,
    pub application_reason: Option<RpApplicationReason>,
    pub error: ProtoError,
}

/// Sans-IO state machine for the PS4/PS5 session HTTP handshake (`session.c:512-538, 993-1208`).
///
/// Handles request formatting, `\r\n\r\n` header buffering, up to 2 automatic `RP-Version`
/// mismatch retries (including the `"5.0" -> Target::Ps4_9` workaround), nonce Base64 decoding,
/// `RpCrypt::init_auth` key derivation, and `QuitReason` mapping.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SessionHandshake {
    #[zeroize(skip)]
    ps5: bool,
    #[zeroize(skip)]
    target: Target,
    #[zeroize(skip)]
    host: String,
    #[zeroize(skip)]
    port: u16,
    regist_key: [u8; RPCRYPT_KEY_SIZE],
    morning: [u8; RPCRYPT_KEY_SIZE],
    #[zeroize(skip)]
    retries_left: u8,
    #[zeroize(skip)]
    recv_buf: Vec<u8>,
}

impl SessionHandshake {
    /// Creates a new handshake starting with `Target::Ps5_1` (if `ps5`) or `Target::Ps4_10`.
    pub fn new(
        ps5: bool,
        host: impl Into<String>,
        port: u16,
        regist_key: [u8; RPCRYPT_KEY_SIZE],
        morning: [u8; RPCRYPT_KEY_SIZE],
    ) -> Self {
        let target = if ps5 { Target::Ps5_1 } else { Target::Ps4_10 };
        Self::with_target(ps5, target, host, port, regist_key, morning)
    }

    /// Creates a new handshake starting with an explicit initial `Target`.
    pub fn with_target(
        ps5: bool,
        target: Target,
        host: impl Into<String>,
        port: u16,
        regist_key: [u8; RPCRYPT_KEY_SIZE],
        morning: [u8; RPCRYPT_KEY_SIZE],
    ) -> Self {
        Self {
            ps5,
            target,
            host: host.into(),
            port,
            regist_key,
            morning,
            retries_left: SESSION_MAX_VERSION_RETRIES,
            recv_buf: Vec::with_capacity(512),
        }
    }

    /// Returns the currently selected protocol target.
    pub const fn target(&self) -> Target {
        self.target
    }

    /// Builds the HTTP request bytes for the current attempt.
    pub fn build_request(&self) -> Result<Vec<u8>, ProtoError> {
        format_session_request(self.target, &self.host, self.port, &self.regist_key)
    }

    /// Resets the internal receive buffer (e.g. before issuing a retry on a new TCP connection).
    pub fn reset_recv_buffer(&mut self) {
        self.recv_buf.clear();
    }

    /// Feeds incoming bytes from the session transport and advances the handshake state machine.
    pub fn feed_response_bytes(
        &mut self,
        chunk: &[u8],
    ) -> Result<SessionHandshakeStep, SessionHandshakeError> {
        const MAX_HEADER_BUF: usize = 512;
        if self.recv_buf.len() + chunk.len() > MAX_HEADER_BUF {
            return Err(SessionHandshakeError {
                quit_reason: QuitReason::SessionRequestUnknown,
                status_code: None,
                application_reason: None,
                error: ProtoError::BufferTooSmall,
            });
        }
        self.recv_buf.extend_from_slice(chunk);

        let Some(header_end) = find_http_header_end(&self.recv_buf) else {
            return Ok(SessionHandshakeStep::NeedMoreData);
        };

        let header_bytes = self.recv_buf[..header_end].to_vec();
        self.recv_buf.clear();
        self.process_response_header(&header_bytes)
    }

    /// Processes a complete HTTP response header block (up to and including `\r\n\r\n`).
    pub fn process_response_header(
        &mut self,
        header_bytes: &[u8],
    ) -> Result<SessionHandshakeStep, SessionHandshakeError> {
        let http_resp = parse_http_response(header_bytes).map_err(|error| SessionHandshakeError {
            quit_reason: QuitReason::SessionRequestUnknown,
            status_code: None,
            application_reason: None,
            error,
        })?;
        self.process_http_response(&http_resp)
    }

    /// Evaluates a parsed [`HttpResponse`] according to `session.c:1140-1197`.
    pub fn process_http_response(
        &mut self,
        http_resp: &HttpResponse,
    ) -> Result<SessionHandshakeStep, SessionHandshakeError> {
        let resp = parse_session_response(http_resp);

        if resp.success {
            let nonce_b64 = resp.nonce_b64.as_deref().unwrap_or("");
            let nonce = decode_session_nonce(nonce_b64).map_err(|error| SessionHandshakeError {
                quit_reason: QuitReason::SessionRequestUnknown,
                status_code: Some(resp.status_code),
                application_reason: resp.application_reason,
                error,
            })?;
            let rpcrypt = RpCrypt::init_auth(self.target, &nonce, &self.morning).map_err(|error| {
                SessionHandshakeError {
                    quit_reason: QuitReason::SessionRequestUnknown,
                    status_code: Some(resp.status_code),
                    application_reason: resp.application_reason,
                    error,
                }
            })?;
            return Ok(SessionHandshakeStep::Established(Box::new(
                SessionEstablished {
                    target: self.target,
                    nonce,
                    rpcrypt,
                },
            )));
        }

        let our_version = self.target.rp_version_string().unwrap_or("");
        let is_version_or_unknown = resp.error_code == RpApplicationReason::CODE_RP_VERSION
            || resp.error_code == RpApplicationReason::CODE_UNKNOWN;

        if is_version_or_unknown
            && self.retries_left > 0
            && let Some(server_ver) = resp.rp_version.as_deref()
            && server_ver != our_version
        {
            let mut parsed = Target::from_rp_version(server_ver, self.ps5);
            if parsed.is_unknown() && server_ver == "5.0" {
                parsed = Target::Ps4_9;
            }
            if !parsed.is_unknown() {
                self.retries_left -= 1;
                self.target = parsed;
                return Ok(SessionHandshakeStep::RetryWithTarget(parsed));
            }
            return Err(SessionHandshakeError {
                quit_reason: QuitReason::SessionRequestRpVersionMismatch,
                status_code: Some(resp.status_code),
                application_reason: resp.application_reason,
                error: ProtoError::HttpError {
                    status_code: resp.status_code,
                    application_reason: resp.application_reason,
                },
            });
        }

        let quit_reason = map_application_reason_to_quit_reason(resp.error_code);
        Err(SessionHandshakeError {
            quit_reason,
            status_code: Some(resp.status_code),
            application_reason: resp.application_reason,
            error: ProtoError::HttpError {
                status_code: resp.status_code,
                application_reason: resp.application_reason,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::base64_encode;

    #[test]
    fn did_layout_matches_session_c() {
        let mid = [0xaa; 16];
        let did = build_did(&mid);
        assert_eq!(&did[..10], &DID_PREFIX);
        assert_eq!(&did[10..26], &mid);
        assert_eq!(&did[26..], &DID_SUFFIX);
    }

    #[test]
    fn handshake_version_mismatch_retry_and_success() {
        let mut regist_key = [0u8; 16];
        regist_key[..4].copy_from_slice(b"1234");
        let morning = [0x22u8; 16];
        let nonce = [0x55u8; 16];
        let nonce_b64 = base64_encode(&nonce);

        let mut hs = SessionHandshake::new(false, "192.168.1.50", SESSION_PORT, regist_key, morning);
        let req1 = String::from_utf8(hs.build_request().unwrap()).unwrap();
        assert!(req1.starts_with("GET /sie/ps4/rp/sess/init HTTP/1.1\r\n"));
        assert!(req1.contains("RP-Registkey: 31323334\r\n"));
        assert!(req1.contains("Rp-Version: 10.0\r\n"));

        // Console responds with RP-Version: 5.0 quirk -> retry with PS4_9 (9.0)
        let mismatch = b"HTTP/1.1 403 Forbidden\r\nRP-Application-Reason: 80108b11\r\nrp-version: 5.0\r\n\r\n";
        let step = hs.feed_response_bytes(mismatch).unwrap();
        assert!(matches!(step, SessionHandshakeStep::RetryWithTarget(Target::Ps4_9)));

        let req2 = String::from_utf8(hs.build_request().unwrap()).unwrap();
        assert!(req2.starts_with("GET /sce/rp/session HTTP/1.1\r\n"));
        assert!(req2.contains("Rp-Version: 9.0\r\n"));

        let ok = format!("HTTP/1.1 200 OK\r\nRP-Nonce: {nonce_b64}\r\n\r\n");
        let step = hs.feed_response_bytes(ok.as_bytes()).unwrap();
        match step {
            SessionHandshakeStep::Established(est) => {
                assert_eq!(est.target, Target::Ps4_9);
                assert_eq!(est.nonce, nonce);
            }
            other => panic!("expected Established, got {other:?}"),
        }
    }

    #[test]
    fn handshake_maps_error_reasons() {
        let mut hs = SessionHandshake::new(true, "10.0.0.2", 9295, [1; 16], [2; 16]);
        let in_use = b"HTTP/1.1 403 Forbidden\r\nRP-Application-Reason: 80108b10\r\n\r\n";
        let err = hs.feed_response_bytes(in_use).unwrap_err();
        assert_eq!(err.quit_reason, QuitReason::SessionRequestRpInUse);
        assert_eq!(err.application_reason, Some(RpApplicationReason::InUse));
    }
}
