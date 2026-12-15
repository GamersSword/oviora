//! Discord local IPC framing, Rich Presence activity JSON generation, Turkish genitive helper,
//! handshake/reply parsing, and sans-IO state tracking (no named-pipe I/O or timers).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::util::{simplified, truncate_utf16_no_split, utf16_len, val_i32, val_str};

pub const DISCORD_CLIENT_ID: &str = "1573005738928771112";
pub const DISCORD_PIPE_COUNT: usize = 10;
pub const DISCORD_RETRY_MS: i64 = 30_000;
pub const DISCORD_HANDSHAKE_MS: i64 = 10_000;
pub const DISCORD_SEND_GAP_MS: i64 = 4_000;
pub const DISCORD_MAX_FRAME_LEN: usize = 1 << 20;

/// Discord local IPC opcodes (`DiscordPresence.cpp:33`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Opcode {
    Handshake = 0,
    Frame = 1,
    Close = 2,
    Ping = 3,
    Pong = 4,
}

impl Opcode {
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::Handshake),
            1 => Some(Self::Frame),
            2 => Some(Self::Close),
            3 => Some(Self::Ping),
            4 => Some(Self::Pong),
            _ => None,
        }
    }
}

/// Turkish genitive after a name: Ahmet'in, Ali'nin, Burak'ın, Oya'nın, Umut'un, Gökhan'ın, Ürün'ün.
/// Exact match with `DiscordPresence::turkishGenitive` (`DiscordPresence.cpp:53-70`).
pub fn turkish_genitive(name: &str) -> String {
    const VOWELS: &str = "aıAIeiEİoOuUöÖüÜ";
    let last_vowel = name.chars().rev().find(|&c| VOWELS.contains(c));
    let Some(last) = last_vowel else {
        return format!("{name}'in");
    };
    let Some(back) = name.chars().next_back() else {
        return format!("{name}'in");
    };
    if !back.is_alphabetic() {
        return format!("{name}'in");
    }
    let vowel = if "aıAI".contains(last) {
        'ı'
    } else if "oOuU".contains(last) {
        'u'
    } else if "öÖüÜ".contains(last) {
        'ü'
    } else {
        'i'
    };
    let ends_vowel = VOWELS.contains(back);
    let mut out = String::with_capacity(name.len() + 6);
    out.push_str(name);
    out.push('\'');
    if ends_vowel {
        out.push('n');
    }
    out.push(vowel);
    out.push('n');
    out
}

/// Simplifies whitespace and truncates to 128 UTF-16 code units without splitting a surrogate pair
/// (`fit` in `DiscordPresence.cpp:36-46`).
pub fn fit_text(text: &str) -> String {
    let s = simplified(text);
    truncate_utf16_no_split(&s, 128).to_string()
}

/// Validates a game cover URL: only `https` URLs <= 256 UTF-16 units on `.playstation.com` or
/// `.playstation.net` (`DiscordPresence::setPlaying`, lines 120-123).
pub fn sanitize_cover_url(icon_url: &str) -> String {
    if utf16_len(icon_url) > 256 {
        return String::new();
    }
    let Ok(url) = Url::parse(icon_url) else {
        return String::new();
    };
    if url.scheme() != "https" {
        return String::new();
    }
    let Some(host) = url.host_str() else {
        return String::new();
    };
    let host_lower = host.to_ascii_lowercase();
    if host_lower.ends_with(".playstation.com") || host_lower.ends_with(".playstation.net") {
        icon_url.to_string()
    } else {
        String::new()
    }
}

/// Localized strings used by `build_activity` (defaults to the Turkish source texts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityStrings {
    pub playing_on_ps5: String,
    pub own_ps5: String,
    pub friend_ps5_anonymous: String,
    pub friend_ps5_pattern: String,
    pub via_oviora_pattern: String,
    pub oviora_tooltip: String,
    pub download_button_label: String,
}

impl Default for ActivityStrings {
    fn default() -> Self {
        Self {
            playing_on_ps5: "PS5'te oynuyor".to_string(),
            own_ps5: "Kendi PS5'inde".to_string(),
            friend_ps5_anonymous: "Bir arkadaşının PS5'inde".to_string(),
            friend_ps5_pattern: "%1'in PS5'inde".to_string(),
            via_oviora_pattern: "%1 · Oviora ile".to_string(),
            oviora_tooltip: "Oviora · PS5 uzaktan oynatma".to_string(),
            download_button_label: "Oviora'yı indir".to_string(),
        }
    }
}

/// Inputs for building a Discord Rich Presence activity object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityInput {
    pub game: String,
    pub icon_url: String,
    pub friend_console: bool,
    pub owner: String,
    pub started_ms: i64,
    #[serde(default = "default_true")]
    pub display_type: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityAssets {
    pub large_image: String,
    pub large_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub small_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub small_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityButton {
    pub label: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityTimestamps {
    pub start: i64,
}

/// Discord `SET_ACTIVITY` activity payload (`DiscordPresence::buildActivity`, lines 337-379).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    #[serde(rename = "type")]
    pub kind: i32,
    pub details: String,
    pub state: String,
    pub assets: ActivityAssets,
    pub buttons: Vec<ActivityButton>,
    pub instance: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_display_type: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamps: Option<ActivityTimestamps>,
}

/// Builds a Discord Rich Presence activity using the default Turkish strings.
pub fn build_activity(input: &ActivityInput) -> Activity {
    build_activity_with_strings(input, &ActivityStrings::default())
}

/// Builds a Discord Rich Presence activity with customizable localized strings.
pub fn build_activity_with_strings(input: &ActivityInput, s: &ActivityStrings) -> Activity {
    let mut details = fit_text(&input.game);
    let known = utf16_len(&details) >= 2;
    if !known {
        details = s.playing_on_ps5.clone();
    }
    let state_base = if !input.friend_console {
        s.own_ps5.clone()
    } else if input.owner.trim().is_empty() {
        s.friend_ps5_anonymous.clone()
    } else {
        let fitted = fit_text(&input.owner);
        let name = truncate_utf16_no_split(&fitted, 100);
        if s.friend_ps5_pattern == "%1'in PS5'inde" {
            format!("{} PS5'inde", turkish_genitive(name))
        } else {
            s.friend_ps5_pattern.replace("%1", name)
        }
    };
    let state = fit_text(&s.via_oviora_pattern.replace("%1", &state_base));
    let details_fitted = fit_text(&details);
    let tooltip = fit_text(&s.oviora_tooltip);
    let icon = sanitize_cover_url(&input.icon_url);
    let assets = if !icon.is_empty() {
        ActivityAssets {
            large_image: icon,
            large_text: details_fitted.clone(),
            small_image: Some("oviora".to_string()),
            small_text: Some(tooltip),
        }
    } else {
        ActivityAssets {
            large_image: "oviora".to_string(),
            large_text: tooltip,
            small_image: None,
            small_text: None,
        }
    };
    let button_label = truncate_utf16_no_split(&s.download_button_label, 32).to_string();
    Activity {
        kind: 0,
        details: details_fitted,
        state,
        assets,
        buttons: vec![ActivityButton {
            label: button_label,
            url: "https://oviora.tr".to_string(),
        }],
        instance: false,
        status_display_type: if known && input.display_type {
            Some(2)
        } else {
            None
        },
        timestamps: if input.started_ms > 0 {
            Some(ActivityTimestamps {
                start: input.started_ms / 1000,
            })
        } else {
            None
        },
    }
}

/// Encodes a raw Discord IPC frame: 4-byte LE opcode, 4-byte LE byte length, followed by `body`.
pub fn encode_frame_bytes(op: i32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&op.to_le_bytes());
    out.extend_from_slice(&(body.len() as i32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Encodes a compact JSON payload into a Discord IPC frame.
pub fn encode_frame_json(op: Opcode, payload: &Value) -> Vec<u8> {
    let json = serde_json::to_vec(payload).unwrap_or_default();
    encode_frame_bytes(op as i32, &json)
}

/// Builds the Discord IPC handshake frame (`op = 0`, `{"v":1,"client_id":"..."}`).
pub fn encode_handshake() -> Vec<u8> {
    encode_frame_json(
        Opcode::Handshake,
        &json!({ "v": 1, "client_id": DISCORD_CLIENT_ID }),
    )
}

/// Builds the Discord IPC pong frame (`op = 4`), echoing the ping's body verbatim.
pub fn encode_pong(ping_body: &[u8]) -> Vec<u8> {
    encode_frame_bytes(Opcode::Pong as i32, ping_body)
}

/// Builds a `SET_ACTIVITY` frame (`activity == None` clears the presence with JSON `null`).
pub fn encode_set_activity(pid: i64, activity: Option<&Activity>, nonce: &str) -> Vec<u8> {
    let act_val = match activity {
        Some(a) => serde_json::to_value(a).unwrap_or(Value::Null),
        None => Value::Null,
    };
    encode_frame_json(
        Opcode::Frame,
        &json!({
            "cmd": "SET_ACTIVITY",
            "args": { "pid": pid, "activity": act_val },
            "nonce": nonce,
        }),
    )
}

/// A single decoded Discord IPC frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawFrame {
    pub op: i32,
    pub body: Vec<u8>,
}

/// Error from decoding a Discord IPC stream (`DiscordPresence::onReadyRead`, lines 245-250).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    MalformedLength(i32),
}

/// Stateful stream buffer that extracts complete Discord IPC frames from arbitrary chunks.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn next_frame(&mut self) -> Result<Option<RawFrame>, FrameError> {
        if self.buf.len() < 8 {
            return Ok(None);
        }
        let op = i32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
        let len = i32::from_le_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]);
        if len < 0 || (len as usize) > DISCORD_MAX_FRAME_LEN {
            return Err(FrameError::MalformedLength(len));
        }
        let total = 8 + (len as usize);
        if self.buf.len() < total {
            return Ok(None);
        }
        let body = self.buf[8..total].to_vec();
        self.buf.drain(..total);
        Ok(Some(RawFrame { op, body }))
    }
}

/// Metadata parsed from Discord's `DISPATCH`/`READY` handshake reply (user PII omitted).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyInfo {
    pub v: i32,
    pub api_endpoint: String,
    pub cdn_host: String,
    pub environment: String,
    pub has_user: bool,
}

/// Parsed incoming Discord IPC event (`DiscordPresence::handleFrame`, lines 261-333).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IncomingEvent {
    Ping {
        payload: Vec<u8>,
    },
    Pong,
    Close {
        code: i32,
    },
    Ready(ReadyInfo),
    SetActivityReply {
        nonce: String,
        ok: bool,
        error_code: i32,
        error_message: String,
    },
    Error {
        cmd: String,
        code: i32,
    },
    Ignored,
}

/// Parses one received Discord IPC frame into a typed event.
pub fn parse_incoming_frame(op: i32, body: &[u8]) -> IncomingEvent {
    match Opcode::from_i32(op) {
        Some(Opcode::Ping) => IncomingEvent::Ping {
            payload: body.to_vec(),
        },
        Some(Opcode::Pong) => IncomingEvent::Pong,
        Some(Opcode::Close) => {
            let obj = serde_json::from_slice::<Value>(body)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            IncomingEvent::Close {
                code: val_i32(obj.get("code"), 0),
            }
        }
        Some(Opcode::Frame) => {
            let obj = serde_json::from_slice::<Value>(body)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let cmd = val_str(obj.get("cmd"));
            let evt = val_str(obj.get("evt"));
            if cmd == "DISPATCH" && evt == "READY" {
                let data = obj.get("data").and_then(Value::as_object);
                let config = data
                    .and_then(|d| d.get("config"))
                    .and_then(Value::as_object);
                return IncomingEvent::Ready(ReadyInfo {
                    v: val_i32(data.and_then(|d| d.get("v")), 0),
                    api_endpoint: val_str(config.and_then(|c| c.get("api_endpoint"))),
                    cdn_host: val_str(config.and_then(|c| c.get("cdn_host"))),
                    environment: val_str(config.and_then(|c| c.get("environment"))),
                    has_user: data.is_some_and(|d| d.contains_key("user")),
                });
            }
            if cmd == "SET_ACTIVITY" {
                let ok = evt != "ERROR";
                let data = obj.get("data").and_then(Value::as_object);
                return IncomingEvent::SetActivityReply {
                    nonce: val_str(obj.get("nonce")),
                    ok,
                    error_code: if ok {
                        0
                    } else {
                        val_i32(data.and_then(|d| d.get("code")), 0)
                    },
                    error_message: if ok {
                        String::new()
                    } else {
                        val_str(data.and_then(|d| d.get("message")))
                    },
                };
            }
            if evt == "ERROR" {
                let data = obj.get("data").and_then(Value::as_object);
                return IncomingEvent::Error {
                    cmd,
                    code: val_i32(data.and_then(|d| d.get("code")), 0),
                };
            }
            IncomingEvent::Ignored
        }
        _ => IncomingEvent::Ignored,
    }
}

/// Decision returned by `DiscordState::plan_flush` (sans-IO rate limiting and diffing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlushPlan {
    NoChange,
    WaitMs(i64),
    Send {
        frame: Vec<u8>,
        cleared: bool,
        log_line: Option<String>,
    },
}

/// Outcome of handling a `SET_ACTIVITY` reply against the in-flight state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityReplyOutcome {
    IgnoredNonce,
    /// Older Discord refused `status_display_type`; `display_type` has been disabled and caller should flush again.
    RetryWithoutDisplayType,
    Answered {
        ok: bool,
        cleared: bool,
    },
}

/// Sans-IO state machine tracking what Discord currently shows, rate-limit window, and `status_display_type` fallback.
#[derive(Debug, Clone)]
pub struct DiscordState {
    pub enabled: bool,
    pub playing: bool,
    pub ready: bool,
    pub input: ActivityInput,
    pub sent: Option<Activity>,
    pub logged: String,
    pub last_send_ms: i64,
    pub pending_nonce: String,
    pub pending_cleared: bool,
}

impl Default for DiscordState {
    fn default() -> Self {
        Self {
            enabled: true,
            playing: false,
            ready: false,
            input: ActivityInput {
                display_type: true,
                ..ActivityInput::default()
            },
            sent: None,
            logged: String::new(),
            last_send_ms: 0,
            pending_nonce: String::new(),
            pending_cleared: false,
        }
    }
}

impl DiscordState {
    pub fn wanted(&self) -> bool {
        self.enabled && self.playing
    }

    pub fn on_disconnected(&mut self) {
        self.ready = false;
        self.sent = None;
        self.logged.clear();
        self.pending_nonce.clear();
    }

    /// Evaluates whether a new `SET_ACTIVITY` frame should be sent at `now_ms`.
    pub fn plan_flush(&mut self, now_ms: i64, pid: i64, nonce: &str) -> FlushPlan {
        if !self.ready {
            return FlushPlan::NoChange;
        }
        let want = if self.wanted() {
            Some(build_activity(&self.input))
        } else {
            None
        };
        if want == self.sent {
            return FlushPlan::NoChange;
        }
        let elapsed = now_ms - self.last_send_ms;
        if elapsed < DISCORD_SEND_GAP_MS {
            return FlushPlan::WaitMs(DISCORD_SEND_GAP_MS - elapsed);
        }
        let cleared = want.is_none();
        let frame = encode_set_activity(pid, want.as_ref(), nonce);
        self.pending_nonce = nonce.to_string();
        self.pending_cleared = cleared;
        let line = match &want {
            Some(a) => format!("{} / {}", a.details, a.state),
            None => String::new(),
        };
        let log_line = if line != self.logged || cleared {
            Some(if cleared {
                "activity cleared".to_string()
            } else {
                format!("activity: {line}")
            })
        } else {
            None
        };
        self.logged = line;
        self.sent = want;
        self.last_send_ms = now_ms;
        FlushPlan::Send {
            frame,
            cleared,
            log_line,
        }
    }

    /// Processes a `SET_ACTIVITY` reply, implementing the `status_display_type` fallback (`DiscordPresence.cpp:308-330`).
    pub fn on_set_activity_reply(&mut self, nonce: &str, ok: bool) -> ActivityReplyOutcome {
        if nonce != self.pending_nonce {
            return ActivityReplyOutcome::IgnoredNonce;
        }
        self.pending_nonce.clear();
        if !ok
            && self.input.display_type
            && self
                .sent
                .as_ref()
                .is_some_and(|a| a.status_display_type.is_some())
        {
            self.input.display_type = false;
            self.sent = None;
            self.last_send_ms = 0;
            return ActivityReplyOutcome::RetryWithoutDisplayType;
        }
        ActivityReplyOutcome::Answered {
            ok,
            cleared: self.pending_cleared,
        }
    }
}

/// Parses one subtitle term-list JSON file into `(UPPER_TITLE_ID, game_name)` pairs
/// (`DiscordPresence::gameForTitleId`, lines 427-433).
pub fn parse_term_list_titles(json_bytes: &[u8]) -> Vec<(String, String)> {
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(json_bytes) else {
        return Vec::new();
    };
    let game = val_str(obj.get("game")).trim().to_string();
    if game.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(Value::Array(ids)) = obj.get("titleIds") {
        for v in ids {
            let id = val_str(Some(v)).to_uppercase();
            out.push((id, game.clone()));
        }
    }
    out
}
