//! Oviora controller input crate (`oviora-input`).
//!
//! Ports `src/remoteplay/ControllerInput.cpp` (+ `.h`) to Rust with a static SDL3 backend on
//! Windows (`cfg(all(windows, feature = "sdl"))`) while keeping all pure session conversion,
//! feedback translation, and device selection rules available on every target (including
//! `aarch64-linux-android`).

pub mod convert;
pub mod selection;

#[cfg(all(windows, feature = "sdl"))]
mod sdl_ffi;

#[cfg(all(windows, feature = "sdl"))]
pub mod controller;

pub use convert::{
    ConsoleEffectIntensity, FeedbackEvent, LogFn, LogLevel, SessionControllerMapper,
    controller_state_to_protocol, feedback_from_rp_event, is_dualsense_haptics_endpoint,
    select_unique_haptics_endpoint, to_proto_controller_state,
};
pub use oviora_proto::feedback::{ControllerTouch, ProtocolControllerState};
pub use oviora_remoteplay::controller::GyroAimMode;
pub use oviora_remoteplay::types::{
    ControllerFeedback, ControllerState, HostTime, MotionSample, Touch, buttons,
};
pub use selection::{
    DeviceSelector, DeviceSlot, ENUMERATE_INTERVAL_100NS, ReconcileOutcome, SwitchOutcome,
};

#[cfg(all(windows, feature = "sdl"))]
pub use controller::{Capabilities, ControllerInput, GamepadInfo};
