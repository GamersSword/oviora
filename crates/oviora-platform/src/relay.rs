//! Network-free request/response models and poll state machine of `PsnRelayBridge`
//! (`src/platform/PsnRelayBridge.cpp`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::util::{val_bool, val_i32, val_i64, val_str};

/// Timeout constants from `PsnRelayBridge.cpp`.
pub const RELAY_HTTP_TIMEOUT_MS: i32 = 20_000;
pub const RELAY_OPEN_TIMEOUT_MS: i32 = 20_000;
pub const RELAY_POLL_TIMEOUT_MS: i32 = 10_000;
pub const RELAY_CLOSE_TIMEOUT_MS: i32 = 5_000;
pub const RELAY_SLOW_POLL_MS: i64 = 2_500;
pub const RELAY_BACKOFF_FAILURES: i32 = 3;

/// `psn_relay_http` request body (`PsnRelayBridge::http`, lines 40-44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PsnRelayHttpRequest {
    pub sid: String,
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

impl PsnRelayHttpRequest {
    pub fn new(sid: &str, op: &str, session_id: Option<&str>, body: Option<&str>) -> Self {
        Self {
            sid: sid.to_string(),
            op: op.to_string(),
            session_id: session_id.filter(|s| !s.is_empty()).map(str::to_string),
            body: body.filter(|s| !s.is_empty()).map(str::to_string),
        }
    }
}

/// `psn_relay_open` request body (`PsnRelayBridge::open`, line 65).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PsnRelayOpenRequest {
    pub sid: String,
    pub pushctx: String,
}

/// `psn_relay_poll` request body (`PsnRelayBridge::poll`, line 81).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PsnRelayPollRequest {
    pub sid: String,
    pub after: i64,
}

/// `psn_relay_close` request body (`PsnRelayBridge::close`, line 142).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PsnRelayCloseRequest {
    pub sid: String,
}

/// Parsed response of `psn_relay_http`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PsnRelayHttpResult {
    pub status: i32,
    pub body: String,
}

/// Parses a `psn_relay_http` reply (`PsnRelayBridge::http`, lines 51-54).
/// Returns `None` (`-1` in C++) when `error` is non-empty or `"status"` is absent.
pub fn parse_http_reply(reply: &Value, error: &str) -> Option<PsnRelayHttpResult> {
    if !error.is_empty() {
        return None;
    }
    let obj = reply.as_object()?;
    if !obj.contains_key("status") {
        return None;
    }
    Some(PsnRelayHttpResult {
        status: val_i32(obj.get("status"), 0),
        body: val_str(obj.get("body")),
    })
}

/// Parses a `psn_relay_open` reply (`PsnRelayBridge::open`, line 68).
pub fn parse_open_reply(reply: &Value, error: &str) -> bool {
    error.is_empty() && val_bool(reply.as_object().and_then(|o| o.get("ok")), false)
}

/// Outcome of processing one `psn_relay_poll` reply (`PsnRelayBridge::poll`, lines 85-133).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PsnRelayPollOutcome {
    /// `1` = `"open"`, `-1` = `"failed"` / `"closed"`, `0` = retry / transitional.
    pub code: i32,
    pub events: Vec<String>,
    pub last: i64,
    pub state: String,
    pub should_sleep_1s: bool,
    pub should_log_warn: bool,
    pub should_log_ended: bool,
    pub should_log_info: bool,
}

/// Stateful poll tracker mirroring `failures`, `last_error`, and `last_state` in `PsnRelayBridge`.
#[derive(Debug, Clone, Default)]
pub struct PsnRelayPollState {
    pub failures: i32,
    pub last_error: String,
    pub last_state: String,
}

impl PsnRelayPollState {
    pub fn handle_reply(
        &mut self,
        reply: &Value,
        error: &str,
        current_last: i64,
        elapsed_ms: i64,
    ) -> PsnRelayPollOutcome {
        let obj = reply.as_object();
        let has_state = obj.is_some_and(|o| o.contains_key("state"));

        if !error.is_empty() && !has_state {
            let should_log_warn = error != self.last_error || self.failures == 0;
            self.last_error = error.to_string();
            self.failures += 1;
            return PsnRelayPollOutcome {
                code: 0,
                events: Vec::new(),
                last: current_last,
                state: String::new(),
                should_sleep_1s: self.failures >= RELAY_BACKOFF_FAILURES,
                should_log_warn,
                should_log_ended: false,
                should_log_info: false,
            };
        }

        let should_log_ended = !error.is_empty() && error != self.last_error;
        self.last_error = error.to_string();
        self.failures = 0;

        let state = val_str(obj.and_then(|o| o.get("state")));
        let mut events = Vec::new();
        let mut new_last = current_last;
        if let Some(Value::Array(list)) = obj.and_then(|o| o.get("events")) {
            for v in list {
                let e = v.as_object();
                events.push(val_str(e.and_then(|o| o.get("data"))));
                let id = val_i64(e.and_then(|o| o.get("id")));
                if id > new_last {
                    new_last = id;
                }
            }
        }
        let server_last = val_i64(obj.and_then(|o| o.get("last")));
        if server_last > new_last {
            new_last = server_last;
        }

        let should_log_info =
            state != self.last_state || !events.is_empty() || elapsed_ms > RELAY_SLOW_POLL_MS;
        self.last_state = state.clone();

        let code = match state.as_str() {
            "open" => 1,
            "failed" | "closed" => -1,
            _ => 0,
        };

        PsnRelayPollOutcome {
            code,
            events,
            last: new_last,
            state,
            should_sleep_1s: false,
            should_log_warn: false,
            should_log_ended,
            should_log_info,
        }
    }
}
