//! Sequence number unwrapping and shared audio/video playback timeline with lower-envelope PLL.
//! Mirrors `include/oviora/remoteplay/Timeline.h` and `src/remoteplay/Timeline.cpp`,
//! including the 2026-11-26 >250 ms phase reset fix that prevents 1.5 s audio lag under packet loss.

use std::collections::VecDeque;
use std::fmt;

use crate::types::{HostTime, TimestampProvenance};

/// Result of observing a 16-bit wrapping frame sequence number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SequenceResult {
    pub value: u64,
    pub accepted: bool,
    pub first: bool,
    pub gap: u32,
}

/// Unwraps monotonic 16-bit wire frame indices into 64-bit counters, rejecting
/// duplicates and backward jumps (`delta == 0 || delta >= 0x8000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sequence16Extender {
    initialized: bool,
    previous: u16,
    extended: u64,
}

impl Sequence16Extender {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe(&mut self, n: u16) -> SequenceResult {
        if !self.initialized {
            self.initialized = true;
            self.previous = n;
            self.extended = u64::from(n);
            return SequenceResult {
                value: self.extended,
                accepted: true,
                first: true,
                gap: 0,
            };
        }
        let delta = n.wrapping_sub(self.previous);
        if delta == 0 || delta >= 0x8000 {
            return SequenceResult {
                value: self.extended,
                accepted: false,
                first: false,
                gap: 0,
            };
        }
        if self.extended > u64::MAX - u64::from(delta) {
            return SequenceResult::default();
        }
        self.extended += u64::from(delta);
        self.previous = n;
        SequenceResult {
            value: self.extended,
            accepted: true,
            first: false,
            gap: u32::from(delta - 1),
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EstimatedStamp {
    pub pts_100ns: i64,
    pub duration_100ns: i64,
    pub discontinuity: bool,
    pub provenance: TimestampProvenance,
}

impl Default for EstimatedStamp {
    fn default() -> Self {
        Self {
            pts_100ns: 0,
            duration_100ns: 0,
            discontinuity: false,
            provenance: TimestampProvenance::LocalEstimated,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidClockConfig;

impl fmt::Display for InvalidClockConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Invalid local clock origin/rate")
    }
}

impl std::error::Error for InvalidClockConfig {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PhaseSample {
    arrival: HostTime,
    error: i64,
}

fn rescale(n: u64, den: u32) -> Option<i64> {
    if den == 0 {
        return None;
    }
    let den64 = u64::from(den);
    let max = i64::MAX as u64;
    let whole = n / den64;
    let rem = n % den64;
    if whole > max / 10_000_000 {
        return None;
    }
    let a = whole * 10_000_000;
    let b = rem * 10_000_000 / den64;
    if a > max - b {
        return None;
    }
    Some((a + b) as i64)
}

/// Shared local origin clock for audio and video with bounded lower-envelope PLL.
///
/// Mirrors `RemotePlayClock` in `Timeline.cpp`.
#[derive(Debug, Clone, Default)]
pub struct RemotePlayClock {
    origin: HostTime,
    video_anchor: HostTime,
    last_arrival: HostTime,
    phase_window: VecDeque<PhaseSample>,
    phase: i64,
    last_pts: i64,
    first_index: u64,
    last_index: u64,
    fps: u32,
    anchored: bool,
}

impl RemotePlayClock {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self, common_origin: HostTime, fps: u32) -> Result<(), InvalidClockConfig> {
        if common_origin < 0 || (fps != 30 && fps != 60) {
            return Err(InvalidClockConfig);
        }
        *self = Self::default();
        self.origin = common_origin;
        self.fps = fps;
        Ok(())
    }

    pub fn video(&mut self, index: u64, arrival: HostTime) -> Option<EstimatedStamp> {
        if self.fps == 0 || arrival < self.origin {
            return None;
        }
        if self.anchored && (index <= self.last_index || arrival < self.last_arrival) {
            return None;
        }
        let mut gap = false;
        if !self.anchored {
            self.video_anchor = arrival - self.origin;
            self.first_index = index;
            self.anchored = true;
        } else if arrival - self.last_arrival > 2_000_000
            || index - self.last_index > u64::from(self.fps / 2)
        {
            self.video_anchor = arrival - self.origin;
            self.first_index = index;
            gap = true;
            self.phase_window.clear();
            self.phase = 0;
        }

        let delta = rescale(index - self.first_index, self.fps)?;
        if self.video_anchor > i64::MAX - delta {
            return None;
        }
        let nominal = self.video_anchor + delta;
        let error = (arrival - self.origin) - nominal;

        while let Some(front) = self.phase_window.front() {
            if front.arrival <= arrival - 10_000_000 {
                self.phase_window.pop_front();
            } else {
                break;
            }
        }
        while let Some(back) = self.phase_window.back() {
            if back.error >= error {
                self.phase_window.pop_back();
            } else {
                break;
            }
        }
        self.phase_window.push_back(PhaseSample { arrival, error });

        let step = 10_000_000 / i64::from(self.fps);
        let min_error = self.phase_window.front().expect("just pushed").error;
        let lag = min_error - self.phase;

        // 2026-11-26 fix: if even the least-late frame of the last second is >250 ms off the
        // estimate (e.g. heavy packet loss lowered console output cadence), re-anchor from this
        // frame rather than letting audio drift 1.5 s behind video while 0.5% slew catches up.
        if !gap && index != self.first_index && lag.unsigned_abs() > 2_500_000 {
            self.video_anchor = arrival - self.origin;
            self.first_index = index;
            self.phase_window.clear();
            self.phase = 0;
            self.last_arrival = arrival;
            self.last_index = index;
            self.last_pts = self.video_anchor;
            return Some(EstimatedStamp {
                pts_100ns: self.video_anchor,
                duration_100ns: step,
                discontinuity: true,
                provenance: TimestampProvenance::LocalEstimated,
            });
        }

        // Normal 0.5% slew; >100 ms sustained offset slews up to half a frame per frame.
        let max_slew = if lag.unsigned_abs() > 1_000_000 {
            step / 2
        } else {
            step / 200
        };
        self.phase += lag.clamp(-max_slew, max_slew);
        if self.phase > 0 && nominal > i64::MAX - self.phase {
            return None;
        }
        let mut pts = nominal + self.phase;
        if index != self.first_index && !gap {
            pts = pts.max(self.last_pts + 1);
        }
        self.last_arrival = arrival;
        self.last_index = index;
        self.last_pts = pts;
        Some(EstimatedStamp {
            pts_100ns: pts,
            duration_100ns: step,
            discontinuity: gap,
            provenance: TimestampProvenance::LocalEstimated,
        })
    }

    pub fn audio_pts(&self, first_sample: u64, rate: u32, audio_start: HostTime) -> Option<i64> {
        if self.fps == 0 || audio_start < self.origin || !(8_000..=192_000).contains(&rate) {
            return None;
        }
        let delta = rescale(first_sample, rate)?;
        let base = audio_start - self.origin;
        if base > i64::MAX - delta {
            return None;
        }
        Some(base + delta)
    }
}
