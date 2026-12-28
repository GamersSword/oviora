// SPDX-License-Identifier: GPL-3.0-only

//! Pure admission capacity estimator, connecting-stage mapping, and PS5 failure-message mapping.
//!
//! Pure port of the timer- and socket-free calculations from
//! `apps/oviora-gecit/GatewaySessionManager.cpp/.h`.

use std::collections::VecDeque;

/// What the gateway tells PHP every 5 s (`gw_capacity`, sozlesme 2 B): the admission budget and usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CapacityReport {
    /// `min(uplink_kbps, measured clean output) * 0.7`.
    pub cap_kbps: u64,
    /// Open sessions' `kbps * 1.2`.
    pub used_kbps: u64,
    /// What the sessions sent over the last ~10 s.
    pub measured_up_kbps: u64,
    /// The whole network card's output over the last ~10 s (0 = unknown).
    pub nic_up_kbps: u64,
    pub sessions: usize,
    /// Configured safety ceiling.
    pub max_sessions: usize,
    /// Whether the line looked full on the last tick.
    pub saturated: bool,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    seconds: f64,
    session_bytes: u64,
    nic_bytes: Option<u64>,
}

/// The gateway's admission budget (sozlesme 2 B), fed every ~5 s.
///
/// `budget = min(uplink_kbps, measured clean output) * 0.7`; each session reserves `kbps * 1.2`.
/// The measured clean output exists only after the line looked full: then it becomes 90% of what
/// actually went out (multiplicative decrease) and grows back 10% per clean tick until it reaches
/// `uplink_kbps` again.
#[derive(Debug, Clone)]
pub struct CapacityEstimator {
    uplink_kbps: u64,
    max_sessions: usize,
    window: VecDeque<Sample>,
    clean_kbps: Option<u64>,
    reserved_kbps: u64,
    sessions: usize,
    saturated: bool,
}

impl CapacityEstimator {
    pub const BUDGET_SHARE: f64 = 0.7;
    pub const RESERVE_FACTOR: f64 = 1.2;
    pub const WINDOW_SECONDS: f64 = 10.0;

    pub fn new(uplink_kbps: u64, max_sessions: usize) -> Self {
        Self {
            uplink_kbps: uplink_kbps.max(1000),
            max_sessions,
            window: VecDeque::new(),
            clean_kbps: None,
            reserved_kbps: 0,
            sessions: 0,
            saturated: false,
        }
    }

    pub fn reserve_kbps(session_kbps: u32) -> u64 {
        (f64::from(session_kbps) * Self::RESERVE_FACTOR).ceil() as u64
    }

    /// One session looks congested: RTT well above its own best, or heavy loss (`0..=1`; `< 0` unknown).
    pub fn session_congested(rtt_ms: i32, best_rtt_ms: i32, loss: f64) -> bool {
        if loss > 0.10 {
            return true;
        }
        rtt_ms > 0
            && best_rtt_ms > 0
            && rtt_ms
                > best_rtt_ms
                    .saturating_mul(2)
                    .max(best_rtt_ms.saturating_add(80))
    }

    /// Feeds one sampling interval. `session_bytes`: bytes sent by sessions since the last tick;
    /// `nic_bytes`: NIC outbound bytes since then (`None` if unknown).
    pub fn tick(
        &mut self,
        seconds: f64,
        session_bytes: u64,
        nic_bytes: Option<u64>,
        reserved_kbps: u64,
        sessions: usize,
        congested_sessions: usize,
    ) {
        self.reserved_kbps = reserved_kbps;
        self.sessions = sessions;
        if !seconds.is_finite() || seconds <= 0.05 {
            return;
        }
        self.window.push_back(Sample {
            seconds,
            session_bytes,
            nic_bytes,
        });
        let mut total: f64 = self.window.iter().map(|w| w.seconds).sum();
        while self.window.len() > 1 {
            let front_secs = self.window.front().map_or(0.0, |w| w.seconds);
            if total - front_secs >= Self::WINDOW_SECONDS {
                total -= front_secs;
                self.window.pop_front();
            } else {
                break;
            }
        }

        let now = self.report();
        // Full line: many sessions suffer at once (not one player's weak home line),
        // or the card sends near the port speed.
        let many_suffer = sessions >= 3
            && congested_sessions >= 2
            && (congested_sessions as f64) > 0.3 * (sessions as f64);
        let card_full =
            now.nic_up_kbps > 0 && (now.nic_up_kbps as f64) >= 0.9 * (self.uplink_kbps as f64);
        self.saturated = many_suffer || card_full;

        if self.saturated {
            let out = now.nic_up_kbps.max(now.measured_up_kbps);
            if out > 0 {
                let clean = ((out as f64) * 0.9).round() as u64;
                self.clean_kbps = Some(match self.clean_kbps {
                    Some(prev) => prev.min(clean),
                    None => clean,
                });
            }
        } else if let Some(prev) = self.clean_kbps {
            // Matches C++: `static_cast<uint64_t>(double(*cleanKbps_) * 1.1) + 1`.
            let grown = ((prev as f64) * 1.1) as u64 + 1;
            if grown >= self.uplink_kbps {
                self.clean_kbps = None;
            } else {
                self.clean_kbps = Some(grown);
            }
        }
    }

    pub fn report(&self) -> CapacityReport {
        let mut seconds = 0.0_f64;
        let mut nic_seconds = 0.0_f64;
        let mut bytes = 0_u64;
        let mut nic = 0_u64;
        for w in &self.window {
            seconds += w.seconds;
            bytes = bytes.saturating_add(w.session_bytes);
            if let Some(nb) = w.nic_bytes {
                nic_seconds += w.seconds;
                nic = nic.saturating_add(nb);
            }
        }

        let measured_up_kbps = if seconds > 0.05 {
            ((bytes as f64) * 8.0 / 1000.0 / seconds) as u64
        } else {
            0
        };
        let nic_up_kbps = if nic_seconds > 0.05 {
            ((nic as f64) * 8.0 / 1000.0 / nic_seconds) as u64
        } else {
            0
        };
        let line = self
            .clean_kbps
            .map_or(self.uplink_kbps, |c| self.uplink_kbps.min(c));
        let cap_kbps = ((line as f64) * Self::BUDGET_SHARE).round() as u64;

        CapacityReport {
            cap_kbps,
            used_kbps: self.reserved_kbps,
            measured_up_kbps,
            nic_up_kbps,
            sessions: self.sessions,
            max_sessions: self.max_sessions,
            saturated: self.saturated,
        }
    }

    pub fn clean_kbps(&self) -> Option<u64> {
        self.clean_kbps
    }
}

/// Mirrors `oviora::remoteplay::ConnectStage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ConnectStage {
    Idle = 0,
    PsnReach = 1,
    PsnPunch = 2,
    Opening = 3,
    PsnData = 4,
    Connected = 5,
}

/// Maps a `remoteplay::ConnectStage` integer to the play page's `gw_state` `stage` name.
/// Returns `""` for `Idle` or unknown values (not reported).
pub fn web_connect_stage(connect_stage: i32) -> &'static str {
    match connect_stage {
        1 => "psn",
        2 => "uyandir",
        3 | 4 => "baglanti",
        5 => "goruntu",
        _ => "",
    }
}

/// Ordering rank (1..=4) of a reported connecting step; steps only move strictly forward.
pub fn web_connect_stage_rank(stage_name: &str) -> Option<u8> {
    match stage_name {
        "psn" => Some(1),
        "uyandir" => Some(2),
        "baglanti" => Some(3),
        "goruntu" => Some(4),
        _ => None,
    }
}

/// Pure inputs to `map_failure_message` (extracted from `NativeSnapshot` + `SessionInbox::Snapshot`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FailureContext {
    pub login_pin_required: bool,
    pub application_reason: u32,
    pub startup_retry_allowed: bool,
    pub last_quit_reason: i32,
}

/// Maps PS5 native failure codes to user-facing Turkish gateway error messages.
pub fn map_failure_message(ctx: FailureContext) -> &'static str {
    if ctx.login_pin_required {
        return "PS5 oturum PIN kodu istiyor.";
    }
    match ctx.application_reason {
        0x8010_8b09 => return "PS5 eşleştirmeyi kabul etmedi.",
        0x8010_8b12 => return "Bu PSN hesabında PS5 Uzaktan Oynatma kapalı.",
        0x8010_8b02 => return "PS5 üzerinde bu PSN hesabı oturumu açık değil.",
        _ => {}
    }
    if ctx.startup_retry_allowed || ctx.application_reason == 0x8010_8b10 {
        return "PS5 şu anda başka bir uzaktan oynatma oturumunda.";
    }
    match ctx.last_quit_reason {
        12 => "PS5 akışı sonlandırdı.",
        14 => "PS5 veri bağlantısı açılamadı (NAT/güvenlik duvarı).",
        15 => "PS5 kontrol oturumunu reddetti.",
        _ => "PS5 bağlantısı kurulamadı veya kesildi.",
    }
}
