//! Controller state & history feedback codecs (`feedback.c`, `controller.c`, `feedbacksender.c`).
//!
//! Wire formats, button bitmasks, quaternion compression, and ordered diff recording are kept
//! consistent with `crates/oviora-remoteplay/src/ps5_packet.rs` and `third_party/chiaki-ng/lib/src/feedback.c`.

use std::collections::VecDeque;
use std::f64::consts::FRAC_1_SQRT_2;

/// Wire length of a v9 (PS4) feedback state payload (`CHIAKI_FEEDBACK_STATE_BUF_SIZE_V9`).
pub const FEEDBACK_STATE_V9_LEN: usize = 0x19;

/// Wire length of a v12 (PS5) feedback state payload (`CHIAKI_FEEDBACK_STATE_BUF_SIZE_V12`).
pub const FEEDBACK_STATE_V12_LEN: usize = 0x1c;

/// Maximum wire length of a feedback state payload (`CHIAKI_FEEDBACK_STATE_BUF_SIZE_MAX`).
pub const FEEDBACK_STATE_MAX_LEN: usize = 0x1c;

/// Maximum wire length of a single feedback history event (`CHIAKI_HISTORY_EVENT_SIZE_MAX`).
pub const HISTORY_EVENT_MAX_LEN: usize = 0x5;

/// Minimum interval between feedback state packets in ms (`FEEDBACK_STATE_TIMEOUT_MIN_MS`).
pub const FEEDBACK_STATE_TIMEOUT_MIN_MS: u64 = 8;

/// Maximum interval between periodic feedback state keep-alive packets in ms (`FEEDBACK_STATE_TIMEOUT_MAX_MS`).
pub const FEEDBACK_STATE_TIMEOUT_MAX_MS: u64 = 200;

/// History ring capacity in `ChiakiFeedbackSender` (`FEEDBACK_HISTORY_BUFFER_SIZE`).
pub const FEEDBACK_HISTORY_BUFFER_SIZE: usize = 0x10;

/// Number of most recent history events retained for repetition (`FEEDBACK_HISTORY_RESEND_EVENT_COUNT`).
pub const FEEDBACK_HISTORY_RESEND_EVENT_COUNT: usize = 0x8;

/// Maximum queued outgoing history packets (`CHIAKI_FEEDBACK_HISTORY_PACKET_QUEUE_SIZE`).
pub const FEEDBACK_HISTORY_PACKET_QUEUE_SIZE: usize = 0x40;

/// Tail resend schedule (ms after sending the newest history packet) from `feedbacksender.c:27`.
pub const FEEDBACK_HISTORY_TAIL_MS: [u64; 4] = [20, 50, 100, 200];

const GYRO_MIN: f32 = -30.0;
const GYRO_MAX: f32 = 30.0;
const ACCEL_MIN: f32 = -5.0;
const ACCEL_MAX: f32 = 5.0;

/// Protocol-level button bitmasks matching `ChiakiControllerButton` / `ChiakiControllerAnalogButton`
/// and `oviora_remoteplay::ps5_packet::protocol_buttons`.
pub mod controller_buttons {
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

/// Touch slot matching `ChiakiControllerTouch` (`id < 0` means released / inactive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerTouch {
    pub x: u16,
    pub y: u16,
    pub id: i8,
}

impl Default for ControllerTouch {
    fn default() -> Self {
        Self { x: 0, y: 0, id: -1 }
    }
}

/// Protocol-level controller state matching `ChiakiControllerState` (`controller.h`) and
/// `oviora_remoteplay::ps5_packet::ProtocolControllerState`.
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
    pub touches: [ControllerTouch; 2],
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
    /// Idle controller state (`chiaki_controller_state_set_idle`).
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
            touches: [ControllerTouch::default(); 2],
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

    /// Extracts the analog + IMU subset encoded in periodic feedback state packets.
    pub const fn to_feedback_state(&self) -> FeedbackState {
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

    /// Compares analog stick and motion fields within `1e-7` (`controller_state_equals_for_feedback_state`).
    pub fn equals_for_feedback_state(&self, other: &Self) -> bool {
        if self.left_x != other.left_x
            || self.left_y != other.left_y
            || self.right_x != other.right_x
            || self.right_y != other.right_y
        {
            return false;
        }
        let close = |a: f32, b: f32| !(a < b - 0.000_000_1_f32 || a > b + 0.000_000_1_f32);
        close(self.gyro_x, other.gyro_x)
            && close(self.gyro_y, other.gyro_y)
            && close(self.gyro_z, other.gyro_z)
            && close(self.accel_x, other.accel_x)
            && close(self.accel_y, other.accel_y)
            && close(self.accel_z, other.accel_z)
            && close(self.orient_x, other.orient_x)
            && close(self.orient_y, other.orient_y)
            && close(self.orient_z, other.orient_z)
            && close(self.orient_w, other.orient_w)
    }

    /// Full equality matching `chiaki_controller_state_equals` (released touches compare by id only).
    pub fn equals_protocol(&self, other: &Self) -> bool {
        self.buttons == other.buttons
            && self.l2_state == other.l2_state
            && self.r2_state == other.r2_state
            && self
                .touches
                .iter()
                .zip(other.touches.iter())
                .all(|(a, b)| a.id == b.id && (a.id < 0 || (a.x == b.x && a.y == b.y)))
            && self.equals_for_feedback_state(other)
    }
}

/// Analog sticks and IMU orientation state (`ChiakiFeedbackState`).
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

/// Compresses a unit quaternion `[x, y, z, w]` into 30 bits (`compress_quat` in `feedback.c:21-44`).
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
    // C casts the float straight to uint16_t; compilers convert through a 32-bit integer, so
    // out-of-range motion values wrap instead of saturating.
    let v = (65_535.0_f32 * (value - min) / (max - min)) as i32 as u16;
    v.to_le_bytes()
}

/// Formats a 25-byte v9 (PS4) feedback state payload (`chiaki_feedback_state_format_v9`).
pub fn format_feedback_state_v9(state: &FeedbackState) -> [u8; FEEDBACK_STATE_V9_LEN] {
    let mut buf = [0u8; FEEDBACK_STATE_V9_LEN];
    buf[0x0] = 0xa0;
    buf[0x1..0x3].copy_from_slice(&quantize_axis(state.gyro_x, GYRO_MIN, GYRO_MAX));
    buf[0x3..0x5].copy_from_slice(&quantize_axis(state.gyro_y, GYRO_MIN, GYRO_MAX));
    buf[0x5..0x7].copy_from_slice(&quantize_axis(state.gyro_z, GYRO_MIN, GYRO_MAX));
    buf[0x7..0x9].copy_from_slice(&quantize_axis(state.accel_x, ACCEL_MIN, ACCEL_MAX));
    buf[0x9..0xb].copy_from_slice(&quantize_axis(state.accel_y, ACCEL_MIN, ACCEL_MAX));
    buf[0xb..0xd].copy_from_slice(&quantize_axis(state.accel_z, ACCEL_MIN, ACCEL_MAX));
    let qc = compress_quat([
        state.orient_x,
        state.orient_y,
        state.orient_z,
        state.orient_w,
    ]);
    buf[0xd..0x11].copy_from_slice(&qc.to_le_bytes());
    buf[0x11..0x13].copy_from_slice(&(state.left_x as u16).to_be_bytes());
    buf[0x13..0x15].copy_from_slice(&(state.left_y as u16).to_be_bytes());
    buf[0x15..0x17].copy_from_slice(&(state.right_x as u16).to_be_bytes());
    buf[0x17..0x19].copy_from_slice(&(state.right_y as u16).to_be_bytes());
    buf
}

/// Formats a 28-byte v12 (PS5) feedback state payload (`chiaki_feedback_state_format_v12`).
pub fn format_feedback_state_v12(state: &FeedbackState) -> [u8; FEEDBACK_STATE_V12_LEN] {
    let mut buf = [0u8; FEEDBACK_STATE_V12_LEN];
    buf[..FEEDBACK_STATE_V9_LEN].copy_from_slice(&format_feedback_state_v9(state));
    buf[0x19] = 0x00;
    buf[0x1a] = 0x00;
    buf[0x1b] = 0x01;
    buf
}

/// Single encoded button or touchpad history event (`ChiakiFeedbackHistoryEvent`, 2/3/5 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FeedbackHistoryEvent {
    buf: [u8; HISTORY_EVENT_MAX_LEN],
    len: usize,
}

impl FeedbackHistoryEvent {
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Encodes a digital or analog button history event (`chiaki_feedback_history_event_set_button`).
    pub fn encode_button(button: u32, state: u8) -> Option<Self> {
        let mut buf = [0u8; HISTORY_EVENT_MAX_LEN];
        buf[0] = 0x80;
        let (code, has_third_byte) = match button {
            controller_buttons::CROSS => (0x88, true),
            controller_buttons::MOON => (0x89, true),
            controller_buttons::BOX => (0x8a, true),
            controller_buttons::PYRAMID => (0x8b, true),
            controller_buttons::DPAD_LEFT => (0x82, true),
            controller_buttons::DPAD_RIGHT => (0x83, true),
            controller_buttons::DPAD_UP => (0x80, true),
            controller_buttons::DPAD_DOWN => (0x81, true),
            controller_buttons::L1 => (0x84, true),
            controller_buttons::R1 => (0x85, true),
            controller_buttons::ANALOG_L2 => (0x86, true),
            controller_buttons::ANALOG_R2 => (0x87, true),
            controller_buttons::L3 => (if state != 0 { 0xaf } else { 0x8f }, false),
            controller_buttons::R3 => (if state != 0 { 0xb0 } else { 0x90 }, false),
            controller_buttons::OPTIONS => (if state != 0 { 0xac } else { 0x8c }, false),
            controller_buttons::SHARE => (if state != 0 { 0xad } else { 0x8d }, false),
            controller_buttons::TOUCHPAD => (if state != 0 { 0xb1 } else { 0x91 }, false),
            controller_buttons::PS => (if state != 0 { 0xae } else { 0x8e }, false),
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

/// Ring buffer of feedback history events (`ChiakiFeedbackHistoryBuffer`, newest-first).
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

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Caps the retained event count to `max_len` (used by `FeedbackSender` after flushing).
    pub fn truncate(&mut self, max_len: usize) {
        if self.len > max_len {
            self.len = max_len;
        }
    }

    /// Pushes an event to the front of the ring (`chiaki_feedback_history_buffer_push`).
    pub fn push(&mut self, event: FeedbackHistoryEvent) {
        let cap = self.events.len();
        self.begin = (self.begin + cap - 1) % cap;
        self.len = (self.len + 1).min(cap);
        self.events[self.begin] = event;
    }

    /// Formats all buffered events newest-first (`chiaki_feedback_history_buffer_format`).
    pub fn format(&self) -> Vec<u8> {
        let cap = self.events.len();
        let mut out = Vec::with_capacity(self.len * HISTORY_EVENT_MAX_LEN);
        for i in 0..self.len {
            out.extend_from_slice(self.events[(self.begin + i) % cap].as_bytes());
        }
        out
    }

    /// Formats into `dst`, returning `None` if `dst` is too small.
    pub fn format_into(&self, dst: &mut [u8]) -> Option<usize> {
        let cap = self.events.len();
        let mut written = 0usize;
        for i in 0..self.len {
            let bytes = self.events[(self.begin + i) % cap].as_bytes();
            if written + bytes.len() > dst.len() {
                return None;
            }
            dst[written..written + bytes.len()].copy_from_slice(bytes);
            written += bytes.len();
        }
        Some(written)
    }

    fn record_buttons<F: FnMut(&mut Self)>(
        &mut self,
        prev: u32,
        now: u32,
        pressed: bool,
        recorded: &mut bool,
        on_push: &mut F,
    ) {
        for i in 0..controller_buttons::DIGITAL_COUNT {
            let button_id = 1u32 << i;
            let p = (prev & button_id) != 0;
            let n = (now & button_id) != 0;
            if p == n || n != pressed {
                continue;
            }
            if let Some(ev) =
                FeedbackHistoryEvent::encode_button(button_id, if n { 0xff } else { 0 })
            {
                self.push(ev);
                *recorded = true;
                on_push(self);
            }
        }
    }

    fn record_analog<F: FnMut(&mut Self)>(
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

    /// Records the diff from `prev` to `now` in console-required order:
    /// button releases -> touchpad changes -> button presses -> L2 -> R2.
    ///
    /// Calls `on_push(self)` after each pushed event (`chiaki_feedback_history_buffer_record_state`).
    pub fn record_state<F: FnMut(&mut Self)>(
        &mut self,
        prev: &ProtocolControllerState,
        now: &ProtocolControllerState,
        mut on_push: F,
    ) -> bool {
        let mut recorded = false;
        self.record_buttons(
            prev.buttons,
            now.buttons,
            false,
            &mut recorded,
            &mut on_push,
        );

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
            controller_buttons::ANALOG_L2,
            prev.l2_state,
            now.l2_state,
            &mut recorded,
            &mut on_push,
        );
        self.record_analog(
            controller_buttons::ANALOG_R2,
            prev.r2_state,
            now.r2_state,
            &mut recorded,
            &mut on_push,
        );
        recorded
    }
}

/// Outgoing feedback action emitted by [`FeedbackSender`].
#[derive(Debug, Clone, PartialEq)]
pub enum FeedbackAction {
    State {
        seq_num: u16,
        state: FeedbackState,
    },
    History {
        seq_num: u16,
        event_count: u8,
        payload: Vec<u8>,
    },
}

#[derive(Debug, Clone)]
struct QueuedHistoryPacket {
    seq_num: u16,
    event_count: u8,
    payload: Vec<u8>,
}

/// Sans-IO feedback sender state machine (`ChiakiFeedbackSender`, `feedbacksender.c`).
#[derive(Debug, Clone)]
pub struct FeedbackSender {
    state_prev: ProtocolControllerState,
    history_prev: ProtocolControllerState,
    state_cur: ProtocolControllerState,
    state_changed: bool,
    state_seq_num: u16,
    last_state_sent_ms: Option<u64>,
    history_buf: FeedbackHistoryBuffer,
    history_seq_num: u16,
    history_queue: VecDeque<QueuedHistoryPacket>,
    history_last: Option<QueuedHistoryPacket>,
    history_last_sent_ms: u64,
    history_tail_resends: usize,
}

impl Default for FeedbackSender {
    fn default() -> Self {
        Self::new()
    }
}

impl FeedbackSender {
    pub fn new() -> Self {
        Self {
            state_prev: ProtocolControllerState::idle(),
            history_prev: ProtocolControllerState::idle(),
            state_cur: ProtocolControllerState::idle(),
            state_changed: false,
            state_seq_num: 0,
            last_state_sent_ms: None,
            history_buf: FeedbackHistoryBuffer::new(FEEDBACK_HISTORY_BUFFER_SIZE),
            history_seq_num: 0,
            history_queue: VecDeque::with_capacity(FEEDBACK_HISTORY_PACKET_QUEUE_SIZE),
            history_last: None,
            history_last_sent_ms: 0,
            history_tail_resends: FEEDBACK_HISTORY_TAIL_MS.len(),
        }
    }

    /// Updates the current controller state (`chiaki_feedback_sender_set_controller_state`),
    /// queuing one history packet per discrete button/touchpad/trigger change.
    pub fn set_controller_state(&mut self, state: ProtocolControllerState) {
        if self.state_cur.equals_protocol(&state) {
            return;
        }
        self.state_cur = state;
        let prev = self.history_prev;
        let history_seq = &mut self.history_seq_num;
        let history_queue = &mut self.history_queue;
        self.history_buf.record_state(&prev, &state, |buf| {
            *history_seq = history_seq.wrapping_add(1);
            let seq_num = history_seq.wrapping_sub(1);
            let event_count = buf.len() as u8;
            let payload = buf.format();
            if history_queue.len() >= FEEDBACK_HISTORY_PACKET_QUEUE_SIZE {
                history_queue.pop_front();
            }
            history_queue.push_back(QueuedHistoryPacket {
                seq_num,
                event_count,
                payload,
            });
            buf.truncate(FEEDBACK_HISTORY_RESEND_EVENT_COUNT);
        });
        self.history_prev = state;
        self.state_changed = true;
    }

    /// History packets waiting to be sent: `(seq_num, event_count, payload)`.
    pub fn queued_history(&self) -> Vec<(u16, u8, Vec<u8>)> {
        self.history_queue
            .iter()
            .map(|p| (p.seq_num, p.event_count, p.payload.clone()))
            .collect()
    }

    /// Sequence number the next history event takes.
    #[inline]
    pub const fn history_seq_num(&self) -> u16 {
        self.history_seq_num
    }

    /// Polls all ready feedback state and history packets at `now_ms` (`feedback_sender_thread_func`).
    pub fn poll_actions(&mut self, now_ms: u64) -> Vec<FeedbackAction> {
        let mut actions = Vec::new();
        let last_state_ms = *self.last_state_sent_ms.get_or_insert(now_ms);

        // Drain queued history packets + evaluate state packet on first pass.
        loop {
            let mut send_state = now_ms.saturating_sub(last_state_ms)
                >= FEEDBACK_STATE_TIMEOUT_MAX_MS
                && self.last_state_sent_ms == Some(last_state_ms);
            if self.state_changed {
                self.state_changed = false;
                send_state = !self.state_cur.equals_for_feedback_state(&self.state_prev);
            }

            if send_state {
                let seq_num = self.state_seq_num;
                self.state_seq_num = self.state_seq_num.wrapping_add(1);
                actions.push(FeedbackAction::State {
                    seq_num,
                    state: self.state_cur.to_feedback_state(),
                });
                self.state_prev = self.state_cur;
                self.last_state_sent_ms = Some(now_ms);
            }

            if let Some(pkt) = self.history_queue.pop_front() {
                actions.push(FeedbackAction::History {
                    seq_num: pkt.seq_num,
                    event_count: pkt.event_count,
                    payload: pkt.payload.clone(),
                });
                self.history_last = Some(pkt);
                self.history_last_sent_ms = now_ms;
                self.history_tail_resends = 0;
                if !self.history_queue.is_empty() {
                    continue;
                }
                break;
            }

            if let Some(last) = &self.history_last
                && self.history_tail_resends < FEEDBACK_HISTORY_TAIL_MS.len()
                && now_ms
                    >= self
                        .history_last_sent_ms
                        .saturating_add(FEEDBACK_HISTORY_TAIL_MS[self.history_tail_resends])
            {
                actions.push(FeedbackAction::History {
                    seq_num: last.seq_num,
                    event_count: last.event_count,
                    payload: last.payload.clone(),
                });
                self.history_tail_resends += 1;
            }
            break;
        }

        actions
    }

    /// Returns the next monotonic deadline in milliseconds for [`Self::poll_actions`].
    pub fn next_deadline_ms(&self, now_ms: u64) -> u64 {
        if !self.history_queue.is_empty() || self.state_changed {
            return now_ms;
        }
        let mut deadline = self
            .last_state_sent_ms
            .unwrap_or(now_ms)
            .saturating_add(FEEDBACK_STATE_TIMEOUT_MAX_MS);
        if self.history_last.is_some() && self.history_tail_resends < FEEDBACK_HISTORY_TAIL_MS.len()
        {
            let tail_due = self
                .history_last_sent_ms
                .saturating_add(FEEDBACK_HISTORY_TAIL_MS[self.history_tail_resends]);
            if tail_due < deadline {
                deadline = tail_due;
            }
        }
        deadline
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeedbackThreadPhase {
    NotStarted,
    WaitTop,
    Waiting(u64),
    Process,
}

/// The feedback sender thread (`feedback_sender_thread_func`) step by step in virtual time: the same
/// waits (whole milliseconds from the loop's clock reads), the same one-packet-per-pass order and
/// the same keep-alive clock, so the datagrams leave at the times the C thread sends them.
#[derive(Debug, Clone)]
pub struct FeedbackThread {
    sender: FeedbackSender,
    last_state_ms: u64,
    phase: FeedbackThreadPhase,
}

impl Default for FeedbackThread {
    fn default() -> Self {
        Self::new()
    }
}

impl FeedbackThread {
    /// `chiaki_feedback_sender_init`; the thread itself starts with [`Self::start`].
    pub fn new() -> Self {
        Self {
            sender: FeedbackSender::new(),
            last_state_ms: 0,
            phase: FeedbackThreadPhase::NotStarted,
        }
    }

    #[inline]
    pub const fn sender(&self) -> &FeedbackSender {
        &self.sender
    }

    /// `chiaki_feedback_sender_set_controller_state`: records history and wakes the thread.
    pub fn set_controller_state(
        &mut self,
        state: ProtocolControllerState,
        now_us: u64,
    ) -> Vec<FeedbackAction> {
        self.sender.set_controller_state(state);
        self.poll(now_us)
    }

    /// The thread starts running: takes its first clock reading and enters its loop.
    pub fn start(&mut self, now_us: u64) -> Vec<FeedbackAction> {
        if self.phase != FeedbackThreadPhase::NotStarted {
            return Vec::new();
        }
        self.last_state_ms = now_us / 1000;
        self.phase = FeedbackThreadPhase::WaitTop;
        self.poll(now_us)
    }

    /// Runs the thread up to its next wait at `now_us` (when its wait ended or it was signaled).
    pub fn poll(&mut self, now_us: u64) -> Vec<FeedbackAction> {
        let mut out = Vec::new();
        let now_ms = now_us / 1000;
        loop {
            match self.phase {
                FeedbackThreadPhase::NotStarted => return out,
                FeedbackThreadPhase::WaitTop => {
                    if !self.sender.history_queue.is_empty() {
                        self.phase = FeedbackThreadPhase::Process;
                        continue;
                    }
                    let since = now_ms.wrapping_sub(self.last_state_ms);
                    let mut timeout = if since < FEEDBACK_STATE_TIMEOUT_MAX_MS {
                        FEEDBACK_STATE_TIMEOUT_MAX_MS - since
                    } else {
                        FEEDBACK_STATE_TIMEOUT_MAX_MS
                    };
                    if self.sender.history_tail_resends < FEEDBACK_HISTORY_TAIL_MS.len() {
                        let due = self.sender.history_last_sent_ms
                            + FEEDBACK_HISTORY_TAIL_MS[self.sender.history_tail_resends];
                        timeout = timeout.min(due.saturating_sub(now_ms));
                    }
                    if self.sender.state_changed || timeout == 0 {
                        self.phase = FeedbackThreadPhase::Process;
                        continue;
                    }
                    self.phase = FeedbackThreadPhase::Waiting(now_us + timeout * 1000);
                    return out;
                }
                FeedbackThreadPhase::Waiting(deadline) => {
                    if self.sender.state_changed || now_us >= deadline {
                        self.phase = FeedbackThreadPhase::Process;
                        continue;
                    }
                    return out;
                }
                FeedbackThreadPhase::Process => {
                    self.process(now_ms, &mut out);
                    self.phase = FeedbackThreadPhase::WaitTop;
                }
            }
        }
    }

    /// When the thread's current wait ends.
    pub fn next_wake_us(&self) -> Option<u64> {
        match self.phase {
            FeedbackThreadPhase::Waiting(t) => Some(t),
            _ => None,
        }
    }

    /// One pass of the loop body after the wait.
    fn process(&mut self, now_ms: u64, out: &mut Vec<FeedbackAction>) {
        let s = &mut self.sender;
        let mut send_state =
            now_ms.wrapping_sub(self.last_state_ms) >= FEEDBACK_STATE_TIMEOUT_MAX_MS;
        let state_now = s.state_cur;
        if s.state_changed {
            s.state_changed = false;
            send_state = !state_now.equals_for_feedback_state(&s.state_prev);
        }
        let mut history = None;
        if let Some(pkt) = s.history_queue.pop_front() {
            history = Some(FeedbackAction::History {
                seq_num: pkt.seq_num,
                event_count: pkt.event_count,
                payload: pkt.payload.clone(),
            });
            s.history_last = Some(pkt);
            s.history_last_sent_ms = now_ms;
            s.history_tail_resends = 0;
        } else if let Some(last) = &s.history_last
            && s.history_tail_resends < FEEDBACK_HISTORY_TAIL_MS.len()
            && now_ms >= s.history_last_sent_ms + FEEDBACK_HISTORY_TAIL_MS[s.history_tail_resends]
        {
            history = Some(FeedbackAction::History {
                seq_num: last.seq_num,
                event_count: last.event_count,
                payload: last.payload.clone(),
            });
            s.history_tail_resends += 1;
        }
        if send_state {
            let seq_num = s.state_seq_num;
            s.state_seq_num = s.state_seq_num.wrapping_add(1);
            out.push(FeedbackAction::State {
                seq_num,
                state: state_now.to_feedback_state(),
            });
        }
        if let Some(h) = history {
            out.push(h);
        }
        if send_state {
            s.state_prev = state_now;
            self.last_state_ms = now_ms;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_sender_emits_tail_resends_and_periodic_state() {
        let mut sender = FeedbackSender::new();
        assert!(sender.poll_actions(1000).is_empty());

        let mut st = ProtocolControllerState::idle();
        st.buttons = controller_buttons::CROSS;
        st.left_x = 12345;
        sender.set_controller_state(st);

        let a0 = sender.poll_actions(1010);
        assert_eq!(a0.len(), 2);
        assert!(matches!(a0[0], FeedbackAction::State { seq_num: 0, .. }));
        assert!(matches!(
            a0[1],
            FeedbackAction::History {
                seq_num: 0,
                event_count: 1,
                ..
            }
        ));

        // Tail resends at +20, +50, +100, +200 ms.
        for &offset in &FEEDBACK_HISTORY_TAIL_MS {
            let acts = sender.poll_actions(1010 + offset);
            assert!(acts.iter().any(|a| matches!(
                a,
                FeedbackAction::History {
                    seq_num: 0,
                    event_count: 1,
                    ..
                }
            )));
        }
        // No more tail resends after 4th.
        let acts = sender.poll_actions(1250);
        assert!(
            !acts
                .iter()
                .any(|a| matches!(a, FeedbackAction::History { .. }))
        );
    }
}
