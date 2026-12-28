//! Video and audio ingress queues with 256-frame / 64 MiB cap, staleness expiration,
//! IDR recovery, 64-byte FFmpeg padding enforcement, and PCM latency budget.
//! Mirrors `include/oviora/remoteplay/VideoIngress.h` and `src/remoteplay/VideoIngress.cpp`.

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;

use crate::annex_b::inspect_annex_b;
use crate::timeline::Sequence16Extender;
use crate::types::{Generation, HostTime, PcmBlock, SampleKind, VideoSample};

/// Queue memory and staleness bounds for `VideoIngress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueLimits {
    pub max_frames: usize,
    pub max_bytes: usize,
    pub max_config_bytes: usize,
    pub max_age_100ns: HostTime,
}

impl Default for QueueLimits {
    fn default() -> Self {
        Self {
            max_frames: 256,
            max_bytes: 64 * 1024 * 1024,
            max_config_bytes: 64 * 1024,
            max_age_100ns: 30_000_000, // 3 s
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressError {
    InvalidQueueLimits,
    InvalidGeneration,
    InvalidAudioBudget,
}

impl fmt::Display for IngressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidQueueLimits => write!(f, "Unsafe remote-play queue limits"),
            Self::InvalidGeneration => write!(f, "Generation zero is invalid"),
            Self::InvalidAudioBudget => write!(f, "Audio buffer must be 10..200 ms"),
        }
    }
}

impl std::error::Error for IngressError {}

impl QueueLimits {
    pub fn validate(&self) -> Result<(), IngressError> {
        if self.max_frames < 1
            || self.max_frames > 512
            || self.max_bytes < 1024
            || self.max_bytes > 128 * 1024 * 1024
            || self.max_config_bytes < 1
            || self.max_config_bytes > self.max_bytes
            || self.max_config_bytes > 1024 * 1024
            || self.max_age_100ns < 10_000
            || self.max_age_100ns > 50_000_000
        {
            return Err(IngressError::InvalidQueueLimits);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushStatus {
    Accepted,
    ConfigStored,
    WaitingForIdr,
    Malformed,
    WrongGeneration,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoQueueStats {
    pub access_units: u64,
    pub config_messages: u64,
    pub accepted: u64,
    pub consumed: u64,
    pub dropped: u64,
    pub rejected: u64,
    pub recoveries: u64,
    pub idr_requests: u64,
    pub depth: usize,
    pub bytes: usize,
    pub high_water_depth: usize,
    pub high_water_bytes: usize,
    pub waiting_for_idr: bool,
    pub epoch: u64,
}

impl Default for VideoQueueStats {
    fn default() -> Self {
        Self {
            access_units: 0,
            config_messages: 0,
            accepted: 0,
            consumed: 0,
            dropped: 0,
            rejected: 0,
            recoveries: 0,
            idr_requests: 0,
            depth: 0,
            bytes: 0,
            high_water_depth: 0,
            high_water_bytes: 0,
            waiting_for_idr: true,
            epoch: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedVideo {
    pub sample: VideoSample,
    /// Full configuration snapshot that must be fed before this AU when `Some`.
    pub config_before: Option<Arc<VideoSample>>,
    pub epoch: u64,
    pub reset_decoder: bool,
}

fn valid_ingress_resolution(width: u32, height: u32) -> bool {
    matches!(
        (width, height),
        (1280, 720) | (1920, 1080) | (960, 540) | (640, 360)
    )
}

/// Pure single-owner state machine for encoded video access-unit ingress.
/// Synchronization (`Mutex`/`Condvar`) stays at the thread/FFI boundary.
#[derive(Debug, Clone)]
pub struct VideoIngress {
    limits: QueueLimits,
    queue: VecDeque<QueuedVideo>,
    config: Option<Arc<VideoSample>>,
    generation: Generation,
    payload_bytes: usize,
    closed: bool,
    waiting: bool,
    pending_idr: bool,
    last_idr: HostTime,
    sequence: Sequence16Extender,
    stats: VideoQueueStats,
}

impl Default for VideoIngress {
    fn default() -> Self {
        Self::new(QueueLimits::default()).expect("default QueueLimits are valid")
    }
}

impl VideoIngress {
    pub fn new(limits: QueueLimits) -> Result<Self, IngressError> {
        limits.validate()?;
        Ok(Self {
            limits,
            queue: VecDeque::new(),
            config: None,
            generation: 0,
            payload_bytes: 0,
            closed: true,
            waiting: true,
            pending_idr: false,
            last_idr: -1,
            sequence: Sequence16Extender::new(),
            stats: VideoQueueStats::default(),
        })
    }

    pub fn begin(&mut self, generation: Generation) -> Result<(), IngressError> {
        if generation == 0 {
            return Err(IngressError::InvalidGeneration);
        }
        self.queue.clear();
        self.config = None;
        self.generation = generation;
        self.payload_bytes = 0;
        self.closed = false;
        self.waiting = true;
        self.pending_idr = false;
        self.last_idr = -1;
        self.sequence.reset();
        self.stats = VideoQueueStats::default();
        Ok(())
    }

    fn update_stats(&mut self) {
        self.stats.depth = self.queue.len();
        self.stats.bytes =
            self.payload_bytes + self.config.as_ref().map_or(0, |c| c.payload.len());
        self.stats.waiting_for_idr = self.waiting;
        self.stats.high_water_depth = self.stats.high_water_depth.max(self.stats.depth);
        self.stats.high_water_bytes = self.stats.high_water_bytes.max(self.stats.bytes);
    }

    fn recover(&mut self) {
        self.stats.dropped += self.queue.len() as u64;
        self.queue.clear();
        self.payload_bytes = 0;
        // Only one epoch increment per recovery episode; repeated P frames do not reset forever.
        if !self.waiting {
            self.stats.epoch += 1;
            self.stats.recoveries += 1;
        }
        self.waiting = true;
        self.pending_idr = true;
        self.update_stats();
    }

    fn expired(&self, now: HostTime) -> bool {
        self.queue.front().is_some_and(|front| {
            now < front.sample.arrival_100ns
                || now - front.sample.arrival_100ns > self.limits.max_age_100ns
        })
    }

    pub fn push(&mut self, sample: VideoSample, now: HostTime) -> PushStatus {
        if self.closed {
            return PushStatus::Closed;
        }
        if sample.generation != self.generation {
            return PushStatus::WrongGeneration;
        }
        if sample.payload.is_empty()
            || sample.arrival_100ns < 0
            || now < sample.arrival_100ns
            || !sample.payload.padding_is_zero()
            || sample.frames_lost < 0
            || !valid_ingress_resolution(sample.width, sample.height)
        {
            self.stats.rejected += 1;
            self.recover();
            return PushStatus::Malformed;
        }

        let nal = inspect_annex_b(sample.payload.bytes(), sample.codec);
        if !nal.valid {
            self.stats.rejected += 1;
            self.recover();
            return PushStatus::Malformed;
        }

        if sample.kind == SampleKind::CodecConfig {
            if !nal.has_config
                || nal.has_picture
                || sample.wire_frame_index.is_some()
                || sample.payload.len() > self.limits.max_config_bytes
            {
                self.stats.rejected += 1;
                self.recover();
                return PushStatus::Malformed;
            }
            self.stats.config_messages += 1;
            let same = self.config.as_ref().is_some_and(|c| {
                c.codec == sample.codec
                    && c.width == sample.width
                    && c.height == sample.height
                    && c.payload.bytes() == sample.payload.bytes()
            });
            if !same {
                self.recover();
                self.config = Some(Arc::new(sample));
            }
            self.update_stats();
            return PushStatus::ConfigStored;
        }

        if sample.kind != SampleKind::AccessUnit || !nal.has_picture {
            self.stats.rejected += 1;
            self.recover();
            return PushStatus::Malformed;
        }

        self.stats.access_units += 1;
        if let Some(wire_idx) = sample.wire_frame_index {
            let seq = self.sequence.observe(wire_idx);
            if !seq.accepted {
                self.stats.rejected += 1;
                return PushStatus::Malformed;
            }
        }

        if now - sample.arrival_100ns > self.limits.max_age_100ns {
            self.stats.dropped += 1;
            self.recover();
            return PushStatus::WaitingForIdr;
        }

        let config_matches = self.config.as_ref().is_some_and(|c| {
            sample.codec == c.codec && sample.width == c.width && sample.height == c.height
        });
        if !config_matches {
            self.stats.dropped += 1;
            self.recover();
            return PushStatus::WaitingForIdr;
        }

        let header_bytes = self.config.as_ref().expect("checked").payload.len();
        if sample.payload.len() > self.limits.max_bytes - header_bytes {
            self.stats.dropped += 1;
            self.recover();
            return PushStatus::WaitingForIdr;
        }

        if self.expired(now)
            || self.queue.len() >= self.limits.max_frames
            || self.payload_bytes > self.limits.max_bytes - header_bytes - sample.payload.len()
        {
            self.recover();
        }

        if self.waiting && !nal.idr && !sample.keyframe {
            self.stats.dropped += 1;
            self.pending_idr = true;
            return PushStatus::WaitingForIdr;
        }

        let reset = self.waiting;
        let payload_len = sample.payload.len();
        self.queue.push_back(QueuedVideo {
            sample,
            config_before: if reset { self.config.clone() } else { None },
            epoch: self.stats.epoch,
            reset_decoder: reset,
        });
        self.payload_bytes += payload_len;
        self.waiting = false;
        if reset {
            self.pending_idr = false;
        }
        self.stats.accepted += 1;
        self.update_stats();
        PushStatus::Accepted
    }

    pub fn try_pop(&mut self, now: HostTime) -> Option<QueuedVideo> {
        if self.closed {
            return None;
        }
        if self.expired(now) {
            self.recover();
            return None;
        }
        let out = self.queue.pop_front()?;
        self.payload_bytes -= out.sample.payload.len();
        self.stats.consumed += 1;
        self.update_stats();
        Some(out)
    }

    pub fn has_data(&self) -> bool {
        !self.closed && !self.queue.is_empty()
    }

    pub fn take_idr_request(&mut self, now: HostTime) -> bool {
        if self.closed
            || !self.pending_idr
            || now < 0
            || (self.last_idr >= 0 && (now < self.last_idr || now - self.last_idr < 5_000_000))
        {
            return false;
        }
        self.last_idr = now;
        self.pending_idr = false;
        self.stats.idr_requests += 1;
        true
    }

    pub fn require_keyframe(&mut self) {
        if !self.closed {
            self.recover();
        }
    }

    pub fn close(&mut self) {
        self.closed = true;
        self.queue.clear();
        self.config = None;
        self.payload_bytes = 0;
        self.pending_idr = false;
        self.update_stats();
    }

    pub fn stats(&self) -> VideoQueueStats {
        self.stats
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AudioQueueStats {
    pub accepted: u64,
    pub consumed: u64,
    pub dropped: u64,
    pub rejected: u64,
    pub buffered_ms: f64,
}

/// Pure single-owner state machine for decoded PCM audio ingress.
#[derive(Debug, Clone)]
pub struct AudioIngress {
    queue: VecDeque<PcmBlock>,
    generation: Generation,
    rate: u32,
    channels: u32,
    max_ms: u32,
    frames: usize,
    next_sample: u64,
    closed: bool,
    gap: bool,
    stats: AudioQueueStats,
}

impl Default for AudioIngress {
    fn default() -> Self {
        Self::new(100).expect("100 ms is valid")
    }
}

impl AudioIngress {
    pub fn new(max_buffered_ms: u32) -> Result<Self, IngressError> {
        if !(10..=200).contains(&max_buffered_ms) {
            return Err(IngressError::InvalidAudioBudget);
        }
        Ok(Self {
            queue: VecDeque::new(),
            generation: 0,
            rate: 0,
            channels: 0,
            max_ms: max_buffered_ms,
            frames: 0,
            next_sample: 0,
            closed: true,
            gap: false,
            stats: AudioQueueStats::default(),
        })
    }

    pub fn begin(&mut self, generation: Generation) -> Result<(), IngressError> {
        if generation == 0 {
            return Err(IngressError::InvalidGeneration);
        }
        self.generation = generation;
        self.rate = 0;
        self.channels = 0;
        self.frames = 0;
        self.next_sample = 0;
        self.closed = false;
        self.gap = true;
        self.queue.clear();
        self.stats = AudioQueueStats::default();
        Ok(())
    }

    pub fn push(&mut self, mut block: PcmBlock) -> bool {
        if self.closed || block.generation != self.generation {
            return false;
        }
        let block_frames = block.frames();
        if !block.valid()
            || block.arrival_100ns < 0
            || block.first_sample > u64::MAX - (block_frames as u64)
        {
            self.stats.rejected += 1;
            return false;
        }
        let budget = (block.rate as usize) * (self.max_ms as usize) / 1000;
        if block_frames > budget {
            self.stats.rejected += 1;
            self.gap = true;
            return false;
        }
        if self.rate != block.rate || self.channels != block.channels {
            self.stats.dropped += self.queue.len() as u64;
            self.queue.clear();
            self.frames = 0;
            self.rate = block.rate;
            self.channels = block.channels;
            self.next_sample = block.first_sample;
            self.gap = true;
        }
        if block.first_sample < self.next_sample {
            self.stats.rejected += 1;
            return false;
        }
        if block.first_sample != self.next_sample {
            self.gap = true;
        }
        while !self.queue.is_empty() && self.frames + block_frames > budget {
            if let Some(front) = self.queue.pop_front() {
                self.frames -= front.frames();
                self.stats.dropped += 1;
                self.gap = true;
            }
        }
        if self.gap
            && let Some(front) = self.queue.front_mut()
        {
            front.discontinuity = true;
        }
        block.discontinuity |= self.gap;
        self.gap = false;
        self.next_sample = block.first_sample + (block_frames as u64);
        self.frames += block_frames;
        self.queue.push_back(block);
        self.stats.accepted += 1;
        self.stats.buffered_ms = 1000.0 * (self.frames as f64) / f64::from(self.rate);
        true
    }

    pub fn try_pop(&mut self) -> Option<PcmBlock> {
        if self.closed {
            return None;
        }
        let out = self.queue.pop_front()?;
        self.frames -= out.frames();
        self.stats.consumed += 1;
        self.stats.buffered_ms = if self.rate > 0 {
            1000.0 * (self.frames as f64) / f64::from(self.rate)
        } else {
            0.0
        };
        Some(out)
    }

    pub fn close(&mut self) {
        self.closed = true;
        self.queue.clear();
        self.frames = 0;
        self.stats.buffered_ms = 0.0;
    }

    pub fn stats(&self) -> AudioQueueStats {
        self.stats
    }
}
