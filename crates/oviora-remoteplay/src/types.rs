//! Core data types shared across `oviora-remoteplay` (matching `include/oviora/remoteplay/Types.h`).

use std::fmt;
use zeroize::Zeroize;

/// Local steady-clock timestamp in 100 ns units. NEVER PS5 render time.
pub type HostTime = i64;

/// Monotonic session generation identifier (0 is invalid).
pub type Generation = u64;

/// 8-byte PSN account identifier (stored little-endian when parsed from decimal).
pub type AccountId = [u8; 8];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Codec {
    #[default]
    H264 = 0,
    H265 = 1,
    H265Hdr = 2,
}

impl Codec {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::H264),
            1 => Some(Self::H265),
            2 => Some(Self::H265Hdr),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum TimestampProvenance {
    #[default]
    Unknown = 0,
    SourceProvided = 1,
    LocalEstimated = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum SessionState {
    #[default]
    Idle = 0,
    Connecting = 1,
    WaitingFirstFrame = 2,
    Streaming = 3,
    LoginPinRequired = 4,
    Failed = 5,
    Stopping = 6,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum SampleKind {
    CodecConfig = 0,
    #[default]
    AccessUnit = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(i32)]
pub enum ConnectStage {
    #[default]
    Idle = 0,
    PsnReach = 1,
    PsnPunch = 2,
    Opening = 3,
    PsnData = 4,
    Connected = 5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoProfile {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: Codec,
}

impl Default for VideoProfile {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 15_000,
            codec: Codec::H264,
        }
    }
}

/// 64 is the required FFmpeg input padding (`AV_INPUT_BUFFER_PADDING_SIZE`).
pub const FFMPEG_INPUT_PADDING: usize = 64;

/// Maximum encoded sample payload accepted by `PaddedBytes::copy` (8 MiB).
pub const MAX_ENCODED_SAMPLE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaddedBytesTooLarge {
    pub len: usize,
}

impl fmt::Display for PaddedBytesTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Encoded sample exceeds 8 MiB ({} bytes)", self.len)
    }
}

impl std::error::Error for PaddedBytesTooLarge {}

/// Encoded bitstream buffer carrying `FFMPEG_INPUT_PADDING` trailing zero bytes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PaddedBytes {
    storage: Vec<u8>,
    size: usize,
}

impl PaddedBytes {
    pub const PADDING: usize = FFMPEG_INPUT_PADDING;

    /// Copies `data` into a zero-padded buffer (`data.len() + 64` bytes).
    /// Rejects payloads larger than 8 MiB before allocation.
    pub fn copy(data: &[u8]) -> Result<Self, PaddedBytesTooLarge> {
        if data.len() > MAX_ENCODED_SAMPLE_BYTES {
            return Err(PaddedBytesTooLarge { len: data.len() });
        }
        let mut storage = vec![0u8; data.len() + Self::PADDING];
        storage[..data.len()].copy_from_slice(data);
        Ok(Self {
            storage,
            size: data.len(),
        })
    }

    /// Constructs a `PaddedBytes` from raw storage and logical length (for testing
    /// malformed/corrupted padding detection parity with C++ `paddingIsZero()`).
    pub fn from_raw_parts(storage: Vec<u8>, size: usize) -> Self {
        let clamped_size = size.min(storage.len());
        Self {
            storage,
            size: clamped_size,
        }
    }

    /// Logical encoded bytes (excluding the trailing 64-byte padding).
    pub fn bytes(&self) -> &[u8] {
        &self.storage[..self.size]
    }

    /// Full backing slice including the 64-byte trailing zero padding (for FFI/FFmpeg).
    pub fn as_padded_slice(&self) -> &[u8] {
        &self.storage
    }

    pub fn len(&self) -> usize {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Mirrors C++ `PaddedBytes::paddingIsZero()`.
    pub fn padding_is_zero(&self) -> bool {
        if self.storage.len() < self.size.saturating_add(Self::PADDING) {
            return self.size == 0 && self.storage.is_empty();
        }
        self.storage[self.size..].iter().all(|&b| b == 0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VideoSample {
    pub generation: Generation,
    pub kind: SampleKind,
    pub codec: Codec,
    pub payload: PaddedBytes,
    /// Present only when supplied by the metadata extension, never invented.
    pub wire_frame_index: Option<u16>,
    pub width: u32,
    pub height: u32,
    pub frames_lost: i32,
    /// NOT a FEC success or a keyframe indicator.
    pub reference_recovered: bool,
    /// Watch mode IRAP override (e.g. H.265 CRA).
    pub keyframe: bool,
    pub arrival_100ns: HostTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NalInfo {
    pub valid: bool,
    pub has_picture: bool,
    pub has_config: bool,
    pub idr: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PcmBlock {
    pub generation: Generation,
    pub channels: u32,
    pub rate: u32,
    /// Per channel, not interleaved element count.
    pub first_sample: u64,
    pub arrival_100ns: HostTime,
    pub discontinuity: bool,
    pub samples: Vec<i16>,
}

impl PcmBlock {
    pub fn frames(&self) -> usize {
        if self.channels > 0 {
            self.samples.len() / (self.channels as usize)
        } else {
            0
        }
    }

    pub fn valid(&self) -> bool {
        self.generation > 0
            && (self.channels == 1 || self.channels == 2)
            && (8_000..=192_000).contains(&self.rate)
            && !self.samples.is_empty()
            && self.samples.len().is_multiple_of(self.channels as usize)
            && self.frames() <= (self.rate / 5) as usize
    }
}

/// Hard cap for stereo 3 kHz haptics PCM samples (100 ms = 300 stereo frames = 600 samples).
pub const MAX_HAPTICS_SAMPLES: usize = 600;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ControllerFeedback {
    pub rumble: bool,
    pub triggers: bool,
    pub motion_reset: bool,
    pub left: u8,
    pub right: u8,
    pub led: bool,
    pub player: bool,
    pub led_color: [u8; 3],
    pub player_index: u8,
    pub left_trigger: [u8; 11],
    pub right_trigger: [u8; 11],
    /// Stereo PCM 3 kHz; hard cap 600 samples (100 ms).
    pub haptics: Vec<i16>,
}

impl ControllerFeedback {
    /// Mirrors C++ `ControllerFeedback::merge`.
    pub fn merge(&mut self, mut next: Self) {
        if next.rumble {
            self.rumble = true;
            self.left = next.left;
            self.right = next.right;
        }
        if next.triggers {
            self.triggers = true;
            self.left_trigger = next.left_trigger;
            self.right_trigger = next.right_trigger;
        }
        self.motion_reset |= next.motion_reset;
        if next.led {
            self.led = true;
            self.led_color = next.led_color;
        }
        if next.player {
            self.player = true;
            self.player_index = next.player_index;
        }
        if next.haptics.len() > MAX_HAPTICS_SAMPLES {
            next.haptics.truncate(MAX_HAPTICS_SAMPLES);
        }
        if self.haptics.len() + next.haptics.len() > MAX_HAPTICS_SAMPLES {
            self.haptics.clear();
        }
        self.haptics.extend_from_slice(&next.haptics);
    }
}

/// Semantic button bitflags matching `ControllerState::Button` in `Types.h`.
pub mod buttons {
    pub const CROSS: u32 = 1 << 0;
    pub const CIRCLE: u32 = 1 << 1;
    pub const SQUARE: u32 = 1 << 2;
    pub const TRIANGLE: u32 = 1 << 3;
    pub const LEFT: u32 = 1 << 4;
    pub const RIGHT: u32 = 1 << 5;
    pub const UP: u32 = 1 << 6;
    pub const DOWN: u32 = 1 << 7;
    pub const L1: u32 = 1 << 8;
    pub const R1: u32 = 1 << 9;
    pub const L3: u32 = 1 << 10;
    pub const R3: u32 = 1 << 11;
    pub const OPTIONS: u32 = 1 << 12;
    pub const SHARE: u32 = 1 << 13;
    pub const TOUCHPAD: u32 = 1 << 14;
    pub const PS: u32 = 1 << 15;
    pub const ALL_MASK: u32 = 0xffff;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Touch {
    pub id: i8,
    pub x: u16,
    pub y: u16,
}

impl Default for Touch {
    fn default() -> Self {
        Self { id: -1, x: 0, y: 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MotionSample {
    pub gyro: [f32; 3],
    pub accel: [f32; 3],
    pub timestamp_us: u64,
}

impl Default for MotionSample {
    fn default() -> Self {
        Self {
            gyro: [0.0, 0.0, 0.0],
            accel: [0.0, 1.0, 0.0],
            timestamp_us: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControllerState {
    /// Distinguishes a released button/touch from focus/device loss.
    pub input_active: bool,
    pub buttons: u32,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
    pub l2: u8,
    pub r2: u8,
    pub touches: [Touch; 2],
    /// SDL coordinate frame: angular velocity rad/s, acceleration in g.
    pub gyro: [f32; 3],
    pub accel: [f32; 3],
    pub motion_timestamp_us: u64,
    pub motion_valid: bool,
    pub motion_samples: [MotionSample; 16],
    pub motion_sample_count: u8,
}

impl Default for ControllerState {
    fn default() -> Self {
        Self {
            input_active: false,
            buttons: 0,
            left_x: 0,
            left_y: 0,
            right_x: 0,
            right_y: 0,
            l2: 0,
            r2: 0,
            touches: [Touch::default(); 2],
            gyro: [0.0, 0.0, 0.0],
            accel: [0.0, 1.0, 0.0],
            motion_timestamp_us: 0,
            motion_valid: false,
            motion_samples: [MotionSample::default(); 16],
            motion_sample_count: 0,
        }
    }
}

/// Sensitive PS5 pairing credentials; wiped on drop via `zeroize`.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct PairingCredentials {
    pub account_id: AccountId,
    pub registration_key: [u8; 16],
    pub session_key: [u8; 16],
}

impl fmt::Debug for PairingCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingCredentials")
            .field("account_id", &"[redacted]")
            .field("registration_key", &"[redacted]")
            .field("session_key", &"[redacted]")
            .finish()
    }
}

impl Drop for PairingCredentials {
    fn drop(&mut self) {
        self.account_id.zeroize();
        self.registration_key.zeroize();
        self.session_key.zeroize();
    }
}
