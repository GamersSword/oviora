// SPDX-License-Identifier: GPL-3.0-only

//! Pure request header/body builders and response parser for PHP `api.php` gateway actions.
//!
//! Pure port of the non-network parts of `apps/oviora-gecit/PhpGatewayClient.cpp/.h`.
//! HTTP transport (`reqwest`) will be layered on top in the next phase.

use crate::capacity::CapacityReport;
use crate::protocol::{GwPollResponse, ProtocolError, parse_gw_poll_response};
use serde::Serialize;
use serde_json::Value;
use std::fmt;

/// Errors returned by pure PHP payload helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhpClientError {
    InvalidSignalJson,
}

impl fmt::Display for PhpClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSignalJson => f.write_str("gw_signal data gecerli JSON degil"),
        }
    }
}

impl std::error::Error for PhpClientError {}

/// Headers every gateway HTTP request carries (`(name, value)`).
///
/// The `X-Oviora-Gecit` value is the gateway secret key: callers must never log these headers.
pub fn request_headers(key: &str, node: &str) -> Vec<(&'static str, String)> {
    let mut headers = Vec::with_capacity(3);
    headers.push(("X-Oviora-Gecit", key.to_string()));
    // The main node ("ana") may send its name too: PHP takes it by address + gecit.key as before.
    if !node.is_empty() {
        headers.push(("X-Oviora-Dugum", node.to_string()));
    }
    // A plain name for the CDN in front of the site (a remote node comes through it).
    headers.push(("User-Agent", "OvioraGecit/1".to_string()));
    headers
}

// Payload structs order fields alphabetically to match `nlohmann::json::dump()`.
#[derive(Serialize)]
struct PollBody {
    a: &'static str,
    after: i64,
}

#[derive(Serialize)]
struct SignalBody<'a> {
    a: &'static str,
    data: Value,
    wsid: &'a str,
}

#[derive(Serialize)]
struct StateBody<'a> {
    a: &'static str,
    error: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    stage: &'a str,
    state: &'a str,
    wsid: &'a str,
}

#[derive(Serialize)]
struct StatsBody<'a> {
    a: &'static str,
    #[serde(skip_serializing_if = "str::is_empty")]
    codec: &'a str,
    fps: f64,
    kbps: i32,
    loss: f64,
    rtt_ms: i32,
    wsid: &'a str,
}

#[derive(Serialize)]
struct CapacityBody<'a> {
    a: &'static str,
    addr: &'a str,
    cap_kbps: u64,
    max_sessions: usize,
    measured_up_kbps: u64,
    nic_up_kbps: u64,
    sessions: usize,
    used_kbps: u64,
}

fn to_json_string<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string())
}

/// Builds the `gw_poll` JSON request body.
pub fn poll_body(after: i64) -> String {
    to_json_string(&PollBody {
        a: "gw_poll",
        after,
    })
}

/// Builds the `gw_signal` JSON request body after validating `data_json` is valid JSON.
pub fn signal_body(wsid: &str, data_json: &str) -> Result<String, PhpClientError> {
    let parsed: Value =
        serde_json::from_str(data_json).map_err(|_| PhpClientError::InvalidSignalJson)?;
    Ok(to_json_string(&SignalBody {
        a: "gw_signal",
        data: parsed,
        wsid,
    }))
}

/// Builds the `gw_state` JSON request body. `stage` is omitted when empty.
pub fn state_body(wsid: &str, state: &str, error: &str, stage: &str) -> String {
    to_json_string(&StateBody {
        a: "gw_state",
        error,
        stage,
        state,
        wsid,
    })
}

/// Builds the `gw_stats` JSON request body. `codec` is omitted when empty.
pub fn stats_body(wsid: &str, kbps: i32, fps: f64, rtt_ms: i32, loss: f64, codec: &str) -> String {
    let safe_fps = if fps.is_finite() { fps } else { 0.0 };
    let safe_loss = if loss.is_finite() { loss } else { 0.0 };
    to_json_string(&StatsBody {
        a: "gw_stats",
        codec,
        fps: safe_fps,
        kbps,
        loss: safe_loss,
        rtt_ms,
        wsid,
    })
}

/// Builds the `gw_capacity` JSON request body.
pub fn capacity_body(report: &CapacityReport, public_address: &str) -> String {
    to_json_string(&CapacityBody {
        a: "gw_capacity",
        addr: public_address,
        cap_kbps: report.cap_kbps,
        max_sessions: report.max_sessions,
        measured_up_kbps: report.measured_up_kbps,
        nic_up_kbps: report.nic_up_kbps,
        sessions: report.sessions,
        used_kbps: report.used_kbps,
    })
}

/// Computes poll retry backoff in milliseconds: `min(2000, 300 * consecutive_errors)`.
pub fn poll_backoff_ms(consecutive_errors: i32) -> u64 {
    let clamped = consecutive_errors.max(0) as u64;
    clamped.saturating_mul(300).min(2000)
}

/// Parses a `gw_poll` JSON response body.
pub fn parse_poll_response(json_text: &str) -> Result<GwPollResponse, ProtocolError> {
    parse_gw_poll_response(json_text)
}
