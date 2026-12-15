//! Sans-IO control channel (`ctrl.c`): HTTP upgrade handshake, counter-based `RpCrypt` binary
//! framing, all control message codecs, and the full sans-IO control state machine.

use crate::http::{HttpResponse, find_http_header_end, parse_http_response};
use crate::rpcrypt::{RPCRYPT_KEY_SIZE, RpCrypt};
use crate::session::{RP_DID_SIZE, SESSION_ID_SIZE_MAX};
use crate::types::{
    Codec, ProtoError, QuitReason, Target, VideoFpsPreset, VideoProfile, VideoResolutionPreset,
    base64_decode, base64_encode, parse_c_atoi, random_bytes,
};
use std::collections::VecDeque;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Default TCP port for the control channel.
pub const CTRL_PORT: u16 = 9295;

/// OS type string sent (with trailing NUL byte) in `RP-OSType`.
pub const CTRL_OS_TYPE: &str = "Win10.0.0";

/// Maximum receive buffer size for ctrl frames (header + payload), matching `ctrl.h`.
pub const CTRL_RECV_BUF_MAX: usize = 4096;

/// Largest ctrl payload allowed over PSN RUDP (`ctrl.c`).
pub const CTRL_RUDP_MAX_PAYLOAD_SIZE: usize = 1200;

/// Maximum UTF-8 byte length for on-screen keyboard text (`session.h`).
pub const KEYBOARD_TEXT_MAX_BYTES: usize = 1024;

/// Periodic unsolicited heartbeat reply interval over PSN RUDP (ms).
pub const CTRL_RUDP_HEARTBEAT_REP_INTERVAL_MS: u64 = 4950;

/// Maximum duration of consecutive RUDP receive errors before failing ctrl (ms).
pub const CTRL_RUDP_ERROR_LIMIT_MS: u64 = 10_000;

/// Retry sleep after a single RUDP receive error (ms).
pub const CTRL_RUDP_ERROR_RETRY_MS: u64 = 50;

/// Fixed 8-byte binary header size of every ctrl message.
pub const CTRL_FRAME_HEADER_SIZE: usize = 8;

/// Size of the `CtrlKeyboardOpenMessage` fixed prefix (`0x1c` unknown + 4-byte length).
pub const KEYBOARD_OPEN_HEADER_SIZE: usize = 0x20;

/// Size of the `CtrlKeyboardTextRequestMessage` fixed prefix.
pub const KEYBOARD_TEXT_REQ_HEADER_SIZE: usize = 0x24;

/// Size of the `CtrlKeyboardTextResponseMessage` fixed prefix.
pub const KEYBOARD_TEXT_RES_HEADER_SIZE: usize = 0x28;

/// Control channel message type identifiers (`CtrlMessageType` in `ctrl.c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum CtrlMessageType {
    DisplayA = 0x0001,
    ConsoleEndNotice = 0x0003,
    LoginPinReq = 0x0004,
    Login = 0x0005,
    KeyboardEnable = 0x000d,
    DualSenseConnect = 0x0011,
    EnableDualSenseFeatures = 0x0013,
    GoHome = 0x0014,
    DisplayB = 0x0016,
    KeyboardEnableToggle = 0x0020,
    KeyboardOpen = 0x0021,
    KeyboardCloseRemote = 0x0022,
    KeyboardTextChangeReq = 0x0023,
    KeyboardTextChangeRes = 0x0024,
    KeyboardCloseReq = 0x0025,
    MicConnect = 0x0030,
    SessionId = 0x0033,
    SwitchToStreamConnection = 0x0034,
    MicToggle = 0x0036,
    GotoBed = 0x0050,
    HeartbeatReq = 0x00fe,
    HeartbeatRep = 0x01fe,
    DisplayDevices = 0x0910,
    LoginPinRep = 0x8004,
}

impl CtrlMessageType {
    /// Converts a raw 16-bit wire message type into a known variant, if recognized.
    pub const fn from_raw(raw: u16) -> Option<Self> {
        match raw {
            0x0001 => Some(Self::DisplayA),
            0x0003 => Some(Self::ConsoleEndNotice),
            0x0004 => Some(Self::LoginPinReq),
            0x0005 => Some(Self::Login),
            0x000d => Some(Self::KeyboardEnable),
            0x0011 => Some(Self::DualSenseConnect),
            0x0013 => Some(Self::EnableDualSenseFeatures),
            0x0014 => Some(Self::GoHome),
            0x0016 => Some(Self::DisplayB),
            0x0020 => Some(Self::KeyboardEnableToggle),
            0x0021 => Some(Self::KeyboardOpen),
            0x0022 => Some(Self::KeyboardCloseRemote),
            0x0023 => Some(Self::KeyboardTextChangeReq),
            0x0024 => Some(Self::KeyboardTextChangeRes),
            0x0025 => Some(Self::KeyboardCloseReq),
            0x0030 => Some(Self::MicConnect),
            0x0033 => Some(Self::SessionId),
            0x0034 => Some(Self::SwitchToStreamConnection),
            0x0036 => Some(Self::MicToggle),
            0x0050 => Some(Self::GotoBed),
            0x00fe => Some(Self::HeartbeatReq),
            0x01fe => Some(Self::HeartbeatRep),
            0x0910 => Some(Self::DisplayDevices),
            0x8004 => Some(Self::LoginPinRep),
            _ => None,
        }
    }
}

/// Login state byte carried by `CTRL_MESSAGE_TYPE_LOGIN` (`0x0005`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CtrlLoginState {
    Success,
    PinIncorrect,
    Other(u8),
}

impl CtrlLoginState {
    pub const fn from_byte(b: u8) -> Self {
        match b {
            0x00 => Self::Success,
            0x01 => Self::PinIncorrect,
            other => Self::Other(other),
        }
    }

    pub const fn to_byte(self) -> u8 {
        match self {
            Self::Success => 0x00,
            Self::PinIncorrect => 0x01,
            Self::Other(b) => b,
        }
    }
}

/// Decrypted `RP-Server-Type` console hardware class (`ctrl.c:1622`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServerType {
    Ps4,
    Ps4Pro,
    Ps5,
    Unknown(u8),
}

impl ServerType {
    pub const fn from_byte(b: u8) -> Self {
        match b {
            0 => Self::Ps4,
            1 => Self::Ps4Pro,
            2 => Self::Ps5,
            other => Self::Unknown(other),
        }
    }

    pub const fn to_byte(self) -> u8 {
        match self {
            Self::Ps4 => 0,
            Self::Ps4Pro => 1,
            Self::Ps5 => 2,
            Self::Unknown(b) => b,
        }
    }
}

/// Returns the HTTP request path for the ctrl connection for `target`.
pub const fn ctrl_request_path(target: Target) -> &'static str {
    match target {
        Target::Ps4_8 | Target::Ps4_9 => "/sce/rp/session/ctrl",
        Target::Ps5Unknown | Target::Ps5_1 => "/sie/ps5/rp/sess/ctrl",
        Target::Ps4Unknown | Target::Ps4_10 => "/sie/ps4/rp/sess/ctrl",
    }
}

/// Maps a PSN RUDP subtype byte to the offset of the ctrl frame inside the RUDP data payload
/// (`rudp_packet_type_data_offset` in `ctrl.c:119-130`).
pub const fn rudp_packet_type_data_offset(subtype: u8) -> usize {
    match subtype {
        0x12 => 8,
        0x26 => 6,
        _ => 2,
    }
}

/// Configuration for building the ctrl HTTP upgrade request and running [`CtrlMachine`].
#[derive(Debug, Clone, Zeroize, ZeroizeOnDrop)]
pub struct CtrlConfig {
    #[zeroize(skip)]
    pub target: Target,
    #[zeroize(skip)]
    pub host: String,
    #[zeroize(skip)]
    pub port: u16,
    pub regist_key: [u8; RPCRYPT_KEY_SIZE],
    pub did: [u8; RP_DID_SIZE],
    #[zeroize(skip)]
    pub video_profile: VideoProfile,
    #[zeroize(skip)]
    pub video_profile_auto_downgrade: bool,
    #[zeroize(skip)]
    pub enable_keyboard: bool,
    #[zeroize(skip)]
    pub enable_dualsense: bool,
    #[zeroize(skip)]
    pub is_rudp: bool,
}

/// Parsed fields from the ctrl HTTP upgrade response (`CtrlResponse` in `ctrl.c:1278-1315`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CtrlHttpResponse {
    pub success: bool,
    pub status_code: i32,
    pub server_type_raw: Option<[u8; RPCRYPT_KEY_SIZE]>,
    pub rp_prohibit: bool,
}

/// Formats the ctrl HTTP upgrade request while advancing `crypt_counter_local` identically to
/// `ctrl_connect` (`ctrl.c:1373-1502`).
pub fn format_ctrl_http_request(
    config: &CtrlConfig,
    rpcrypt: &RpCrypt,
    crypt_counter_local: &mut u64,
) -> Vec<u8> {
    let auth_enc = rpcrypt.encrypt(*crypt_counter_local, &config.regist_key);
    *crypt_counter_local += 1;
    let auth_b64 = base64_encode(&auth_enc);

    let did_enc = rpcrypt.encrypt(*crypt_counter_local, &config.did);
    *crypt_counter_local += 1;
    let did_b64 = base64_encode(&did_enc);

    // `ctrl.c` includes the trailing NUL byte in `RP-OSType`.
    let mut ostype_plain = Vec::with_capacity(CTRL_OS_TYPE.len() + 1);
    ostype_plain.extend_from_slice(CTRL_OS_TYPE.as_bytes());
    ostype_plain.push(0);
    let ostype_enc = rpcrypt.encrypt(*crypt_counter_local, &ostype_plain);
    *crypt_counter_local += 1;
    let ostype_b64 = base64_encode(&ostype_enc);

    let have_bitrate = config.target >= Target::Ps4_10;
    let bitrate_b64 = if have_bitrate {
        let bitrate = [0u8; 4];
        let bitrate_enc = rpcrypt.encrypt(*crypt_counter_local, &bitrate);
        *crypt_counter_local += 1;
        Some(base64_encode(&bitrate_enc))
    } else {
        None
    };

    let have_streaming_type = config.target.is_ps5();
    let streaming_type_b64 = if have_streaming_type {
        let streaming_type: u32 = match config.video_profile.codec {
            Codec::H265 => 2,
            Codec::H265Hdr => 3,
            Codec::H264 => 1,
        };
        let streaming_type_buf = streaming_type.to_le_bytes();
        let streaming_type_enc = rpcrypt.encrypt(*crypt_counter_local, &streaming_type_buf);
        *crypt_counter_local += 1;
        Some(base64_encode(&streaming_type_enc))
    } else {
        None
    };

    let path = ctrl_request_path(config.target);
    let rp_version = config.target.rp_version_string().unwrap_or("");
    let pad_proc = if config.target.is_ps5() {
        "RP-PadProcNo: 3\r\n"
    } else {
        ""
    };

    let mut req = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: {host}:{port}\r\n\
         User-Agent: remoteplay Windows\r\n\
         Connection: keep-alive\r\n\
         Content-Length: 0\r\n\
         RP-Auth: {auth_b64}\r\n\
         RP-Version: {rp_version}\r\n\
         RP-Did: {did_b64}\r\n\
         RP-ControllerType: 3\r\n\
         RP-ClientType: 11\r\n\
         RP-OSType: {ostype_b64}\r\n\
         RP-ConPath: 1\r\n\
         {pad_proc}",
        host = config.host,
        port = config.port,
    );

    if let Some(b) = bitrate_b64 {
        req.push_str("RP-StartBitrate: ");
        req.push_str(&b);
        req.push_str("\r\n");
    }
    if let Some(s) = streaming_type_b64 {
        req.push_str("RP-StreamingType: ");
        req.push_str(&s);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");

    // PSN RUDP PS5 counter offset (`ctrl.c:1498-1502`).
    if config.is_rudp && config.target.is_ps5() {
        *crypt_counter_local += 1;
    }

    req.into_bytes()
}

/// Parses the ctrl HTTP upgrade response matching `parse_ctrl_response` (`ctrl.c:1286-1315`).
pub fn parse_ctrl_http_response(http_response: &HttpResponse) -> CtrlHttpResponse {
    if http_response.code != 200 {
        return CtrlHttpResponse {
            success: false,
            status_code: http_response.code,
            server_type_raw: None,
            rp_prohibit: false,
        };
    }

    let mut server_type_raw: Option<[u8; RPCRYPT_KEY_SIZE]> = None;
    let mut rp_prohibit = false;

    for header in http_response.headers.iter().rev() {
        if header.key == "RP-Server-Type" {
            let Ok(decoded) = base64_decode(&header.value) else {
                return CtrlHttpResponse {
                    success: false,
                    status_code: http_response.code,
                    server_type_raw: None,
                    rp_prohibit: false,
                };
            };
            if decoded.len() > RPCRYPT_KEY_SIZE {
                // `chiaki_base64_decode` fails with BUF_TOO_SMALL when decoded size > 16.
                return CtrlHttpResponse {
                    success: false,
                    status_code: http_response.code,
                    server_type_raw: None,
                    rp_prohibit: false,
                };
            }
            if decoded.len() == RPCRYPT_KEY_SIZE {
                let mut arr = [0u8; RPCRYPT_KEY_SIZE];
                arr.copy_from_slice(&decoded);
                server_type_raw = Some(arr);
            } else {
                server_type_raw = None;
            }
        } else if header.key == "RP-Prohibit" {
            rp_prohibit = parse_c_atoi(&header.value) == 1;
        }
    }

    CtrlHttpResponse {
        success: true,
        status_code: http_response.code,
        server_type_raw,
        rp_prohibit,
    }
}

/// Applies the `RP-Server-Type` auto-downgrade rules from `ctrl.c:1624-1643` to `profile`.
///
/// Returns `true` if `profile` was modified.
pub fn apply_server_type_downgrade(
    server_type: ServerType,
    auto_downgrade: bool,
    profile: &mut VideoProfile,
) -> bool {
    let mut changed = false;
    if server_type == ServerType::Ps4 && auto_downgrade && profile.height == 1080 {
        let fps = if profile.max_fps == 60 {
            VideoFpsPreset::Fps60
        } else {
            VideoFpsPreset::Fps30
        };
        *profile = VideoProfile::from_preset(VideoResolutionPreset::P720, fps);
        changed = true;
    }
    if matches!(server_type, ServerType::Ps4 | ServerType::Ps4Pro) && profile.codec != Codec::H264 {
        profile.codec = Codec::H264;
        changed = true;
    }
    changed
}

/// Encodes a single binary ctrl frame (`[len: u32 BE][type: u16 BE][0x0000][encrypted payload]`),
/// advancing `crypt_counter_local` iff `payload` is non-empty (`ctrl.c:715-788`).
pub fn encode_ctrl_frame(
    rpcrypt: &RpCrypt,
    crypt_counter_local: &mut u64,
    is_rudp: bool,
    msg_type: u16,
    payload: &[u8],
) -> Result<Vec<u8>, ProtoError> {
    if is_rudp && payload.len() > CTRL_RUDP_MAX_PAYLOAD_SIZE {
        return Err(ProtoError::BufferTooSmall);
    }
    let payload_len_u32 = u32::try_from(payload.len()).map_err(|_| ProtoError::BufferTooSmall)?;

    let mut frame = Vec::with_capacity(CTRL_FRAME_HEADER_SIZE + payload.len());
    frame.extend_from_slice(&payload_len_u32.to_be_bytes());
    frame.extend_from_slice(&msg_type.to_be_bytes());
    frame.extend_from_slice(&0u16.to_be_bytes());

    if !payload.is_empty() {
        let counter = if is_rudp && msg_type == CtrlMessageType::LoginPinRep as u16 {
            let local_counter = *crypt_counter_local as u16;
            *crypt_counter_local += 1;
            u64::from(local_counter.wrapping_sub(1))
        } else {
            let c = *crypt_counter_local;
            *crypt_counter_local += 1;
            c
        };
        let enc = rpcrypt.encrypt(counter, payload);
        frame.extend_from_slice(&enc);
    }

    Ok(frame)
}

/// Raw decrypted control frame extracted from the byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedCtrlFrame {
    pub msg_type: u16,
    pub payload: Vec<u8>,
}

/// Decodes and decrypts a single complete binary ctrl frame from `frame_bytes`, advancing
/// `crypt_counter_remote` iff `payload_size > 0`.
pub fn decode_ctrl_frame(
    rpcrypt: &RpCrypt,
    crypt_counter_remote: &mut u64,
    frame_bytes: &[u8],
) -> Result<(DecodedCtrlFrame, usize), ProtoError> {
    if frame_bytes.len() < CTRL_FRAME_HEADER_SIZE {
        return Err(ProtoError::BufferTooSmall);
    }
    let payload_size =
        u32::from_be_bytes([frame_bytes[0], frame_bytes[1], frame_bytes[2], frame_bytes[3]])
            as usize;
    let total_size = CTRL_FRAME_HEADER_SIZE
        .checked_add(payload_size)
        .ok_or(ProtoError::BufferOverflow)?;
    if total_size > CTRL_RECV_BUF_MAX {
        return Err(ProtoError::BufferOverflow);
    }
    if frame_bytes.len() < total_size {
        return Err(ProtoError::BufferTooSmall);
    }

    let msg_type = u16::from_be_bytes([frame_bytes[4], frame_bytes[5]]);
    let mut payload = frame_bytes[CTRL_FRAME_HEADER_SIZE..total_size].to_vec();
    if !payload.is_empty() {
        let counter = *crypt_counter_remote;
        *crypt_counter_remote += 1;
        rpcrypt.decrypt_in_place(counter, &mut payload);
    }

    Ok((DecodedCtrlFrame { msg_type, payload }, total_size))
}

/// Payload builders for outbound ctrl messages.
pub mod payload {
    use super::*;

    /// DualSense feature enable payload (`0x0013`).
    pub const DUALSENSE_ENABLE: [u8; 3] = [0x00, 0x40, 0x00];

    /// DualSense connect payload (`0x0011`).
    pub const DUALSENSE_CONNECT: [u8; 16] = [
        0xa0, 0xab, 0x51, 0xbd, 0xd1, 0x7e, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00,
        0x00,
    ];

    /// Keyboard enable signature payload (`0x000d`).
    pub const KEYBOARD_ENABLE_SIG: [u8; 16] = [
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x05, 0xae, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ];

    /// Keyboard enable toggle payload (`0x0020`).
    pub const KEYBOARD_ENABLE_TOGGLE: [u8; 1] = [0x01];

    /// Go-home button payload (`0x0014`).
    pub const GO_HOME: [u8; 16] = [
        0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ];

    /// Microphone connect payload (`0x0030`).
    pub const MIC_CONNECT: [u8; 2] = [0x00, 0x00];

    /// Display devices payload (`0x0910`).
    pub const DISPLAY_DEVICES: [u8; 4] = [0x00, 0x00, 0x00, 0x00];

    /// Keyboard accept payload (`0x0025`).
    pub const KEYBOARD_ACCEPT: [u8; 4] = [0x00, 0x00, 0x00, 0x00];

    /// Keyboard reject payload (`0x0025`).
    pub const KEYBOARD_REJECT: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

    /// Builds the 4-byte microphone mute/unmute toggle payload (`0x0036`).
    pub const fn mic_toggle(muted: bool) -> [u8; 4] {
        [0, 1, if muted { 0 } else { 1 }, 89]
    }

    /// Encodes a `KEYBOARD_TEXT_CHANGE_REQ` (`0x0023`) payload (`ctrl.c:288-319`).
    pub fn keyboard_text_change_req(counter: u32, text: &str) -> Result<Vec<u8>, ProtoError> {
        let bytes = text.as_bytes();
        if bytes.len() > KEYBOARD_TEXT_MAX_BYTES {
            return Err(ProtoError::BufferTooSmall);
        }
        let len = bytes.len() as u32;
        let mut out = vec![0u8; KEYBOARD_TEXT_REQ_HEADER_SIZE + bytes.len()];
        out[0..4].copy_from_slice(&counter.to_be_bytes());
        out[4..8].copy_from_slice(&len.to_be_bytes());
        // [8..16] unk1 = 0, [16..32] unk2 = 0
        out[32..36].copy_from_slice(&len.to_be_bytes());
        out[KEYBOARD_TEXT_REQ_HEADER_SIZE..].copy_from_slice(bytes);
        Ok(out)
    }
}

/// Decoded `KEYBOARD_OPEN` (`0x0021`) payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardOpenPayload {
    pub header_unk: [u8; 0x1c],
    pub text: Option<String>,
}

/// Decodes a `KEYBOARD_OPEN` (`0x0021`) payload matching `ctrl_message_received_keyboard_open`.
pub fn decode_keyboard_open(payload: &[u8]) -> Result<KeyboardOpenPayload, ProtoError> {
    if payload.len() < KEYBOARD_OPEN_HEADER_SIZE {
        return Err(ProtoError::InvalidData);
    }
    let mut header_unk = [0u8; 0x1c];
    header_unk.copy_from_slice(&payload[..0x1c]);
    let raw_len = u32::from_be_bytes([payload[0x1c], payload[0x1d], payload[0x1e], payload[0x1f]])
        as usize;
    let clamped = raw_len.min(payload.len() - KEYBOARD_OPEN_HEADER_SIZE);
    let text = if clamped > 0 {
        Some(
            String::from_utf8_lossy(
                &payload[KEYBOARD_OPEN_HEADER_SIZE..KEYBOARD_OPEN_HEADER_SIZE + clamped],
            )
            .into_owned(),
        )
    } else {
        None
    };
    Ok(KeyboardOpenPayload { header_unk, text })
}

/// Decoded `KEYBOARD_TEXT_CHANGE_RES` (`0x0024`) payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardTextChangePayload {
    pub counter: u32,
    pub text: Option<String>,
}

/// Decodes a `KEYBOARD_TEXT_CHANGE_RES` (`0x0024`) payload matching
/// `ctrl_message_received_keyboard_text_change`.
pub fn decode_keyboard_text_change(
    payload: &[u8],
) -> Result<KeyboardTextChangePayload, ProtoError> {
    if payload.len() < KEYBOARD_TEXT_RES_HEADER_SIZE {
        return Err(ProtoError::InvalidData);
    }
    let counter = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let raw_len = u32::from_be_bytes([payload[8], payload[9], payload[10], payload[11]]) as usize;
    let clamped = raw_len.min(payload.len() - KEYBOARD_TEXT_RES_HEADER_SIZE);
    let text = if clamped > 0 {
        Some(
            String::from_utf8_lossy(
                &payload[KEYBOARD_TEXT_RES_HEADER_SIZE..KEYBOARD_TEXT_RES_HEADER_SIZE + clamped],
            )
            .into_owned(),
        )
    } else {
        None
    };
    Ok(KeyboardTextChangePayload { counter, text })
}

/// Validates and parses a `SESSION_ID` (`0x0033`) payload (`ctrl.c:999-1047`).
///
/// Returns `Ok(session_id)` if valid, or `Err(ProtoError::InvalidData)` if the caller should
/// fall back to [`build_fallback_session_id`].
pub fn parse_session_id_payload(payload: &[u8]) -> Result<String, ProtoError> {
    if payload.len() < 2 {
        return Err(ProtoError::InvalidData);
    }
    // Skip leading length/tag byte (normally 0x4a).
    let body = &payload[1..];
    if body.len() >= SESSION_ID_SIZE_MAX - 1 || body.len() < 24 {
        return Err(ProtoError::InvalidData);
    }
    if !body.iter().all(|b| b.is_ascii_alphanumeric()) {
        return Err(ProtoError::InvalidData);
    }
    let s = core::str::from_utf8(body).map_err(|_| ProtoError::InvalidData)?;
    Ok(s.to_owned())
}

/// Builds a fallback session ID from monotonic seconds and 48 random bytes (`ctrl.c:855-877`).
pub fn build_fallback_session_id(time_seconds: i64, rand_bytes: &[u8; 48]) -> String {
    let mut out = format!("{time_seconds}");
    out.push_str(&base64_encode(rand_bytes));
    out
}

/// Generates a fallback session ID using OS cryptographic randomness.
pub fn generate_fallback_session_id(time_seconds: i64) -> Result<String, ProtoError> {
    let rand_bytes = random_bytes::<48>()?;
    Ok(build_fallback_session_id(time_seconds, &rand_bytes))
}

/// Events emitted by the sans-IO [`CtrlMachine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CtrlEvent {
    /// Ctrl HTTP upgrade completed; `server_type` is `Some` if `RP-Server-Type` was valid.
    Connected {
        server_type: Option<ServerType>,
        rp_prohibit: bool,
        video_profile: VideoProfile,
    },
    /// Console sent a valid (or fallback-substituted) session ID.
    SessionId { session_id: String, fallback: bool },
    /// Console requested the user's login PIN (initially or after an incorrect attempt).
    LoginPinRequested { pin_incorrect: bool },
    /// Console sent a `LOGIN` (`0x0005`) status byte.
    LoginResult(CtrlLoginState),
    /// Console sent a heartbeat request (a reply frame was already queued automatically).
    HeartbeatReceived,
    /// Console acknowledged switching to stream connection (PSN RUDP).
    SwitchToStreamConnectionAck,
    /// Protected-content display state changed (`true` = cannot display).
    DisplayRestricted(bool),
    /// Console opened its on-screen keyboard.
    KeyboardOpen {
        header_unk: [u8; 0x1c],
        text: Option<String>,
        max_length: u32,
    },
    /// Console confirmed/updated on-screen keyboard text.
    KeyboardTextChange { counter: u32, text: Option<String> },
    /// Console closed its on-screen keyboard.
    KeyboardRemoteClose,
    /// Console sent a 4-byte end-notice code (`0x0003`, e.g. `0x80fc105a`).
    ConsoleEndNotice(u32),
    /// Unrecognized ctrl message type (decrypted payload preserved for diagnostics).
    UnknownMessage { msg_type: u16, payload: Vec<u8> },
    /// Fatal protocol error on the ctrl channel.
    Failed(QuitReason),
}

/// Connection phase of [`CtrlMachine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtrlPhase {
    /// Initial state before [`CtrlMachine::start_http_upgrade`] is called.
    Init,
    /// HTTP request sent; waiting for HTTP response headers terminated by `\r\n\r\n`.
    AwaitingHttpResponse,
    /// Binary encrypted ctrl message loop active.
    Running,
    /// Terminal failed state.
    Failed(QuitReason),
}

/// Pure sans-IO control channel state machine mirroring `ctrl.c`.
///
/// The caller owns the TCP or RUDP transport:
/// 1. Call [`Self::start_http_upgrade`] to obtain the initial HTTP request bytes.
/// 2. Feed incoming bytes via [`Self::feed_bytes`] (or [`Self::feed_rudp_ctrl_payload`] for RUDP).
/// 3. Poll outbound bytes/frames via [`Self::poll_transmit`].
/// 4. Poll decoded [`CtrlEvent`]s via [`Self::poll_event`].
/// 5. For PSN RUDP, periodically call [`Self::on_tick`] with monotonic milliseconds so unsolicited
///    heartbeat replies are emitted every 4,950 ms once the first heartbeat request arrives.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct CtrlMachine {
    config: CtrlConfig,
    rpcrypt: RpCrypt,
    #[zeroize(skip)]
    phase: CtrlPhase,
    #[zeroize(skip)]
    crypt_counter_local: u64,
    #[zeroize(skip)]
    crypt_counter_remote: u64,
    #[zeroize(skip)]
    keyboard_text_counter: u32,
    #[zeroize(skip)]
    recv_buf: Vec<u8>,
    #[zeroize(skip)]
    out_queue: VecDeque<Vec<u8>>,
    #[zeroize(skip)]
    events: VecDeque<CtrlEvent>,
    #[zeroize(skip)]
    session_id: Option<String>,
    #[zeroize(skip)]
    login_pin_requested: bool,
    #[zeroize(skip)]
    login_state: Option<CtrlLoginState>,
    #[zeroize(skip)]
    cant_display_a: bool,
    #[zeroize(skip)]
    cant_display_b: bool,
    #[zeroize(skip)]
    stream_switch_received: bool,
    #[zeroize(skip)]
    console_end_notice: Option<u32>,
    #[zeroize(skip)]
    heartbeat_rep_last_ms: Option<u64>,
    #[zeroize(skip)]
    server_type: Option<ServerType>,
    /// Builds a fallback session id from the monotonic clock in ms (`ctrl_message_set_fallback_session_id`);
    /// OS randomness when unset.
    #[zeroize(skip)]
    fallback_source: Option<FallbackSessionIdSource>,
    /// The HTTP upgrade request (carries the encrypted auth values).
    last_request: Vec<u8>,
}

/// Builds a fallback session id at the given monotonic time in ms.
pub type FallbackSessionIdSource = Box<dyn FnMut(u64) -> Result<String, ProtoError> + Send>;

impl CtrlMachine {
    /// Creates a new sans-IO ctrl state machine using the `RpCrypt` established during session init.
    pub fn new(config: CtrlConfig, rpcrypt: RpCrypt) -> Self {
        Self {
            config,
            rpcrypt,
            phase: CtrlPhase::Init,
            crypt_counter_local: 0,
            crypt_counter_remote: 0,
            keyboard_text_counter: 0,
            recv_buf: Vec::with_capacity(512),
            out_queue: VecDeque::new(),
            events: VecDeque::new(),
            session_id: None,
            login_pin_requested: false,
            login_state: None,
            cant_display_a: false,
            cant_display_b: false,
            stream_switch_received: false,
            console_end_notice: None,
            heartbeat_rep_last_ms: None,
            server_type: None,
            fallback_source: None,
            last_request: Vec::new(),
        }
    }

    /// Takes fallback session ids from `source` (injected randomness).
    pub fn set_fallback_source(&mut self, source: FallbackSessionIdSource) {
        self.fallback_source = Some(source);
    }

    fn make_fallback_session_id(&mut self, now_ms: u64) -> Result<String, ProtoError> {
        match self.fallback_source.as_mut() {
            Some(source) => source(now_ms),
            None => generate_fallback_session_id((now_ms / 1000) as i64),
        }
    }

    pub const fn phase(&self) -> CtrlPhase {
        self.phase
    }

    pub const fn crypt_counter_local(&self) -> u64 {
        self.crypt_counter_local
    }

    pub const fn crypt_counter_remote(&self) -> u64 {
        self.crypt_counter_remote
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub const fn login_state(&self) -> Option<CtrlLoginState> {
        self.login_state
    }

    pub const fn server_type(&self) -> Option<ServerType> {
        self.server_type
    }

    pub const fn video_profile(&self) -> VideoProfile {
        self.config.video_profile
    }

    pub const fn console_end_notice(&self) -> Option<u32> {
        self.console_end_notice
    }

    /// Starts the ctrl HTTP upgrade handshake and queues the HTTP `GET` request for transmission.
    pub fn start_http_upgrade(&mut self) -> Vec<u8> {
        self.crypt_counter_local = 0;
        self.crypt_counter_remote = 0;
        self.recv_buf.clear();
        let req = format_ctrl_http_request(
            &self.config,
            &self.rpcrypt,
            &mut self.crypt_counter_local,
        );
        self.phase = CtrlPhase::AwaitingHttpResponse;
        self.out_queue.push_back(req.clone());
        self.last_request = req.clone();
        req
    }

    /// Pops the next outbound chunk (HTTP request or encoded binary ctrl frame).
    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        self.out_queue.pop_front()
    }

    /// Pops the next decoded [`CtrlEvent`].
    pub fn poll_event(&mut self) -> Option<CtrlEvent> {
        self.events.pop_front()
    }

    /// Takes the received bytes not yet forming a whole frame (left after the HTTP response
    /// header), for a caller that frames the rest of the stream itself.
    pub fn take_partial_frame(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.recv_buf)
    }

    /// Feeds raw bytes received from the transport (`now_ms` = monotonic clock in milliseconds).
    ///
    /// Like C, which `recv`s into fixed buffers (512 bytes for the HTTP response, 4 KiB for frames),
    /// a large chunk is taken in pieces and frames are handled between them.
    pub fn feed_bytes(&mut self, data: &[u8], now_ms: u64) {
        let mut data = data;
        while !data.is_empty() {
            match self.phase {
                CtrlPhase::Failed(_) | CtrlPhase::Init => return,
                CtrlPhase::AwaitingHttpResponse => {
                    let take = data.len().min(512usize.saturating_sub(self.recv_buf.len()));
                    self.recv_buf.extend_from_slice(&data[..take]);
                    data = &data[take..];
                    let Some(header_end) = find_http_header_end(&self.recv_buf) else {
                        if self.recv_buf.len() >= 512 {
                            self.fail(QuitReason::CtrlConnectFailed);
                        }
                        continue;
                    };
                    let header_bytes = self.recv_buf[..header_end].to_vec();
                    self.recv_buf.drain(..header_end);
                    if !self.handle_http_response(&header_bytes) {
                        return;
                    }
                    self.drain_frames(now_ms);
                }
                CtrlPhase::Running => {
                    let room = CTRL_RECV_BUF_MAX - self.recv_buf.len();
                    if room == 0 {
                        self.fail(QuitReason::CtrlUnknown);
                        return;
                    }
                    let take = data.len().min(room);
                    self.recv_buf.extend_from_slice(&data[..take]);
                    data = &data[take..];
                    self.drain_frames(now_ms);
                }
            }
        }
    }

    /// The HTTP response is awaited again on a new connection (ctrl's one retry after a timeout):
    /// the same request is sent again, partial bytes of the old connection are gone.
    pub fn restart_http_wait(&mut self) -> Vec<u8> {
        self.recv_buf.clear();
        self.last_request.clone()
    }

    /// When [`Self::on_tick`] next sends the PSN heartbeat reply (ms), if one is due at all.
    pub fn next_tick_ms(&self) -> Option<u64> {
        if self.phase != CtrlPhase::Running || !self.config.is_rudp {
            return None;
        }
        self.heartbeat_rep_last_ms.map(|l| l + CTRL_RUDP_HEARTBEAT_REP_INTERVAL_MS)
    }

    /// Periodic timer hook (`now_ms` = monotonic clock in milliseconds).
    ///
    /// For PSN RUDP, emits an unsolicited `HEARTBEAT_REP` whenever `>= 4950 ms` have elapsed
    /// since the last heartbeat reply (matching `ctrl.c:513-520`). Returns the time in ms until
    /// the next heartbeat reply is due, if applicable.
    pub fn on_tick(&mut self, now_ms: u64) -> Option<u64> {
        if self.phase != CtrlPhase::Running || !self.config.is_rudp {
            return None;
        }
        let last_ms = self.heartbeat_rep_last_ms?;
        let elapsed = now_ms.saturating_sub(last_ms);
        if elapsed >= CTRL_RUDP_HEARTBEAT_REP_INTERVAL_MS {
            let _ = self.queue_message(CtrlMessageType::HeartbeatRep as u16, &[]);
            self.heartbeat_rep_last_ms = Some(now_ms);
            Some(CTRL_RUDP_HEARTBEAT_REP_INTERVAL_MS)
        } else {
            Some(CTRL_RUDP_HEARTBEAT_REP_INTERVAL_MS - elapsed)
        }
    }

    /// Queues an arbitrary raw ctrl message (encrypted and framed immediately).
    pub fn queue_message(&mut self, msg_type: u16, payload: &[u8]) -> Result<(), ProtoError> {
        let frame = encode_ctrl_frame(
            &self.rpcrypt,
            &mut self.crypt_counter_local,
            self.config.is_rudp,
            msg_type,
            payload,
        )?;
        self.out_queue.push_back(frame);
        Ok(())
    }

    /// Sends the user's login PIN (`LOGIN_PIN_REP`, `0x8004`).
    pub fn send_login_pin(&mut self, pin: &[u8]) -> Result<(), ProtoError> {
        self.queue_message(CtrlMessageType::LoginPinRep as u16, pin)
    }

    /// Sends `GOTO_BED` (`0x0050`) to put the console into rest mode.
    pub fn send_goto_bed(&mut self) -> Result<(), ProtoError> {
        self.queue_message(CtrlMessageType::GotoBed as u16, &[])
    }

    /// Sends `GO_HOME` (`0x0014`).
    pub fn send_go_home(&mut self) -> Result<(), ProtoError> {
        self.queue_message(CtrlMessageType::GoHome as u16, &payload::GO_HOME)
    }

    /// Sends `MIC_CONNECT` (`0x0030`).
    pub fn send_mic_connect(&mut self) -> Result<(), ProtoError> {
        self.queue_message(CtrlMessageType::MicConnect as u16, &payload::MIC_CONNECT)
    }

    /// Sends `MIC_TOGGLE` (`0x0036`).
    pub fn send_mic_toggle(&mut self, muted: bool) -> Result<(), ProtoError> {
        let body = payload::mic_toggle(muted);
        self.queue_message(CtrlMessageType::MicToggle as u16, &body)
    }

    /// Sends `KEYBOARD_TEXT_CHANGE_REQ` (`0x0023`), incrementing the internal keyboard counter.
    pub fn send_keyboard_set_text(&mut self, text: &str) -> Result<(), ProtoError> {
        if text.len() > KEYBOARD_TEXT_MAX_BYTES {
            return Err(ProtoError::BufferTooSmall);
        }
        self.keyboard_text_counter = self.keyboard_text_counter.wrapping_add(1);
        let body = payload::keyboard_text_change_req(self.keyboard_text_counter, text)?;
        self.queue_message(CtrlMessageType::KeyboardTextChangeReq as u16, &body)
    }

    /// Sends `KEYBOARD_CLOSE_REQ` (`0x0025`) with accept (`0`).
    pub fn send_keyboard_accept(&mut self) -> Result<(), ProtoError> {
        self.queue_message(
            CtrlMessageType::KeyboardCloseReq as u16,
            &payload::KEYBOARD_ACCEPT,
        )
    }

    /// Sends `KEYBOARD_CLOSE_REQ` (`0x0025`) with reject (`1`).
    pub fn send_keyboard_reject(&mut self) -> Result<(), ProtoError> {
        self.queue_message(
            CtrlMessageType::KeyboardCloseReq as u16,
            &payload::KEYBOARD_REJECT,
        )
    }

    /// Sets a fallback session ID (when the console never sent `SESSION_ID`) and sends the
    /// post-session feature-enable burst, matching `session.c:678-687`.
    pub fn apply_fallback_session_id(&mut self, time_seconds: i64) -> Result<(), ProtoError> {
        if self.session_id.is_some() {
            return Ok(());
        }
        let sid = self.make_fallback_session_id(time_seconds.max(0) as u64 * 1000)?;
        self.session_id = Some(sid.clone());
        self.events.push_back(CtrlEvent::SessionId {
            session_id: sid,
            fallback: true,
        });
        self.enable_features();
        Ok(())
    }

    /// Sends the feature-enable sequence (`ctrl_enable_features`, `ctrl.c:962-986`).
    pub fn enable_features(&mut self) {
        if self.config.enable_dualsense {
            let _ = self.queue_message(
                CtrlMessageType::EnableDualSenseFeatures as u16,
                &payload::DUALSENSE_ENABLE,
            );
            let _ = self.queue_message(
                CtrlMessageType::DualSenseConnect as u16,
                &payload::DUALSENSE_CONNECT,
            );
        }
        if self.config.enable_keyboard && !self.config.is_rudp {
            let _ = self.queue_message(
                CtrlMessageType::KeyboardEnable as u16,
                &payload::KEYBOARD_ENABLE_SIG,
            );
            let _ = self.queue_message(
                CtrlMessageType::KeyboardEnableToggle as u16,
                &payload::KEYBOARD_ENABLE_TOGGLE,
            );
        }
        let _ = self.send_mic_toggle(false);
        let _ = self.send_mic_toggle(false);
        let _ = self.queue_message(
            CtrlMessageType::DisplayDevices as u16,
            &payload::DISPLAY_DEVICES,
        );
    }

    fn handle_http_response(&mut self, header_bytes: &[u8]) -> bool {
        let Ok(http_resp) = parse_http_response(header_bytes) else {
            self.fail(QuitReason::CtrlConnectFailed);
            return false;
        };
        let parsed = parse_ctrl_http_response(&http_resp);
        if !parsed.success {
            self.fail(QuitReason::CtrlConnectFailed);
            return false;
        }

        if let Some(mut raw_server_type) = parsed.server_type_raw {
            let counter = self.crypt_counter_remote;
            self.crypt_counter_remote += 1;
            self.rpcrypt.decrypt_in_place(counter, &mut raw_server_type);
            let st = ServerType::from_byte(raw_server_type[0]);
            self.server_type = Some(st);
            apply_server_type_downgrade(
                st,
                self.config.video_profile_auto_downgrade,
                &mut self.config.video_profile,
            );
        }

        if parsed.rp_prohibit {
            self.events.push_back(CtrlEvent::DisplayRestricted(true));
        }

        self.phase = CtrlPhase::Running;
        self.events.push_back(CtrlEvent::Connected {
            server_type: self.server_type,
            rp_prohibit: parsed.rp_prohibit,
            video_profile: self.config.video_profile,
        });
        true
    }

    fn drain_frames(&mut self, now_ms: u64) {
        while self.recv_buf.len() >= CTRL_FRAME_HEADER_SIZE {
            let payload_size = u32::from_be_bytes([
                self.recv_buf[0],
                self.recv_buf[1],
                self.recv_buf[2],
                self.recv_buf[3],
            ]) as usize;
            let Some(total) = CTRL_FRAME_HEADER_SIZE.checked_add(payload_size) else {
                self.fail(QuitReason::CtrlUnknown);
                return;
            };
            if total > CTRL_RECV_BUF_MAX {
                self.fail(QuitReason::CtrlUnknown);
                return;
            }
            if self.recv_buf.len() < total {
                break;
            }

            let Ok((frame, consumed)) = decode_ctrl_frame(
                &self.rpcrypt,
                &mut self.crypt_counter_remote,
                &self.recv_buf[..total],
            ) else {
                self.fail(QuitReason::CtrlUnknown);
                return;
            };
            self.recv_buf.drain(..consumed);
            self.dispatch_frame(frame, now_ms);
            if matches!(self.phase, CtrlPhase::Failed(_)) {
                return;
            }
        }
    }

    fn dispatch_frame(&mut self, frame: DecodedCtrlFrame, now_ms: u64) {
        match CtrlMessageType::from_raw(frame.msg_type) {
            Some(CtrlMessageType::SessionId) => {
                if self.session_id.is_none() {
                    match parse_session_id_payload(&frame.payload) {
                        Ok(sid) => {
                            self.session_id = Some(sid.clone());
                            self.events.push_back(CtrlEvent::SessionId {
                                session_id: sid,
                                fallback: false,
                            });
                        }
                        Err(_) => {
                            if let Ok(sid) = self.make_fallback_session_id(now_ms) {
                                self.session_id = Some(sid.clone());
                                self.events.push_back(CtrlEvent::SessionId {
                                    session_id: sid,
                                    fallback: true,
                                });
                            }
                        }
                    }
                }
                self.enable_features();
            }
            Some(CtrlMessageType::HeartbeatReq) => {
                let _ = self.queue_message(CtrlMessageType::HeartbeatRep as u16, &[]);
                self.heartbeat_rep_last_ms = Some(now_ms);
                self.events.push_back(CtrlEvent::HeartbeatReceived);
            }
            Some(CtrlMessageType::LoginPinReq) => {
                self.login_pin_requested = true;
                if self.session_id.is_some() {
                    // `ctrl_failed()` for the session; the ctrl loop itself keeps running.
                    self.events
                        .push_back(CtrlEvent::Failed(QuitReason::CtrlUnknown));
                    return;
                }
                self.events.push_back(CtrlEvent::LoginPinRequested {
                    pin_incorrect: false,
                });
            }
            Some(CtrlMessageType::Login) => {
                let Some(&byte) = frame.payload.first() else {
                    return;
                };
                let state = CtrlLoginState::from_byte(byte);
                self.login_state = Some(state);
                self.events.push_back(CtrlEvent::LoginResult(state));
                match state {
                    CtrlLoginState::Success => {
                        self.login_pin_requested = false;
                    }
                    CtrlLoginState::PinIncorrect => {
                        if self.login_pin_requested {
                            self.events.push_back(CtrlEvent::LoginPinRequested {
                                pin_incorrect: true,
                            });
                        }
                    }
                    CtrlLoginState::Other(_) => {}
                }
            }
            Some(CtrlMessageType::KeyboardOpen) => {
                if let Ok(open) = decode_keyboard_open(&frame.payload) {
                    self.events.push_back(CtrlEvent::KeyboardOpen {
                        header_unk: open.header_unk,
                        text: open.text,
                        max_length: KEYBOARD_TEXT_MAX_BYTES as u32,
                    });
                }
            }
            Some(CtrlMessageType::KeyboardTextChangeRes) => {
                if let Ok(res) = decode_keyboard_text_change(&frame.payload) {
                    self.events.push_back(CtrlEvent::KeyboardTextChange {
                        counter: res.counter,
                        text: res.text,
                    });
                }
            }
            Some(CtrlMessageType::KeyboardCloseRemote) => {
                self.events.push_back(CtrlEvent::KeyboardRemoteClose);
            }
            Some(CtrlMessageType::DisplayA) => {
                if let Some(&b0) = frame.payload.first() {
                    if b0 == 0x01 {
                        self.cant_display_a = true;
                    } else if b0 == 0x00 && !self.cant_display_b {
                        self.cant_display_a = false;
                        self.events.push_back(CtrlEvent::DisplayRestricted(false));
                    }
                }
            }
            Some(CtrlMessageType::DisplayB) => {
                if frame.payload.len() >= 2 {
                    let is_clear = frame.payload[0] == 0x01 && frame.payload[1] == 0xff;
                    if self.cant_display_a && !is_clear && !self.cant_display_b {
                        self.cant_display_b = true;
                        self.events.push_back(CtrlEvent::DisplayRestricted(true));
                    }
                    if self.cant_display_b && is_clear {
                        self.cant_display_b = false;
                    }
                }
            }
            Some(CtrlMessageType::SwitchToStreamConnection) => {
                if !self.stream_switch_received {
                    self.stream_switch_received = true;
                    self.events
                        .push_back(CtrlEvent::SwitchToStreamConnectionAck);
                }
            }
            Some(CtrlMessageType::ConsoleEndNotice) if frame.payload.len() == 4 => {
                let code = u32::from_be_bytes([
                    frame.payload[0],
                    frame.payload[1],
                    frame.payload[2],
                    frame.payload[3],
                ]);
                self.console_end_notice = Some(code);
                self.events.push_back(CtrlEvent::ConsoleEndNotice(code));
            }
            _ => {
                self.events.push_back(CtrlEvent::UnknownMessage {
                    msg_type: frame.msg_type,
                    payload: frame.payload,
                });
            }
        }
    }

    fn fail(&mut self, reason: QuitReason) {
        self.phase = CtrlPhase::Failed(reason);
        self.events.push_back(CtrlEvent::Failed(reason));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::build_did;

    fn test_config(target: Target, is_rudp: bool) -> CtrlConfig {
        CtrlConfig {
            target,
            host: "192.168.1.50".to_owned(),
            port: CTRL_PORT,
            regist_key: *b"0123456789abcdef",
            did: build_did(&[0x33; 16]),
            video_profile: VideoProfile {
                width: 1920,
                height: 1080,
                max_fps: 60,
                bitrate: 15000,
                codec: Codec::H265,
            },
            video_profile_auto_downgrade: true,
            enable_keyboard: true,
            enable_dualsense: true,
            is_rudp,
        }
    }

    #[test]
    fn ctrl_state_machine_full_lifecycle() {
        let rpcrypt = RpCrypt::init_auth(Target::Ps5_1, &[0x11; 16], &[0x22; 16]).unwrap();
        let mut ctrl = CtrlMachine::new(test_config(Target::Ps5_1, false), rpcrypt.clone());

        let req = ctrl.start_http_upgrade();
        assert!(ctrl.poll_transmit().is_some());
        let req_str = String::from_utf8(req).unwrap();
        assert!(req_str.starts_with("GET /sie/ps5/rp/sess/ctrl HTTP/1.1\r\n"));
        assert!(req_str.contains("RP-PadProcNo: 3\r\n"));
        assert!(req_str.contains("RP-StartBitrate: "));
        assert!(req_str.contains("RP-StreamingType: "));
        assert_eq!(ctrl.crypt_counter_local(), 5);

        // Encrypt server type = 2 (PS5) with remote counter 0
        let mut st_plain = [0u8; 16];
        st_plain[0] = 2;
        let st_enc = rpcrypt.encrypt(0, &st_plain);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nRP-Server-Type: {}\r\n\r\n",
            base64_encode(&st_enc)
        );

        // Append an encrypted SESSION_ID frame right after HTTP headers!
        let mut remote_counter = 1u64;
        let mut sid_payload = vec![0x4au8];
        sid_payload.extend_from_slice(b"AbCdEf01234567890123456789abcdef");
        let sid_frame = encode_ctrl_frame(
            &rpcrypt,
            &mut remote_counter,
            false,
            CtrlMessageType::SessionId as u16,
            &sid_payload,
        )
        .unwrap();

        let mut wire = resp.into_bytes();
        wire.extend_from_slice(&sid_frame);
        ctrl.feed_bytes(&wire, 1000);

        assert_eq!(ctrl.phase(), CtrlPhase::Running);
        assert_eq!(ctrl.server_type(), Some(ServerType::Ps5));
        assert_eq!(
            ctrl.session_id(),
            Some("AbCdEf01234567890123456789abcdef")
        );

        // Connected + SessionId events
        assert!(matches!(ctrl.poll_event(), Some(CtrlEvent::Connected { server_type: Some(ServerType::Ps5), .. })));
        assert!(matches!(ctrl.poll_event(), Some(CtrlEvent::SessionId { fallback: false, .. })));

        // Feature enable queued 7 messages: DualSense (2) + Keyboard (2) + MicToggle x2 + DisplayDevices (1)
        let mut sent = 0;
        while ctrl.poll_transmit().is_some() {
            sent += 1;
        }
        assert_eq!(sent, 7);

        // Heartbeat request (empty payload -> does not increment remote counter)
        let hb_req = encode_ctrl_frame(
            &rpcrypt,
            &mut remote_counter,
            false,
            CtrlMessageType::HeartbeatReq as u16,
            &[],
        )
        .unwrap();
        ctrl.feed_bytes(&hb_req, 2000);
        assert_eq!(ctrl.poll_event(), Some(CtrlEvent::HeartbeatReceived));
        let hb_rep = ctrl.poll_transmit().unwrap();
        assert_eq!(hb_rep, [0, 0, 0, 0, 0x01, 0xfe, 0, 0]);

        // Console end notice (0x0003)
        let notice = encode_ctrl_frame(
            &rpcrypt,
            &mut remote_counter,
            false,
            CtrlMessageType::ConsoleEndNotice as u16,
            &0x80fc_105au32.to_be_bytes(),
        )
        .unwrap();
        ctrl.feed_bytes(&notice, 3000);
        assert_eq!(
            ctrl.poll_event(),
            Some(CtrlEvent::ConsoleEndNotice(0x80fc_105a))
        );
    }

    #[test]
    fn rudp_heartbeat_tick_and_no_keyboard_enable() {
        let rpcrypt = RpCrypt::init_auth(Target::Ps5_1, &[0x11; 16], &[0x22; 16]).unwrap();
        let mut ctrl = CtrlMachine::new(test_config(Target::Ps5_1, true), rpcrypt.clone());
        let _ = ctrl.start_http_upgrade();
        let _ = ctrl.poll_transmit();
        // PS5 + RUDP adds +1 to local counter after HTTP request (5 + 1 = 6)
        assert_eq!(ctrl.crypt_counter_local(), 6);

        ctrl.feed_bytes(b"HTTP/1.1 200 OK\r\n\r\n", 100);
        assert_eq!(ctrl.phase(), CtrlPhase::Running);
        // No heartbeat yet -> tick returns None
        assert_eq!(ctrl.on_tick(10_000), None);

        // Receive heartbeat at t=1000
        let mut rc = 0u64;
        let hb = encode_ctrl_frame(&rpcrypt, &mut rc, true, CtrlMessageType::HeartbeatReq as u16, &[]).unwrap();
        ctrl.feed_bytes(&hb, 1000);
        assert!(ctrl.poll_transmit().is_some()); // immediate reply

        // At t=5000 (4000ms elapsed < 4950ms): no reply yet
        assert_eq!(ctrl.on_tick(5000), Some(950));
        assert!(ctrl.poll_transmit().is_none());

        // At t=5950 (4950ms elapsed): unsolicited reply queued
        assert_eq!(ctrl.on_tick(5950), Some(CTRL_RUDP_HEARTBEAT_REP_INTERVAL_MS));
        assert_eq!(ctrl.poll_transmit().unwrap(), [0, 0, 0, 0, 0x01, 0xfe, 0, 0]);
    }
}
