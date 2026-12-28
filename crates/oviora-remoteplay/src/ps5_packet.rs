//! Controller state to PS5 Remote Play packet conversion:
//! - Semantic `ControllerState` -> protocol `ProtocolControllerState` mapping (`ChiakiBackend.cpp:598-627`)
//! - Madgwick IMU orientation filter & fuzz filter (`third_party/chiaki-ng/lib/src/orientation.c`)
//! - PS5 wire feedback state v9 (25 B) / v12 (28 B) formatting & quaternion compression (`feedback.c:21-85`)
//! - PS5 wire button & touchpad history events and ordered diff recording (`feedback.c:87-297`)

use std::f64::consts::FRAC_1_SQRT_2;

use crate::types::{ControllerState, Touch, buttons};

/// Protocol-level button bitmask constants matching `ChiakiControllerButton` and `ChiakiControllerAnalogButton`.
pub mod protocol_buttons {
    pub const CROSS: u32 = 1 << 0;
    pub const MOON: u32 = 1 << 1;
    pub const BOX: u32 = 1 << 2;
    pub const PYRAMID: u32 = 1 << 3;
    pub const DPAD_LEFT: u32 = 1 << 4;
    pub const DPAD_RIGHT: u32 = 1 << 5;
    pub const DPAD_UP: u32 = 1 << 6;
    pub const DPAD_DOWN: u32 = 1 << 7;
    pub const L1: u32 = 1 << 8;
    pub const R1: u32 = 1 << 9;
    pub const L3: u32 = 1 << 10;
    pub const R3: u32 = 1 << 11;
    pub const OPTIONS: u32 = 1 << 12;
    pub const SHARE: u32 = 1 << 13;
    pub const TOUCHPAD: u32 = 1 << 14;
    pub const PS: u32 = 1 << 15;
    pub const ANALOG_L2: u32 = 1 << 16;
    pub const ANALOG_R2: u32 = 1 << 17;
    pub const DIGITAL_COUNT: u8 = 16;
}

/// Protocol-level controller state matching `ChiakiControllerState`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProtocolControllerState {
    pub buttons: u32,
    pub l2_state: u8,
    pub r2_state: u8,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
    pub touch_id_next: u8,
    pub touches: [Touch; 2],
    pub gyro_x: f32,
    pub gyro_y: f32,
    pub gyro_z: f32,
    pub accel_x: f32,
    pub accel_y: f32,
    pub accel_z: f32,
    pub orient_x: f32,
    pub orient_y: f32,
    pub orient_z: f32,
    pub orient_w: f32,
}

impl Default for ProtocolControllerState {
    fn default() -> Self {
        Self::idle()
    }
}

impl ProtocolControllerState {
    /// Matches `chiaki_controller_state_set_idle`.
    pub fn idle() -> Self {
        Self {
            buttons: 0,
            l2_state: 0,
            r2_state: 0,
            left_x: 0,
            left_y: 0,
            right_x: 0,
            right_y: 0,
            touch_id_next: 0,
            touches: [Touch::default(); 2],
            gyro_x: 0.0,
            gyro_y: 0.0,
            gyro_z: 0.0,
            accel_x: 0.0,
            accel_y: 1.0,
            accel_z: 0.0,
            orient_x: 0.0,
            orient_y: 0.0,
            orient_z: 0.0,
            orient_w: 1.0,
        }
    }

    /// Extracts the analog + IMU portion encoded in PS5 periodic feedback state packets.
    pub fn to_feedback_state(&self) -> FeedbackState {
        FeedbackState {
            gyro_x: self.gyro_x,
            gyro_y: self.gyro_y,
            gyro_z: self.gyro_z,
            accel_x: self.accel_x,
            accel_y: self.accel_y,
            accel_z: self.accel_z,
            orient_x: self.orient_x,
            orient_y: self.orient_y,
            orient_z: self.orient_z,
            orient_w: self.orient_w,
            left_x: self.left_x,
            left_y: self.left_y,
            right_x: self.right_x,
            right_y: self.right_y,
        }
    }
}

// ---------------------------------------------------------------------------
// Madgwick orientation filter & tracker (matching orientation.c + ChiakiBackend.cpp:613-624)
// ---------------------------------------------------------------------------

#[allow(clippy::approx_constant)]
const SIN_1_4_PI: f64 = 0.7071067811865475;
#[allow(clippy::approx_constant)]
const SIN_NEG_1_4_PI: f64 = -0.7071067811865475;
#[allow(clippy::approx_constant)]
const COS_1_4_PI: f64 = 0.7071067811865476;
#[allow(clippy::approx_constant)]
const COS_NEG_1_4_PI: f64 = 0.7071067811865476;

const WARMUP_SAMPLES_COUNT: u32 = 30;
const BETA_WARMUP: f32 = 20.0;
const BETA_DEFAULT: f32 = 0.05;
const ORIENT_FUZZ: f32 = 0.0007;
const FUZZ_FILTER_PREV_WEIGHT: f32 = 0.75;
const FUZZ_FILTER_PREV_WEIGHT2X: f32 = 0.6;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Orientation {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub w: f32,
}

impl Default for Orientation {
    fn default() -> Self {
        Self::new()
    }
}

fn inv_sqrt(x: f32) -> f32 {
    // C uses `1.0f / sqrt(x)` where `sqrt` is double-precision.
    (1.0_f64 / f64::from(x).sqrt()) as f32
}

fn fuzz(cur: f32, prev: &mut f32, threshold: f32, wprev: f32, wprev2x: f32) {
    if cur < *prev + threshold / 2.0_f32 && cur > *prev - threshold / 2.0_f32 {
        return;
    }
    if cur < *prev + threshold && cur > *prev - threshold {
        *prev = wprev * *prev + (1.0_f32 - wprev) * cur;
        return;
    }
    if cur < *prev + threshold * 2.0_f32 && cur > *prev - threshold * 2.0_f32 {
        *prev = wprev2x * *prev + (1.0_f32 - wprev2x) * cur;
        return;
    }
    *prev = cur;
}

impl Orientation {
    /// 90 deg rotation around X for Madgwick (`chiaki_orientation_init`).
    pub fn new() -> Self {
        Self {
            x: SIN_1_4_PI as f32,
            y: 0.0,
            z: 0.0,
            w: COS_1_4_PI as f32,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        gx: f32,
        gy: f32,
        gz: f32,
        mut ax: f32,
        mut ay: f32,
        mut az: f32,
        beta: f32,
        time_step_sec: f32,
    ) {
        let mut q0 = self.w;
        let mut q1 = self.x;
        let mut q2 = self.y;
        let mut q3 = self.z;

        let mut q_dot1 = 0.5_f32 * (-q1 * gx - q2 * gy - q3 * gz);
        let mut q_dot2 = 0.5_f32 * (q0 * gx + q2 * gz - q3 * gy);
        let mut q_dot3 = 0.5_f32 * (q0 * gy - q1 * gz + q3 * gx);
        let mut q_dot4 = 0.5_f32 * (q0 * gz + q1 * gy - q2 * gx);

        if !(ax == 0.0_f32 && ay == 0.0_f32 && az == 0.0_f32) {
            let mut recip_norm = inv_sqrt(ax * ax + ay * ay + az * az);
            ax *= recip_norm;
            ay *= recip_norm;
            az *= recip_norm;

            let _2q0 = 2.0_f32 * q0;
            let _2q1 = 2.0_f32 * q1;
            let _2q2 = 2.0_f32 * q2;
            let _2q3 = 2.0_f32 * q3;
            let _4q0 = 4.0_f32 * q0;
            let _4q1 = 4.0_f32 * q1;
            let _4q2 = 4.0_f32 * q2;
            let _8q1 = 8.0_f32 * q1;
            let _8q2 = 8.0_f32 * q2;
            let q0q0 = q0 * q0;
            let q1q1 = q1 * q1;
            let q2q2 = q2 * q2;
            let q3q3 = q3 * q3;

            let mut s0 = _4q0 * q2q2 + _2q2 * ax + _4q0 * q1q1 - _2q1 * ay;
            let mut s1 = _4q1 * q3q3 - _2q3 * ax + 4.0_f32 * q0q0 * q1 - _2q0 * ay - _4q1
                + _8q1 * q1q1
                + _8q1 * q2q2
                + _4q1 * az;
            let mut s2 = 4.0_f32 * q0q0 * q2 + _2q0 * ax + _4q2 * q3q3 - _2q3 * ay - _4q2
                + _8q2 * q1q1
                + _8q2 * q2q2
                + _4q2 * az;
            let mut s3 = 4.0_f32 * q1q1 * q3 - _2q1 * ax + 4.0_f32 * q2q2 * q3 - _2q2 * ay;

            recip_norm = s0 * s0 + s1 * s1 + s2 * s2 + s3 * s3;
            if recip_norm > 0.000_001_f32 {
                recip_norm = inv_sqrt(recip_norm);
                s0 *= recip_norm;
                s1 *= recip_norm;
                s2 *= recip_norm;
                s3 *= recip_norm;

                q_dot1 -= beta * s0;
                q_dot2 -= beta * s1;
                q_dot3 -= beta * s2;
                q_dot4 -= beta * s3;
            }
        }

        q0 += q_dot1 * time_step_sec;
        q1 += q_dot2 * time_step_sec;
        q2 += q_dot3 * time_step_sec;
        q3 += q_dot4 * time_step_sec;

        let recip_norm = inv_sqrt(q0 * q0 + q1 * q1 + q2 * q2 + q3 * q3);
        q0 *= recip_norm;
        q1 *= recip_norm;
        q2 *= recip_norm;
        q3 *= recip_norm;

        fuzz(
            q0,
            &mut self.w,
            ORIENT_FUZZ,
            FUZZ_FILTER_PREV_WEIGHT,
            FUZZ_FILTER_PREV_WEIGHT2X,
        );
        fuzz(
            q1,
            &mut self.x,
            ORIENT_FUZZ,
            FUZZ_FILTER_PREV_WEIGHT,
            FUZZ_FILTER_PREV_WEIGHT2X,
        );
        fuzz(
            q2,
            &mut self.y,
            ORIENT_FUZZ,
            FUZZ_FILTER_PREV_WEIGHT,
            FUZZ_FILTER_PREV_WEIGHT2X,
        );
        fuzz(
            q3,
            &mut self.z,
            ORIENT_FUZZ,
            FUZZ_FILTER_PREV_WEIGHT,
            FUZZ_FILTER_PREV_WEIGHT2X,
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AccelNewZero {
    pub accel_x: f32,
    pub accel_y: f32,
    pub accel_z: f32,
}

impl AccelNewZero {
    pub fn inactive(real_accel: bool) -> Self {
        Self {
            accel_x: 0.0,
            accel_y: if real_accel { 1.0 } else { 0.0 },
            accel_z: 0.0,
        }
    }

    pub fn active(accel_x: f32, accel_y: f32, accel_z: f32, real_accel: bool) -> Self {
        Self {
            accel_x,
            accel_y: if real_accel { accel_y } else { accel_y - 1.0 },
            accel_z,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OrientationTracker {
    pub gyro_x: f32,
    pub gyro_y: f32,
    pub gyro_z: f32,
    pub accel_x: f32,
    pub accel_y: f32,
    pub accel_z: f32,
    pub orient: Orientation,
    pub timestamp: u32,
    pub sample_index: u32,
}

impl Default for OrientationTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl OrientationTracker {
    pub fn new() -> Self {
        Self {
            gyro_x: 0.0,
            gyro_y: 0.0,
            gyro_z: 0.0,
            accel_x: 0.0,
            accel_y: 1.0,
            accel_z: 0.0,
            orient: Orientation::new(),
            timestamp: 0,
            sample_index: 0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        gx: f32,
        gy: f32,
        gz: f32,
        mut ax: f32,
        mut ay: f32,
        mut az: f32,
        accel_zero: &AccelNewZero,
        accel_zero_applied: bool,
        timestamp_us: u32,
    ) {
        self.gyro_x = gx;
        self.gyro_y = gy;
        self.gyro_z = gz;
        if !accel_zero_applied {
            ax -= accel_zero.accel_x;
            ay -= accel_zero.accel_y;
            az -= accel_zero.accel_z;
        }
        self.accel_x = ax;
        self.accel_y = ay;
        self.accel_z = az;
        self.sample_index = self.sample_index.wrapping_add(1);
        if self.sample_index <= 1 {
            self.timestamp = timestamp_us;
            return;
        }
        let mut delta_us = u64::from(timestamp_us);
        if delta_us < u64::from(self.timestamp) {
            delta_us += 1u64 << 32;
        }
        delta_us -= u64::from(self.timestamp);
        self.timestamp = timestamp_us;
        let beta = if self.sample_index < WARMUP_SAMPLES_COUNT {
            BETA_WARMUP
        } else {
            BETA_DEFAULT
        };
        self.orient.update(
            gx,
            gy,
            gz,
            ax,
            ay,
            az,
            beta,
            (delta_us as f32) / 1_000_000.0_f32,
        );
    }

    pub fn apply_to_controller_state(&self, state: &mut ProtocolControllerState) {
        state.gyro_x = self.gyro_x;
        state.gyro_y = self.gyro_y;
        state.gyro_z = self.gyro_z;
        state.accel_x = self.accel_x;
        state.accel_y = self.accel_y;
        state.accel_z = self.accel_z;
        // -90 deg rotation around X from Madgwick (promoted to f64 in C constants)
        let w = f64::from(self.orient.w);
        let x = f64::from(self.orient.x);
        let y = f64::from(self.orient.y);
        let z = f64::from(self.orient.z);
        state.orient_w = (COS_NEG_1_4_PI * w - SIN_NEG_1_4_PI * x) as f32;
        state.orient_x = (COS_NEG_1_4_PI * x + SIN_NEG_1_4_PI * w) as f32;
        state.orient_y = (COS_NEG_1_4_PI * y - SIN_NEG_1_4_PI * z) as f32;
        state.orient_z = (COS_NEG_1_4_PI * z + SIN_NEG_1_4_PI * y) as f32;
    }
}

/// Maps `ControllerState` into `ProtocolControllerState`, deduplicating motion batches and
/// resetting the orientation tracker after >100 ms gaps (`ChiakiBackend.cpp:598-626`).
#[derive(Debug, Clone, Default)]
pub struct ControllerProtocolMapper {
    orientation: OrientationTracker,
    accel_zero: AccelNewZero,
    last_motion_us: u64,
}

impl ControllerProtocolMapper {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets motion deduplication on console `MOTION_RESET` feedback (`ChiakiBackend.cpp:631`).
    pub fn reset_motion(&mut self) {
        self.last_motion_us = 0;
    }

    fn apply_motion(&mut self, gyro: [f32; 3], accel: [f32; 3], timestamp_us: u64) {
        if timestamp_us == 0
            || !gyro.iter().all(|v| v.is_finite())
            || !accel.iter().all(|v| v.is_finite())
        {
            return;
        }
        if self.last_motion_us != 0 && timestamp_us <= self.last_motion_us {
            return;
        }
        if self.last_motion_us == 0 || timestamp_us - self.last_motion_us > 100_000 {
            self.orientation = OrientationTracker::new();
            self.accel_zero = AccelNewZero::inactive(false);
        }
        self.orientation.update(
            gyro[0],
            gyro[1],
            gyro[2],
            accel[0],
            accel[1],
            accel[2],
            &self.accel_zero,
            false,
            timestamp_us as u32,
        );
        self.last_motion_us = timestamp_us;
    }

    pub fn map_state(&mut self, state: &ControllerState) -> ProtocolControllerState {
        let mut c = ProtocolControllerState::idle();
        const MAP: [(u32, u32); 16] = [
            (buttons::CROSS, protocol_buttons::CROSS),
            (buttons::CIRCLE, protocol_buttons::MOON),
            (buttons::SQUARE, protocol_buttons::BOX),
            (buttons::TRIANGLE, protocol_buttons::PYRAMID),
            (buttons::LEFT, protocol_buttons::DPAD_LEFT),
            (buttons::RIGHT, protocol_buttons::DPAD_RIGHT),
            (buttons::UP, protocol_buttons::DPAD_UP),
            (buttons::DOWN, protocol_buttons::DPAD_DOWN),
            (buttons::L1, protocol_buttons::L1),
            (buttons::R1, protocol_buttons::R1),
            (buttons::L3, protocol_buttons::L3),
            (buttons::R3, protocol_buttons::R3),
            (buttons::OPTIONS, protocol_buttons::OPTIONS),
            (buttons::SHARE, protocol_buttons::SHARE),
            (buttons::TOUCHPAD, protocol_buttons::TOUCHPAD),
            (buttons::PS, protocol_buttons::PS),
        ];
        for (semantic, target) in MAP {
            if (state.buttons & semantic) != 0 {
                c.buttons |= target;
            }
        }
        c.touches = state.touches;
        if state.motion_valid {
            let count = usize::from(state.motion_sample_count).min(state.motion_samples.len());
            for sample in &state.motion_samples[..count] {
                self.apply_motion(sample.gyro, sample.accel, sample.timestamp_us);
            }
            self.apply_motion(state.gyro, state.accel, state.motion_timestamp_us);
            self.orientation.apply_to_controller_state(&mut c);
        } else {
            self.last_motion_us = 0;
        }
        c.l2_state = state.l2;
        c.r2_state = state.r2;
        c.left_x = state.left_x;
        c.left_y = state.left_y;
        c.right_x = state.right_x;
        c.right_y = state.right_y;
        c
    }
}

// ---------------------------------------------------------------------------
// PS5 wire feedback packets (matching third_party/chiaki-ng/lib/src/feedback.c)
// ---------------------------------------------------------------------------

pub const FEEDBACK_STATE_V9_LEN: usize = 0x19;
pub const FEEDBACK_STATE_V12_LEN: usize = 0x1c;
pub const HISTORY_EVENT_MAX_LEN: usize = 0x5;

const GYRO_MIN: f32 = -30.0;
const GYRO_MAX: f32 = 30.0;
const ACCEL_MIN: f32 = -5.0;
const ACCEL_MAX: f32 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FeedbackState {
    pub gyro_x: f32,
    pub gyro_y: f32,
    pub gyro_z: f32,
    pub accel_x: f32,
    pub accel_y: f32,
    pub accel_z: f32,
    pub orient_x: f32,
    pub orient_y: f32,
    pub orient_z: f32,
    pub orient_w: f32,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
}

/// Compresses a unit quaternion `[x, y, z, w]` into 30 bits (`feedback.c:21-44`).
pub fn compress_quat(q: [f32; 4]) -> u32 {
    let mut largest_i = 0usize;
    for i in 1..4 {
        if f64::from(q[i]).abs() > f64::from(q[largest_i]).abs() {
            largest_i = i;
        }
    }
    let mut r: u32 = u32::from(f64::from(q[largest_i]) < 0.0) | ((largest_i as u32) << 1);
    let scale = f64::from(0x1ff as f32) / (2.0_f64 * FRAC_1_SQRT_2);
    for i in 0..3 {
        let qi = if i < largest_i { i } else { i + 1 };
        let mut v = q[qi];
        if f64::from(v) < -FRAC_1_SQRT_2 {
            v = (-FRAC_1_SQRT_2) as f32;
        }
        if f64::from(v) > FRAC_1_SQRT_2 {
            v = FRAC_1_SQRT_2 as f32;
        }
        v = (f64::from(v) + FRAC_1_SQRT_2) as f32;
        v = (f64::from(v) * scale) as f32;
        r |= (v as u32) << (3 + i * 9);
    }
    r
}

fn quantize_axis(value: f32, min: f32, max: f32) -> [u8; 2] {
    let v = (65_535.0_f32 * (value - min) / (max - min)) as u16;
    v.to_le_bytes()
}

/// Encodes a 25-byte v9 feedback state packet (`chiaki_feedback_state_format_v9`).
pub fn format_feedback_state_v9(state: &FeedbackState) -> [u8; FEEDBACK_STATE_V9_LEN] {
    let mut buf = [0u8; FEEDBACK_STATE_V9_LEN];
    buf[0x0] = 0xa0;
    buf[0x1..0x3].copy_from_slice(&quantize_axis(state.gyro_x, GYRO_MIN, GYRO_MAX));
    buf[0x3..0x5].copy_from_slice(&quantize_axis(state.gyro_y, GYRO_MIN, GYRO_MAX));
    buf[0x5..0x7].copy_from_slice(&quantize_axis(state.gyro_z, GYRO_MIN, GYRO_MAX));
    buf[0x7..0x9].copy_from_slice(&quantize_axis(state.accel_x, ACCEL_MIN, ACCEL_MAX));
    buf[0x9..0xb].copy_from_slice(&quantize_axis(state.accel_y, ACCEL_MIN, ACCEL_MAX));
    buf[0xb..0xd].copy_from_slice(&quantize_axis(state.accel_z, ACCEL_MIN, ACCEL_MAX));
    let qc = compress_quat([state.orient_x, state.orient_y, state.orient_z, state.orient_w]);
    buf[0xd..0x11].copy_from_slice(&qc.to_le_bytes());
    buf[0x11..0x13].copy_from_slice(&(state.left_x as u16).to_be_bytes());
    buf[0x13..0x15].copy_from_slice(&(state.left_y as u16).to_be_bytes());
    buf[0x15..0x17].copy_from_slice(&(state.right_x as u16).to_be_bytes());
    buf[0x17..0x19].copy_from_slice(&(state.right_y as u16).to_be_bytes());
    buf
}

/// Encodes a 28-byte PS5 v12 feedback state packet (`chiaki_feedback_state_format_v12`).
pub fn format_feedback_state_v12(state: &FeedbackState) -> [u8; FEEDBACK_STATE_V12_LEN] {
    let mut buf = [0u8; FEEDBACK_STATE_V12_LEN];
    let v9 = format_feedback_state_v9(state);
    buf[..FEEDBACK_STATE_V9_LEN].copy_from_slice(&v9);
    buf[0x19] = 0x00;
    buf[0x1a] = 0x00;
    buf[0x1b] = 0x01;
    buf
}

/// Single encoded PS5 feedback history event (2, 3, or 5 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FeedbackHistoryEvent {
    buf: [u8; HISTORY_EVENT_MAX_LEN],
    len: usize,
}

impl FeedbackHistoryEvent {
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Encodes a digital or analog button history event (`chiaki_feedback_history_event_set_button`).
    pub fn encode_button(button: u32, state: u8) -> Option<Self> {
        let mut buf = [0u8; HISTORY_EVENT_MAX_LEN];
        buf[0] = 0x80;
        let (code, has_third_byte) = match button {
            protocol_buttons::CROSS => (0x88, true),
            protocol_buttons::MOON => (0x89, true),
            protocol_buttons::BOX => (0x8a, true),
            protocol_buttons::PYRAMID => (0x8b, true),
            protocol_buttons::DPAD_LEFT => (0x82, true),
            protocol_buttons::DPAD_RIGHT => (0x83, true),
            protocol_buttons::DPAD_UP => (0x80, true),
            protocol_buttons::DPAD_DOWN => (0x81, true),
            protocol_buttons::L1 => (0x84, true),
            protocol_buttons::R1 => (0x85, true),
            protocol_buttons::ANALOG_L2 => (0x86, true),
            protocol_buttons::ANALOG_R2 => (0x87, true),
            protocol_buttons::L3 => (if state != 0 { 0xaf } else { 0x8f }, false),
            protocol_buttons::R3 => (if state != 0 { 0xb0 } else { 0x90 }, false),
            protocol_buttons::OPTIONS => (if state != 0 { 0xac } else { 0x8c }, false),
            protocol_buttons::SHARE => (if state != 0 { 0xad } else { 0x8d }, false),
            protocol_buttons::TOUCHPAD => (if state != 0 { 0xb1 } else { 0x91 }, false),
            protocol_buttons::PS => (if state != 0 { 0xae } else { 0x8e }, false),
            _ => return None,
        };
        buf[1] = code;
        let len = if has_third_byte {
            buf[2] = state;
            3
        } else {
            2
        };
        Some(Self { buf, len })
    }

    /// Encodes a 5-byte touchpad history event (`chiaki_feedback_history_event_set_touchpad`).
    pub fn encode_touchpad(down: bool, pointer_id: u8, x: u16, y: u16) -> Self {
        let buf = [
            if down { 0xd0 } else { 0xc0 },
            pointer_id & 0x7f,
            (x >> 4) as u8,
            (((x & 0x0f) << 4) as u8) | ((y >> 8) as u8),
            y as u8,
        ];
        Self { buf, len: 5 }
    }
}

/// Ring buffer of PS5 feedback history events (`ChiakiFeedbackHistoryBuffer`).
#[derive(Debug, Clone)]
pub struct FeedbackHistoryBuffer {
    events: Vec<FeedbackHistoryEvent>,
    begin: usize,
    len: usize,
}

impl FeedbackHistoryBuffer {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "FeedbackHistoryBuffer capacity must be > 0");
        Self {
            events: vec![FeedbackHistoryEvent::default(); capacity],
            begin: 0,
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Pushes an event to the front of the history ring (`chiaki_feedback_history_buffer_push`).
    pub fn push(&mut self, event: FeedbackHistoryEvent) {
        let cap = self.events.len();
        self.begin = (self.begin + cap - 1) % cap;
        self.len = (self.len + 1).min(cap);
        self.events[self.begin] = event;
    }

    /// Serializes all buffered events newest-first (`chiaki_feedback_history_buffer_format`).
    pub fn format(&self) -> Vec<u8> {
        let cap = self.events.len();
        let mut out = Vec::with_capacity(self.len * HISTORY_EVENT_MAX_LEN);
        for i in 0..self.len {
            let ev = &self.events[(self.begin + i) % cap];
            out.extend_from_slice(ev.as_bytes());
        }
        out
    }

    /// Serializes into a bounded slice, returning `None` if `dst` is too small.
    pub fn format_into(&self, dst: &mut [u8]) -> Option<usize> {
        let cap = self.events.len();
        let mut written = 0usize;
        for i in 0..self.len {
            let ev = &self.events[(self.begin + i) % cap];
            let bytes = ev.as_bytes();
            if written + bytes.len() > dst.len() {
                return None;
            }
            dst[written..written + bytes.len()].copy_from_slice(bytes);
            written += bytes.len();
        }
        Some(written)
    }

    fn record_buttons<F: FnMut(&Self)>(
        &mut self,
        prev: u32,
        now: u32,
        pressed: bool,
        recorded: &mut bool,
        on_push: &mut F,
    ) {
        for i in 0..protocol_buttons::DIGITAL_COUNT {
            let button_id = 1u32 << i;
            let p = (prev & button_id) != 0;
            let n = (now & button_id) != 0;
            if p == n || n != pressed {
                continue;
            }
            if let Some(ev) = FeedbackHistoryEvent::encode_button(button_id, if n { 0xff } else { 0 }) {
                self.push(ev);
                *recorded = true;
                on_push(self);
            }
        }
    }

    fn record_analog<F: FnMut(&Self)>(
        &mut self,
        button: u32,
        prev: u8,
        now: u8,
        recorded: &mut bool,
        on_push: &mut F,
    ) {
        if prev == now {
            return;
        }
        if let Some(ev) = FeedbackHistoryEvent::encode_button(button, now) {
            self.push(ev);
            *recorded = true;
            on_push(self);
        }
    }

    /// Records the diff from `prev` to `now` in PS5's required order:
    /// button releases -> touchpad changes -> button presses -> L2 -> R2.
    /// Invokes `on_push` after every single pushed event (`chiaki_feedback_history_buffer_record_state`).
    pub fn record_state<F: FnMut(&Self)>(
        &mut self,
        prev: &ProtocolControllerState,
        now: &ProtocolControllerState,
        mut on_push: F,
    ) -> bool {
        let mut recorded = false;
        self.record_buttons(prev.buttons, now.buttons, false, &mut recorded, &mut on_push);

        for i in 0..2 {
            let p = prev.touches[i];
            let n = now.touches[i];
            if p.id != n.id && p.id >= 0 {
                let ev = FeedbackHistoryEvent::encode_touchpad(false, p.id as u8, p.x, p.y);
                self.push(ev);
                recorded = true;
                on_push(self);
            } else if n.id >= 0 && (p.id != n.id || p.x != n.x || p.y != n.y) {
                let ev = FeedbackHistoryEvent::encode_touchpad(true, n.id as u8, n.x, n.y);
                self.push(ev);
                recorded = true;
                on_push(self);
            }
        }

        self.record_buttons(prev.buttons, now.buttons, true, &mut recorded, &mut on_push);
        self.record_analog(
            protocol_buttons::ANALOG_L2,
            prev.l2_state,
            now.l2_state,
            &mut recorded,
            &mut on_push,
        );
        self.record_analog(
            protocol_buttons::ANALOG_R2,
            prev.r2_state,
            now.r2_state,
            &mut recorded,
            &mut on_push,
        );
        recorded
    }
}
