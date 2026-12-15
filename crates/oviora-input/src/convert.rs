//! SDL-free session conversion and feedback translation:
//! - [`SessionControllerMapper`]: converts [`ControllerState`] into [`ProtocolControllerState`]
//!   matching `ChiakiBackend.cpp:598-627` via `oviora_remoteplay::ps5_packet::ControllerProtocolMapper`.
//! - [`feedback_from_rp_event`]: maps [`RpEvent`] feedback variants into [`FeedbackEvent`].
//! - [`select_unique_haptics_endpoint`]: fail-closed 4-channel DualSense audio endpoint matcher.

use oviora_proto::feedback::{ControllerTouch, ProtocolControllerState};
use oviora_remoteplay::ps5_packet::{
    ControllerProtocolMapper, ProtocolControllerState as RemotePlayProtocolState,
};
use oviora_remoteplay::types::{ControllerFeedback, ControllerState, MAX_HAPTICS_SAMPLES};
use oviora_rp::RpEvent;

/// Diagnostic log severity emitted by [`ControllerInput`](crate::ControllerInput).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

/// Optional callback invoked for diagnostic log messages (`level, tag, message`).
pub type LogFn = fn(LogLevel, &'static str, &str);

/// Console-reported DualSense vibration or adaptive-trigger intensity
/// (`ChiakiDualSenseEffectIntensity` in `streamconnection.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ConsoleEffectIntensity {
    Off = 0,
    #[default]
    Strong = 1,
    Medium = 2,
    Weak = 3,
}

impl ConsoleEffectIntensity {
    /// Decodes the wire intensity byte from the console (`0=Off, 1=Strong, 2=Medium, 3=Weak`).
    /// Unknown values fall back to [`Self::Strong`] so feedback is not silently suppressed.
    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Off,
            1 => Self::Strong,
            2 => Self::Medium,
            3 => Self::Weak,
            _ => Self::Strong,
        }
    }

    /// Gain multiplier corresponding to the console intensity setting.
    pub const fn gain(self) -> f32 {
        match self {
            Self::Off => 0.0,
            Self::Weak => 0.25,
            Self::Medium => 0.5,
            Self::Strong => 1.0,
        }
    }
}

/// Session feedback event translated from [`oviora_rp::RpEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedbackEvent {
    /// Controller feedback payload (rumble, adaptive triggers, LEDs, player index, motion reset, or haptics PCM).
    Feedback(ControllerFeedback),
    /// Console haptic/vibration intensity setting (`RpEvent::HapticIntensity`).
    HapticIntensity(ConsoleEffectIntensity),
    /// Console adaptive trigger intensity setting (`RpEvent::TriggerIntensity`).
    TriggerIntensity(ConsoleEffectIntensity),
}

/// Translates an [`oviora_rp::RpEvent`] into a controller [`FeedbackEvent`], if applicable.
///
/// Mirrors `ChiakiBackend.cpp:272-276, 283-290` plus the console intensity events emitted by
/// `oviora-rp`. Returns `None` for non-feedback events or malformed haptics payloads.
pub fn feedback_from_rp_event(event: &RpEvent) -> Option<FeedbackEvent> {
    match event {
        RpEvent::Rumble { left, right } => Some(FeedbackEvent::Feedback(ControllerFeedback {
            rumble: true,
            left: *left,
            right: *right,
            ..ControllerFeedback::default()
        })),
        RpEvent::TriggerEffects {
            type_left,
            type_right,
            left,
            right,
        } => {
            let mut left_trigger = [0u8; 11];
            left_trigger[0] = *type_left;
            left_trigger[1..].copy_from_slice(left);
            let mut right_trigger = [0u8; 11];
            right_trigger[0] = *type_right;
            right_trigger[1..].copy_from_slice(right);
            Some(FeedbackEvent::Feedback(ControllerFeedback {
                triggers: true,
                left_trigger,
                right_trigger,
                ..ControllerFeedback::default()
            }))
        }
        RpEvent::LedColor(rgb) => Some(FeedbackEvent::Feedback(ControllerFeedback {
            led: true,
            led_color: *rgb,
            ..ControllerFeedback::default()
        })),
        RpEvent::PlayerIndex(index) => Some(FeedbackEvent::Feedback(ControllerFeedback {
            player: true,
            player_index: *index,
            ..ControllerFeedback::default()
        })),
        RpEvent::MotionReset => Some(FeedbackEvent::Feedback(ControllerFeedback {
            motion_reset: true,
            ..ControllerFeedback::default()
        })),
        RpEvent::Haptics(bytes) => {
            // Stereo 16-bit PCM: 4 bytes per frame, capped at 600 samples (1200 bytes = 100 ms at 3 kHz).
            if bytes.is_empty()
                || !bytes.len().is_multiple_of(4)
                || bytes.len() > MAX_HAPTICS_SAMPLES * 2
            {
                return None;
            }
            let haptics: Vec<i16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| i16::from_le_bytes(c))
                .collect();
            Some(FeedbackEvent::Feedback(ControllerFeedback {
                haptics,
                ..ControllerFeedback::default()
            }))
        }
        RpEvent::HapticIntensity(v) => {
            Some(FeedbackEvent::HapticIntensity(ConsoleEffectIntensity::from_u8(*v)))
        }
        RpEvent::TriggerIntensity(v) => {
            Some(FeedbackEvent::TriggerIntensity(ConsoleEffectIntensity::from_u8(*v)))
        }
        _ => None,
    }
}

/// Converts `oviora_remoteplay`'s protocol state into `oviora_proto`'s wire-facing
/// [`ProtocolControllerState`] field-by-field.
pub fn to_proto_controller_state(src: &RemotePlayProtocolState) -> ProtocolControllerState {
    ProtocolControllerState {
        buttons: src.buttons,
        l2_state: src.l2_state,
        r2_state: src.r2_state,
        left_x: src.left_x,
        left_y: src.left_y,
        right_x: src.right_x,
        right_y: src.right_y,
        touch_id_next: src.touch_id_next,
        touches: [
            ControllerTouch {
                x: src.touches[0].x,
                y: src.touches[0].y,
                id: src.touches[0].id,
            },
            ControllerTouch {
                x: src.touches[1].x,
                y: src.touches[1].y,
                id: src.touches[1].id,
            },
        ],
        gyro_x: src.gyro_x,
        gyro_y: src.gyro_y,
        gyro_z: src.gyro_z,
        accel_x: src.accel_x,
        accel_y: src.accel_y,
        accel_z: src.accel_z,
        orient_x: src.orient_x,
        orient_y: src.orient_y,
        orient_z: src.orient_z,
        orient_w: src.orient_w,
    }
}

/// Stateful converter from [`ControllerState`] to [`ProtocolControllerState`].
///
/// Mirrors `ChiakiBackend::submitController` (`ChiakiBackend.cpp:598-627`): maps the 16 digital
/// buttons, 2 touchpad fingers, triggers, sticks, and runs the Madgwick orientation tracker with
/// sample deduplication and >100 ms gap reset. Call [`Self::reset_motion`] when
/// [`RpEvent::MotionReset`] arrives.
#[derive(Debug, Clone, Default)]
pub struct SessionControllerMapper {
    inner: ControllerProtocolMapper,
}

impl SessionControllerMapper {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets motion deduplication on console `MotionReset` (`ChiakiBackend.cpp:631`).
    pub fn reset_motion(&mut self) {
        self.inner.reset_motion();
    }

    /// Converts `state` into [`ProtocolControllerState`], updating internal IMU orientation state.
    pub fn map_state(&mut self, state: &ControllerState) -> ProtocolControllerState {
        let mapped = self.inner.map_state(state);
        to_proto_controller_state(&mapped)
    }
}

/// One-shot stateless conversion from [`ControllerState`] to [`ProtocolControllerState`].
///
/// For live sessions with gyro/accel orientation tracking across polls, use
/// [`SessionControllerMapper`] instead so the Madgwick filter integrates continuously.
pub fn controller_state_to_protocol(state: &ControllerState) -> ProtocolControllerState {
    let mut mapper = SessionControllerMapper::new();
    mapper.map_state(state)
}

/// Returns true when an audio playback endpoint matches a 4-channel DualSense haptics device
/// (`ControllerInput.cpp:216`).
pub fn is_dualsense_haptics_endpoint(name: &str, channels: i32) -> bool {
    channels == 4 && (name.contains("Wireless Controller") || name.contains("DualSense"))
}

/// Selects the DualSense haptics audio endpoint ID, failing closed unless there is exactly one
/// matching 4-channel endpoint and exactly one connected gamepad (`ControllerInput.cpp:214-220`).
pub fn select_unique_haptics_endpoint<'a, Id: Copy>(
    endpoints: impl IntoIterator<Item = (Id, &'a str, i32)>,
    gamepad_count: usize,
) -> Option<Id> {
    if gamepad_count != 1 {
        return None;
    }
    let mut selected = None;
    let mut matches = 0usize;
    for (id, name, channels) in endpoints {
        if is_dualsense_haptics_endpoint(name, channels) {
            selected = Some(id);
            matches += 1;
        }
    }
    if matches == 1 { selected } else { None }
}
