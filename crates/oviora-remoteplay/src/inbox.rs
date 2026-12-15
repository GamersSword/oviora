//! Session callback inbox state machine, generation fencing, and 1-second rolling telemetry.
//! Mirrors `include/oviora/remoteplay/SessionInbox.h` and `src/remoteplay/SessionInbox.cpp`,
//! taking explicit `now: HostTime` timestamps so the logic is deterministic and lock-free.

use std::collections::VecDeque;
use std::fmt;

use crate::ingress::{
    AudioIngress, AudioQueueStats, IngressError, PushStatus, QueueLimits, QueuedVideo,
    VideoIngress, VideoQueueStats,
};
use crate::types::{
    Generation, HostTime, PcmBlock, SampleKind, SessionState, VideoProfile, VideoSample,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboxError {
    InvalidLimits(IngressError),
    NegativeOrigin,
    NotIdle,
    GenerationExhausted,
    StillAccepting,
}

impl fmt::Display for InboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLimits(e) => write!(f, "{e}"),
            Self::NegativeOrigin => write!(f, "Negative local clock origin"),
            Self::NotIdle => write!(f, "Stop and join previous backend before a new session"),
            Self::GenerationExhausted => write!(f, "Session generation exhausted"),
            Self::StillAccepting => write!(f, "Invalidate before join/finishStop"),
        }
    }
}

impl std::error::Error for InboxError {}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SessionSnapshot {
    pub generation: Generation,
    pub state: SessionState,
    pub common_origin_100ns: HostTime,
    pub stale_callbacks: u64,
    pub error_code: i32,
    pub video: VideoQueueStats,
    pub audio: AudioQueueStats,
    pub last_video_100ns: HostTime,
    pub last_audio_100ns: HostTime,
    pub decode_started_100ns: HostTime,
    pub last_decoded_100ns: HostTime,
    pub decoded_frames: u64,
    pub received_bytes: u64,
    pub frames_lost: u64,
    pub reference_recovery_events: u64,
    pub received_fps: f64,
    pub decoded_fps: f64,
    pub video_mbps: f64,
    pub decode_mean_ms: Option<f64>,
    pub decode_p95_ms: Option<f64>,
    pub ingress_wait_mean_ms: Option<f64>,
    pub rates_ready: bool,
    pub hardware_decode: bool,
    pub decode_fallback: bool,
    pub decode_confirmed: bool,
    pub requested_profile: VideoProfile,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct TimedSample {
    time: HostTime,
    value: f64,
}

fn push_window_sample(q: &mut VecDeque<TimedSample>, now: HostTime, value: f64) {
    while let Some(front) = q.front() {
        if q.len() >= 4096 || front.time <= now - 10_000_000 {
            q.pop_front();
        } else {
            break;
        }
    }
    q.push_back(TimedSample { time: now, value });
}

fn aggregate_window(
    q: &VecDeque<TimedSample>,
    now: HostTime,
    compute_p95: bool,
) -> (Option<f64>, Option<f64>) {
    let mut values = Vec::new();
    let mut sum = 0.0_f64;
    for s in q {
        if s.time > now - 10_000_000 {
            values.push(s.value);
            sum += s.value;
        }
    }
    if values.is_empty() {
        return (None, None);
    }
    let mean = sum / (values.len() as f64);
    let p95 = if compute_p95 {
        values.sort_by(f64::total_cmp);
        let idx = (values.len() * 95).div_ceil(100) - 1;
        Some(values[idx])
    } else {
        None
    };
    (Some(mean), p95)
}

/// Pure, lock-free state machine mirroring `SessionInbox` (`SessionInbox.cpp`).
///
/// The C++ `SessionInbox::Token` weak-pointer lifetime guard and `std::mutex` remain at the
/// threading/FFI boundary; all state transitions, generation checks, queues, and rolling rate
/// calculations live here.
#[derive(Debug, Clone)]
pub struct SessionInbox {
    generation: Generation,
    state: SessionState,
    origin: HostTime,
    accepting: bool,
    stale: u64,
    error: i32,
    video: VideoIngress,
    audio: AudioIngress,
    last_video: HostTime,
    last_audio: HostTime,
    decode_start: HostTime,
    last_decoded: HostTime,
    decoded_frames: u64,
    received_bytes: u64,
    frames_lost: u64,
    reference_recovery_events: u64,
    hardware_decode: bool,
    decode_fallback: bool,
    decode_confirmed: bool,
    requested_profile: VideoProfile,
    received: VecDeque<TimedSample>,
    decoded: VecDeque<TimedSample>,
    decode_times: VecDeque<TimedSample>,
    ingress_wait: VecDeque<TimedSample>,
}

impl Default for SessionInbox {
    fn default() -> Self {
        Self::new(QueueLimits::default()).expect("default QueueLimits are valid")
    }
}

impl SessionInbox {
    pub fn new(limits: QueueLimits) -> Result<Self, InboxError> {
        let video = VideoIngress::new(limits).map_err(InboxError::InvalidLimits)?;
        Ok(Self {
            generation: 0,
            state: SessionState::Idle,
            origin: 0,
            accepting: false,
            stale: 0,
            error: 0,
            video,
            audio: AudioIngress::default(),
            last_video: 0,
            last_audio: 0,
            decode_start: 0,
            last_decoded: 0,
            decoded_frames: 0,
            received_bytes: 0,
            frames_lost: 0,
            reference_recovery_events: 0,
            hardware_decode: false,
            decode_fallback: false,
            decode_confirmed: false,
            requested_profile: VideoProfile::default(),
            received: VecDeque::new(),
            decoded: VecDeque::new(),
            decode_times: VecDeque::new(),
            ingress_wait: VecDeque::new(),
        })
    }

    fn current(&mut self, generation: Generation) -> bool {
        if !self.accepting || generation != self.generation {
            self.stale += 1;
            return false;
        }
        true
    }

    pub fn begin(&mut self, common_origin: HostTime) -> Result<Generation, InboxError> {
        if common_origin < 0 {
            return Err(InboxError::NegativeOrigin);
        }
        if self.state != SessionState::Idle {
            return Err(InboxError::NotIdle);
        }
        if self.generation == Generation::MAX {
            return Err(InboxError::GenerationExhausted);
        }
        self.generation += 1;
        self.video
            .begin(self.generation)
            .expect("generation is non-zero");
        self.audio
            .begin(self.generation)
            .expect("generation is non-zero");
        self.origin = common_origin;
        self.state = SessionState::Connecting;
        self.accepting = true;
        self.error = 0;
        self.last_video = 0;
        self.last_audio = 0;
        self.decode_start = 0;
        self.last_decoded = 0;
        self.decoded_frames = 0;
        self.received_bytes = 0;
        self.frames_lost = 0;
        self.reference_recovery_events = 0;
        self.hardware_decode = false;
        self.decode_fallback = false;
        self.decode_confirmed = false;
        self.received.clear();
        self.decoded.clear();
        self.decode_times.clear();
        self.ingress_wait.clear();
        Ok(self.generation)
    }

    pub fn invalidate(&mut self) {
        self.accepting = false;
        if self.state != SessionState::Idle {
            self.state = SessionState::Stopping;
        }
        self.video.close();
        self.audio.close();
    }

    pub fn finish_stop(&mut self) -> Result<(), InboxError> {
        if self.accepting {
            return Err(InboxError::StillAccepting);
        }
        self.state = SessionState::Idle;
        Ok(())
    }

    pub fn is_current(&self, generation: Generation) -> bool {
        self.accepting && self.generation == generation
    }

    pub fn decoded_frame_ready(&mut self, generation: Generation) -> bool {
        if !self.accepting
            || self.generation != generation
            || (self.state != SessionState::WaitingFirstFrame
                && self.state != SessionState::Streaming)
        {
            return false;
        }
        self.state = SessionState::Streaming;
        true
    }

    pub fn try_video(&mut self, now: HostTime) -> Option<QueuedVideo> {
        if !self.accepting {
            return None;
        }
        self.video.try_pop(now)
    }

    pub fn try_audio(&mut self) -> Option<PcmBlock> {
        if !self.accepting {
            return None;
        }
        self.audio.try_pop()
    }

    pub fn take_idr_request(&mut self, now: HostTime) -> bool {
        self.accepting && self.video.take_idr_request(now)
    }

    pub fn decode_failed(&mut self, generation: Generation) {
        if self.accepting && self.generation == generation {
            self.video.require_keyframe();
        }
    }

    pub fn decode_started(&mut self, now: HostTime, arrival: HostTime) {
        self.decode_start = now;
        if arrival > 0 && now >= arrival {
            push_window_sample(&mut self.ingress_wait, now, ((now - arrival) as f64) / 10_000.0);
        }
    }

    pub fn decode_finished(&mut self, now: HostTime) {
        if self.decode_start > 0 && now >= self.decode_start {
            push_window_sample(
                &mut self.decode_times,
                now,
                ((now - self.decode_start) as f64) / 10_000.0,
            );
        }
        self.decode_start = 0;
    }

    pub fn frame_decoded(&mut self, now: HostTime) {
        self.last_decoded = now;
        self.decoded_frames += 1;
        push_window_sample(&mut self.decoded, now, 1.0);
    }

    pub fn decoder_backend(&mut self, hardware: bool, fallback: bool) {
        self.hardware_decode = hardware;
        self.decode_fallback = fallback;
        self.decode_confirmed = true;
    }

    pub fn stream_profile(&mut self, profile: VideoProfile) {
        self.requested_profile = profile;
    }

    /// Mirrors `SessionInbox::Token::video(sample)` with explicit callback timestamp `now`.
    pub fn push_video(
        &mut self,
        token_generation: Generation,
        sample: VideoSample,
        now: HostTime,
    ) -> bool {
        if !self.current(token_generation) {
            return false;
        }
        if sample.generation != token_generation {
            return false;
        }
        if sample.kind == SampleKind::AccessUnit {
            self.last_video = now;
            let bytes = sample.payload.len();
            self.received_bytes += bytes as u64;
            self.frames_lost += sample.frames_lost.max(0) as u64;
            if sample.reference_recovered {
                self.reference_recovery_events += 1;
            }
            push_window_sample(&mut self.received, self.last_video, bytes as f64);
        }
        let status = self.video.push(sample, now);
        matches!(status, PushStatus::Accepted | PushStatus::ConfigStored)
    }

    /// Mirrors `SessionInbox::Token::audio(block)` with explicit callback timestamp `now`.
    pub fn push_audio(
        &mut self,
        token_generation: Generation,
        block: PcmBlock,
        now: HostTime,
    ) -> bool {
        if !self.current(token_generation) || block.generation != token_generation {
            return false;
        }
        self.last_audio = now;
        self.audio.push(block)
    }

    /// Mirrors `SessionInbox::Token::connected()`.
    pub fn on_connected(&mut self, token_generation: Generation) {
        if !self.current(token_generation) {
            return;
        }
        if self.state == SessionState::Connecting || self.state == SessionState::LoginPinRequired {
            self.state = SessionState::WaitingFirstFrame;
        }
    }

    /// Mirrors `SessionInbox::Token::loginPinRequired()`.
    pub fn on_login_pin_required(&mut self, token_generation: Generation) {
        if self.current(token_generation) {
            self.state = SessionState::LoginPinRequired;
        }
    }

    /// Mirrors `SessionInbox::Token::failed(code)`.
    pub fn on_failed(&mut self, token_generation: Generation, code: i32) {
        if !self.current(token_generation) {
            return;
        }
        self.error = code;
        self.state = SessionState::Failed;
        self.accepting = false;
        self.video.close();
        self.audio.close();
    }

    pub fn quick_snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            generation: self.generation,
            state: self.state,
            common_origin_100ns: self.origin,
            stale_callbacks: self.stale,
            error_code: self.error,
            video: self.video.stats(),
            audio: self.audio.stats(),
            last_video_100ns: self.last_video,
            last_audio_100ns: self.last_audio,
            decode_started_100ns: self.decode_start,
            last_decoded_100ns: self.last_decoded,
            decoded_frames: self.decoded_frames,
            received_bytes: self.received_bytes,
            frames_lost: self.frames_lost,
            reference_recovery_events: self.reference_recovery_events,
            received_fps: 0.0,
            decoded_fps: 0.0,
            video_mbps: 0.0,
            decode_mean_ms: None,
            decode_p95_ms: None,
            ingress_wait_mean_ms: None,
            rates_ready: false,
            hardware_decode: self.hardware_decode,
            decode_fallback: self.decode_fallback,
            decode_confirmed: self.decode_confirmed,
            requested_profile: self.requested_profile,
        }
    }

    /// Full snapshot with 1-second rolling rates and p95 decode latency at `now`.
    pub fn snapshot(&self, now: HostTime) -> SessionSnapshot {
        let mut result = self.quick_snapshot();
        result.rates_ready = now - self.origin >= 10_000_000;
        for v in &self.received {
            if v.time > now - 10_000_000 {
                result.received_fps += 1.0;
                result.video_mbps += v.value * 8.0 / 1_000_000.0;
            }
        }
        for v in &self.decoded {
            if v.time > now - 10_000_000 {
                result.decoded_fps += 1.0;
            }
        }
        let (decode_mean, decode_p95) = aggregate_window(&self.decode_times, now, true);
        let (wait_mean, _) = aggregate_window(&self.ingress_wait, now, false);
        result.decode_mean_ms = decode_mean;
        result.decode_p95_ms = decode_p95;
        result.ingress_wait_mean_ms = wait_mean;
        result
    }
}
