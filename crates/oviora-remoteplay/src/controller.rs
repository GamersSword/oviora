//! Pure controller state, button/trigger mapping, touchpad edge queue, stationary gyro
//! calibration, gyro-to-right-stick aim, and DualSense rumble/trigger/haptics formatting.
//! Mirrors the SDL-free logic of `src/remoteplay/ControllerInput.cpp`.

use std::collections::VecDeque;

use crate::types::{ControllerFeedback, ControllerState, HostTime, MotionSample, Touch, buttons};

/// Standard gravity in m/s² (`SDL_STANDARD_GRAVITY`).
pub const STANDARD_GRAVITY: f32 = 9.80665;

/// Semantic gamepad buttons matching the SDL3 `SDL_GamepadButton` values read in `ControllerInput.cpp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GamepadButton {
    South,
    East,
    West,
    North,
    DpadLeft,
    DpadRight,
    DpadUp,
    DpadDown,
    LeftShoulder,
    RightShoulder,
    LeftStick,
    RightStick,
    Start,
    Back,
    Guide,
    Touchpad,
}

/// Maps a semantic gamepad button to its `ControllerState` button bitflag.
pub fn map_gamepad_button(button: GamepadButton) -> u32 {
    match button {
        GamepadButton::South => buttons::CROSS,
        GamepadButton::East => buttons::CIRCLE,
        GamepadButton::West => buttons::SQUARE,
        GamepadButton::North => buttons::TRIANGLE,
        GamepadButton::DpadLeft => buttons::LEFT,
        GamepadButton::DpadRight => buttons::RIGHT,
        GamepadButton::DpadUp => buttons::UP,
        GamepadButton::DpadDown => buttons::DOWN,
        GamepadButton::LeftShoulder => buttons::L1,
        GamepadButton::RightShoulder => buttons::R1,
        GamepadButton::LeftStick => buttons::L3,
        GamepadButton::RightStick => buttons::R3,
        GamepadButton::Start => buttons::OPTIONS,
        GamepadButton::Back => buttons::SHARE,
        GamepadButton::Guide => buttons::PS,
        GamepadButton::Touchpad => buttons::TOUCHPAD,
    }
}

/// Builds a `ControllerState::buttons` bitmask from an iterator of pressed `GamepadButton`s.
pub fn buttons_mask(pressed: impl IntoIterator<Item = GamepadButton>) -> u32 {
    pressed
        .into_iter()
        .fold(0u32, |mask, b| mask | map_gamepad_button(b))
}

/// Normalizes a signed 16-bit SDL trigger axis (`0..=32767`) into `0..=255`.
/// Mirrors `ControllerInput.cpp:142-143`.
pub fn normalize_trigger(axis: i16) -> u8 {
    ((i32::from(axis).max(0) * 255) / 32_767) as u8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchpadEventKind {
    Down,
    Up,
    Motion,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchpadEvent {
    pub kind: TouchpadEventKind,
    pub touchpad: i32,
    pub finger: i32,
    pub x: f32,
    pub y: f32,
}

/// Result of feeding a touchpad event to `TouchpadTracker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchpadUpdate {
    Ignored,
    Updated,
    QueueOverflowReleased,
}

/// Dual-finger touchpad finger-ID allocator and 16-entry edge queue (`ControllerInput.cpp:97-106, 144-152`).
#[derive(Debug, Clone, Default)]
pub struct TouchpadTracker {
    next_touch_id: u8,
    state: [Touch; 2],
    queue: VecDeque<[Touch; 2]>,
}

impl TouchpadTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.state = [Touch::default(); 2];
    }

    /// Resets touch state and queue (called on device activation or focus loss).
    pub fn reset_device(&mut self) {
        self.clear();
    }

    fn quantize_point(x: f32, y: f32) -> (u16, u16) {
        let qx = (x.clamp(0.0, 1.0) * 1919.0_f32) as u16;
        let qy = (y.clamp(0.0, 1.0) * 1079.0_f32) as u16;
        (qx, qy)
    }

    pub fn push_event(&mut self, event: TouchpadEvent) -> TouchpadUpdate {
        if event.touchpad != 0
            || !(0..2).contains(&event.finger)
            || !event.x.is_finite()
            || !event.y.is_finite()
        {
            return TouchpadUpdate::Ignored;
        }
        let finger = event.finger as usize;
        if event.kind == TouchpadEventKind::Up {
            self.state[finger] = Touch::default();
        } else {
            let value = &mut self.state[finger];
            if value.id < 0 {
                value.id = (self.next_touch_id & 0x7f) as i8;
                self.next_touch_id = self.next_touch_id.wrapping_add(1);
            }
            let (qx, qy) = Self::quantize_point(event.x, event.y);
            value.x = qx;
            value.y = qy;
        }

        if let Some(back) = self.queue.back_mut()
            && back[0].id == self.state[0].id
            && back[1].id == self.state[1].id
        {
            *back = self.state;
            TouchpadUpdate::Updated
        } else if self.queue.len() < 16 {
            self.queue.push_back(self.state);
            TouchpadUpdate::Updated
        } else {
            self.queue.clear();
            self.state = [Touch::default(); 2];
            self.queue.push_back(self.state);
            TouchpadUpdate::QueueOverflowReleased
        }
    }

    /// Consumes the next queued touch edge, or falls back to direct polled finger state
    /// (`polled[finger] = Some((x, y))` when down with finite coordinates).
    pub fn poll(&mut self, polled: [Option<(f32, f32)>; 2]) -> [Touch; 2] {
        if let Some(front) = self.queue.pop_front() {
            return front;
        }
        for (finger, reading) in polled.into_iter().enumerate() {
            if let Some((x, y)) = reading
                && x.is_finite()
                && y.is_finite()
            {
                let touch = &mut self.state[finger];
                if touch.id < 0 {
                    touch.id = (self.next_touch_id & 0x7f) as i8;
                    self.next_touch_id = self.next_touch_id.wrapping_add(1);
                }
                let (qx, qy) = Self::quantize_point(x, y);
                touch.x = qx;
                touch.y = qy;
            } else {
                self.state[finger] = Touch::default();
            }
        }
        self.state
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorKind {
    Accel,
    Gyro,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationEvent {
    None,
    Completed,
    TimedOut,
}

/// IMU sensor unit conversion, stationary gyro bias calibration, and 16-sample per-poll batching.
/// Mirrors `ControllerInput.cpp:86-89, 107-125, 153, 236-239`.
#[derive(Debug, Clone)]
pub struct MotionProcessor {
    gyro_enabled: bool,
    accel_enabled: bool,
    gyro_bias: [f32; 3],
    bias_sum: [f32; 3],
    sensor_gyro: [f32; 3],
    sensor_accel: [f32; 3],
    calibration_samples: u32,
    calibrating: bool,
    have_gyro: bool,
    have_accel: bool,
    calibration_start: HostTime,
    sensor_stamp_us: u64,
}

impl Default for MotionProcessor {
    fn default() -> Self {
        Self {
            gyro_enabled: false,
            accel_enabled: false,
            gyro_bias: [0.0; 3],
            bias_sum: [0.0; 3],
            sensor_gyro: [0.0; 3],
            sensor_accel: [0.0, 1.0, 0.0],
            calibration_samples: 0,
            calibrating: false,
            have_gyro: false,
            have_accel: false,
            calibration_start: 0,
            sensor_stamp_us: 0,
        }
    }
}

impl MotionProcessor {
    pub fn new(gyro_enabled: bool, accel_enabled: bool) -> Self {
        Self {
            gyro_enabled,
            accel_enabled,
            ..Self::default()
        }
    }

    pub fn set_sensors(&mut self, gyro_enabled: bool, accel_enabled: bool) {
        self.gyro_enabled = gyro_enabled;
        self.accel_enabled = accel_enabled;
        self.sensor_stamp_us = 0;
        self.have_gyro = false;
        self.have_accel = false;
        self.gyro_bias = [0.0; 3];
        self.calibrating = false;
    }

    pub fn clear_reading_flags(&mut self) {
        self.have_gyro = false;
        self.have_accel = false;
    }

    pub fn start_calibration(&mut self) -> bool {
        if !self.gyro_enabled || !self.accel_enabled {
            return false;
        }
        self.bias_sum = [0.0; 3];
        self.calibration_samples = 0;
        self.calibration_start = 0;
        self.calibrating = true;
        true
    }

    pub fn is_calibrating(&self) -> bool {
        self.calibrating
    }

    pub fn gyro_bias(&self) -> [f32; 3] {
        self.gyro_bias
    }

    /// Checks calibration 10-second timeout during a focused poll (`ControllerInput.cpp:86-89`).
    pub fn check_calibration_timeout(&mut self, now_100ns: HostTime, focused: bool) -> CalibrationEvent {
        if self.calibrating && focused {
            if self.calibration_start == 0 {
                self.calibration_start = now_100ns;
            } else if now_100ns - self.calibration_start > 100_000_000 {
                self.calibrating = false;
                return CalibrationEvent::TimedOut;
            }
        }
        CalibrationEvent::None
    }

    /// Processes a single SDL sensor update (`timestamp_ns` in nanoseconds, accel in m/s², gyro in rad/s),
    /// appending calibrated `MotionSample`s into `state.motion_samples` (max 16, dropping oldest).
    pub fn push_sensor_update(
        &mut self,
        kind: SensorKind,
        data: [f32; 3],
        timestamp_ns: u64,
        state: &mut ControllerState,
    ) -> CalibrationEvent {
        if !data.iter().all(|v| v.is_finite()) {
            return CalibrationEvent::None;
        }
        match kind {
            SensorKind::Accel => {
                for i in 0..3 {
                    self.sensor_accel[i] = data[i] / STANDARD_GRAVITY;
                }
                self.have_accel = true;
            }
            SensorKind::Gyro => {
                self.sensor_gyro = data;
                self.have_gyro = true;
            }
        }
        self.sensor_stamp_us = timestamp_ns / 1000;
        let mut cal_event = CalibrationEvent::None;
        if self.have_accel && self.have_gyro {
            if self.calibrating && kind == SensorKind::Gyro {
                let mut g2 = 0.0_f32;
                let mut a2 = 0.0_f32;
                for i in 0..3 {
                    g2 += self.sensor_gyro[i] * self.sensor_gyro[i];
                    a2 += self.sensor_accel[i] * self.sensor_accel[i];
                }
                if g2 < 0.01_f32 && (a2 - 1.0_f32).abs() < 0.1_f32 {
                    for i in 0..3 {
                        self.bias_sum[i] += self.sensor_gyro[i];
                    }
                    self.calibration_samples += 1;
                } else {
                    self.calibration_samples = 0;
                    self.bias_sum = [0.0; 3];
                }
                if self.calibration_samples >= 120 {
                    let denom = self.calibration_samples as f32;
                    for i in 0..3 {
                        self.gyro_bias[i] = self.bias_sum[i] / denom;
                    }
                    self.calibrating = false;
                    cal_event = CalibrationEvent::Completed;
                }
            }
            let reading = MotionSample {
                gyro: [
                    self.sensor_gyro[0] - self.gyro_bias[0],
                    self.sensor_gyro[1] - self.gyro_bias[1],
                    self.sensor_gyro[2] - self.gyro_bias[2],
                ],
                accel: self.sensor_accel,
                timestamp_us: self.sensor_stamp_us,
            };
            let count = usize::from(state.motion_sample_count);
            if count < state.motion_samples.len() {
                state.motion_samples[count] = reading;
                state.motion_sample_count += 1;
            } else {
                state.motion_samples.copy_within(1.., 0);
                state.motion_samples[15] = reading;
            }
        }
        cal_event
    }

    /// Populates `state.motion_valid`, `motion_timestamp_us`, `accel`, and bias-corrected `gyro`.
    pub fn apply_latest(&self, state: &mut ControllerState) {
        if self.gyro_enabled && self.accel_enabled && self.have_gyro && self.have_accel {
            state.motion_valid = true;
            state.motion_timestamp_us = self.sensor_stamp_us;
            state.accel = self.sensor_accel;
            for i in 0..3 {
                state.gyro[i] = self.sensor_gyro[i] - self.gyro_bias[i];
            }
        }
    }
}

/// Gyro-to-right-stick aim mode (`ControllerInput.h:32-34`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum GyroAimMode {
    #[default]
    Off = 0,
    WhileL2 = 1,
    Always = 2,
}

impl GyroAimMode {
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::WhileL2,
            2 => Self::Always,
            _ => Self::Off,
        }
    }
}

/// Applies gyro aim deflection onto `state.right_x` and `state.right_y` (`ControllerInput.cpp:157-166`).
pub fn apply_gyro_aim(state: &mut ControllerState, mode: GyroAimMode, sensitivity: f32) {
    if mode == GyroAimMode::Off
        || !state.motion_valid
        || (mode != GyroAimMode::Always && state.l2 <= 40)
    {
        return;
    }
    let to_stick = |rate: f32, stick: i16| -> i16 {
        if rate.abs() < 0.02_f32 {
            return stick;
        }
        let v = (rate * sensitivity * 0.55_f32).clamp(-1.0_f32, 1.0_f32);
        let sign = if v > 0.0_f32 { 1.0_f32 } else { -1.0_f32 };
        let lifted = sign * (0.14_f32 + 0.86_f32 * v.abs());
        (i32::from(stick) + (lifted * 32_767.0_f32) as i32).clamp(-32_768, 32_767) as i16
    };
    state.right_x = to_stick(-state.gyro[1], state.right_x);
    state.right_y = to_stick(-state.gyro[0], state.right_y);
}

/// Scales an 8-bit PS5 rumble intensity with the user's rumble multiplier into 16-bit SDL rumble.
/// Mirrors `ControllerInput.cpp:197`.
pub fn scale_rumble(intensity: u8, rumble_scale: f32) -> u16 {
    if intensity == 0 || rumble_scale <= 0.0_f32 {
        return 0;
    }
    let x = (f32::from(intensity) * 257.0_f32 * rumble_scale).min(65_535.0_f32);
    x.max(512.0_f32) as u16
}

/// Formats the 47-byte SDL DualSense adaptive-trigger effects payload (`ControllerInput.cpp:200-205`).
pub fn format_dualsense_triggers(left_trigger: &[u8; 11], right_trigger: &[u8; 11]) -> [u8; 47] {
    let mut effect = [0u8; 47];
    effect[0] = 0x0c;
    effect[10..21].copy_from_slice(right_trigger);
    effect[21..32].copy_from_slice(left_trigger);
    effect
}

/// Formats the 47-byte SDL DualSense trigger-release payload (`ControllerInput.cpp:174`).
pub fn format_dualsense_release_triggers() -> [u8; 47] {
    let mut effect = [0u8; 47];
    effect[0] = 0x0c;
    effect[10] = 5;
    effect[21] = 5;
    effect
}

/// Expands stereo 3 kHz DualSense haptics PCM into 4-channel PCM (`[0, 0, L, R]`) with gain scaling.
/// Mirrors `ControllerInput.cpp:227-230`.
pub fn format_haptics_quad(stereo_pcm: &[i16], haptic_scale: f32) -> Vec<i16> {
    let mut quad = Vec::with_capacity(stereo_pcm.len() * 2);
    let apply_scale = !(0.99_f32..=1.01_f32).contains(&haptic_scale);
    let gain = |v: i16| -> i16 {
        if apply_scale {
            ((f32::from(v) * haptic_scale).round() as i32).clamp(-32_768, 32_767) as i16
        } else {
            v
        }
    };
    let mut i = 0usize;
    while i + 1 < stereo_pcm.len() {
        quad.push(0);
        quad.push(0);
        quad.push(gain(stereo_pcm[i]));
        quad.push(gain(stereo_pcm[i + 1]));
        i += 2;
    }
    quad
}

/// Remembered console light bar and player LED state (`ControllerInput.cpp:52, 181-193`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LightState {
    pub have_led: bool,
    pub led_color: [u8; 3],
    pub player_index: i32,
}

impl Default for LightState {
    fn default() -> Self {
        Self {
            have_led: false,
            led_color: [0; 3],
            player_index: -1,
        }
    }
}

impl LightState {
    pub fn apply_feedback(&mut self, feedback: &ControllerFeedback) -> bool {
        if !feedback.led && !feedback.player {
            return false;
        }
        if feedback.led {
            self.have_led = true;
            self.led_color = feedback.led_color;
        }
        if feedback.player {
            self.player_index = i32::from(feedback.player_index);
        }
        true
    }

    /// Returns the 0-based SDL player index when the console reported a 1-based player number (`> 0`).
    pub fn sdl_player_index(&self) -> Option<i32> {
        if self.player_index > 0 {
            Some(self.player_index - 1)
        } else {
            None
        }
    }
}
