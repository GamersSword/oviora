//! Remote Play over the LAN on tokio.
//!
//! [`RemotePlaySession::connect`] runs `oviora_proto`'s sans-IO [`SessionMachine`] (session request,
//! ctrl, Senkusha, stream connection; timed like the C session threads) over real TCP/UDP sockets
//! and turns its output into [`RpEvent`]s: stages, the video codec configuration followed by access
//! units, audio decoded to 48 kHz int16 PCM (feature `opus`), rumble / haptics / trigger effects,
//! and the final quit reason. App input goes in with [`RpInput`] (controller state, IDR requests,
//! downstream loss, login PIN, stop).
//!
//! [`profile`] reads the consoles Oviora already registered, so a session can use an existing
//! pairing.
//!
//! [`SessionMachine`]: oviora_proto::session_machine::SessionMachine

pub mod audio;
pub mod mic;
pub mod profile;
pub mod psn;
mod runtime;

use std::fmt;

pub use oviora_proto::feedback::{ControllerTouch, ProtocolControllerState};
pub use oviora_proto::session_machine::SessionStage;
pub use oviora_proto::types::{Codec, QuitReason};
pub use runtime::{RemotePlaySession, RpSender};

/// The console to connect to (a registration made earlier).
#[derive(Clone)]
pub struct LanTarget {
    /// IP address or host name.
    pub host: String,
    pub ps5: bool,
    /// `RP-Registkey` of the registration.
    pub regist_key: [u8; 16],
    /// The registration's session key ("morning").
    pub morning: [u8; 16],
    /// Console ports (tests only use other values).
    pub ports: RpPorts,
}

impl fmt::Debug for LanTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LanTarget")
            .field("host", &self.host)
            .field("ps5", &self.ps5)
            .field("ports", &self.ports)
            .finish_non_exhaustive()
    }
}

impl Drop for LanTarget {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.regist_key.zeroize();
        self.morning.zeroize();
    }
}

/// Console ports: TCP session/ctrl, UDP Senkusha, UDP stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpPorts {
    pub session: u16,
    pub senkusha: u16,
    pub stream: u16,
}

impl Default for RpPorts {
    fn default() -> Self {
        Self {
            session: oviora_proto::session::SESSION_PORT,
            senkusha: oviora_proto::session_machine::SENKUSHA_UDP_PORT,
            stream: oviora_proto::session_machine::STREAM_UDP_PORT,
        }
    }
}

/// Picture size presets the console accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    P360,
    P540,
    P720,
    P1080,
}

/// What to stream (Oviora's defaults: 1080p60 H.265, 5% reported loss cap, no IDR on FEC failure).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamProfile {
    pub resolution: Resolution,
    /// 30 or 60.
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: Codec,
    pub adaptive_resolution: bool,
    pub enable_dualsense: bool,
    pub enable_keyboard: bool,
    /// Highest packet loss share reported to the console.
    pub packet_loss_max: f64,
    pub enable_idr_on_fec_failure: bool,
}

impl Default for StreamProfile {
    fn default() -> Self {
        Self {
            resolution: Resolution::P1080,
            fps: 60,
            bitrate_kbps: 15_000,
            codec: Codec::H265,
            adaptive_resolution: false,
            enable_dualsense: true,
            enable_keyboard: true,
            packet_loss_max: 0.05,
            enable_idr_on_fec_failure: false,
        }
    }
}

/// Output of a session.
#[derive(Debug, Clone, PartialEq)]
pub enum RpEvent {
    Stage(SessionStage),
    /// The console wants the login PIN; answer with [`RpInput::LoginPin`].
    LoginPinRequest { pin_incorrect: bool },
    /// Senkusha's measurement (or the fallback values when it failed).
    NetworkProbe {
        mtu_in: u32,
        mtu_out: u32,
        rtt_us: u64,
        measured: bool,
    },
    /// Streaming started (`CHIAKI_EVENT_CONNECTED`).
    Connected,
    /// Codec configuration (SPS/PPS, plus VPS for H.265) in Annex-B form; comes before the access
    /// units it applies to and again when the console switches resolution.
    VideoConfig {
        codec: Codec,
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
    /// One access unit (Annex-B).
    VideoFrame {
        data: Vec<u8>,
        frame_index: u16,
        /// Frames lost right before this one.
        frames_lost: i32,
        /// A reference frame was rewritten to an older one the decoder has.
        reference_recovered: bool,
        /// Contains a clean IDR picture.
        keyframe: bool,
        width: u32,
        height: u32,
    },
    /// The audio format (always 48 kHz from a PS4/PS5).
    AudioFormat { channels: u32, rate: u32 },
    /// Decoded audio: interleaved 16-bit PCM (one Opus frame, or its concealment when it was lost).
    Audio {
        pcm: Vec<i16>,
        channels: u32,
        rate: u32,
    },
    /// An Opus packet (`None`: lost) when built without the `opus` feature.
    AudioPacket(Option<Vec<u8>>),
    /// DualSense haptics PCM as sent by the console.
    Haptics(Vec<u8>),
    Rumble { left: u8, right: u8 },
    TriggerEffects {
        type_left: u8,
        type_right: u8,
        left: [u8; 10],
        right: [u8; 10],
    },
    LedColor([u8; 3]),
    PlayerIndex(u8),
    MotionReset,
    HapticIntensity(u8),
    TriggerIntensity(u8),
    /// The console cannot show the picture (protected content).
    DisplayRestricted(bool),
    /// The console opened its on-screen keyboard (answer with KeyboardText + KeyboardAccept, or KeyboardReject).
    KeyboardOpen { text: String, max_length: u32 },
    /// The console changed / closed its keyboard.
    KeyboardText(String),
    KeyboardClosed,
    /// The console's "the stream may end soon" notice.
    ConsoleEndNotice(u32),
    VideoFecFailure { frame_index: i32, idr_request_sent: bool },
    ConnectionQuality {
        target_bitrate: u32,
        upstream_bitrate: u32,
        rtt: f64,
        loss: u64,
        measured_bitrate_mbps: f64,
        /// Our own measured packet loss, 0..1.
        packet_loss: f64,
    },
    /// The session ended.
    Closed {
        reason: QuitReason,
        reason_str: Option<String>,
    },
}

/// Input to a session.
#[derive(Debug, Clone, PartialEq)]
pub enum RpInput {
    /// The full controller state (send whenever it changes; Oviora's input loop runs every 4 ms).
    Controller(ProtocolControllerState),
    RequestIdr,
    /// Loss of the link after this client (e.g. a browser behind a gateway), in 1/1000.
    SetDownstreamLoss(i32),
    LoginPin(String),
    /// The on-screen keyboard: the text typed so far, accept (Enter), reject (cancel).
    KeyboardText(String),
    KeyboardAccept,
    KeyboardReject,
    /// Put the console into rest mode.
    GotoBed,
    // mic: begin
    /// The console starts listening for this client's microphone
    /// (`chiaki_session_connect_microphone`); send once per session, before the first toggle.
    MicConnect,
    /// Microphone on (`true`, "unmute") or off (`chiaki_session_toggle_microphone`).
    MicToggle(bool),
    /// One 40-byte Opus frame of microphone audio ([`mic::MicEncoder`]); other sizes are dropped.
    MicOpus(Vec<u8>),
    // mic: end
    Stop,
}

/// Why [`RemotePlaySession::connect`] could not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpError {
    /// The host name did not resolve.
    Resolve(String),
}

impl fmt::Display for RpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Resolve(h) => write!(f, "cannot resolve console address {h}"),
        }
    }
}

impl std::error::Error for RpError {}
