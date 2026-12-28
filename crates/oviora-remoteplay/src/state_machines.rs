//! Pure header-only remoteplay state machines:
//! - `InputGate` (`InputGate.h`)
//! - `StreamRecovery` (`StreamRecovery.h`)
//! - `PacketPump` (`PacketPump.h`)
//! - `LatestMailbox` (`LatestMailbox.h`)

use std::fmt;

use crate::types::{ControllerState, Generation, HostTime, buttons};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZeroGenerationError;

impl fmt::Display for ZeroGenerationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Generation zero is invalid")
    }
}

impl std::error::Error for ZeroGenerationError {}

/// Focus and 100 ms staleness gate for controller input (`InputGate.h`).
#[derive(Debug, Clone, Default)]
pub struct InputGate {
    generation: Generation,
    focused: bool,
    state: ControllerState,
    stamp: HostTime,
}

impl InputGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin(&mut self, generation: Generation) -> Result<(), ZeroGenerationError> {
        if generation == 0 {
            return Err(ZeroGenerationError);
        }
        self.generation = generation;
        self.focused = false;
        self.state = ControllerState::default();
        self.stamp = 0;
        Ok(())
    }

    pub fn set_focused(&mut self, value: bool) {
        self.focused = value;
        self.state = ControllerState::default();
        self.stamp = 0;
    }

    pub fn update(
        &mut self,
        generation: Generation,
        mut state: ControllerState,
        now: HostTime,
    ) -> bool {
        if generation != self.generation || !self.focused || now < 0 || now < self.stamp {
            return false;
        }
        state.buttons &= buttons::ALL_MASK;
        self.state = state;
        self.stamp = now;
        true
    }

    pub fn sample(&self, generation: Generation, now: HostTime) -> ControllerState {
        if !self.focused
            || generation != self.generation
            || now < self.stamp
            || now - self.stamp > 1_000_000
        {
            return ControllerState::default();
        }
        self.state
    }
}

/// Outage retry, keyframe-request, and handshake timeout state machine (`StreamRecovery.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    Wait,
    Keyframe,
    Reconnect,
    Fail,
}

#[derive(Debug, Clone)]
pub struct StreamRecovery {
    last_progress: i64,
    healthy_since: i64,
    keyframes: u32,
    reconnects: u32,
    episode_retries: u32,
    ever_video: bool,
    current_video: bool,
}

impl Default for StreamRecovery {
    fn default() -> Self {
        Self {
            last_progress: 0,
            healthy_since: -1,
            keyframes: 0,
            reconnects: 0,
            episode_retries: 0,
            ever_video: false,
            current_video: false,
        }
    }
}

impl StreamRecovery {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_attempt(&mut self, now_ms: i64) {
        self.last_progress = now_ms;
        self.healthy_since = -1;
        self.keyframes = 0;
        self.current_video = false;
    }

    pub fn handshake_progress(&mut self, now_ms: i64) {
        if !self.current_video {
            self.last_progress = now_ms;
        }
    }

    pub fn frame(&mut self, now_ms: i64) -> bool {
        if !self.current_video
            || self.healthy_since < 0
            || now_ms < self.last_progress
            || now_ms - self.last_progress >= 1000
        {
            self.healthy_since = now_ms;
        }
        self.last_progress = now_ms;
        self.keyframes = 0;
        self.ever_video = true;
        self.current_video = true;
        if self.episode_retries > 0 && now_ms - self.healthy_since >= 30_000 {
            self.episode_retries = 0;
            return true;
        }
        false
    }

    pub fn poll(
        &mut self,
        now_ms: i64,
        login_pin: bool,
        failed: bool,
        retry_allowed: bool,
        startup_retry_allowed: bool,
    ) -> RecoveryAction {
        let silent = now_ms - self.last_progress;
        if login_pin {
            return if silent >= 120_000 {
                RecoveryAction::Fail
            } else {
                RecoveryAction::Wait
            };
        }
        if failed && !retry_allowed {
            return RecoveryAction::Fail;
        }
        let timeout = if self.current_video { 6_000 } else { 30_000 };
        if failed || silent >= timeout {
            if (!self.ever_video && !(failed && startup_retry_allowed)) || self.episode_retries >= 3
            {
                return RecoveryAction::Fail;
            }
            self.episode_retries += 1;
            self.reconnects += 1;
            return RecoveryAction::Reconnect;
        }
        if self.current_video
            && self.keyframes < 2
            && silent >= 1_000 + i64::from(self.keyframes) * 2_000
        {
            self.keyframes += 1;
            return RecoveryAction::Keyframe;
        }
        RecoveryAction::Wait
    }

    pub fn reconnects(&self) -> u32 {
        self.reconnects
    }

    pub fn episode_retries(&self) -> u32 {
        self.episode_retries
    }
}

/// FFmpeg send/receive EAGAIN protocol driver (`PacketPump.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendStatus {
    Accepted,
    NeedDrain,
    End,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveStatus {
    Frame,
    NeedInput,
    End,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PumpStatus {
    Idle,
    Yield,
    End,
    Error,
    ProtocolViolation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PumpStats {
    pub accepted: u64,
    pub frames: u64,
    pub eagain: u64,
}

pub trait PacketCodec<P> {
    fn send(&mut self, packet: &P) -> SendStatus;
    fn receive(&mut self) -> ReceiveStatus;
}

#[derive(Debug, Clone)]
pub struct PacketPump<P> {
    pending: Option<P>,
    draining: bool,
    retry: bool,
    drain_progress: bool,
    ended: bool,
    failed: bool,
    stats: PumpStats,
}

impl<P> Default for PacketPump<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P> PacketPump<P> {
    pub fn new() -> Self {
        Self {
            pending: None,
            draining: false,
            retry: false,
            drain_progress: false,
            ended: false,
            failed: false,
            stats: PumpStats::default(),
        }
    }

    pub fn submit(&mut self, packet: P) -> bool {
        if self.pending.is_some() || self.ended || self.failed {
            return false;
        }
        self.pending = Some(packet);
        true
    }

    pub fn step<C: PacketCodec<P>>(&mut self, codec: &mut C, budget: usize) -> PumpStatus {
        if self.failed {
            return PumpStatus::Error;
        }
        if self.ended {
            return PumpStatus::End;
        }
        if budget == 0 {
            return PumpStatus::Yield;
        }
        for _ in 0..budget {
            if self.draining {
                match codec.receive() {
                    ReceiveStatus::Frame => {
                        self.stats.frames += 1;
                        self.drain_progress = true;
                    }
                    ReceiveStatus::NeedInput => {
                        self.draining = false;
                        if self.retry && !self.drain_progress {
                            self.failed = true;
                            return PumpStatus::ProtocolViolation;
                        }
                        self.retry = false;
                        self.drain_progress = false;
                        if self.pending.is_none() {
                            return PumpStatus::Idle;
                        }
                    }
                    ReceiveStatus::End => {
                        self.ended = true;
                        self.pending = None;
                        return PumpStatus::End;
                    }
                    ReceiveStatus::Error => {
                        self.failed = true;
                        return PumpStatus::Error;
                    }
                }
            } else {
                let Some(pkt) = self.pending.as_ref() else {
                    return PumpStatus::Idle;
                };
                match codec.send(pkt) {
                    SendStatus::Accepted => {
                        self.stats.accepted += 1;
                        self.pending = None;
                        self.draining = true;
                        self.drain_progress = false;
                        self.retry = false;
                    }
                    SendStatus::NeedDrain => {
                        self.stats.eagain += 1;
                        self.draining = true;
                        self.drain_progress = false;
                        self.retry = true;
                    }
                    SendStatus::End => {
                        self.ended = true;
                        self.pending = None;
                        return PumpStatus::End;
                    }
                    SendStatus::Error => {
                        self.failed = true;
                        return PumpStatus::Error;
                    }
                }
            }
        }
        PumpStatus::Yield
    }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn drained(&self) -> bool {
        self.pending.is_none() && !self.draining
    }

    pub fn stats(&self) -> PumpStats {
        self.stats
    }

    pub fn reset(&mut self) {
        self.pending = None;
        self.draining = false;
        self.retry = false;
        self.drain_progress = false;
        self.ended = false;
        self.failed = false;
        self.stats = PumpStats::default();
    }
}

/// Generation- and sequence-fenced single-slot mailbox for decoded frames (`LatestMailbox.h`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailboxEntry<T> {
    pub generation: Generation,
    pub sequence: u64,
    pub value: T,
}

#[derive(Debug, Clone)]
pub struct LatestMailbox<T> {
    entry: Option<MailboxEntry<T>>,
    generation: Generation,
    last_sequence: u64,
    overwritten: u64,
    closed: bool,
}

impl<T> Default for LatestMailbox<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LatestMailbox<T> {
    pub fn new() -> Self {
        Self {
            entry: None,
            generation: 0,
            last_sequence: 0,
            overwritten: 0,
            closed: true,
        }
    }

    pub fn begin(&mut self, generation: Generation) -> Result<Option<MailboxEntry<T>>, ZeroGenerationError> {
        if generation == 0 {
            return Err(ZeroGenerationError);
        }
        let retired = self.entry.take();
        self.generation = generation;
        self.closed = false;
        self.overwritten = 0;
        self.last_sequence = 0;
        Ok(retired)
    }

    /// Publishes a newer entry; returns `(accepted, retired_entry)` so callers may drop the retired
    /// frame outside any lock.
    pub fn publish(&mut self, incoming: MailboxEntry<T>) -> (bool, Option<MailboxEntry<T>>) {
        if self.closed
            || incoming.generation != self.generation
            || incoming.sequence <= self.last_sequence
        {
            return (false, None);
        }
        self.last_sequence = incoming.sequence;
        let retired = self.entry.replace(incoming);
        if retired.is_some() {
            self.overwritten += 1;
        }
        (true, retired)
    }

    pub fn take(&mut self) -> Option<MailboxEntry<T>> {
        self.entry.take()
    }

    pub fn close(&mut self) -> Option<MailboxEntry<T>> {
        self.closed = true;
        self.entry.take()
    }

    pub fn overwritten(&self) -> u64 {
        self.overwritten
    }
}
