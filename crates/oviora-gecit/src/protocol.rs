// SPDX-License-Identifier: GPL-3.0-only

//! DataChannel binary `kumanda` packet parser, JSON `kontrol` messages, quality ladder,
//! and `gw_poll` response parser.
//!
//! Pure port of `apps/oviora-gecit/DataChannelProtocol.cpp/.h`.

use serde::Serialize;
use serde_json::Value;
use std::fmt;
use zeroize::Zeroize;

/// Semantic controller button bitmask (mirrors `oviora::remoteplay::ControllerState::Button`).
pub mod button {
    pub const CROSS: u32 = 1 << 0;
    pub const CIRCLE: u32 = 1 << 1;
    pub const SQUARE: u32 = 1 << 2;
    pub const TRIANGLE: u32 = 1 << 3;
    pub const LEFT: u32 = 1 << 4;
    pub const RIGHT: u32 = 1 << 5;
    pub const UP: u32 = 1 << 6;
    pub const DOWN: u32 = 1 << 7;
    pub const L1: u32 = 1 << 8;
    pub const R1: u32 = 1 << 9;
    pub const L3: u32 = 1 << 10;
    pub const R3: u32 = 1 << 11;
    pub const OPTIONS: u32 = 1 << 12;
    pub const SHARE: u32 = 1 << 13;
    pub const TOUCHPAD: u32 = 1 << 14;
    pub const PS: u32 = 1 << 15;
}

/// Touchpad contact point (`id == -1` means inactive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Touch {
    pub id: i8,
    pub x: u16,
    pub y: u16,
}

impl Default for Touch {
    fn default() -> Self {
        Self { id: -1, x: 0, y: 0 }
    }
}

/// Gamepad state updated by binary `kumanda` packets (mirrors `oviora::remoteplay::ControllerState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ControllerState {
    pub input_active: bool,
    pub buttons: u32,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
    pub l2: u8,
    pub r2: u8,
    pub touches: [Touch; 2],
}

/// Tracks 8-bit modular sequence numbers on the unreliable `kumanda` channel.
#[derive(Debug, Clone, Copy, Default)]
pub struct KumandaSeqTracker {
    initialized: bool,
    last_seq: u8,
}

impl KumandaSeqTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn accept(&mut self, seq: u8) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.last_seq = seq;
            return true;
        }
        let delta = seq.wrapping_sub(self.last_seq);
        if delta == 0 || delta >= 128 {
            return false;
        }
        self.last_seq = seq;
        true
    }

    pub fn reset(&mut self) {
        self.initialized = false;
        self.last_seq = 0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KumandaParseResult {
    UpdatedState,
    UpdatedTouches,
    StaleSeq,
    Invalid,
}

/// Parses a binary `kumanda` DataChannel packet (contract section 4):
/// - type 1 (14 bytes, LE): `u8 1 | u8 seq | u16 buttons | i16 lx | i16 ly | i16 rx | i16 ry | u8 l2 | u8 r2`
/// - type 2 (2 + 5*n bytes, LE): `u8 2 | u8 n | n * (u8 id | u16 x | u16 y)`, `n <= 2`
pub fn parse_kumanda_packet(
    data: &[u8],
    seq_tracker: &mut KumandaSeqTracker,
    state: &mut ControllerState,
) -> KumandaParseResult {
    let Some(&pkt_type) = data.first() else {
        return KumandaParseResult::Invalid;
    };

    if pkt_type == 1 {
        if data.len() != 14 {
            return KumandaParseResult::Invalid;
        }
        let seq = data[1];
        if !seq_tracker.accept(seq) {
            return KumandaParseResult::StaleSeq;
        }
        state.input_active = true;
        state.buttons = u32::from(u16::from_le_bytes([data[2], data[3]]));
        state.left_x = i16::from_le_bytes([data[4], data[5]]);
        state.left_y = i16::from_le_bytes([data[6], data[7]]);
        state.right_x = i16::from_le_bytes([data[8], data[9]]);
        state.right_y = i16::from_le_bytes([data[10], data[11]]);
        state.l2 = data[12];
        state.r2 = data[13];
        return KumandaParseResult::UpdatedState;
    }

    if pkt_type == 2 {
        if data.len() < 2 {
            return KumandaParseResult::Invalid;
        }
        let count = usize::from(data[1]);
        if count > 2 || data.len() != 2 + count * 5 {
            return KumandaParseResult::Invalid;
        }
        state.input_active = true;
        state.touches = [Touch::default(); 2];
        for (i, touch) in state.touches.iter_mut().enumerate().take(count) {
            let off = 2 + i * 5;
            let raw_id = data[off];
            let raw_x = u16::from_le_bytes([data[off + 1], data[off + 2]]);
            let raw_y = u16::from_le_bytes([data[off + 3], data[off + 4]]);
            touch.id = (raw_id & 0x7F) as i8;
            touch.x = raw_x.min(1919);
            touch.y = raw_y.min(941);
        }
        return KumandaParseResult::UpdatedTouches;
    }

    KumandaParseResult::Invalid
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KontrolIncomingType {
    Unknown,
    Idr,
    Bye,
    Stats,
}

/// Browser `getStats()` summary sent on `kontrol` every 5 s (contract v2 section E).
/// Missing or out-of-range fields remain `-1.0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BrowserStatsReport {
    pub loss: f64,
    pub jitter_ms: f64,
    pub fps: f64,
    pub decode_ms: f64,
}

impl Default for BrowserStatsReport {
    fn default() -> Self {
        Self {
            loss: -1.0,
            jitter_ms: -1.0,
            fps: -1.0,
            decode_ms: -1.0,
        }
    }
}

/// Parses an incoming browser `kontrol` JSON message. `stats` is filled only for `"stats"`.
pub fn parse_kontrol_message(
    text: &str,
    stats: Option<&mut BrowserStatsReport>,
) -> KontrolIncomingType {
    // The channel is browser-controlled: cap the size before handing it to the JSON parser.
    if text.len() > 4096 {
        return KontrolIncomingType::Unknown;
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) else {
        return KontrolIncomingType::Unknown;
    };
    let Some(t) = map.get("t").and_then(Value::as_str) else {
        return KontrolIncomingType::Unknown;
    };
    match t {
        "idr" => KontrolIncomingType::Idr,
        "bye" => KontrolIncomingType::Bye,
        "stats" => {
            if let Some(st) = stats {
                let num = |key: &str, lo: f64, hi: f64| -> f64 {
                    map.get(key)
                        .and_then(Value::as_f64)
                        .filter(|&v| v >= lo && v <= hi)
                        .unwrap_or(-1.0)
                };
                *st = BrowserStatsReport {
                    loss: num("loss", 0.0, 1.0),
                    jitter_ms: num("jitter_ms", 0.0, 60_000.0),
                    fps: num("fps", 0.0, 1_000.0),
                    decode_ms: num("decode_ms", 0.0, 60_000.0),
                };
            }
            KontrolIncomingType::Stats
        }
        _ => KontrolIncomingType::Unknown,
    }
}

// Outgoing `kontrol` payloads have fields ordered alphabetically to match `nlohmann::json::dump()`.
#[derive(Serialize)]
struct KontrolState<'a> {
    s: &'a str,
    t: &'static str,
}

#[derive(Serialize)]
struct KontrolRumble {
    l: u8,
    r: u8,
    t: &'static str,
}

#[derive(Serialize)]
struct KontrolError<'a> {
    m: &'a str,
    t: &'static str,
}

#[derive(Serialize)]
struct KontrolIdr {
    t: &'static str,
}

#[derive(Serialize)]
struct KontrolNet {
    kbps: i32,
    loss: f64,
    rtt_ms: i32,
    t: &'static str,
}

#[derive(Serialize)]
struct KontrolSuggest<'a> {
    q: &'a str,
    t: &'static str,
}

#[derive(Serialize)]
struct KontrolQuality<'a> {
    q: &'a str,
    t: &'static str,
    why: &'a str,
}

fn to_json_string<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string())
}

pub fn make_kontrol_state_json(state: &str) -> String {
    to_json_string(&KontrolState {
        s: state,
        t: "state",
    })
}

pub fn make_kontrol_rumble_json(left: u8, right: u8) -> String {
    to_json_string(&KontrolRumble {
        l: left,
        r: right,
        t: "rumble",
    })
}

pub fn make_kontrol_error_json(message: &str) -> String {
    to_json_string(&KontrolError {
        m: message,
        t: "error",
    })
}

pub fn make_kontrol_idr_json() -> String {
    to_json_string(&KontrolIdr { t: "idr" })
}

pub fn make_kontrol_net_json(kbps: i32, rtt_ms: i32, loss: f64) -> String {
    let clamped = if loss.is_nan() {
        0.0
    } else {
        loss.clamp(0.0, 1.0)
    };
    let rounded_loss = (clamped * 1000.0).round() / 1000.0;
    to_json_string(&KontrolNet {
        kbps: kbps.max(0),
        loss: rounded_loss,
        rtt_ms,
        t: "net",
    })
}

pub fn make_kontrol_suggest_json(quality: &str) -> String {
    to_json_string(&KontrolSuggest {
        q: quality,
        t: "suggest",
    })
}

pub fn make_kontrol_quality_json(quality: &str, why: &str) -> String {
    to_json_string(&KontrolQuality {
        q: quality,
        t: "quality",
        why,
    })
}

/// Quality ladder step (contract v2 section A). Ordered from highest to lowest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoQualityStep {
    pub label: &'static str,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
}

pub const QUALITY_LADDER: [VideoQualityStep; 5] = [
    VideoQualityStep {
        label: "1080p60",
        width: 1920,
        height: 1080,
        fps: 60,
        kbps: 15000,
    },
    VideoQualityStep {
        label: "1080p30",
        width: 1920,
        height: 1080,
        fps: 30,
        kbps: 10000,
    },
    VideoQualityStep {
        label: "720p60",
        width: 1280,
        height: 720,
        fps: 60,
        kbps: 10000,
    },
    VideoQualityStep {
        label: "720p30",
        width: 1280,
        height: 720,
        fps: 30,
        kbps: 6000,
    },
    VideoQualityStep {
        label: "540p60",
        width: 960,
        height: 540,
        fps: 60,
        kbps: 5000,
    },
];

pub fn find_quality_step(label: &str) -> Option<&'static VideoQualityStep> {
    QUALITY_LADDER.iter().find(|s| s.label == label)
}

/// The step to suggest when the current one does not fit the browser's path, or `None` at the
/// bottom. Keeps 60 fps where possible (games suffer more from 30 fps than from 540p).
pub fn lower_quality_step(label: &str) -> Option<&'static VideoQualityStep> {
    let next = match label {
        "1080p60" => "720p60",
        "1080p30" => "720p30",
        "720p60" | "720p30" => "540p60",
        _ => return None,
    };
    find_quality_step(next)
}

/// Label of the ladder step closest to a stream (e.g. from the PS5 SPS + measured fps).
pub fn quality_label_for(width: u32, height: u32, fps: u32) -> &'static str {
    let scaled_w = (u64::from(width) * 9 / 16).min(u64::from(u32::MAX)) as u32;
    let rows = height.max(scaled_w);
    if rows < 700 {
        return "540p60"; // The ladder has no 540p30.
    }
    let sixty = fps == 0 || fps > 40;
    match (rows >= 1000, sixty) {
        (true, true) => "1080p60",
        (true, false) => "1080p30",
        (false, true) => "720p60",
        (false, false) => "720p30",
    }
}

/// Session start job delivered by `gw_poll`. `psn_token` is zeroized on drop.
pub struct GwStartJob {
    pub wsid: String,
    pub psn_duid: String,
    pub psn_account_id_b64: String,
    pub psn_token: String,
    pub nickname: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// `"h264"` | `"h265"` (contract v3 G; anything else normalizes to `"h264"`).
    pub codec: String,
    /// Optional ladder label (`"720p60"`); empty when PHP sent only `video`.
    pub quality: String,
}

impl Default for GwStartJob {
    fn default() -> Self {
        Self {
            wsid: String::new(),
            psn_duid: String::new(),
            psn_account_id_b64: String::new(),
            psn_token: String::new(),
            nickname: String::new(),
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 15000,
            codec: "h264".to_string(),
            quality: String::new(),
        }
    }
}

impl GwStartJob {
    pub fn wipe_token(&mut self) {
        self.psn_token.zeroize();
    }
}

impl Drop for GwStartJob {
    fn drop(&mut self) {
        self.wipe_token();
    }
}

impl fmt::Debug for GwStartJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GwStartJob")
            .field("wsid", &self.wsid)
            .field("psn_duid", &self.psn_duid)
            .field("psn_account_id_b64", &self.psn_account_id_b64)
            .field(
                "psn_token",
                if self.psn_token.is_empty() {
                    &""
                } else {
                    &"[REDACTED]"
                },
            )
            .field("nickname", &self.nickname)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("fps", &self.fps)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("codec", &self.codec)
            .field("quality", &self.quality)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GwSignalJob {
    pub wsid: String,
    pub data: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GwStopJob {
    pub wsid: String,
    pub reason: String,
}

#[derive(Debug)]
pub enum GwJob {
    Start(GwStartJob),
    Signal(GwSignalJob),
    Stop(GwStopJob),
}

#[derive(Debug, Default)]
pub struct GwPollResponse {
    pub last: i64,
    pub jobs: Vec<GwJob>,
}

/// Snaps a start job's video parameters to a profile the PS5 session API can produce
/// (1920x1080, 1280x720, or 960x540; 30 or 60 fps; 1000..=100000 kbps).
pub fn normalize_start_video(job: &mut GwStartJob) -> VideoQualityStep {
    let mut out = if let Some(step) = find_quality_step(&job.quality) {
        let mut s = *step;
        // PHP's kbps (a server setting) wins over the ladder default when `video` agrees with the label.
        if job.bitrate_kbps > 0 && job.height == step.height && job.fps == step.fps {
            s.kbps = job.bitrate_kbps;
        }
        s
    } else {
        // Snap to the PS5's presets: 1080p, 720p, or 540p.
        let preset_idx = if job.height >= 1000 || job.width >= 1700 {
            if job.fps == 30 { 1 } else { 0 }
        } else if job.height >= 700 || job.width >= 1200 {
            if job.fps == 30 { 3 } else { 2 }
        } else {
            4
        };
        let mut s = QUALITY_LADDER[preset_idx];
        if job.bitrate_kbps > 0 {
            s.kbps = job.bitrate_kbps;
        }
        s
    };

    out.kbps = out.kbps.clamp(1000, 100_000);
    job.width = out.width;
    job.height = out.height;
    job.fps = out.fps;
    job.bitrate_kbps = out.kbps;
    job.quality = out.label.to_string();
    out
}

/// Normalizes `video.codec` of a start job: `"h265"` for h265/hevc (any ASCII case), `"h264"` otherwise.
pub fn normalize_start_codec(codec: &str) -> String {
    let prefix = &codec.as_bytes()[..codec.len().min(16)];
    if prefix.eq_ignore_ascii_case(b"h265") || prefix.eq_ignore_ascii_case(b"hevc") {
        "h265".to_string()
    } else {
        "h264".to_string()
    }
}

pub fn is_valid_wsid(wsid: &str) -> bool {
    !wsid.is_empty()
        && wsid.len() <= 64
        && wsid
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'-' || b == b'_')
}

pub fn short_wsid(wsid: &str) -> String {
    wsid.chars().take(8).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    NotJsonObject,
    JobsNotArray,
    UnexpectedFieldType,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotJsonObject => f.write_str("gw_poll yaniti JSON nesnesi degil"),
            Self::JobsNotArray => f.write_str("gw_poll jobs dizi degil"),
            Self::UnexpectedFieldType => {
                f.write_str("gw_poll yaniti beklenmeyen alan turu iceriyor")
            }
        }
    }
}

impl std::error::Error for ProtocolError {}

/// Reads a string field matching `nlohmann::json::value(key, default)`: missing uses `default`,
/// present with a non-string value fails the whole poll reply with `UnexpectedFieldType`.
fn opt_str_strict(
    map: &serde_json::Map<String, Value>,
    key: &str,
    default: &str,
) -> Result<String, ProtocolError> {
    match map.get(key) {
        None => Ok(default.to_string()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(ProtocolError::UnexpectedFieldType),
    }
}

fn opt_u32_strict(
    map: &serde_json::Map<String, Value>,
    key: &str,
    default: u32,
) -> Result<u32, ProtocolError> {
    match map.get(key) {
        None => Ok(default),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(ProtocolError::UnexpectedFieldType),
    }
}

/// Parses `{jobs:[...], last:...}` returned by `gw_poll`.
pub fn parse_gw_poll_response(json_text: &str) -> Result<GwPollResponse, ProtocolError> {
    let root =
        serde_json::from_str::<Value>(json_text).map_err(|_| ProtocolError::NotJsonObject)?;
    let Value::Object(root_map) = root else {
        return Err(ProtocolError::NotJsonObject);
    };

    let mut out = GwPollResponse::default();
    if let Some(last_val) = root_map.get("last")
        && let Some(last) = last_val.as_i64()
    {
        out.last = last;
    }

    let Some(jobs_val) = root_map.get("jobs") else {
        return Ok(out);
    };
    let Value::Array(jobs_arr) = jobs_val else {
        return Err(ProtocolError::JobsNotArray);
    };

    for item in jobs_arr {
        let Value::Object(item_map) = item else {
            continue;
        };
        let job_type = opt_str_strict(item_map, "type", "")?;

        match job_type.as_str() {
            "start" => {
                let wsid = opt_str_strict(item_map, "wsid", "")?;
                if !is_valid_wsid(&wsid) {
                    continue;
                }
                let Some(Value::Object(psn_map)) = item_map.get("psn") else {
                    continue;
                };

                let mut start = GwStartJob::default();
                start.wsid = wsid;
                start.psn_duid = opt_str_strict(psn_map, "duid", "")?;
                start.psn_account_id_b64 = opt_str_strict(psn_map, "account_id", "")?;
                start.psn_token = opt_str_strict(psn_map, "token", "")?;
                start.nickname = opt_str_strict(psn_map, "nickname", "")?;

                if let Some(Value::Object(vid_map)) = item_map.get("video") {
                    start.width = opt_u32_strict(vid_map, "width", 1920)?;
                    start.height = opt_u32_strict(vid_map, "height", 1080)?;
                    start.fps = opt_u32_strict(vid_map, "fps", 60)?;
                    start.bitrate_kbps = opt_u32_strict(vid_map, "kbps", 15000)?;
                    if let Some(vc) = vid_map.get("codec").and_then(Value::as_str) {
                        start.codec = normalize_start_codec(vc);
                    }
                    if let Some(vq) = vid_map.get("quality").and_then(Value::as_str) {
                        start.quality = vq.to_string();
                    }
                }
                if let Some(q) = item_map.get("quality").and_then(Value::as_str) {
                    start.quality = q.to_string();
                }
                if let Some(c) = item_map.get("codec").and_then(Value::as_str) {
                    start.codec = normalize_start_codec(c);
                }
                out.jobs.push(GwJob::Start(start));
            }
            "signal" => {
                let Some(data_val @ Value::Object(_)) = item_map.get("data") else {
                    continue;
                };
                let wsid = opt_str_strict(item_map, "wsid", "")?;
                if !is_valid_wsid(&wsid) {
                    continue;
                }
                out.jobs.push(GwJob::Signal(GwSignalJob {
                    wsid,
                    data: data_val.clone(),
                }));
            }
            "stop" => {
                let wsid = opt_str_strict(item_map, "wsid", "")?;
                if !is_valid_wsid(&wsid) {
                    continue;
                }
                let reason = opt_str_strict(item_map, "reason", "")?;
                out.jobs.push(GwJob::Stop(GwStopJob { wsid, reason }));
            }
            _ => {
                // Any other type (e.g. the removed izlet_* / izle_* jobs) is skipped.
            }
        }
    }

    Ok(out)
}
