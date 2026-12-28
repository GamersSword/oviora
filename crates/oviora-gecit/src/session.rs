// SPDX-License-Identifier: GPL-3.0-only

//! WebRTC gateway session powered by `str0m` (sans-IO): UDP socket management in `gecit.ini`'s
//! `udp=` range, custom video pacer matching C++'s burst/rate logic, SDP codec/fmtp negotiation
//! (`H.264` / `H.265` / `Opus`), ICE candidate handling and reconnects, DataChannels (`kumanda`
//! binary and `kontrol` JSON), RTCP feedback parsing (`PLI`/`FIR`/`NACK`/`RR`/`REMB`), and link
//! grace / congestion supervision.
//!
//! Port of `apps/oviora-gecit/WebRtcGatewaySession.cpp/.h`.

use crate::config::{GatewayConfig, GatewayEnv};
use crate::log;
use crate::protocol::{
    BrowserStatsReport, KontrolIncomingType, lower_quality_step, make_kontrol_error_json,
    make_kontrol_net_json, make_kontrol_rumble_json, make_kontrol_state_json,
    make_kontrol_suggest_json, parse_kontrol_message, quality_label_for, short_wsid,
};
use crate::relay_cache::{
    H264SpsInfo, H265StreamInfo, VideoCodec, parse_h264_sps, parse_h265_sps, parse_h265_vps,
    scan_access_unit, video_codec_name,
};

use serde_json::{Value, json};
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use str0m::bwe::BweKind;
use str0m::change::SdpOffer;
use str0m::channel::ChannelId;
use str0m::crypto::CryptoProvider;
use str0m::format::{Codec, CodecConfig, CodecSpec, FormatParams, PayloadParams};
use str0m::media::{Frequency, KeyframeRequestKind, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::rtp::{Extension, ExtensionMap};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};

/// Contract v2 D: a dropped browser link keeps the session (and the PS5 link) this long.
const DISCONNECT_GRACE: Duration = Duration::from_secs(15);
/// Browsers send RTCP receiver reports about once a second; a gap this long while ICE still
/// says connected means the path is dead.
const FEEDBACK_GAP: Duration = Duration::from_secs(4);
/// Video NACK history = 1024 packets (~0.65 s at 15 Mbit/s, matches C++ `kVideoNackHistory`).
pub const VIDEO_NACK_HISTORY: usize = 1024;
const PLAYOUT_DELAY_URI: &str = "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay";

/// Rolling port cursor so concurrent sessions bind distinct ports inside `udp_begin..=udp_end`.
static NEXT_UDP_OFFSET: AtomicU16 = AtomicU16::new(0);

/// Process-wide `str0m` crypto provider (`rust-crypto` backend).
fn str0m_crypto_provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| Arc::new(str0m::crypto::from_feature_flags())))
}

/// Process-wide gateway environment tunables, read once and logged if fault injection is active.
fn gateway_env() -> &'static GatewayEnv {
    static ENV: OnceLock<GatewayEnv> = OnceLock::new();
    ENV.get_or_init(|| {
        let e = GatewayEnv::from_env();
        if e.test_loss_permille != 0 || e.test_drop_frame_every != 0 {
            log::warn(
                "gecit-webrtc",
                format!(
                    "TEST fault injection active: rtpLossPermille={} dropFrameEvery={}",
                    e.test_loss_permille, e.test_drop_frame_every
                ),
            );
        }
        e
    })
}

/// Callback invoked when binary `kumanda` gamepad packets arrive.
pub type KumandaCallback = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// Callbacks invoked by `WebRtcGatewaySession` on session events.
#[derive(Default)]
pub struct WebRtcSessionCallbacks {
    pub on_local_signal: Option<Arc<dyn Fn(String) + Send + Sync>>,
    pub on_connected: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Called at most once when the browser link is permanently gone (grace expiry or terminal failure).
    pub on_disconnected: Option<Arc<dyn Fn(String) + Send + Sync>>,
    pub on_pli_requested: Option<Arc<dyn Fn() + Send + Sync>>,
    pub on_kumanda: Option<KumandaCallback>,
    pub on_bye: Option<Arc<dyn Fn() + Send + Sync>>,
    pub on_browser_stats: Option<Arc<dyn Fn(BrowserStatsReport) + Send + Sync>>,
    /// Disabled unless `OVIORA_GECIT_PS5_KAYIP_KANCASI=1`.
    pub on_congestion_hook: Option<Arc<dyn Fn(f64, i32) + Send + Sync>>,
}

/// Snapshot of WebRTC session statistics (matches C++ `WebRtcStatsSnapshot`).
#[derive(Debug, Clone, PartialEq)]
pub struct WebRtcStatsSnapshot {
    pub video_frames_sent: u64,
    pub video_bytes_sent: u64,
    pub audio_bytes_sent: u64,
    pub rtt_ms: i32,
    pub connected: bool,
    pub rr_loss: f64,
    pub remb_kbps: i32,
    pub browser: BrowserStatsReport,
    pub plis_received: u64,
    pub firs_received: u64,
    pub nacked_packets: u64,
    pub frames_held_for_keyframe: u64,
    pub pacer_queue_ms: i32,
    pub in_grace: bool,
    pub reconnects: u32,
}

impl Default for WebRtcStatsSnapshot {
    fn default() -> Self {
        Self {
            video_frames_sent: 0,
            video_bytes_sent: 0,
            audio_bytes_sent: 0,
            rtt_ms: -1,
            connected: false,
            rr_loss: -1.0,
            remb_kbps: -1,
            browser: BrowserStatsReport::default(),
            plis_received: 0,
            firs_received: 0,
            nacked_packets: 0,
            frames_held_for_keyframe: 0,
            pacer_queue_ms: 0,
            in_grace: false,
            reconnects: 0,
        }
    }
}

/// RTCP feedback summary parsed from a (compound) RTCP packet (matches C++ `RtcpFeedbackSummary`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RtcpFeedbackSummary {
    pub plis: i32,
    /// RFC 5104 FIR (PT 206 FMT 4) and legacy RFC 2032 FIR (PT 196).
    pub firs: i32,
    /// Sequence numbers requested in generic NACKs.
    pub nacked_packets: i32,
    /// True when a report block for `media_ssrc` was present.
    pub has_report: bool,
    pub fraction_lost: f64,
    /// LSR (middle 32 bits of our SR's NTP time).
    pub last_sr: u32,
    /// DLSR in 1/65536 s units.
    pub delay_since_sr: u32,
    /// Interarrival jitter in RTP timestamp units.
    pub jitter: u32,
    pub remb_bps: Option<u64>,
}

// -----------------------------------------------------------------------------------------------
// Pure SDP / Codec / RTCP helpers (exposed for unit tests and offer negotiation)
// -----------------------------------------------------------------------------------------------

/// One codec entry from an SDP `m=` section (`a=rtpmap`, `a=fmtp`, plus linked RTX PT if offered).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdpMediaCodec {
    pub pt: u8,
    pub format: String,
    pub clock_rate: u32,
    pub fmtps: Vec<String>,
    pub rtx_pt: Option<u8>,
}

/// Parsed SDP media section (lightweight representation for codec/extmap selection & unit tests).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SdpMediaSection {
    pub media_type: String,
    pub mid: String,
    pub codecs: Vec<SdpMediaCodec>,
    pub extmaps: Vec<(u8, String)>,
}

impl SdpMediaSection {
    pub fn new(media_type: impl Into<String>, mid: impl Into<String>) -> Self {
        Self {
            media_type: media_type.into(),
            mid: mid.into(),
            codecs: Vec::new(),
            extmaps: Vec::new(),
        }
    }

    pub fn add_codec(
        &mut self,
        pt: u8,
        format: impl Into<String>,
        clock_rate: u32,
        fmtp: Option<&str>,
    ) {
        let mut fmtps = Vec::new();
        if let Some(f) = fmtp
            && !f.is_empty()
        {
            fmtps.push(f.to_string());
        }
        self.codecs.push(SdpMediaCodec {
            pt,
            format: format.into(),
            clock_rate,
            fmtps,
            rtx_pt: None,
        });
    }

    pub fn add_h264(&mut self, pt: u8, fmtp: Option<&str>) {
        self.add_codec(pt, "H264", 90_000, fmtp);
    }

    pub fn add_h265(&mut self, pt: u8, fmtp: Option<&str>) {
        self.add_codec(pt, "H265", 90_000, fmtp);
    }

    pub fn add_vp8(&mut self, pt: u8) {
        self.add_codec(pt, "VP8", 90_000, None);
    }

    pub fn add_opus(&mut self, pt: u8) {
        self.add_codec(pt, "opus", 48_000, None);
    }

    pub fn add_pcmu(&mut self, pt: u8) {
        self.add_codec(pt, "PCMU", 8_000, None);
    }

    pub fn codec_by_pt(&self, pt: u8) -> Option<&SdpMediaCodec> {
        self.codecs.iter().find(|c| c.pt == pt)
    }
}

struct SectionBuilder {
    sec: SdpMediaSection,
    m_pts: Vec<u8>,
    rtpmaps: Vec<(u8, String)>,
    fmtps: Vec<(u8, String)>,
}

/// Parses `m=` sections from an SDP string into `SdpMediaSection` entries (preserving payload order).
pub fn parse_sdp_media_sections(sdp: &str) -> Vec<SdpMediaSection> {
    let mut sections: Vec<SdpMediaSection> = Vec::new();
    let mut current: Option<SectionBuilder> = None;

    let finalize = |b: SectionBuilder| -> SdpMediaSection {
        let SectionBuilder {
            mut sec,
            m_pts,
            rtpmaps,
            fmtps,
        } = b;
        // Identify RTX PTs (`a=rtpmap:<rtx> rtx/...` + `a=fmtp:<rtx> apt=<primary>`).
        let mut rtx_for: Vec<(u8, u8)> = Vec::new();
        for (pt, val) in &rtpmaps {
            let fmt = val.split('/').next().unwrap_or("");
            if fmt.eq_ignore_ascii_case("rtx") {
                for (fpt, fline) in &fmtps {
                    if fpt == pt {
                        let kv = fmtp_pairs(std::slice::from_ref(fline));
                        let apt = fmtp_int(&kv, "apt", -1);
                        if (0..=127).contains(&apt) {
                            rtx_for.push((apt as u8, *pt));
                        }
                    }
                }
            }
        }

        for pt in m_pts {
            let Some((_, val)) = rtpmaps.iter().find(|(p, _)| *p == pt) else {
                // Static audio PTs when rtpmap is omitted.
                if pt == 0 {
                    sec.add_pcmu(0);
                }
                continue;
            };
            let mut parts = val.split('/');
            let format = parts.next().unwrap_or("").to_string();
            let clock_rate = parts
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(90_000);
            let codec_fmtps: Vec<String> = fmtps
                .iter()
                .filter(|(p, _)| *p == pt)
                .map(|(_, line)| line.clone())
                .collect();
            let rtx_pt = rtx_for
                .iter()
                .find(|(apt, _)| *apt == pt)
                .map(|(_, rtx)| *rtx);
            sec.codecs.push(SdpMediaCodec {
                pt,
                format,
                clock_rate,
                fmtps: codec_fmtps,
                rtx_pt,
            });
        }
        sec
    };

    for raw_line in sdp.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("m=") {
            if let Some(b) = current.take() {
                sections.push(finalize(b));
            }
            let mut parts = rest.split_whitespace();
            let media_type = parts.next().unwrap_or("").to_ascii_lowercase();
            let _port = parts.next();
            let _proto = parts.next();
            let pts: Vec<u8> = parts.filter_map(|p| p.parse::<u8>().ok()).collect();
            current = Some(SectionBuilder {
                sec: SdpMediaSection::new(media_type, ""),
                m_pts: pts,
                rtpmaps: Vec::new(),
                fmtps: Vec::new(),
            });
            continue;
        }
        let Some(b) = current.as_mut() else {
            continue;
        };
        if let Some(mid) = line.strip_prefix("a=mid:") {
            b.sec.mid = mid.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            if let Some((pt_str, val)) = rest.split_once(' ')
                && let Ok(pt) = pt_str.parse::<u8>()
            {
                b.rtpmaps.push((pt, val.trim().to_string()));
            }
        } else if let Some(rest) = line.strip_prefix("a=fmtp:") {
            if let Some((pt_str, val)) = rest.split_once(' ')
                && let Ok(pt) = pt_str.parse::<u8>()
            {
                b.fmtps.push((pt, val.trim().to_string()));
            }
        } else if let Some(rest) = line.strip_prefix("a=extmap:")
            && let Some((id_part, uri)) = rest.split_once(' ')
        {
            let id_str = id_part.split('/').next().unwrap_or(id_part);
            if let Ok(id) = id_str.parse::<u8>() {
                b.sec.extmaps.push((id, uri.trim().to_string()));
            }
        }
    }
    if let Some(b) = current.take() {
        sections.push(finalize(b));
    }
    sections
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum H264Family {
    ConstrainedBaseline,
    Baseline,
    Main,
    ConstrainedHigh,
    High,
    High444,
    Other,
}

fn h264_family(profile_idc: u8, iop: u8) -> H264Family {
    match profile_idc {
        0x42 => {
            if (iop & 0x40) != 0 {
                H264Family::ConstrainedBaseline
            } else {
                H264Family::Baseline
            }
        }
        0x4D => H264Family::Main,
        0x64 => {
            if (iop & 0x0C) == 0x0C {
                H264Family::ConstrainedHigh
            } else {
                H264Family::High
            }
        }
        0xF4 => H264Family::High444,
        _ => H264Family::Other,
    }
}

fn h264_family_name(f: H264Family) -> &'static str {
    match f {
        H264Family::ConstrainedBaseline => "constrained-baseline",
        H264Family::Baseline => "baseline",
        H264Family::Main => "main",
        H264Family::ConstrainedHigh => "constrained-high",
        H264Family::High => "high",
        H264Family::High444 => "high-444",
        H264Family::Other => "other",
    }
}

fn parse_profile_level_id(hex: &str) -> Option<[u8; 3]> {
    let bytes = hex.as_bytes();
    if bytes.len() < 6 {
        return None;
    }
    let mut out = [0u8; 3];
    for i in 0..3 {
        let mut v = 0u8;
        for k in 0..2 {
            let c = bytes[i * 2 + k];
            v <<= 4;
            match c {
                b'0'..=b'9' => v |= c - b'0',
                b'a'..=b'f' => v |= c - b'a' + 10,
                b'A'..=b'F' => v |= c - b'A' + 10,
                _ => return None,
            }
        }
        out[i] = v;
    }
    Some(out)
}

fn family_preference(stream: H264Family, offered: H264Family) -> i32 {
    use H264Family::*;
    const K_HIGH: [H264Family; 6] = [
        High,
        ConstrainedHigh,
        Main,
        High444,
        ConstrainedBaseline,
        Baseline,
    ];
    const K_CHIGH: [H264Family; 6] = [
        ConstrainedHigh,
        High,
        High444,
        Main,
        ConstrainedBaseline,
        Baseline,
    ];
    const K_MAIN: [H264Family; 6] = [
        Main,
        High,
        ConstrainedHigh,
        High444,
        ConstrainedBaseline,
        Baseline,
    ];
    const K_CB: [H264Family; 6] = [
        ConstrainedBaseline,
        Baseline,
        Main,
        ConstrainedHigh,
        High,
        High444,
    ];
    const K_BASE: [H264Family; 6] = [
        Baseline,
        ConstrainedBaseline,
        Main,
        High,
        ConstrainedHigh,
        High444,
    ];
    const K_444: [H264Family; 6] = [
        High444,
        High,
        ConstrainedHigh,
        Main,
        ConstrainedBaseline,
        Baseline,
    ];
    let order = match stream {
        ConstrainedHigh => &K_CHIGH,
        Main => &K_MAIN,
        ConstrainedBaseline => &K_CB,
        Baseline => &K_BASE,
        High444 => &K_444,
        _ => &K_HIGH,
    };
    for (i, &cand) in order.iter().enumerate() {
        if cand == offered {
            return 60 - (i as i32) * 10;
        }
    }
    0
}

fn fmtp_pairs(fmtps: &[String]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in fmtps {
        for raw_item in line.split(';') {
            let item = raw_item.trim_matches([' ', '\r', '\n']);
            if item.is_empty() {
                continue;
            }
            if let Some((k, v)) = item.split_once('=') {
                out.push((k.to_ascii_lowercase(), v.to_string()));
            } else {
                out.push((item.to_ascii_lowercase(), String::new()));
            }
        }
    }
    out
}

fn fmtp_int(kv: &[(String, String)], key: &str, fallback: i32) -> i32 {
    for (k, v) in kv {
        if k != key {
            continue;
        }
        return parse_c_strtol(v).unwrap_or(fallback);
    }
    fallback
}

fn fmtp_string(kv: &[(String, String)], key: &str) -> String {
    for (k, v) in kv {
        if k == key {
            return v.clone();
        }
    }
    String::new()
}

fn parse_c_strtol(s: &str) -> Option<i32> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let neg = match bytes[i] {
        b'-' => {
            i += 1;
            true
        }
        b'+' => {
            i += 1;
            false
        }
        _ => false,
    };
    let start = i;
    let mut acc: i64 = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        acc = acc
            .saturating_mul(10)
            .saturating_add(i64::from(bytes[i] - b'0'));
        i += 1;
    }
    if i == start {
        return None;
    }
    let val = if neg { -acc } else { acc };
    Some(val.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32)
}

fn h265_profile_name(profile_id: u8) -> &'static str {
    match profile_id {
        1 => "main",
        2 => "main10",
        3 => "main-still",
        4 => "rext",
        _ => "other",
    }
}

/// Selects the best H.264 payload type from a video SDP media section (matches C++ `selectH264PayloadType`).
pub fn select_h264_payload_type(
    media: &SdpMediaSection,
    stream: Option<H264SpsInfo>,
) -> Option<u8> {
    let stream_family = stream
        .map(|s| h264_family(s.profile_idc, s.constraint_flags))
        .unwrap_or(H264Family::High);
    let mut best_pt: Option<u8> = None;
    let mut best_score = -1i32;

    for c in &media.codecs {
        if !c.format.eq_ignore_ascii_case("h264") {
            continue;
        }
        let mut packetization_mode_1 = false;
        let mut asymmetry = false;
        let mut profile_level_id = "42001f".to_string(); // RFC 6184 default
        for fmtp in &c.fmtps {
            let low = fmtp.to_ascii_lowercase();
            if low.contains("packetization-mode=1") {
                packetization_mode_1 = true;
            }
            if low.contains("level-asymmetry-allowed=1") {
                asymmetry = true;
            }
            if let Some(pos) = low.find("profile-level-id=") {
                let start = pos + 17;
                let end = (start + 6).min(low.len());
                if low.is_char_boundary(start) && low.is_char_boundary(end) {
                    profile_level_id = low[start..end].to_string();
                }
            }
        }
        let offered = parse_profile_level_id(&profile_level_id)
            .map(|pl| h264_family(pl[0], pl[1]))
            .unwrap_or(H264Family::Other);
        let score = if packetization_mode_1 { 1000 } else { 100 }
            + family_preference(stream_family, offered)
            + i32::from(asymmetry);
        if score > best_score {
            best_score = score;
            best_pt = Some(c.pt);
        }
    }
    best_pt
}

/// Selects the best H.265 payload type from a video SDP media section (matches C++ `selectH265PayloadType`).
pub fn select_h265_payload_type(
    media: &SdpMediaSection,
    stream: Option<H265StreamInfo>,
) -> Option<u8> {
    let stream_profile = stream
        .filter(|s| s.profile_idc != 0)
        .map(|s| i32::from(s.profile_idc))
        .unwrap_or(1);
    let stream_tier = stream.map(|s| i32::from(s.tier_flag)).unwrap_or(0);
    let stream_level = stream
        .filter(|s| s.level_idc != 0)
        .map(|s| i32::from(s.level_idc))
        .unwrap_or(0);

    let mut best_pt: Option<u8> = None;
    let mut best_score = -1i32;

    for c in &media.codecs {
        if !c.format.eq_ignore_ascii_case("h265") && !c.format.eq_ignore_ascii_case("hevc") {
            continue;
        }
        let kv = fmtp_pairs(&c.fmtps);
        if fmtp_int(&kv, "profile-space", 0) != 0 {
            continue;
        }
        let tx_mode = fmtp_string(&kv, "tx-mode").to_ascii_lowercase();
        if !tx_mode.is_empty() && tx_mode != "srst" {
            continue;
        }
        let profile = fmtp_int(&kv, "profile-id", 1);
        let tier = fmtp_int(&kv, "tier-flag", 0);
        let level = fmtp_int(&kv, "level-id", 93);

        let mut score = if profile == stream_profile {
            600
        } else if stream_profile == 1 && profile == 2 {
            500
        } else if profile == 4 {
            300
        } else {
            100
        };
        if tier >= stream_tier {
            score += 20;
        }
        if stream_level == 0 || level >= stream_level {
            score += 10;
        }
        if score > best_score {
            best_score = score;
            best_pt = Some(c.pt);
        }
    }
    best_pt
}

/// Lowest HEVC Main-tier `level-id` (`30 * level`) for picture size, frame rate, and bitrate
/// (H.265 Table A.8 / A.9; matches C++ `h265LevelIdFor`).
pub fn h265_level_id_for(width: u32, height: u32, fps: u32, kbps: u32) -> u8 {
    struct Level {
        id: u8,
        max_luma_ps: u64,
        max_luma_sr: u64,
        max_br_kbps: u32,
    }
    const LEVELS: [Level; 13] = [
        Level {
            id: 30,
            max_luma_ps: 36_864,
            max_luma_sr: 552_960,
            max_br_kbps: 128,
        },
        Level {
            id: 60,
            max_luma_ps: 122_880,
            max_luma_sr: 3_686_400,
            max_br_kbps: 1_500,
        },
        Level {
            id: 63,
            max_luma_ps: 245_760,
            max_luma_sr: 7_372_800,
            max_br_kbps: 3_000,
        },
        Level {
            id: 90,
            max_luma_ps: 552_960,
            max_luma_sr: 16_588_800,
            max_br_kbps: 6_000,
        },
        Level {
            id: 93,
            max_luma_ps: 983_040,
            max_luma_sr: 33_177_600,
            max_br_kbps: 10_000,
        },
        Level {
            id: 120,
            max_luma_ps: 2_228_224,
            max_luma_sr: 66_846_720,
            max_br_kbps: 12_000,
        },
        Level {
            id: 123,
            max_luma_ps: 2_228_224,
            max_luma_sr: 133_693_440,
            max_br_kbps: 20_000,
        },
        Level {
            id: 150,
            max_luma_ps: 8_912_896,
            max_luma_sr: 267_386_880,
            max_br_kbps: 25_000,
        },
        Level {
            id: 153,
            max_luma_ps: 8_912_896,
            max_luma_sr: 534_773_760,
            max_br_kbps: 40_000,
        },
        Level {
            id: 156,
            max_luma_ps: 8_912_896,
            max_luma_sr: 1_069_547_520,
            max_br_kbps: 60_000,
        },
        Level {
            id: 180,
            max_luma_ps: 35_651_584,
            max_luma_sr: 1_069_547_520,
            max_br_kbps: 60_000,
        },
        Level {
            id: 183,
            max_luma_ps: 35_651_584,
            max_luma_sr: 2_139_095_040,
            max_br_kbps: 120_000,
        },
        Level {
            id: 186,
            max_luma_ps: 35_651_584,
            max_luma_sr: 4_278_190_080,
            max_br_kbps: 240_000,
        },
    ];
    let ps = u64::from(width) * u64::from(height);
    let sr = ps.saturating_mul(u64::from(fps.max(1)));
    for l in &LEVELS {
        if ps <= l.max_luma_ps && sr <= l.max_luma_sr && kbps <= l.max_br_kbps {
            return l.id;
        }
    }
    186
}

/// Builds the answer `a=fmtp` value for the chosen H.265 PT (matches C++ `h265AnswerFmtp`).
pub fn h265_answer_fmtp(offered_fmtps: &[String], level_id: i32) -> String {
    let mut kv = fmtp_pairs(offered_fmtps);
    if level_id > 0 {
        let mut replaced = false;
        let lvl = level_id.to_string();
        for (k, v) in &mut kv {
            if k == "level-id" {
                *v = lvl.clone();
                replaced = true;
            }
        }
        if !replaced {
            kv.push(("level-id".to_string(), lvl));
        }
    }
    let mut out = String::new();
    for (k, v) in kv {
        if !out.is_empty() {
            out.push(';');
        }
        if v.is_empty() {
            out.push_str(&k);
        } else {
            out.push_str(&k);
            out.push('=');
            out.push_str(&v);
        }
    }
    out
}

/// Selects the first Opus payload type from an audio SDP media section (matches C++ `selectOpusPayloadType`).
pub fn select_opus_payload_type(media: &SdpMediaSection) -> Option<u8> {
    media
        .codecs
        .iter()
        .find(|c| c.format.eq_ignore_ascii_case("opus"))
        .map(|c| c.pt)
}

fn read_be16(b: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([b[off], b[off + 1]])
}

fn read_be32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Parses one (possibly compound) RTCP packet for feedback targeting `media_ssrc`
/// (matches C++ `WebRtcGatewaySession::parseRtcpFeedback`).
pub fn parse_rtcp_feedback(b: &[u8], media_ssrc: u32) -> RtcpFeedbackSummary {
    let mut out = RtcpFeedbackSummary::default();
    let mut off = 0usize;

    let read_blocks = |out: &mut RtcpFeedbackSummary, mut at: usize, end: usize, count: usize| {
        for _ in 0..count {
            if at + 24 > end {
                break;
            }
            if read_be32(b, at) == media_ssrc {
                out.has_report = true;
                out.fraction_lost = f64::from(b[at + 4]) / 256.0;
                out.jitter = read_be32(b, at + 12);
                out.last_sr = read_be32(b, at + 16);
                out.delay_since_sr = read_be32(b, at + 20);
            }
            at += 24;
        }
    };

    while off + 4 <= b.len() {
        let first = b[off];
        if (first >> 6) != 2 {
            break;
        }
        let count = usize::from(first & 0x1F);
        let pt = b[off + 1];
        let len = (usize::from(read_be16(b, off + 2)) + 1) * 4;
        if off + len > b.len() {
            break;
        }
        let end = off + len;
        match pt {
            200 => {
                // SR: 4 header + 4 SSRC + 20 sender info, then report blocks.
                if len >= 28 {
                    read_blocks(&mut out, off + 28, end, count);
                }
            }
            201 => {
                // RR
                if len >= 8 {
                    read_blocks(&mut out, off + 8, end, count);
                }
            }
            196 => {
                // Legacy FIR (RFC 2032)
                out.firs += 1;
            }
            205 => {
                // RTPFB; FMT 1 = generic NACK, FCI = PID(16) BLP(16)
                if count == 1 && len >= 12 {
                    let media = read_be32(b, off + 8);
                    if media == media_ssrc || media == 0 {
                        let mut at = off + 12;
                        while at + 4 <= end {
                            let blp = read_be16(b, at + 2);
                            out.nacked_packets += 1 + (blp.count_ones() as i32);
                            at += 4;
                        }
                    }
                }
            }
            206 => {
                // PSFB
                if len >= 12 {
                    if count == 1 {
                        // PLI
                        let media = read_be32(b, off + 8);
                        if media == media_ssrc || media == 0 {
                            out.plis += 1;
                        }
                    } else if count == 4 {
                        // FIR (RFC 5104): FCI = SSRC(32) seq(8) reserved(24)
                        let mut at = off + 12;
                        while at + 8 <= end {
                            if read_be32(b, at) == media_ssrc {
                                out.firs += 1;
                                break;
                            }
                            at += 8;
                        }
                    } else if count == 15 && len >= 20 && &b[off + 12..off + 16] == b"REMB" {
                        let exp = b[off + 17] >> 2;
                        let mantissa = (u32::from(b[off + 17] & 0x03) << 16)
                            | (u32::from(b[off + 18]) << 8)
                            | u32::from(b[off + 19]);
                        if exp <= 46 {
                            out.remb_bps = Some(u64::from(mantissa) << exp);
                        }
                    }
                }
            }
            _ => {}
        }
        off = end;
    }
    out
}

/// Extracts `a=ice-ufrag:` from an SDP string (matches C++ `sdpIceUfrag`).
pub fn sdp_ice_ufrag(sdp: &str) -> String {
    let Some(pos) = sdp.find("a=ice-ufrag:") else {
        return String::new();
    };
    let rest = &sdp[pos + 12..];
    let end = rest.find(['\r', '\n', ' ']).unwrap_or(rest.len());
    rest[..end].to_string()
}

/// Extracts the `ufrag` attribute of a trickled ICE candidate line (matches C++ `candidateUfrag`).
pub fn candidate_ufrag(cand: &str) -> String {
    let Some(pos) = cand.find(" ufrag ") else {
        return String::new();
    };
    let rest = &cand[pos + 7..];
    let end = rest.find(' ').unwrap_or(rest.len());
    rest[..end].to_string()
}

fn sdp_fingerprint(sdp: &str) -> String {
    let Some(pos) = sdp.find("a=fingerprint:") else {
        return String::new();
    };
    let rest = &sdp[pos + 14..];
    let end = rest.find(['\r', '\n']).unwrap_or(rest.len());
    rest[..end].to_string()
}

fn normalize_candidate_attr(cand: &str) -> String {
    let s = cand.strip_prefix("a=").unwrap_or(cand);
    s.trim_end_matches(['\r', '\n', ' ']).to_string()
}

// -----------------------------------------------------------------------------------------------
// VideoPacer — exact port of C++ `WebRtcGatewaySession::VideoPacer` burst/rate logic
// -----------------------------------------------------------------------------------------------

/// Token-bucket video packet pacer (exact match to C++ `VideoPacer`):
/// - Burst: 12,000 bytes
/// - Rate: `max(2_000_000 B/s [16 Mbit/s], 4.0 * 1s_input_rate)`
/// - Max queue hold: 40 ms
/// - Optional deterministic test RTP packet loss (`OVIORA_GECIT_TEST_KAYIP`, permille).
pub struct VideoPacer {
    enabled: bool,
    loss_permille: i32,
    rng_state: u32,
    budget: f64,
    last: Instant,
    buckets: [u64; 4],
    bucket_start: Instant,
    bucket_idx: usize,
    delay_sum_ms: f64,
    delay_count: u64,
    delay_window_start: Instant,
    last_mean_delay_ms: i32,
    queue: VecDeque<(SocketAddr, Vec<u8>, Instant)>,
}

impl VideoPacer {
    const BURST_BYTES: f64 = 12_000.0;
    const MIN_RATE_BYTES: f64 = 2_000_000.0; // 16 Mbit/s
    const MAX_DELAY: Duration = Duration::from_millis(40);

    pub fn new(enabled: bool, loss_permille: i32, now: Instant) -> Self {
        Self {
            enabled,
            loss_permille,
            rng_state: 0x0071,
            budget: Self::BURST_BYTES,
            last: now,
            buckets: [0; 4],
            bucket_start: now,
            bucket_idx: 0,
            delay_sum_ms: 0.0,
            delay_count: 0,
            delay_window_start: now,
            last_mean_delay_ms: 0,
            queue: VecDeque::new(),
        }
    }

    pub fn mean_queue_ms(&self) -> i32 {
        self.last_mean_delay_ms
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn clear(&mut self) {
        self.queue.clear();
    }

    fn count_bytes(&mut self, now: Instant, n: usize) {
        while now.saturating_duration_since(self.bucket_start) >= Duration::from_millis(250) {
            self.bucket_start += Duration::from_millis(250);
            self.bucket_idx = (self.bucket_idx + 1) % self.buckets.len();
            self.buckets[self.bucket_idx] = 0;
            if now.saturating_duration_since(self.bucket_start) > Duration::from_secs(2) {
                self.buckets = [0; 4];
                self.bucket_start = now;
            }
        }
        self.buckets[self.bucket_idx] = self.buckets[self.bucket_idx].saturating_add(n as u64);
    }

    fn rate_bytes_per_sec(&self) -> f64 {
        let sum: u64 = self.buckets.iter().sum();
        Self::MIN_RATE_BYTES.max(4.0 * (sum as f64))
    }

    fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.budget = Self::BURST_BYTES.min(self.budget + dt * self.rate_bytes_per_sec());
        self.last = now;
    }

    fn record_delay(&mut self, now: Instant, ms: f64) {
        self.delay_sum_ms += ms;
        self.delay_count += 1;
        if now.saturating_duration_since(self.delay_window_start) >= Duration::from_secs(1) {
            self.last_mean_delay_ms = if self.delay_count > 0 {
                (self.delay_sum_ms / (self.delay_count as f64)).round() as i32
            } else {
                0
            };
            self.delay_sum_ms = 0.0;
            self.delay_count = 0;
            self.delay_window_start = now;
        }
    }

    fn drop_for_test(&mut self) -> bool {
        if self.loss_permille <= 0 {
            return false;
        }
        // Park-Miller LCG matching `std::minstd_rand{0x0071u}`.
        self.rng_state = ((u64::from(self.rng_state) * 48_271) % 2_147_483_647) as u32;
        ((self.rng_state % 1000) as i32) < self.loss_permille
    }

    /// Submits one outgoing video RTP packet.
    /// Returns `Some((dest, data))` if it should be transmitted immediately, or `None` if queued or dropped.
    pub fn push(
        &mut self,
        dest: SocketAddr,
        data: Vec<u8>,
        now: Instant,
    ) -> Option<(SocketAddr, Vec<u8>)> {
        self.refill(now);
        self.count_bytes(now, data.len());
        if self.drop_for_test() {
            return None;
        }
        if !self.enabled || (self.queue.is_empty() && self.budget > 0.0) {
            self.budget -= data.len() as f64;
            self.record_delay(now, 0.0);
            Some((dest, data))
        } else {
            self.queue.push_back((dest, data, now));
            None
        }
    }

    /// Drains packets whose budget is ready or that have waited `>= MAX_DELAY`.
    pub fn drain_due(&mut self, now: Instant) -> Vec<(SocketAddr, Vec<u8>)> {
        let mut out = Vec::new();
        self.refill(now);
        while let Some((_, _, at)) = self.queue.front() {
            if self.budget <= 0.0 && now.saturating_duration_since(*at) < Self::MAX_DELAY {
                break;
            }
            if let Some((dest, data, enqueued_at)) = self.queue.pop_front() {
                self.budget -= data.len() as f64;
                let delay_ms = now.saturating_duration_since(enqueued_at).as_secs_f64() * 1000.0;
                self.record_delay(now, delay_ms);
                out.push((dest, data));
            }
        }
        out
    }
}

// -----------------------------------------------------------------------------------------------
// UDP port binding + local IP & minimal RFC 5389 STUN client helper
// -----------------------------------------------------------------------------------------------

fn detect_host_ipv4() -> Ipv4Addr {
    if let Ok(sock) = StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        && sock.connect("8.8.8.8:80").is_ok()
        && let Ok(SocketAddr::V4(v4)) = sock.local_addr()
        && !v4.ip().is_unspecified()
    {
        return *v4.ip();
    }
    Ipv4Addr::LOCALHOST
}

fn bind_udp_in_range(udp_begin: u16, udp_end: u16) -> Result<(UdpSocket, u16), String> {
    let range_len = u32::from(udp_end.saturating_sub(udp_begin)) + 1;
    let start_offset = u32::from(NEXT_UDP_OFFSET.fetch_add(1, Ordering::Relaxed)) % range_len;

    for i in 0..range_len {
        let port = udp_begin + ((start_offset + i) % range_len) as u16;
        if let Ok(std_sock) = StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)) {
            if let Err(e) = std_sock.set_nonblocking(true) {
                return Err(format!("UDP nonblocking hatasi: {e}"));
            }
            match UdpSocket::from_std(std_sock) {
                Ok(sock) => return Ok((sock, port)),
                Err(e) => return Err(format!("tokio UdpSocket hatasi: {e}")),
            }
        }
    }
    Err(format!(
        "UDP portu acilamadi ({udp_begin}-{udp_end} araligi dolu)"
    ))
}

const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;

fn build_stun_binding_request(tx_id: [u8; 12]) -> [u8; 20] {
    let mut pkt = [0u8; 20];
    pkt[0..2].copy_from_slice(&0x0001u16.to_be_bytes()); // Binding Request
    pkt[2..4].copy_from_slice(&0u16.to_be_bytes()); // Length = 0
    pkt[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt[8..20].copy_from_slice(&tx_id);
    pkt
}

/// Parses a STUN Binding Success Response (`0x0101`) for `XOR-MAPPED-ADDRESS` (`0x0020`)
/// or `MAPPED-ADDRESS` (`0x0001`).
fn parse_stun_binding_response(pkt: &[u8], expected_tx_id: &[u8; 12]) -> Option<SocketAddr> {
    if pkt.len() < 20 {
        return None;
    }
    if u16::from_be_bytes([pkt[0], pkt[1]]) != 0x0101 {
        return None;
    }
    if u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]) != STUN_MAGIC_COOKIE {
        return None;
    }
    if &pkt[8..20] != expected_tx_id {
        return None;
    }
    let msg_len = usize::from(u16::from_be_bytes([pkt[2], pkt[3]]));
    let end = (20 + msg_len).min(pkt.len());
    let mut off = 20usize;
    let mut mapped_fallback: Option<SocketAddr> = None;

    while off + 4 <= end {
        let attr_type = u16::from_be_bytes([pkt[off], pkt[off + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]));
        let val_start = off + 4;
        let val_end = val_start + attr_len;
        if val_end > end {
            break;
        }
        let val = &pkt[val_start..val_end];
        if attr_type == 0x0020 && val.len() >= 8 && val[1] == 0x01 {
            // XOR-MAPPED-ADDRESS IPv4
            let port = u16::from_be_bytes([val[2], val[3]]) ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
            let ip = Ipv4Addr::new(
                val[4] ^ cookie[0],
                val[5] ^ cookie[1],
                val[6] ^ cookie[2],
                val[7] ^ cookie[3],
            );
            return Some(SocketAddr::new(IpAddr::V4(ip), port));
        } else if attr_type == 0x0001 && val.len() >= 8 && val[1] == 0x01 {
            // MAPPED-ADDRESS IPv4
            let port = u16::from_be_bytes([val[2], val[3]]);
            let ip = Ipv4Addr::new(val[4], val[5], val[6], val[7]);
            mapped_fallback = Some(SocketAddr::new(IpAddr::V4(ip), port));
        }
        let padded = (attr_len + 3) & !3;
        off = val_start + padded;
    }
    mapped_fallback
}

fn parse_stun_host_port(uri: &str) -> Option<String> {
    let rest = uri
        .strip_prefix("stun:")
        .or_else(|| uri.strip_prefix("stuns:"))
        .unwrap_or(uri)
        .trim();
    if rest.is_empty() {
        return None;
    }
    if rest.contains(':') {
        Some(rest.to_string())
    } else {
        Some(format!("{rest}:3478"))
    }
}

// -----------------------------------------------------------------------------------------------
// Shared state + Worker loop
// -----------------------------------------------------------------------------------------------

struct LinkMonitor {
    last_activity: Option<Instant>,
    fraction_lost: f64,
    rr_at: Option<Instant>,
    rtt_ms: i32,
    rtt_at: Option<Instant>,
    fallback_rtt_ms: i32,
    remb_bps: u64,
    remb_at: Option<Instant>,
}

impl Default for LinkMonitor {
    fn default() -> Self {
        Self {
            last_activity: None,
            fraction_lost: -1.0,
            rr_at: None,
            rtt_ms: -1,
            rtt_at: None,
            fallback_rtt_ms: -1,
            remb_bps: 0,
            remb_at: None,
        }
    }
}

impl LinkMonitor {
    fn touch(&mut self, now: Instant) {
        self.last_activity = Some(now);
    }

    fn reset_activity(&mut self) {
        self.last_activity = None;
        self.fraction_lost = -1.0;
        self.rr_at = None;
        self.rtt_ms = -1;
        self.rtt_at = None;
        self.fallback_rtt_ms = -1;
        self.remb_bps = 0;
        self.remb_at = None;
    }
}

#[derive(Default)]
struct SpsState {
    last_sps: Vec<u8>,
    stream_sps: Option<H264SpsInfo>,
    stream_h265: Option<H265StreamInfo>,
    negotiated_h265_level: i32,
    negotiated_profile: String,
    hint_width: u32,
    hint_height: u32,
    hint_fps: u32,
    hint_kbps: u32,
}

#[derive(Default)]
struct LinkState {
    grace_active: bool,
    grace_deadline: Option<Instant>,
    feedback_gap: bool,
    ever_connected: bool,
}

struct CodecState {
    requested: VideoCodec,
    locked: Option<VideoCodec>,
}

struct SharedState {
    short_id: String,
    udp_begin: u16,
    udp_end: u16,
    public_address: String,
    stun_servers: Vec<String>,
    callbacks: WebRtcSessionCallbacks,
    congestion_hook_enabled: bool,
    test_drop_frame_every: u64,

    codec_mu: Mutex<CodecState>,
    codec_cv: Condvar,
    send_h265: AtomicBool,

    sps_mu: Mutex<SpsState>,
    monitor_mu: Mutex<LinkMonitor>,
    link_mu: Mutex<LinkState>,
    pli_mu: Mutex<Option<Instant>>,
    dc_state_mu: Mutex<(String, BrowserStatsReport, Option<Instant>)>,

    closed: AtomicBool,
    connected: AtomicBool,
    end_notified: AtomicBool,
    video_track_open: AtomicBool,
    audio_track_open: AtomicBool,
    video_paused: AtomicBool,
    need_keyframe: AtomicBool,

    reconnects: AtomicU32,
    frames_held: AtomicU64,
    video_frames_sent: AtomicU64,
    video_bytes_sent: AtomicU64,
    audio_bytes_sent: AtomicU64,
    audio_samples_sent: AtomicU64,
    test_frame_counter: AtomicU64,
    plis_received: AtomicU64,
    firs_received: AtomicU64,
    nacked_packets: AtomicU64,
    pacer_queue_ms: AtomicI32,
}

impl SharedState {
    fn trigger_pli(&self, force: bool) {
        {
            let mut last = self.pli_mu.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if !force
                && let Some(prev) = *last
                && now.saturating_duration_since(prev) < Duration::from_millis(500)
            {
                return;
            }
            *last = Some(now);
        }
        if !self.closed.load(Ordering::Acquire)
            && let Some(cb) = &self.callbacks.on_pli_requested
        {
            cb();
        }
    }

    fn start_grace(&self, why: &str) {
        let mut link = self.link_mu.lock().unwrap_or_else(|e| e.into_inner());
        if link.grace_active || self.end_notified.load(Ordering::Acquire) {
            return;
        }
        link.grace_active = true;
        link.grace_deadline = Some(Instant::now() + DISCONNECT_GRACE);
        log::info(
            "gecit-webrtc",
            format!(
                "wsid={} browser link down ({why}): keeping session and PS5 link for {} s",
                self.short_id,
                DISCONNECT_GRACE.as_secs()
            ),
        );
    }

    fn cancel_grace(&self, why: &str) {
        let mut link = self.link_mu.lock().unwrap_or_else(|e| e.into_inner());
        if !link.grace_active || link.feedback_gap {
            return;
        }
        link.grace_active = false;
        link.grace_deadline = None;
        log::info(
            "gecit-webrtc",
            format!("wsid={} browser link back ({why})", self.short_id),
        );
    }

    fn end_link(&self, reason: &str) {
        if self.closed.load(Ordering::Acquire) || self.end_notified.swap(true, Ordering::AcqRel) {
            return;
        }
        {
            let mut link = self.link_mu.lock().unwrap_or_else(|e| e.into_inner());
            link.grace_active = false;
            link.grace_deadline = None;
        }
        log::info(
            "gecit-webrtc",
            format!("wsid={} browser link ended ({reason})", self.short_id),
        );
        if let Some(cb) = &self.callbacks.on_disconnected {
            cb(reason.to_string());
        }
    }

    fn stats_snapshot(&self) -> WebRtcStatsSnapshot {
        let now = Instant::now();
        let mut s = WebRtcStatsSnapshot {
            video_frames_sent: self.video_frames_sent.load(Ordering::Relaxed),
            video_bytes_sent: self.video_bytes_sent.load(Ordering::Relaxed),
            audio_bytes_sent: self.audio_bytes_sent.load(Ordering::Relaxed),
            connected: self.connected.load(Ordering::Relaxed),
            plis_received: self.plis_received.load(Ordering::Relaxed),
            firs_received: self.firs_received.load(Ordering::Relaxed),
            nacked_packets: self.nacked_packets.load(Ordering::Relaxed),
            frames_held_for_keyframe: self.frames_held.load(Ordering::Relaxed),
            reconnects: self.reconnects.load(Ordering::Relaxed),
            pacer_queue_ms: self.pacer_queue_ms.load(Ordering::Relaxed),
            ..Default::default()
        };
        {
            let mon = self.monitor_mu.lock().unwrap_or_else(|e| e.into_inner());
            if mon.fraction_lost >= 0.0
                && mon
                    .rr_at
                    .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(5))
            {
                s.rr_loss = mon.fraction_lost;
            }
            if mon.rtt_ms >= 0
                && mon
                    .rtt_at
                    .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(5))
            {
                s.rtt_ms = mon.rtt_ms;
            } else if mon.fallback_rtt_ms >= 0 {
                s.rtt_ms = mon.fallback_rtt_ms;
            }
            if mon.remb_bps > 0
                && mon
                    .remb_at
                    .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(5))
            {
                s.remb_kbps = (mon.remb_bps / 1000) as i32;
            }
        }
        {
            let dc = self.dc_state_mu.lock().unwrap_or_else(|e| e.into_inner());
            if dc
                .2
                .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(15))
            {
                s.browser = dc.1;
            }
        }
        {
            let link = self.link_mu.lock().unwrap_or_else(|e| e.into_inner());
            s.in_grace = link.grace_active;
        }
        s
    }
}

enum SessionCmd {
    Signal {
        data: Value,
        reply: oneshot::Sender<Result<(), String>>,
    },
    VideoFrame {
        annex_b: Vec<u8>,
        now: Instant,
    },
    AudioPacket {
        opus: Vec<u8>,
        sample_pos: u64,
        now: Instant,
    },
    SendKontrol(String),
    Close {
        done: oneshot::Sender<()>,
    },
}

struct PendingCandidate {
    ufrag: String,
    cand_str: String,
}

struct ActiveRtc {
    rtc: Rtc,
    socket: UdpSocket,
    local_port: u16,
    host_ip: Ipv4Addr,
    pacer: VideoPacer,
    video_mid: Option<Mid>,
    video_pt: Option<Pt>,
    video_rtx_pt: Option<Pt>,
    audio_mid: Option<Mid>,
    audio_pt: Option<Pt>,
    playout_delay_enabled: bool,
    playout_min: u16,
    playout_max: u16,
    video_origin: Option<Instant>,
    kumanda_ch: Option<ChannelId>,
    kontrol_ch: Option<ChannelId>,
    ice_disconnected: bool,
    stun_tx_id: Option<[u8; 12]>,
    stun_done: bool,
    last_nacks_cumulative: u64,
    last_plis_cumulative: u64,
    last_firs_cumulative: u64,
}

impl ActiveRtc {
    fn destination_for_source(&self, source: SocketAddr) -> SocketAddr {
        if source.ip().is_loopback() {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), self.local_port)
        } else {
            SocketAddr::new(IpAddr::V4(self.host_ip), self.local_port)
        }
    }

    fn is_video_rtp_packet(&self, data: &[u8]) -> bool {
        if data.len() < 12 || (data[0] >> 6) != 2 {
            return false;
        }
        // RTCP uses packet types 192..=223 (200..=207 in practice); never pace RTCP.
        if (192..=223).contains(&data[1]) {
            return false;
        }
        let pt = data[1] & 0x7F;
        self.video_pt.is_some_and(|v| *v == pt) || self.video_rtx_pt.is_some_and(|r| *r == pt)
    }

    fn send_kontrol_text(&mut self, text: &str) {
        let Some(ch_id) = self.kontrol_ch else {
            return;
        };
        if let Some(mut ch) = self.rtc.channel(ch_id) {
            let _ = ch.write(false, text.as_bytes());
        }
    }
}

struct WorkerTrackers {
    next_sample_at: Instant,
    next_net_at: Instant,
    net_last_bytes: u64,
    sample_last_bytes: u64,
    sample_last_frames: u64,
    sample_kbps: i32,
    sample_fps: f64,
    bad_seconds: i32,
    min_rtt_ms: i32,
    last_suggest_at: Option<Instant>,
}

impl WorkerTrackers {
    fn new(now: Instant) -> Self {
        Self {
            next_sample_at: now + Duration::from_secs(1),
            next_net_at: now + Duration::from_secs(5),
            net_last_bytes: 0,
            sample_last_bytes: 0,
            sample_last_frames: 0,
            sample_kbps: 0,
            sample_fps: 0.0,
            bad_seconds: 0,
            min_rtt_ms: -1,
            last_suggest_at: None,
        }
    }
}

/// Manages one WebRTC session for a single `wsid` using `str0m` on a dedicated async sans-IO task.
pub struct WebRtcGatewaySession {
    shared: Arc<SharedState>,
    cmd_tx: mpsc::UnboundedSender<SessionCmd>,
    /// Keeps an internal runtime alive only when constructed outside an existing Tokio runtime.
    _owned_rt: Option<tokio::runtime::Runtime>,
}

impl WebRtcGatewaySession {
    /// Creates a new WebRTC gateway session and spawns its sans-IO loop on the current Tokio runtime
    /// (or a dedicated lightweight runtime if constructed from a non-Tokio thread, e.g. sync tests).
    pub fn new(
        wsid: impl Into<String>,
        config: &GatewayConfig,
        callbacks: WebRtcSessionCallbacks,
    ) -> Self {
        let wsid = wsid.into();
        let short_id = short_wsid(&wsid);
        let env = gateway_env();
        let shared = Arc::new(SharedState {
            short_id,
            udp_begin: config.udp_begin,
            udp_end: config.udp_end,
            public_address: config.public_address.clone(),
            stun_servers: config.stun_servers.clone(),
            callbacks,
            congestion_hook_enabled: env.congestion_hook,
            test_drop_frame_every: env.test_drop_frame_every.max(0) as u64,

            codec_mu: Mutex::new(CodecState {
                requested: VideoCodec::H264,
                locked: None,
            }),
            codec_cv: Condvar::new(),
            send_h265: AtomicBool::new(false),

            sps_mu: Mutex::new(SpsState::default()),
            monitor_mu: Mutex::new(LinkMonitor::default()),
            link_mu: Mutex::new(LinkState::default()),
            pli_mu: Mutex::new(None),
            dc_state_mu: Mutex::new((
                "baglaniyor".to_string(),
                BrowserStatsReport::default(),
                None,
            )),

            closed: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            end_notified: AtomicBool::new(false),
            video_track_open: AtomicBool::new(false),
            audio_track_open: AtomicBool::new(false),
            video_paused: AtomicBool::new(false),
            need_keyframe: AtomicBool::new(true),

            reconnects: AtomicU32::new(0),
            frames_held: AtomicU64::new(0),
            video_frames_sent: AtomicU64::new(0),
            video_bytes_sent: AtomicU64::new(0),
            audio_bytes_sent: AtomicU64::new(0),
            audio_samples_sent: AtomicU64::new(0),
            test_frame_counter: AtomicU64::new(0),
            plis_received: AtomicU64::new(0),
            firs_received: AtomicU64::new(0),
            nacked_packets: AtomicU64::new(0),
            pacer_queue_ms: AtomicI32::new(0),
        });

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let loop_shared = Arc::clone(&shared);
        let owned_rt = match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(session_loop(loop_shared, cmd_rx));
                None
            }
            Err(_) => {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build();
                match rt {
                    Ok(rt) => {
                        rt.spawn(session_loop(loop_shared, cmd_rx));
                        Some(rt)
                    }
                    Err(e) => {
                        log::error("gecit-webrtc", format!("tokio runtime olusturulamadi: {e}"));
                        None
                    }
                }
            }
        };

        Self {
            shared,
            cmd_tx,
            _owned_rt: owned_rt,
        }
    }

    /// Handles a browser signal (`{"type":"offer","sdp":...}` or `{"candidate":...,"mid":...}`).
    /// Waits for the sans-IO task to apply the signal so `video_codec()` is updated on return.
    pub fn handle_remote_signal(&self, data: &Value) -> Result<(), String> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err("oturum kapatildi".to_string());
        }
        if !data.is_object() {
            return Err("gecersiz sinyal JSON".to_string());
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCmd::Signal {
                data: data.clone(),
                reply: tx,
            })
            .map_err(|_| "oturum kapatildi".to_string())?;

        // Support being called from either sync or async context without deadlocking Tokio workers.
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| rx.blocking_recv())
                .map_err(|_| "oturum kapatildi".to_string())?
        } else {
            rx.blocking_recv()
                .map_err(|_| "oturum kapatildi".to_string())?
        }
    }

    /// Async counterpart of [`Self::handle_remote_signal`].
    pub async fn handle_remote_signal_async(&self, data: Value) -> Result<(), String> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err("oturum kapatildi".to_string());
        }
        if !data.is_object() {
            return Err("gecersiz sinyal JSON".to_string());
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCmd::Signal { data, reply: tx })
            .map_err(|_| "oturum kapatildi".to_string())?;
        rx.await.map_err(|_| "oturum kapatildi".to_string())?
    }

    /// Sends one Annex-B video access unit of the locked codec.
    pub fn send_video_frame(&self, annex_b: &[u8]) -> bool {
        if self.shared.closed.load(Ordering::Acquire) || annex_b.is_empty() {
            return false;
        }
        let h265 = self.shared.send_h265.load(Ordering::Relaxed);
        let scan = scan_access_unit(
            annex_b,
            if h265 {
                VideoCodec::H265
            } else {
                VideoCodec::H264
            },
        );
        if h265 && (!scan.sps.is_empty() || !scan.vps.is_empty()) {
            let ps = if !scan.sps.is_empty() {
                scan.sps
            } else {
                scan.vps
            };
            let mut sps_st = self.shared.sps_mu.lock().unwrap_or_else(|e| e.into_inner());
            if sps_st.last_sps.as_slice() != ps {
                sps_st.last_sps = ps.to_vec();
                let info = if !scan.sps.is_empty() {
                    parse_h265_sps(scan.sps)
                } else {
                    None
                }
                .or_else(|| {
                    if !scan.vps.is_empty() {
                        parse_h265_vps(scan.vps)
                    } else {
                        None
                    }
                });
                if let Some(info) = info {
                    sps_st.stream_h265 = Some(info);
                    log::info(
                        "gecit-webrtc",
                        format!(
                            "wsid={} PS5 H265 profile-id={} ({}) tier-flag={} level-id={} {}x{} {}bit",
                            self.shared.short_id,
                            info.profile_idc,
                            h265_profile_name(info.profile_idc),
                            info.tier_flag,
                            info.level_idc,
                            info.width,
                            info.height,
                            info.bit_depth_luma
                        ),
                    );
                    if !sps_st.negotiated_profile.is_empty() {
                        let kv = fmtp_pairs(std::slice::from_ref(&sps_st.negotiated_profile));
                        let neg_profile = fmtp_int(&kv, "profile-id", 1);
                        if neg_profile != i32::from(info.profile_idc)
                            && !(info.profile_idc == 1 && neg_profile == 2)
                        {
                            log::warn(
                                "gecit-webrtc",
                                format!(
                                    "wsid={} negotiated H265 profile-id={} differs from the PS5 stream ({}); the browser offered no closer match",
                                    self.shared.short_id, neg_profile, info.profile_idc
                                ),
                            );
                        }
                    }
                    if sps_st.negotiated_h265_level > 0
                        && i32::from(info.level_idc) > sps_st.negotiated_h265_level
                    {
                        log::info(
                            "gecit-webrtc",
                            format!(
                                "wsid={} PS5 H265 level-id {} above the answered {}",
                                self.shared.short_id, info.level_idc, sps_st.negotiated_h265_level
                            ),
                        );
                    }
                }
            }
        } else if !h265 && !scan.sps.is_empty() {
            let mut sps_st = self.shared.sps_mu.lock().unwrap_or_else(|e| e.into_inner());
            if sps_st.last_sps.as_slice() != scan.sps {
                sps_st.last_sps = scan.sps.to_vec();
                sps_st.stream_sps = parse_h264_sps(scan.sps);
                if let Some(info) = sps_st.stream_sps {
                    let f = h264_family(info.profile_idc, info.constraint_flags);
                    log::info(
                        "gecit-webrtc",
                        format!(
                            "wsid={} PS5 H264 profile {:02x}{:02x}{:02x} ({}) {}x{}",
                            self.shared.short_id,
                            info.profile_idc,
                            info.constraint_flags,
                            info.level_idc,
                            h264_family_name(f),
                            info.width,
                            info.height
                        ),
                    );
                    if let Some(plid) = parse_profile_level_id(&sps_st.negotiated_profile)
                        && family_preference(f, h264_family(plid[0], plid[1])) < 50
                    {
                        log::warn(
                            "gecit-webrtc",
                            format!(
                                "wsid={} negotiated profile {} differs from the PS5 stream ({}); the browser offered no closer match",
                                self.shared.short_id,
                                sps_st.negotiated_profile,
                                h264_family_name(f)
                            ),
                        );
                    }
                }
            }
        }

        if !self.shared.video_track_open.load(Ordering::Acquire) {
            return false;
        }
        let drop_every = self.shared.test_drop_frame_every;
        if drop_every > 0 && !scan.idr {
            let count = self
                .shared
                .test_frame_counter
                .fetch_add(1, Ordering::Relaxed)
                + 1;
            if count.is_multiple_of(drop_every) {
                return true;
            }
        }
        if self.shared.video_paused.load(Ordering::Acquire) {
            return false;
        }
        if self.shared.need_keyframe.load(Ordering::Acquire) {
            if !scan.idr {
                self.shared.frames_held.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            self.shared.need_keyframe.store(false, Ordering::Release);
        }

        if self
            .cmd_tx
            .send(SessionCmd::VideoFrame {
                annex_b: annex_b.to_vec(),
                now: Instant::now(),
            })
            .is_err()
        {
            return false;
        }
        self.shared
            .video_frames_sent
            .fetch_add(1, Ordering::Relaxed);
        self.shared
            .video_bytes_sent
            .fetch_add(annex_b.len() as u64, Ordering::Relaxed);
        true
    }

    /// Sends one raw Opus packet (or advances timestamp by `frame_samples` when empty on PLC).
    pub fn send_audio_packet(&self, opus_packet: &[u8], frame_samples: u32) -> bool {
        if self.shared.closed.load(Ordering::Acquire) {
            return false;
        }
        let step = u64::from(if frame_samples > 0 {
            frame_samples
        } else {
            480
        });
        let sample_pos = self
            .shared
            .audio_samples_sent
            .fetch_add(step, Ordering::Relaxed);
        if !self.shared.audio_track_open.load(Ordering::Acquire) || opus_packet.is_empty() {
            return false;
        }
        if self
            .cmd_tx
            .send(SessionCmd::AudioPacket {
                opus: opus_packet.to_vec(),
                sample_pos,
                now: Instant::now(),
            })
            .is_err()
        {
            return false;
        }
        self.shared
            .audio_bytes_sent
            .fetch_add(opus_packet.len() as u64, Ordering::Relaxed);
        true
    }

    pub fn is_video_ready(&self) -> bool {
        !self.shared.closed.load(Ordering::Acquire)
            && self.shared.video_track_open.load(Ordering::Acquire)
    }

    pub fn has_sent_video_frame(&self) -> bool {
        self.shared.video_frames_sent.load(Ordering::Relaxed) > 0
    }

    pub fn set_requested_video_codec(&self, codec: VideoCodec) {
        let mut st = self
            .shared
            .codec_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.requested = codec;
    }

    pub fn wait_for_video_codec(&self, timeout: Duration) -> VideoCodec {
        let mut st = self
            .shared
            .codec_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if st.locked.is_none() && !self.shared.closed.load(Ordering::Acquire) && !timeout.is_zero()
        {
            let (guard, _) = self
                .shared
                .codec_cv
                .wait_timeout_while(st, timeout, |s| {
                    s.locked.is_none() && !self.shared.closed.load(Ordering::Acquire)
                })
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
        if let Some(c) = st.locked {
            return c;
        }
        st.locked = Some(VideoCodec::H264);
        self.shared.send_h265.store(false, Ordering::Release);
        if !self.shared.closed.load(Ordering::Acquire) {
            log::info(
                "gecit-webrtc",
                format!(
                    "wsid={} no browser offer within {} ms: video codec h264",
                    self.shared.short_id,
                    timeout.as_millis()
                ),
            );
        }
        VideoCodec::H264
    }

    pub fn lock_video_codec(&self, codec: VideoCodec) -> VideoCodec {
        let out = {
            let mut st = self
                .shared
                .codec_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if st.locked.is_none() {
                st.locked = Some(codec);
                self.shared
                    .send_h265
                    .store(codec == VideoCodec::H265, Ordering::Release);
            }
            st.locked.unwrap_or(codec)
        };
        self.shared.codec_cv.notify_all();
        out
    }

    pub fn video_codec(&self) -> Option<VideoCodec> {
        self.shared
            .codec_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .locked
    }

    pub fn set_video_profile_hint(&self, width: u32, height: u32, fps: u32, kbps: u32) {
        let mut sps = self.shared.sps_mu.lock().unwrap_or_else(|e| e.into_inner());
        sps.hint_width = width;
        sps.hint_height = height;
        sps.hint_fps = fps;
        sps.hint_kbps = kbps;
    }

    pub fn send_state(&self, state: &str) {
        {
            let mut dc = self
                .shared
                .dc_state_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            dc.0 = state.to_string();
        }
        self.send_kontrol_text(make_kontrol_state_json(state));
    }

    pub fn send_rumble(&self, left: u8, right: u8) {
        self.send_kontrol_text(make_kontrol_rumble_json(left, right));
    }

    pub fn send_error(&self, message: &str) {
        self.send_kontrol_text(make_kontrol_error_json(message));
    }

    fn send_kontrol_text(&self, json_text: String) {
        if self.shared.closed.load(Ordering::Acquire) {
            return;
        }
        let _ = self.cmd_tx.send(SessionCmd::SendKontrol(json_text));
    }

    pub fn stats(&self) -> WebRtcStatsSnapshot {
        self.shared.stats_snapshot()
    }

    pub fn negotiated_h264_profile_level_id(&self) -> String {
        self.shared
            .sps_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .negotiated_profile
            .clone()
    }

    pub fn close(&self) {
        if self.shared.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // Wake anyone waiting on codec decision.
        {
            let _g = self
                .shared
                .codec_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
        }
        self.shared.codec_cv.notify_all();

        let (tx, rx) = oneshot::channel();
        if self.cmd_tx.send(SessionCmd::Close { done: tx }).is_ok() {
            if tokio::runtime::Handle::try_current().is_ok() {
                let _ = tokio::task::block_in_place(|| rx.blocking_recv());
            } else {
                let _ = rx.blocking_recv();
            }
        }
    }
}

impl Drop for WebRtcGatewaySession {
    fn drop(&mut self) {
        self.close();
    }
}

// -----------------------------------------------------------------------------------------------
// Sans-IO Tokio session loop
// -----------------------------------------------------------------------------------------------

async fn session_loop(shared: Arc<SharedState>, mut cmd_rx: mpsc::UnboundedReceiver<SessionCmd>) {
    let mut active: Option<ActiveRtc> = None;
    let mut remote_offer_applied = false;
    let mut remote_ufrag = String::new();
    let mut remote_fingerprint = String::new();
    let mut pending_candidates: Vec<PendingCandidate> = Vec::new();
    let mut trackers = WorkerTrackers::new(Instant::now());
    let mut recv_buf = vec![0u8; 65_536];
    let mut worker_interval = tokio::time::interval(Duration::from_millis(100));
    worker_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut next_rtc_timeout: Option<Instant> = None;

    loop {
        // Compute pacer wake deadline (1 ms while packets are queued).
        let pacer_wake = active
            .as_ref()
            .filter(|a| !a.pacer.is_empty())
            .map(|_| Instant::now() + Duration::from_millis(1));

        tokio::select! {
            biased;

            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                match cmd {
                    SessionCmd::Close { done } => {
                        detach_active(&shared, &mut active);
                        let _ = done.send(());
                        break;
                    }
                    SessionCmd::Signal { data, reply } => {
                        let res = handle_signal_cmd(
                            &shared,
                            &data,
                            &mut active,
                            &mut remote_offer_applied,
                            &mut remote_ufrag,
                            &mut remote_fingerprint,
                            &mut pending_candidates,
                            &mut next_rtc_timeout,
                        ).await;
                        let _ = reply.send(res);
                    }
                    SessionCmd::VideoFrame { annex_b, now } => {
                        if let Some(a) = active.as_mut()
                            && let (Some(mid), Some(pt)) = (a.video_mid, a.video_pt)
                            && let Some(mut writer) = a.rtc.writer(mid)
                        {
                            let origin = *a.video_origin.get_or_insert(now);
                            let elapsed = now.saturating_duration_since(origin);
                            let rtp_ticks = ((elapsed.as_secs_f64() * 90_000.0).round()) as u64;
                            if a.playout_delay_enabled {
                                writer = writer.playout_delay(
                                    MediaTime::from_hundredths(u64::from(a.playout_min)),
                                    MediaTime::from_hundredths(u64::from(a.playout_max)),
                                );
                            }
                            let _ = writer.write(pt, now, MediaTime::from_90khz(rtp_ticks), annex_b);
                            drain_rtc(&shared, a, &mut next_rtc_timeout).await;
                        }
                    }
                    SessionCmd::AudioPacket { opus, sample_pos, now } => {
                        if let Some(a) = active.as_mut()
                            && let (Some(mid), Some(pt)) = (a.audio_mid, a.audio_pt)
                            && let Some(writer) = a.rtc.writer(mid)
                        {
                            let _ = writer.write(
                                pt,
                                now,
                                MediaTime::new(sample_pos, Frequency::FORTY_EIGHT_KHZ),
                                opus,
                            );
                            drain_rtc(&shared, a, &mut next_rtc_timeout).await;
                        }
                    }
                    SessionCmd::SendKontrol(text) => {
                        if let Some(a) = active.as_mut() {
                            a.send_kontrol_text(&text);
                            drain_rtc(&shared, a, &mut next_rtc_timeout).await;
                        }
                    }
                }
            }

            recv_res = async {
                match active.as_ref() {
                    Some(a) => a.socket.recv_from(&mut recv_buf).await,
                    None => std::future::pending().await,
                }
            } => {
                if let (Ok((n, source)), Some(a)) = (recv_res, active.as_mut()) {
                    let now = Instant::now();
                    let pkt = &recv_buf[..n];
                    // Check if this is our STUN srflx binding response first.
                    if let Some(tx_id) = a.stun_tx_id
                        && !a.stun_done
                        && let Some(mapped) = parse_stun_binding_response(pkt, &tx_id)
                    {
                        a.stun_done = true;
                        let base = SocketAddr::new(IpAddr::V4(a.host_ip), a.local_port);
                        if let Ok(cand) = Candidate::server_reflexive(mapped, base, "udp") {
                            let sdp_cand = cand.to_sdp_string();
                            a.rtc.add_local_candidate(cand);
                            if !shared.closed.load(Ordering::Acquire)
                                && let Some(cb) = &shared.callbacks.on_local_signal
                            {
                                let msg = json!({"candidate": sdp_cand, "mid": "0"});
                                cb(msg.to_string());
                            }
                            drain_rtc(&shared, a, &mut next_rtc_timeout).await;
                        }
                        continue;
                    }

                    // SRTCP packets carry unencrypted header byte 1 in 192..=223 (RR/SR/NACK/PLI/FIR/REMB).
                    let is_rtcp = pkt.len() >= 8
                        && (pkt[0] >> 6) == 2
                        && (192..=223).contains(&pkt[1]);
                    let destination = a.destination_for_source(source);
                    if let Ok(contents) = pkt.try_into() {
                        let input = Input::Receive(
                            now,
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination,
                                contents,
                            },
                        );
                        if a.rtc.handle_input(input).is_ok() {
                            if is_rtcp {
                                shared
                                    .monitor_mu
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .touch(now);
                            }
                            drain_rtc(&shared, a, &mut next_rtc_timeout).await;
                        }
                    }
                }
            }

            _ = async {
                match pacer_wake {
                    Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(a) = active.as_mut() {
                    let now = Instant::now();
                    let due = a.pacer.drain_due(now);
                    shared
                        .pacer_queue_ms
                        .store(a.pacer.mean_queue_ms(), Ordering::Relaxed);
                    for (dest, data) in due {
                        let _ = a.socket.send_to(&data, dest).await;
                    }
                }
            }

            _ = async {
                match next_rtc_timeout {
                    Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(a) = active.as_mut() {
                    let now = Instant::now();
                    if a.rtc.handle_input(Input::Timeout(now)).is_ok() {
                        drain_rtc(&shared, a, &mut next_rtc_timeout).await;
                    }
                } else {
                    next_rtc_timeout = None;
                }
            }

            _ = worker_interval.tick() => {
                worker_tick(&shared, &mut active, &mut trackers, &mut next_rtc_timeout).await;
            }
        }
    }
}

fn detach_active(shared: &SharedState, active: &mut Option<ActiveRtc>) {
    if let Some(mut a) = active.take() {
        a.pacer.clear();
        a.rtc.disconnect();
    }
    shared.connected.store(false, Ordering::Release);
    shared.video_track_open.store(false, Ordering::Release);
    shared.audio_track_open.store(false, Ordering::Release);
    shared.need_keyframe.store(true, Ordering::Release);
    shared.video_paused.store(false, Ordering::Release);
    shared.pacer_queue_ms.store(0, Ordering::Relaxed);
    {
        let mut link = shared.link_mu.lock().unwrap_or_else(|e| e.into_inner());
        link.feedback_gap = false;
    }
    shared
        .monitor_mu
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .reset_activity();
}

#[allow(clippy::too_many_arguments)]
async fn handle_signal_cmd(
    shared: &SharedState,
    data: &Value,
    active: &mut Option<ActiveRtc>,
    remote_offer_applied: &mut bool,
    remote_ufrag: &mut String,
    remote_fingerprint: &mut String,
    pending_candidates: &mut Vec<PendingCandidate>,
    next_rtc_timeout: &mut Option<Instant>,
) -> Result<(), String> {
    if shared.closed.load(Ordering::Acquire) {
        return Err("oturum kapatildi".to_string());
    }

    if let Some(sig_type) = data.get("type").and_then(Value::as_str)
        && sig_type == "offer"
    {
        let Some(offer_sdp) = data.get("sdp").and_then(Value::as_str) else {
            return Err("offer sdp eksik".to_string());
        };
        let ufrag = sdp_ice_ufrag(offer_sdp);
        let fingerprint = sdp_fingerprint(offer_sdp);
        let mut rebuilt = false;
        let mut same_peer = false;

        if *remote_offer_applied {
            let is_dead = active
                .as_ref()
                .is_none_or(|a| !a.rtc.is_alive() || a.ice_disconnected);
            if (!ufrag.is_empty() && ufrag != *remote_ufrag) || is_dead {
                same_peer = !fingerprint.is_empty() && fingerprint == *remote_fingerprint;
                detach_active(shared, active);
                *remote_offer_applied = false;
                remote_ufrag.clear();
                rebuilt = true;
            }
        }

        let (new_active, answer_sdp) = build_active_rtc_for_offer(shared, offer_sdp).await?;
        *active = Some(new_active);
        *remote_offer_applied = true;
        *remote_ufrag = ufrag;
        *remote_fingerprint = fingerprint;

        if let Some(a) = active.as_mut() {
            for pending in pending_candidates.drain(..) {
                if !pending.ufrag.is_empty() && pending.ufrag != *remote_ufrag {
                    continue;
                }
                if let Ok(cand) = Candidate::from_sdp_string(&pending.cand_str) {
                    a.rtc.add_remote_candidate(cand);
                }
            }
            drain_rtc(shared, a, next_rtc_timeout).await;
        }

        if rebuilt {
            let n = shared.reconnects.fetch_add(1, Ordering::Relaxed) + 1;
            log::info(
                "gecit-webrtc",
                format!(
                    "wsid={} browser reconnect #{n}: new PeerConnection, PS5 link kept",
                    shared.short_id
                ),
            );
            if same_peer {
                log::warn(
                    "gecit-webrtc",
                    format!(
                        "wsid={} ICE restart on the same browser connection is not supported; the browser should reconnect with a new RTCPeerConnection",
                        shared.short_id
                    ),
                );
            }
            let mut link = shared.link_mu.lock().unwrap_or_else(|e| e.into_inner());
            link.grace_active = true;
            link.grace_deadline = Some(Instant::now() + DISCONNECT_GRACE);
        }

        if !shared.closed.load(Ordering::Acquire)
            && let Some(cb) = &shared.callbacks.on_local_signal
        {
            let msg = json!({"sdp": answer_sdp, "type": "answer"});
            cb(msg.to_string());
        }
        log::info(
            "gecit-webrtc",
            format!("wsid={} SDP answer sent", shared.short_id),
        );
        return Ok(());
    }

    if let Some(raw_cand) = data.get("candidate").and_then(Value::as_str) {
        let cand_str = normalize_candidate_attr(raw_cand);
        if cand_str.is_empty() {
            return Ok(()); // End-of-candidates marker.
        }
        let ufrag = candidate_ufrag(&cand_str);
        if *remote_offer_applied && (ufrag.is_empty() || ufrag == *remote_ufrag) {
            if let Some(a) = active.as_mut()
                && let Ok(cand) = Candidate::from_sdp_string(&cand_str)
            {
                a.rtc.add_remote_candidate(cand);
                drain_rtc(shared, a, next_rtc_timeout).await;
            }
        } else if pending_candidates.len() < 64 {
            pending_candidates.push(PendingCandidate { ufrag, cand_str });
        }
        return Ok(());
    }

    Ok(())
}

/// Builds a configured `str0m::Rtc` + UDP socket for an incoming browser SDP offer and returns
/// `(ActiveRtc, answer_sdp_string)`.
async fn build_active_rtc_for_offer(
    shared: &SharedState,
    offer_sdp: &str,
) -> Result<(ActiveRtc, String), String> {
    let sections = parse_sdp_media_sections(offer_sdp);
    let env = gateway_env();
    let now = Instant::now();

    let (sps_opt, hevc_opt, hint_w, hint_h, hint_fps, hint_kbps) = {
        let s = shared.sps_mu.lock().unwrap_or_else(|e| e.into_inner());
        (
            s.stream_sps,
            s.stream_h265,
            s.hint_width,
            s.hint_height,
            s.hint_fps,
            s.hint_kbps,
        )
    };

    let mut payload_params: Vec<PayloadParams> = Vec::new();
    let mut chosen_video_pt: Option<Pt> = None;
    let mut chosen_video_rtx_pt: Option<Pt> = None;
    let mut chosen_audio_pt: Option<Pt> = None;
    let mut h265_fmtp_override: Option<(u8, String)> = None;
    let mut playout_delay_ext_id: Option<u8> = None;

    // 1. Video negotiation (codec decision + exact PT / fmtp selection).
    if let Some(video_sec) = sections.iter().find(|s| s.media_type == "video") {
        let (codec, decided_now, requested) = {
            let st = shared.codec_mu.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(locked) = st.locked {
                (locked, false, st.requested)
            } else {
                let picked = if st.requested == VideoCodec::H265
                    && select_h265_payload_type(video_sec, hevc_opt).is_some()
                {
                    VideoCodec::H265
                } else {
                    VideoCodec::H264
                };
                (picked, true, st.requested)
            }
        };
        let is_h265 = codec == VideoCodec::H265;
        let pt_opt = if is_h265 {
            select_h265_payload_type(video_sec, hevc_opt)
        } else {
            select_h264_payload_type(video_sec, sps_opt)
        };

        if let Some(pt) = pt_opt {
            if decided_now {
                {
                    let mut st = shared.codec_mu.lock().unwrap_or_else(|e| e.into_inner());
                    if st.locked.is_none() {
                        st.locked = Some(codec);
                        shared.send_h265.store(is_h265, Ordering::Release);
                    }
                }
                shared.codec_cv.notify_all();
                if requested == VideoCodec::H265 && !is_h265 {
                    log::warn(
                        "gecit-webrtc",
                        format!(
                            "wsid={} browser offered no usable H265: falling back to H264",
                            shared.short_id
                        ),
                    );
                }
                log::info(
                    "gecit-webrtc",
                    format!(
                        "wsid={} video codec {} (requested {})",
                        shared.short_id,
                        video_codec_name(codec),
                        video_codec_name(requested)
                    ),
                );
            }

            let offered_codec = video_sec.codec_by_pt(pt);
            let rtx_pt = offered_codec.and_then(|c| c.rtx_pt);
            let offered_fmtps = offered_codec.map(|c| c.fmtps.as_slice()).unwrap_or(&[]);

            let mut negotiated_profile = String::new();
            let mut answered_h265_level = 0i32;

            let format_params = if is_h265 {
                let kv = fmtp_pairs(offered_fmtps);
                let profile_id = fmtp_int(&kv, "profile-id", 1).clamp(1, 31) as u8;
                let tier_flag = fmtp_int(&kv, "tier-flag", 0).clamp(0, 1) as u8;
                let offered_level = fmtp_int(&kv, "level-id", 93).clamp(30, 186);

                if let Some(h) = hevc_opt
                    && h.level_idc > 0
                {
                    answered_h265_level = i32::from(h.level_idc);
                } else if hint_h > 0 {
                    answered_h265_level =
                        i32::from(h265_level_id_for(hint_w, hint_h, hint_fps, hint_kbps));
                }
                negotiated_profile = h265_answer_fmtp(offered_fmtps, answered_h265_level);
                if answered_h265_level <= 0 {
                    answered_h265_level = offered_level;
                }
                h265_fmtp_override = Some((pt, negotiated_profile.clone()));
                let lvl = answered_h265_level.clamp(30, 186) as u8;
                FormatParams::parse_line(&format!(
                    "profile-id={profile_id};tier-flag={tier_flag};level-id={lvl}"
                ))
            } else {
                let mut pm = 0u8;
                let mut asym = false;
                let mut plid_hex = "42001f".to_string();
                for fmtp in offered_fmtps {
                    let low = fmtp.to_ascii_lowercase();
                    if low.contains("packetization-mode=1") {
                        pm = 1;
                    }
                    if low.contains("level-asymmetry-allowed=1") {
                        asym = true;
                    }
                    if let Some(pos) = low.find("profile-level-id=") {
                        let start = pos + 17;
                        let end = (start + 6).min(low.len());
                        if low.is_char_boundary(start) && low.is_char_boundary(end) {
                            plid_hex = low[start..end].to_string();
                            negotiated_profile = plid_hex.clone();
                        }
                    }
                }
                let plid_u32 = u32::from_str_radix(&plid_hex, 16).unwrap_or(0x42001f);
                FormatParams {
                    level_asymmetry_allowed: Some(asym),
                    packetization_mode: Some(pm),
                    profile_level_id: Some(plid_u32),
                    ..Default::default()
                }
            };

            let mut params = PayloadParams::new(
                Pt::new_with_value(pt),
                rtx_pt.map(Pt::new_with_value),
                CodecSpec {
                    codec: if is_h265 { Codec::H265 } else { Codec::H264 },
                    clock_rate: Frequency::NINETY_KHZ,
                    channels: None,
                    format: format_params,
                },
            );
            // Disable TWCC feedback so browsers fall back to RTCP RR + REMB (matches C++).
            params.set_fb_transport_cc(false);
            params.set_fb_nack(true);
            params.set_fb_pli(true);
            params.set_fb_fir(true);
            params.set_fb_remb(true);
            payload_params.push(params);

            chosen_video_pt = Some(Pt::new_with_value(pt));
            chosen_video_rtx_pt = rtx_pt.map(Pt::new_with_value);

            for (id, uri) in &video_sec.extmaps {
                if uri == PLAYOUT_DELAY_URI && env.playout_delay {
                    playout_delay_ext_id = Some(*id);
                }
            }

            {
                let mut s = shared.sps_mu.lock().unwrap_or_else(|e| e.into_inner());
                s.negotiated_profile = negotiated_profile.clone();
                s.negotiated_h265_level = if is_h265 { answered_h265_level } else { 0 };
            }

            let pd_id = playout_delay_ext_id.unwrap_or(0);
            if is_h265 {
                let stream_str = hevc_opt
                    .map(|h| {
                        format!(
                            "profile-id={} tier-flag={} level-id={}",
                            h.profile_idc, h.tier_flag, h.level_idc
                        )
                    })
                    .unwrap_or_else(|| "bilinmiyor".to_string());
                log::info(
                    "gecit-webrtc",
                    format!(
                        "wsid={} negotiated H265 pt={pt} fmtp={} stream={stream_str} playoutDelayExt={pd_id} pacing={}",
                        shared.short_id,
                        if negotiated_profile.is_empty() {
                            "-"
                        } else {
                            &negotiated_profile
                        },
                        env.pacing
                    ),
                );
            } else {
                let stream_str = sps_opt
                    .map(|s| {
                        format!(
                            "{:02x}{:02x}{:02x}",
                            s.profile_idc, s.constraint_flags, s.level_idc
                        )
                    })
                    .unwrap_or_else(|| "bilinmiyor".to_string());
                log::info(
                    "gecit-webrtc",
                    format!(
                        "wsid={} negotiated H264 pt={pt} profile-level-id={} stream={stream_str} playoutDelayExt={pd_id} pacing={}",
                        shared.short_id,
                        if negotiated_profile.is_empty() {
                            "-"
                        } else {
                            &negotiated_profile
                        },
                        env.pacing
                    ),
                );
            }
        } else {
            log::warn(
                "gecit-webrtc",
                format!(
                    "wsid={} offer missing {}",
                    shared.short_id,
                    if is_h265 { "H265" } else { "H264" }
                ),
            );
        }
    }

    // 2. Audio negotiation (Opus).
    if let Some(audio_sec) = sections.iter().find(|s| s.media_type == "audio") {
        if let Some(pt) = select_opus_payload_type(audio_sec) {
            let mut params = PayloadParams::new(
                Pt::new_with_value(pt),
                None,
                CodecSpec {
                    codec: Codec::Opus,
                    clock_rate: Frequency::FORTY_EIGHT_KHZ,
                    channels: Some(2),
                    format: FormatParams {
                        min_p_time: Some(10),
                        use_inband_fec: Some(true),
                        ..Default::default()
                    },
                },
            );
            params.set_fb_transport_cc(false);
            payload_params.push(params);
            chosen_audio_pt = Some(Pt::new_with_value(pt));
            log::info(
                "gecit-webrtc",
                format!("wsid={} negotiated Opus pt={pt}", shared.short_id),
            );
        } else {
            log::warn(
                "gecit-webrtc",
                format!("wsid={} offer missing Opus", shared.short_id),
            );
        }
    }

    // 3. Configure str0m Rtc without TWCC extension and with 1024-packet NACK history.
    let mut exts = ExtensionMap::empty();
    exts.set(1, Extension::RtpMid);
    exts.set(2, Extension::AbsoluteSendTime);
    if env.playout_delay {
        let pd_id = playout_delay_ext_id
            .filter(|&id| (1..=14).contains(&id))
            .unwrap_or(5);
        exts.set(pd_id, Extension::PlayoutDelay);
    }

    let mut cfg = RtcConfig::new()
        .set_crypto_provider(str0m_crypto_provider())
        .set_extension_map(exts)
        .set_send_buffer_video(VIDEO_NACK_HISTORY)
        .set_sctp_max_message_size(64 * 1024)
        .set_stats_interval(Some(Duration::from_secs(1)));
    *cfg.codec_config() = CodecConfig::new_from_payload_params(payload_params);

    let mut rtc = cfg.build(now);

    // 4. Bind UDP socket in configured range and add host / public / STUN candidates.
    let (socket, local_port) = bind_udp_in_range(shared.udp_begin, shared.udp_end)?;
    let host_ip = detect_host_ipv4();
    let host_addr = SocketAddr::new(IpAddr::V4(host_ip), local_port);
    if let Ok(cand) = Candidate::host(host_addr, "udp") {
        rtc.add_local_candidate(cand);
    }
    if host_ip != Ipv4Addr::LOCALHOST {
        let lo_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local_port);
        if let Ok(cand) = Candidate::host(lo_addr, "udp") {
            rtc.add_local_candidate(cand);
        }
    }
    if let Ok(pub_ip) = shared.public_address.parse::<Ipv4Addr>()
        && pub_ip != host_ip
        && !pub_ip.is_unspecified()
    {
        let pub_addr = SocketAddr::new(IpAddr::V4(pub_ip), local_port);
        if let Ok(cand) = Candidate::server_reflexive(pub_addr, host_addr, "udp") {
            rtc.add_local_candidate(cand);
        }
    }

    // 5. Accept SDP offer -> create SDP answer.
    let offer = SdpOffer::from_sdp_string(offer_sdp)
        .map_err(|e| format!("SDP offer ayristirma hatasi: {e}"))?;
    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|e| format!("SDP offer kabul hatasi: {e}"))?;

    // Configure 1024-packet RTX cache with no resend-ratio cap on every video StreamTx.
    let video_mid = sections
        .iter()
        .find(|s| s.media_type == "video")
        .filter(|_| chosen_video_pt.is_some())
        .map(|s| Mid::from(s.mid.as_str()));
    let audio_mid = sections
        .iter()
        .find(|s| s.media_type == "audio")
        .filter(|_| chosen_audio_pt.is_some())
        .map(|s| Mid::from(s.mid.as_str()));

    if let Some(mid) = video_mid
        && let Some(stream) = rtc.direct_api().stream_tx_by_mid(mid, None)
    {
        stream.set_rtx_cache(VIDEO_NACK_HISTORY, Duration::from_secs(3), None);
    }

    let mut answer_sdp = answer.to_sdp_string();
    if let Some((pt, desired_fmtp)) = h265_fmtp_override
        && !desired_fmtp.is_empty()
    {
        answer_sdp = rewrite_sdp_fmtp(&answer_sdp, pt, &desired_fmtp);
    }

    // Optional STUN binding probe (non-blocking) when STUN servers are configured.
    let mut stun_tx_id: Option<[u8; 12]> = None;
    if let Some(stun_uri) = shared.stun_servers.first()
        && let Some(host_port) = parse_stun_host_port(stun_uri)
        && let Ok(mut addrs) = tokio::net::lookup_host(&host_port).await
        && let Some(stun_addr) = addrs.find(|a| a.is_ipv4())
    {
        let mut tx_id = [0u8; 12];
        let seed = (now.elapsed().as_nanos() as u64) ^ u64::from(local_port);
        tx_id[..8].copy_from_slice(&seed.to_le_bytes());
        tx_id[8..12].copy_from_slice(b"OVIO");
        let req = build_stun_binding_request(tx_id);
        if socket.send_to(&req, stun_addr).await.is_ok() {
            stun_tx_id = Some(tx_id);
        }
    }

    let active = ActiveRtc {
        rtc,
        socket,
        local_port,
        host_ip,
        pacer: VideoPacer::new(env.pacing, env.test_loss_permille, now),
        video_mid,
        video_pt: chosen_video_pt,
        video_rtx_pt: chosen_video_rtx_pt,
        audio_mid,
        audio_pt: chosen_audio_pt,
        playout_delay_enabled: env.playout_delay && playout_delay_ext_id.is_some(),
        playout_min: env.playout_min,
        playout_max: env.playout_max,
        video_origin: None,
        kumanda_ch: None,
        kontrol_ch: None,
        ice_disconnected: false,
        stun_tx_id,
        stun_done: false,
        last_nacks_cumulative: 0,
        last_plis_cumulative: 0,
        last_firs_cumulative: 0,
    };

    Ok((active, answer_sdp))
}

/// Replaces `a=fmtp:<pt> ...` in an SDP answer string (used for H.265 `tx-mode=SRST` + `level-id`).
fn rewrite_sdp_fmtp(sdp: &str, pt: u8, new_fmtp: &str) -> String {
    let prefix = format!("a=fmtp:{pt} ");
    let mut replaced = false;
    let mut out = String::with_capacity(sdp.len() + 32);
    for line in sdp.split("\r\n") {
        if line.is_empty() && out.ends_with("\r\n") {
            continue;
        }
        if line.starts_with(&prefix) {
            out.push_str(&prefix);
            out.push_str(new_fmtp);
            out.push_str("\r\n");
            replaced = true;
        } else {
            out.push_str(line);
            out.push_str("\r\n");
        }
    }
    if !replaced {
        let rtpmap_prefix = format!("a=rtpmap:{pt} ");
        let mut with_fmtp = String::with_capacity(out.len() + prefix.len() + new_fmtp.len() + 2);
        for line in out.split("\r\n") {
            if line.is_empty() {
                continue;
            }
            with_fmtp.push_str(line);
            with_fmtp.push_str("\r\n");
            if line.starts_with(&rtpmap_prefix) {
                with_fmtp.push_str(&prefix);
                with_fmtp.push_str(new_fmtp);
                with_fmtp.push_str("\r\n");
            }
        }
        return with_fmtp;
    }
    out
}

/// Drains `str0m::Rtc::poll_output` until `Output::Timeout(t)` (required single-mutation invariant).
async fn drain_rtc(
    shared: &SharedState,
    active: &mut ActiveRtc,
    next_rtc_timeout: &mut Option<Instant>,
) {
    loop {
        match active.rtc.poll_output() {
            Ok(Output::Timeout(t)) => {
                *next_rtc_timeout = Some(t);
                break;
            }
            Ok(Output::Transmit(tx)) => {
                let now = Instant::now();
                let data: Vec<u8> = tx.contents.into();
                if active.is_video_rtp_packet(&data) {
                    if let Some((dest, pkt)) = active.pacer.push(tx.destination, data, now) {
                        let _ = active.socket.send_to(&pkt, dest).await;
                    }
                    shared
                        .pacer_queue_ms
                        .store(active.pacer.mean_queue_ms(), Ordering::Relaxed);
                } else {
                    let _ = active.socket.send_to(&data, tx.destination).await;
                }
            }
            Ok(Output::Event(ev)) => {
                handle_rtc_event(shared, active, ev);
            }
            Err(e) => {
                log::warn(
                    "gecit-webrtc",
                    format!("wsid={} str0m poll error: {e}", shared.short_id),
                );
                break;
            }
        }
    }
}

fn handle_rtc_event(shared: &SharedState, active: &mut ActiveRtc, ev: Event) {
    if shared.closed.load(Ordering::Acquire) {
        return;
    }
    let now = Instant::now();
    match ev {
        Event::Connected => {
            active.ice_disconnected = false;
            shared.connected.store(true, Ordering::Release);
            let reconnected = {
                let mut link = shared.link_mu.lock().unwrap_or_else(|e| e.into_inner());
                let was = link.ever_connected;
                link.ever_connected = true;
                was
            };
            log::info(
                "gecit-webrtc",
                format!("wsid={} state=connected", shared.short_id),
            );
            shared.cancel_grace(if reconnected {
                "browser reconnected"
            } else {
                "connected"
            });
            if active.video_mid.is_some() {
                shared.need_keyframe.store(true, Ordering::Release);
                shared.video_track_open.store(true, Ordering::Release);
                log::info(
                    "gecit-webrtc",
                    format!("wsid={} video track open", shared.short_id),
                );
                shared.trigger_pli(false);
            }
            if active.audio_mid.is_some() {
                shared.audio_track_open.store(true, Ordering::Release);
                log::info(
                    "gecit-webrtc",
                    format!("wsid={} audio track open", shared.short_id),
                );
            }
            if let Some(cb) = &shared.callbacks.on_connected {
                cb();
            }
        }
        Event::IceConnectionStateChange(state) => {
            let label = match state {
                IceConnectionState::New => "new",
                IceConnectionState::Checking => "connecting",
                IceConnectionState::Connected | IceConnectionState::Completed => "connected",
                IceConnectionState::Disconnected => "disconnected",
            };
            if state == IceConnectionState::Disconnected {
                active.ice_disconnected = true;
                shared.connected.store(false, Ordering::Release);
                shared.video_track_open.store(false, Ordering::Release);
                shared.audio_track_open.store(false, Ordering::Release);
                log::info(
                    "gecit-webrtc",
                    format!("wsid={} state={label}", shared.short_id),
                );
                shared.start_grace("disconnected");
            }
        }
        Event::Closed => {
            active.ice_disconnected = true;
            shared.connected.store(false, Ordering::Release);
            shared.video_track_open.store(false, Ordering::Release);
            shared.audio_track_open.store(false, Ordering::Release);
            log::info(
                "gecit-webrtc",
                format!("wsid={} state=disconnected", shared.short_id),
            );
            // DTLS close_notify / SCTP abort (page reload or tab replacement): keep session for grace.
            shared.start_grace("disconnected");
        }
        Event::MediaAdded(ma) => match ma.kind {
            MediaKind::Video => {
                if active.video_mid.is_none() {
                    active.video_mid = Some(ma.mid);
                }
            }
            MediaKind::Audio => {
                if active.audio_mid.is_none() {
                    active.audio_mid = Some(ma.mid);
                }
            }
        },
        Event::ChannelOpen(id, label) => {
            if label == "kumanda" {
                active.kumanda_ch = Some(id);
                log::info(
                    "gecit-webrtc",
                    format!("wsid={} dc kumanda open", shared.short_id),
                );
            } else if label == "kontrol" {
                active.kontrol_ch = Some(id);
                log::info(
                    "gecit-webrtc",
                    format!("wsid={} dc kontrol open", shared.short_id),
                );
                let last_state = shared
                    .dc_state_mu
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .0
                    .clone();
                if !last_state.is_empty() {
                    active.send_kontrol_text(&make_kontrol_state_json(&last_state));
                }
            } else {
                log::warn(
                    "gecit-webrtc",
                    format!("wsid={} unexpected DataChannel ignored", shared.short_id),
                );
            }
        }
        Event::ChannelData(cd) => {
            shared
                .monitor_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .touch(now);
            if Some(cd.id) == active.kumanda_ch {
                if cd.binary
                    && let Some(cb) = &shared.callbacks.on_kumanda
                {
                    cb(&cd.data);
                }
            } else if Some(cd.id) == active.kontrol_ch
                && let Ok(text) = std::str::from_utf8(&cd.data)
            {
                let mut report = BrowserStatsReport::default();
                match parse_kontrol_message(text, Some(&mut report)) {
                    KontrolIncomingType::Idr => shared.trigger_pli(false),
                    KontrolIncomingType::Bye => {
                        if let Some(cb) = &shared.callbacks.on_bye {
                            cb();
                        }
                    }
                    KontrolIncomingType::Stats => {
                        {
                            let mut dc =
                                shared.dc_state_mu.lock().unwrap_or_else(|e| e.into_inner());
                            dc.1 = report;
                            dc.2 = Some(now);
                        }
                        if let Some(cb) = &shared.callbacks.on_browser_stats {
                            cb(report);
                        }
                    }
                    KontrolIncomingType::Unknown => {}
                }
            }
        }
        Event::KeyframeRequest(req) => {
            shared
                .monitor_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .touch(now);
            match req.kind {
                KeyframeRequestKind::Pli => {
                    shared.plis_received.fetch_add(1, Ordering::Relaxed);
                }
                KeyframeRequestKind::Fir => {
                    shared.firs_received.fetch_add(1, Ordering::Relaxed);
                }
            }
            shared.trigger_pli(false);
        }
        Event::EgressBitrateEstimate(BweKind::Remb { estimate, .. }) => {
            let bps = estimate.as_u64();
            let mut mon = shared.monitor_mu.lock().unwrap_or_else(|e| e.into_inner());
            mon.touch(now);
            mon.remb_bps = bps;
            mon.remb_at = Some(now);
        }
        Event::MediaEgressStats(st) => {
            if Some(st.mid) == active.video_mid {
                // Track incremental counters across possible PeerConnection rebuilds.
                if st.nacks >= active.last_nacks_cumulative {
                    let delta = st.nacks - active.last_nacks_cumulative;
                    active.last_nacks_cumulative = st.nacks;
                    shared.nacked_packets.fetch_add(delta, Ordering::Relaxed);
                }
                if st.plis >= active.last_plis_cumulative {
                    active.last_plis_cumulative = st.plis;
                }
                if st.firs >= active.last_firs_cumulative {
                    active.last_firs_cumulative = st.firs;
                }
                let mut mon = shared.monitor_mu.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(loss) = st.loss {
                    mon.fraction_lost = f64::from(loss).clamp(0.0, 1.0);
                    mon.rr_at = Some(now);
                    mon.touch(now);
                }
                if let Some(rtt) = st.rtt {
                    mon.rtt_ms = rtt.as_millis().min(i32::MAX as u128) as i32;
                    mon.rtt_at = Some(now);
                }
            }
        }
        Event::PeerStats(ps) => {
            let fallback = ps.rtt.or_else(|| {
                ps.selected_candidate_pair
                    .and_then(|pair| pair.current_round_trip_time)
            });
            if let Some(rtt) = fallback {
                let mut mon = shared.monitor_mu.lock().unwrap_or_else(|e| e.into_inner());
                mon.fallback_rtt_ms = rtt.as_millis().min(i32::MAX as u128) as i32;
            }
        }
        _ => {}
    }
}

async fn worker_tick(
    shared: &SharedState,
    active: &mut Option<ActiveRtc>,
    trackers: &mut WorkerTrackers,
    next_rtc_timeout: &mut Option<Instant>,
) {
    if shared.closed.load(Ordering::Acquire) || shared.end_notified.load(Ordering::Acquire) {
        return;
    }
    let now = Instant::now();

    // 1. Grace deadline expiry (15 s).
    let expired = {
        let mut link = shared.link_mu.lock().unwrap_or_else(|e| e.into_inner());
        if link.grace_active && link.grace_deadline.is_some_and(|deadline| now >= deadline) {
            link.grace_active = false;
            link.grace_deadline = None;
            true
        } else {
            false
        }
    };
    if expired {
        shared.end_link("grace expired");
        return;
    }

    // 2. Feedback gap detection (4 s silence while ICE still reports connected).
    let last_activity = shared
        .monitor_mu
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last_activity;
    if let Some(last_at) = last_activity
        && shared.connected.load(Ordering::Acquire)
    {
        let gap = now.saturating_duration_since(last_at);
        let (gap_started, gap_ended) = {
            let mut link = shared.link_mu.lock().unwrap_or_else(|e| e.into_inner());
            if !link.feedback_gap && gap > FEEDBACK_GAP {
                link.feedback_gap = true;
                (true, false)
            } else if link.feedback_gap && gap < Duration::from_secs(1) {
                link.feedback_gap = false;
                (false, true)
            } else {
                (false, false)
            }
        };
        if gap_started {
            shared.video_paused.store(true, Ordering::Release);
            shared.start_grace("no browser feedback for 4 s");
        } else if gap_ended {
            shared.need_keyframe.store(true, Ordering::Release);
            shared.video_paused.store(false, Ordering::Release);
            shared.cancel_grace("browser feedback resumed");
            shared.trigger_pli(false);
        }
    }

    // 3. Re-request keyframe once per second while waiting for an IDR.
    if shared.need_keyframe.load(Ordering::Acquire)
        && shared.video_track_open.load(Ordering::Acquire)
        && !shared.video_paused.load(Ordering::Acquire)
    {
        let due = {
            let last = shared.pli_mu.lock().unwrap_or_else(|e| e.into_inner());
            last.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(1))
        };
        if due {
            shared.trigger_pli(false);
        }
    }

    // 4. 1-second congestion evaluation (exact C++ `evaluateCongestion`).
    if now >= trackers.next_sample_at {
        trackers.next_sample_at = now + Duration::from_secs(1);
        if let Some(suggest_json) = evaluate_congestion(shared, trackers, now)
            && let Some(a) = active.as_mut()
        {
            a.send_kontrol_text(&suggest_json);
            drain_rtc(shared, a, next_rtc_timeout).await;
        }
    }

    // 5. 5-second `kontrol` `net` JSON report.
    if now >= trackers.next_net_at {
        let st = shared.stats_snapshot();
        let total = st.video_bytes_sent.saturating_add(st.audio_bytes_sent);
        let period_start = trackers.next_net_at - Duration::from_secs(5);
        let secs = now.saturating_duration_since(period_start).as_secs_f64();
        let delta = total.saturating_sub(trackers.net_last_bytes);
        let kbps = if secs > 0.5 {
            ((delta as f64) * 8.0 / 1000.0 / secs).round() as i32
        } else {
            0
        };
        trackers.net_last_bytes = total;
        trackers.next_net_at = now + Duration::from_secs(5);
        if shared.connected.load(Ordering::Acquire)
            && let Some(a) = active.as_mut()
        {
            let net_json = make_kontrol_net_json(kbps, st.rtt_ms, st.rr_loss.max(0.0));
            a.send_kontrol_text(&net_json);
            drain_rtc(shared, a, next_rtc_timeout).await;
        }
    }
}

fn evaluate_congestion(
    shared: &SharedState,
    trackers: &mut WorkerTrackers,
    now: Instant,
) -> Option<String> {
    let total = shared
        .video_bytes_sent
        .load(Ordering::Relaxed)
        .saturating_add(shared.audio_bytes_sent.load(Ordering::Relaxed));
    let frames = shared.video_frames_sent.load(Ordering::Relaxed);
    trackers.sample_kbps = (total.saturating_sub(trackers.sample_last_bytes) * 8 / 1000) as i32;
    trackers.sample_fps = frames.saturating_sub(trackers.sample_last_frames) as f64;
    trackers.sample_last_bytes = total;
    trackers.sample_last_frames = frames;

    if !shared.connected.load(Ordering::Acquire)
        || shared.video_paused.load(Ordering::Acquire)
        || trackers.sample_kbps < 300
    {
        trackers.bad_seconds = 0;
        return None;
    }

    let (rr_loss, rtt, remb) = {
        let mon = shared.monitor_mu.lock().unwrap_or_else(|e| e.into_inner());
        let l = if mon.fraction_lost >= 0.0
            && mon
                .rr_at
                .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(3))
        {
            mon.fraction_lost
        } else {
            -1.0
        };
        let r = if mon.rtt_ms >= 0
            && mon
                .rtt_at
                .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(5))
        {
            mon.rtt_ms
        } else {
            -1
        };
        let b = if mon.remb_bps > 0
            && mon
                .remb_at
                .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(3))
        {
            mon.remb_bps
        } else {
            0
        };
        (l, r, b)
    };

    let browser_loss = {
        let dc = shared.dc_state_mu.lock().unwrap_or_else(|e| e.into_inner());
        if dc
            .2
            .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(7))
        {
            dc.1.loss
        } else {
            -1.0
        }
    };
    let pacer_ms = shared.pacer_queue_ms.load(Ordering::Relaxed);

    if rtt >= 0 && (trackers.min_rtt_ms < 0 || rtt < trackers.min_rtt_ms) {
        trackers.min_rtt_ms = rtt;
    }

    let mut why = String::new();
    if rr_loss >= 0.05 {
        why.push_str(&format!(" rr_loss={rr_loss:.2}"));
    }
    if browser_loss >= 0.05 {
        why.push_str(&format!(" browser_loss={browser_loss:.2}"));
    }
    if rtt >= 0 && trackers.min_rtt_ms >= 0 && rtt >= 300.max(trackers.min_rtt_ms + 150) {
        why.push_str(&format!(" rtt={rtt}ms(min {})", trackers.min_rtt_ms));
    }
    if pacer_ms >= 15 && !why.is_empty() {
        why.push_str(&format!(" send_queue={pacer_ms}ms"));
    }
    if remb > 0 && (remb as f64) < 0.7 * f64::from(trackers.sample_kbps) * 1000.0 {
        why.push_str(&format!(
            " remb={}kbps<sent {}kbps",
            remb / 1000,
            trackers.sample_kbps
        ));
    }

    if why.is_empty() {
        trackers.bad_seconds = 0;
        return None;
    }
    trackers.bad_seconds += 1;
    if trackers.bad_seconds < 20 {
        return None;
    }
    trackers.bad_seconds = 0;

    let label = {
        let s = shared.sps_mu.lock().unwrap_or_else(|e| e.into_inner());
        if s.hint_height > 0 {
            quality_label_for(s.hint_width, s.hint_height, s.hint_fps)
        } else if let Some(sps) = s.stream_sps
            && sps.height > 0
        {
            quality_label_for(
                sps.width,
                sps.height,
                if trackers.sample_fps > 40.0 { 60 } else { 30 },
            )
        } else if let Some(h265) = s.stream_h265
            && h265.height > 0
        {
            quality_label_for(
                h265.width,
                h265.height,
                if trackers.sample_fps > 40.0 { 60 } else { 30 },
            )
        } else {
            ""
        }
    };

    let lower = if label.is_empty() {
        None
    } else {
        lower_quality_step(label)
    };
    let cooled = trackers
        .last_suggest_at
        .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(60));
    log::info(
        "gecit-webrtc",
        format!(
            "wsid={} congestion for 20 s:{why} quality={} -> {}",
            shared.short_id,
            if label.is_empty() { "?" } else { label },
            match (lower, cooled) {
                (Some(step), true) => step.label,
                _ => "-",
            }
        ),
    );

    let out_json = if let (Some(step), true) = (lower, cooled) {
        trackers.last_suggest_at = Some(now);
        Some(make_kontrol_suggest_json(step.label))
    } else {
        None
    };

    if shared.congestion_hook_enabled
        && let Some(cb) = &shared.callbacks.on_congestion_hook
    {
        cb(rr_loss.max(browser_loss), rtt);
    }

    out_json
}
