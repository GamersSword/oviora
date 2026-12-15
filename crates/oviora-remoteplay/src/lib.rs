//! Network-, thread-, and SDL-free logic of Oviora's PS5 Remote Play layer (`src/remoteplay/`).
//!
//! All modules are pure Rust with `#![forbid(unsafe_code)]`, so the same crate runs identically
//! on Windows and `aarch64-linux-android` without threads, sockets, DPAPI, or SDL3.
#![forbid(unsafe_code)]

pub mod annex_b;
pub mod controller;
pub mod inbox;
pub mod ingress;
pub mod profile;
pub mod ps5_packet;
pub mod state_machines;
pub mod timeline;
pub mod types;
pub mod validation;

pub use annex_b::inspect_annex_b;
pub use inbox::{InboxError, SessionInbox, SessionSnapshot};
pub use ingress::{
    AudioIngress, AudioQueueStats, IngressError, PushStatus, QueueLimits, QueuedVideo,
    VideoIngress, VideoQueueStats,
};
pub use profile::{
    MAX_PROFILE_FILE_BYTES, ProfileEncodeError, ProfileLoadError, ProfileRecord, decode_profile,
    encode_profile, is_migratable_profile_filename,
};
pub use state_machines::{
    InputGate, LatestMailbox, MailboxEntry, PacketCodec, PacketPump, PumpStats, PumpStatus,
    ReceiveStatus, RecoveryAction, SendStatus, StreamRecovery, ZeroGenerationError,
};
pub use timeline::{EstimatedStamp, InvalidClockConfig, RemotePlayClock, Sequence16Extender, SequenceResult};
pub use types::{
    AccountId, Codec, ConnectStage, ControllerFeedback, ControllerState, FFMPEG_INPUT_PADDING,
    Generation, HostTime, MAX_ENCODED_SAMPLE_BYTES, MAX_HAPTICS_SAMPLES, MotionSample, NalInfo,
    PaddedBytes, PaddedBytesTooLarge, PairingCredentials, PcmBlock, SampleKind, SessionState,
    TimestampProvenance, Touch, VideoProfile, VideoSample, buttons,
};
pub use validation::{
    RetryPolicy, account_id_from_base64, account_id_from_decimal, account_id_to_base64,
    directed_broadcast_ipv4, downstream_loss_permille, hex_to_bytes, parse_pairing_pin,
    parse_wakeup_credential, quit_reason, retry_policy_for_quit_reason, sanitized_upstream,
    valid_console_id, valid_host, valid_login_pin, valid_profile_id,
};
