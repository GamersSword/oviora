//! Bit-for-bit parity tests against golden vectors produced by the real C++ / C code
//! (`Validation.cpp`, `AnnexB.cpp`, `Timeline.cpp`, `VideoIngress.cpp`, `SessionInbox.cpp`,
//! `ProfileStore.cpp`, `ControllerInput.cpp`, `InputGate.h`, `StreamRecovery.h`, `PacketPump.h`,
//! `LatestMailbox.h`, `controller.c`, `feedback.c`, `orientation.c`).

use std::collections::VecDeque;
use std::path::PathBuf;

use oviora_remoteplay::controller::{
    GamepadButton, GyroAimMode, LightState, MotionProcessor, STANDARD_GRAVITY, SensorKind,
    TouchpadEvent, TouchpadEventKind, TouchpadTracker, apply_gyro_aim, buttons_mask,
    format_dualsense_triggers, format_haptics_quad, normalize_trigger, scale_rumble,
};
use oviora_remoteplay::ps5_packet::{
    AccelNewZero, FeedbackHistoryBuffer, FeedbackHistoryEvent, FeedbackState, OrientationTracker,
    ProtocolControllerState, format_feedback_state_v9, format_feedback_state_v12,
    protocol_buttons,
};
use oviora_remoteplay::*;
use serde::Deserialize;

fn vector_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("vectors")
        .join(name)
}

fn load_json<T: for<'de> Deserialize<'de>>(name: &str) -> T {
    let text = std::fs::read_to_string(vector_path(name)).expect("read vector file");
    serde_json::from_str(&text).expect("parse vector json")
}

fn unhex(s: &str) -> Vec<u8> {
    if s.is_empty() {
        return Vec::new();
    }
    hex_to_bytes(s).expect("valid hex")
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

// ---------------------------------------------------------------------------
// 1. Validation vectors
// ---------------------------------------------------------------------------
#[derive(Deserialize)]
struct ValidationVectors {
    video_profiles: Vec<VpCase>,
    account_id_b64: Vec<B64Case>,
    account_id_dec: Vec<DecCase>,
    pairing_pins: Vec<PinCase>,
    hosts: Vec<BoolCase>,
    profile_ids: Vec<BoolCase>,
    pcm_valid: Vec<PcmCase>,
    feedback_merge: FeedbackMergeCase,
}

#[derive(Deserialize)]
struct VpCase {
    w: u32,
    h: u32,
    fps: u32,
    bitrate: u32,
    codec: u32,
    error: Option<String>,
}

#[derive(Deserialize)]
struct B64Case {
    input: String,
    bytes: Option<String>,
    roundtrip: Option<String>,
}

#[derive(Deserialize)]
struct DecCase {
    input: String,
    bytes: Option<String>,
    b64: Option<String>,
}

#[derive(Deserialize)]
struct PinCase {
    input: String,
    value: Option<u32>,
}

#[derive(Deserialize)]
struct BoolCase {
    input: String,
    valid: bool,
}

#[derive(Deserialize)]
struct PcmCase {
    #[serde(rename = "gen")]
    generation: u64,
    ch: u32,
    rate: u32,
    samples: usize,
    frames: usize,
    valid: bool,
}

#[derive(Deserialize)]
struct FeedbackMergeCase {
    rumble: bool,
    left: u8,
    right: u8,
    triggers: bool,
    motion_reset: bool,
    led: bool,
    player: bool,
    player_index: u8,
    haptics_len: usize,
    haptics_first: i16,
    capped_len: usize,
}

#[test]
fn golden_validation_vectors() {
    let v: ValidationVectors = load_json("validation_vectors.json");

    for c in &v.video_profiles {
        let vp = VideoProfile {
            width: c.w,
            height: c.h,
            fps: c.fps,
            bitrate_kbps: c.bitrate,
            codec: Codec::from_u32(c.codec).unwrap(),
        };
        assert_eq!(vp.validate().map(str::to_string), c.error, "vp {vp:?}");
    }

    for c in &v.account_id_b64 {
        let parsed = account_id_from_base64(&c.input);
        assert_eq!(
            parsed.map(|b| to_hex(&b)),
            c.bytes,
            "b64 input {:?}",
            c.input
        );
        assert_eq!(parsed.map(|b| account_id_to_base64(&b)), c.roundtrip);
    }

    for c in &v.account_id_dec {
        let parsed = account_id_from_decimal(&c.input);
        assert_eq!(
            parsed.map(|b| to_hex(&b)),
            c.bytes,
            "dec input {:?}",
            c.input
        );
        assert_eq!(parsed.map(|b| account_id_to_base64(&b)), c.b64);
    }

    for c in &v.pairing_pins {
        assert_eq!(parse_pairing_pin(&c.input), c.value, "pin {:?}", c.input);
    }

    for c in &v.hosts {
        assert_eq!(valid_host(&c.input), c.valid, "host {:?}", c.input);
    }

    for c in &v.profile_ids {
        assert_eq!(valid_profile_id(&c.input), c.valid, "pid {:?}", c.input);
    }

    for c in &v.pcm_valid {
        let b = PcmBlock {
            generation: c.generation,
            channels: c.ch,
            rate: c.rate,
            samples: vec![0; c.samples],
            ..Default::default()
        };
        assert_eq!(b.frames(), c.frames);
        assert_eq!(b.valid(), c.valid);
    }

    let mut fb = ControllerFeedback::default();
    fb.merge(ControllerFeedback {
        rumble: true,
        left: 10,
        right: 20,
        led: true,
        led_color: [1, 2, 3],
        haptics: vec![7; 400],
        ..Default::default()
    });
    fb.merge(ControllerFeedback {
        triggers: true,
        left_trigger: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
        right_trigger: [11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1],
        player: true,
        player_index: 2,
        motion_reset: true,
        haptics: vec![9; 300],
        ..Default::default()
    });
    let mut fb2 = ControllerFeedback::default();
    fb2.merge(ControllerFeedback {
        haptics: vec![-3; 750],
        ..Default::default()
    });
    let exp = &v.feedback_merge;
    assert_eq!(fb.rumble, exp.rumble);
    assert_eq!(fb.left, exp.left);
    assert_eq!(fb.right, exp.right);
    assert_eq!(fb.triggers, exp.triggers);
    assert_eq!(fb.motion_reset, exp.motion_reset);
    assert_eq!(fb.led, exp.led);
    assert_eq!(fb.player, exp.player);
    assert_eq!(fb.player_index, exp.player_index);
    assert_eq!(fb.haptics.len(), exp.haptics_len);
    assert_eq!(fb.haptics[0], exp.haptics_first);
    assert_eq!(fb2.haptics.len(), exp.capped_len);
}

// ---------------------------------------------------------------------------
// 2. Annex-B vectors
// ---------------------------------------------------------------------------
#[derive(Deserialize)]
struct AnnexBVectors {
    cases: Vec<AnnexBCase>,
}

#[derive(Deserialize)]
struct AnnexBCase {
    codec: u32,
    hex: String,
    valid: bool,
    has_picture: bool,
    has_config: bool,
    idr: bool,
}

#[test]
fn golden_annex_b_vectors() {
    let v: AnnexBVectors = load_json("annex_b_vectors.json");
    for (i, c) in v.cases.iter().enumerate() {
        let info = inspect_annex_b(&unhex(&c.hex), Codec::from_u32(c.codec).unwrap());
        assert_eq!(
            info,
            NalInfo {
                valid: c.valid,
                has_picture: c.has_picture,
                has_config: c.has_config,
                idr: c.idr,
            },
            "annex_b case {i} codec={} hex={}",
            c.codec,
            c.hex
        );
    }
}

// ---------------------------------------------------------------------------
// 3. Timeline vectors (Sequence16 + RemotePlayClock incl. 2026-11-26 >250 ms reset)
// ---------------------------------------------------------------------------
#[derive(Deserialize)]
struct TimelineVectors {
    sequence16: Vec<SeqCase>,
    clock_jitter_and_gap: ClockRun,
    clock_loss_fast_slew: ClockRun,
    clock_loss_250ms_reset: ClockRun,
    clock_30fps_fast: ClockRun,
    audio_pts: Vec<AudioPtsCase>,
}

#[derive(Deserialize)]
struct SeqCase {
    #[serde(rename = "in")]
    input: u16,
    value: u64,
    accepted: bool,
    first: bool,
    gap: u32,
}

#[derive(Deserialize)]
struct ClockRun {
    origin: i64,
    fps: u32,
    steps: Vec<ClockStep>,
}

#[derive(Deserialize)]
struct ClockStep {
    index: u64,
    arrival: i64,
    out: Option<ClockStampOut>,
}

#[derive(Deserialize)]
struct ClockStampOut {
    pts: i64,
    dur: i64,
    disc: bool,
}

#[derive(Deserialize)]
struct AudioPtsCase {
    first: u64,
    rate: u32,
    start: i64,
    out: Option<i64>,
}

#[test]
fn golden_timeline_vectors() {
    let v: TimelineVectors = load_json("timeline_vectors.json");

    let mut seq = Sequence16Extender::new();
    for (i, c) in v.sequence16.iter().enumerate() {
        let r = seq.observe(c.input);
        assert_eq!(
            r,
            SequenceResult {
                value: c.value,
                accepted: c.accepted,
                first: c.first,
                gap: c.gap,
            },
            "seq16 step {i}"
        );
    }

    for (name, run) in [
        ("jitter_and_gap", &v.clock_jitter_and_gap),
        ("loss_fast_slew", &v.clock_loss_fast_slew),
        ("loss_250ms_reset", &v.clock_loss_250ms_reset),
        ("30fps_fast", &v.clock_30fps_fast),
    ] {
        let mut clk = RemotePlayClock::new();
        clk.reset(run.origin, run.fps).unwrap();
        let mut saw_loss_reset = false;
        for (i, step) in run.steps.iter().enumerate() {
            let got = clk.video(step.index, step.arrival);
            match (&got, &step.out) {
                (None, None) => {}
                (Some(g), Some(e)) => {
                    assert_eq!(g.pts_100ns, e.pts, "{name} step {i} pts");
                    assert_eq!(g.duration_100ns, e.dur, "{name} step {i} dur");
                    assert_eq!(g.discontinuity, e.disc, "{name} step {i} disc");
                    if g.discontinuity {
                        saw_loss_reset = true;
                    }
                }
                _ => panic!("{name} step {i}: got {got:?}, expected some={}", step.out.is_some()),
            }
        }
        if name == "loss_250ms_reset" {
            assert!(saw_loss_reset, "2026-11-26 >250ms phase reset must trigger");
        }
    }

    let mut aclk = RemotePlayClock::new();
    aclk.reset(1_000_000, 60).unwrap();
    for c in &v.audio_pts {
        assert_eq!(aclk.audio_pts(c.first, c.rate, c.start), c.out);
    }
}

// ---------------------------------------------------------------------------
// 4. VideoIngress & AudioIngress vectors
// ---------------------------------------------------------------------------
#[derive(Deserialize)]
struct IngressVectors {
    video_steps: Vec<VideoStep>,
    audio_steps: Vec<AudioStep>,
}

#[derive(Deserialize)]
struct VideoStatsJson {
    access_units: u64,
    config_messages: u64,
    accepted: u64,
    consumed: u64,
    dropped: u64,
    rejected: u64,
    recoveries: u64,
    idr_requests: u64,
    depth: usize,
    bytes: usize,
    high_water_depth: usize,
    high_water_bytes: usize,
    waiting_for_idr: bool,
    epoch: u64,
}

#[derive(Deserialize)]
struct VideoStep {
    op: String,
    #[serde(default)]
    label: String,
    status: Option<u8>,
    got: Option<bool>,
    epoch: Option<u64>,
    reset_decoder: Option<bool>,
    has_config_before: Option<bool>,
    payload_len: Option<usize>,
    taken: Option<bool>,
    stats: VideoStatsJson,
}

#[derive(Deserialize)]
struct AudioStep {
    op: String,
    label: String,
    ok: Option<bool>,
    got: Option<bool>,
    first_sample: Option<u64>,
    disc: Option<bool>,
    accepted: u64,
    consumed: u64,
    dropped: u64,
    rejected: u64,
    buffered_ms: f64,
}

fn assert_video_stats(got: VideoQueueStats, exp: &VideoStatsJson, ctx: &str) {
    assert_eq!(got.access_units, exp.access_units, "{ctx} access_units");
    assert_eq!(got.config_messages, exp.config_messages, "{ctx} config_messages");
    assert_eq!(got.accepted, exp.accepted, "{ctx} accepted");
    assert_eq!(got.consumed, exp.consumed, "{ctx} consumed");
    assert_eq!(got.dropped, exp.dropped, "{ctx} dropped");
    assert_eq!(got.rejected, exp.rejected, "{ctx} rejected");
    assert_eq!(got.recoveries, exp.recoveries, "{ctx} recoveries");
    assert_eq!(got.idr_requests, exp.idr_requests, "{ctx} idr_requests");
    assert_eq!(got.depth, exp.depth, "{ctx} depth");
    assert_eq!(got.bytes, exp.bytes, "{ctx} bytes");
    assert_eq!(got.high_water_depth, exp.high_water_depth, "{ctx} high_water_depth");
    assert_eq!(got.high_water_bytes, exp.high_water_bytes, "{ctx} high_water_bytes");
    assert_eq!(got.waiting_for_idr, exp.waiting_for_idr, "{ctx} waiting_for_idr");
    assert_eq!(got.epoch, exp.epoch, "{ctx} epoch");
}

#[test]
fn golden_ingress_vectors() {
    let v: IngressVectors = load_json("ingress_vectors.json");

    let mut vi = VideoIngress::new(QueueLimits {
        max_frames: 3,
        max_bytes: 2048,
        max_config_bytes: 128,
        max_age_100ns: 1_000_000,
    })
    .unwrap();

    let sps_pps: &[u8] = &[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80];
    let sps_pps2: &[u8] = &[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x28, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80];
    let idr_nal: &[u8] = &[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x11, 0x22];
    let p_nal: &[u8] = &[0, 0, 0, 1, 0x41, 0x9a, 0x11, 0x22];
    let h265_cfg: &[u8] = &[
        0, 0, 0, 1, 0x40, 0x01, 0, 0, 0, 1, 0x42, 0x01, 0, 0, 0, 1, 0x44, 0x01,
    ];
    let h265_cra: &[u8] = &[0, 0, 0, 1, 0x2a, 0x01, 0xaa, 0xbb];

    let mk = |g, kind, codec, bytes: &[u8], widx, w, h, arr, kf| VideoSample {
        generation: g,
        kind,
        codec,
        payload: PaddedBytes::copy(bytes).unwrap(),
        wire_frame_index: widx,
        width: w,
        height: h,
        arrival_100ns: arr,
        keyframe: kf,
        ..Default::default()
    };

    let mut idx = 0usize;
    let check_push = |vi: &mut VideoIngress, idx: &mut usize, sample: VideoSample, now: i64| {
        let exp = &v.video_steps[*idx];
        assert_eq!(exp.op, "push");
        let st = vi.push(sample, now) as u8;
        assert_eq!(st, exp.status.unwrap(), "push step {}", exp.label);
        assert_video_stats(vi.stats(), &exp.stats, &exp.label);
        *idx += 1;
    };
    let check_pop = |vi: &mut VideoIngress, idx: &mut usize, now: i64| {
        let exp = &v.video_steps[*idx];
        assert_eq!(exp.op, "pop");
        let q = vi.try_pop(now);
        assert_eq!(q.is_some(), exp.got.unwrap(), "pop step {}", exp.label);
        if let Some(q) = q {
            assert_eq!(q.epoch, exp.epoch.unwrap());
            assert_eq!(q.reset_decoder, exp.reset_decoder.unwrap());
            assert_eq!(q.config_before.is_some(), exp.has_config_before.unwrap());
            assert_eq!(q.sample.payload.len(), exp.payload_len.unwrap());
        }
        assert_video_stats(vi.stats(), &exp.stats, &exp.label);
        *idx += 1;
    };
    let check_idr = |vi: &mut VideoIngress, idx: &mut usize, now: i64| {
        let exp = &v.video_steps[*idx];
        assert_eq!(exp.op, "idr");
        assert_eq!(vi.take_idr_request(now), exp.taken.unwrap(), "idr {}", exp.label);
        assert_video_stats(vi.stats(), &exp.stats, &exp.label);
        *idx += 1;
    };

    check_push(&mut vi, &mut idx, mk(1, SampleKind::CodecConfig, Codec::H264, sps_pps, None, 1920, 1080, 100, false), 100);
    vi.begin(1).unwrap();
    check_push(&mut vi, &mut idx, mk(2, SampleKind::CodecConfig, Codec::H264, sps_pps, None, 1920, 1080, 100, false), 100);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::CodecConfig, Codec::H264, sps_pps, None, 800, 600, 100, false), 100);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::CodecConfig, Codec::H264, sps_pps, None, 1920, 1080, 100, false), 100);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::CodecConfig, Codec::H264, sps_pps, None, 1920, 1080, 110, false), 110);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::AccessUnit, Codec::H264, p_nal, Some(10), 1920, 1080, 120, false), 120);
    check_idr(&mut vi, &mut idx, 200);
    check_idr(&mut vi, &mut idx, 1_000_000);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::AccessUnit, Codec::H264, idr_nal, Some(11), 1920, 1080, 300, false), 300);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::AccessUnit, Codec::H264, p_nal, Some(12), 1920, 1080, 400, false), 400);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::AccessUnit, Codec::H264, p_nal, Some(12), 1920, 1080, 450, false), 450);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::AccessUnit, Codec::H264, p_nal, Some(14), 1920, 1080, 500, false), 500);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::AccessUnit, Codec::H264, p_nal, Some(15), 1920, 1080, 600, false), 600);
    check_idr(&mut vi, &mut idx, 5_200_200);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::CodecConfig, Codec::H265, h265_cfg, None, 640, 360, 5_300_000, false), 5_300_000);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::AccessUnit, Codec::H265, h265_cra, Some(16), 640, 360, 5_400_000, false), 5_400_000);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::AccessUnit, Codec::H265, h265_cra, Some(17), 640, 360, 5_500_000, true), 5_500_000);
    check_pop(&mut vi, &mut idx, 5_600_000);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::CodecConfig, Codec::H264, sps_pps2, None, 960, 540, 6_000_000, false), 6_000_000);
    check_push(&mut vi, &mut idx, mk(1, SampleKind::AccessUnit, Codec::H264, idr_nal, Some(18), 960, 540, 6_100_000, false), 6_100_000);
    check_pop(&mut vi, &mut idx, 7_200_000);
    vi.close();
    assert_video_stats(vi.stats(), &v.video_steps[idx].stats, "close");
    assert_eq!(idx + 1, v.video_steps.len());

    // AudioIngress
    let mut ai = AudioIngress::new(50).unwrap();
    ai.begin(1).unwrap();
    let mk_pcm = |g, ch: u32, rate, first, frames: usize| PcmBlock {
        generation: g,
        channels: ch,
        rate,
        first_sample: first,
        arrival_100ns: 1000,
        discontinuity: false,
        samples: vec![123; frames * ch as usize],
    };
    let mut aidx = 0usize;
    let check_apush = |ai: &mut AudioIngress, aidx: &mut usize, blk: PcmBlock| {
        let exp = &v.audio_steps[*aidx];
        assert_eq!(exp.op, "push");
        assert_eq!(ai.push(blk), exp.ok.unwrap(), "audio push {}", exp.label);
        let st = ai.stats();
        assert_eq!(st.accepted, exp.accepted);
        assert_eq!(st.consumed, exp.consumed);
        assert_eq!(st.dropped, exp.dropped);
        assert_eq!(st.rejected, exp.rejected);
        assert!((st.buffered_ms - exp.buffered_ms).abs() < 1e-4);
        *aidx += 1;
    };
    let check_apop = |ai: &mut AudioIngress, aidx: &mut usize| {
        let exp = &v.audio_steps[*aidx];
        assert_eq!(exp.op, "pop");
        let b = ai.try_pop();
        assert_eq!(b.is_some(), exp.got.unwrap(), "audio pop {}", exp.label);
        if let Some(b) = b {
            assert_eq!(b.first_sample, exp.first_sample.unwrap());
            assert_eq!(b.discontinuity, exp.disc.unwrap());
        }
        let st = ai.stats();
        assert_eq!(st.accepted, exp.accepted);
        assert_eq!(st.consumed, exp.consumed);
        assert_eq!(st.dropped, exp.dropped);
        assert_eq!(st.rejected, exp.rejected);
        assert!((st.buffered_ms - exp.buffered_ms).abs() < 1e-4);
        *aidx += 1;
    };
    check_apush(&mut ai, &mut aidx, mk_pcm(1, 2, 48_000, 0, 960));
    check_apush(&mut ai, &mut aidx, mk_pcm(1, 2, 48_000, 960, 960));
    check_apush(&mut ai, &mut aidx, mk_pcm(1, 2, 48_000, 500, 480));
    check_apush(&mut ai, &mut aidx, mk_pcm(1, 2, 48_000, 1920, 960));
    check_apop(&mut ai, &mut aidx);
    check_apush(&mut ai, &mut aidx, mk_pcm(1, 2, 48_000, 4000, 480));
    check_apop(&mut ai, &mut aidx);
    check_apop(&mut ai, &mut aidx);
    check_apush(&mut ai, &mut aidx, mk_pcm(1, 2, 48_000, 4480, 2401));
    check_apush(&mut ai, &mut aidx, mk_pcm(1, 1, 48_000, 0, 480));
    check_apop(&mut ai, &mut aidx);
    assert_eq!(aidx, v.audio_steps.len());
}

// ---------------------------------------------------------------------------
// 5. SessionInbox & state machine vectors
// ---------------------------------------------------------------------------
#[derive(Deserialize)]
struct InboxVectors {
    session_inbox: InboxCase,
    input_gate: GateCase,
    stream_recovery: RecoveryCase,
    packet_pump: PumpCase,
    latest_mailbox: MailboxCase,
}

#[derive(Deserialize)]
struct InboxCase {
    gen1: u64,
    gen2: u64,
    state_pin: u8,
    state_wait: u8,
    ready_ok: bool,
    state_stream: u8,
    state_stop: u8,
    stale_after_stop: u64,
    decoded_frames: u64,
    hw: bool,
    confirmed: bool,
    state_idle: u8,
    state_fail: u8,
    error_fail: i32,
}

#[derive(Deserialize)]
struct GateCase {
    u_unfocused: bool,
    u_ok: bool,
    fresh_buttons: u32,
    fresh_lx: i16,
    stale_buttons: u32,
    stale_lx: i16,
}

#[derive(Deserialize)]
struct RecoveryCase {
    hs_wait: u8,
    hs_fail: u8,
    startup_retry: u8,
    rep0: bool,
    kf1: u8,
    kf2: u8,
    wait: u8,
    reconn: u8,
    rep1: bool,
    reconnects: u32,
    episode_retries: u32,
}

#[derive(Deserialize)]
struct PumpCase {
    status1: u8,
    accepted: u64,
    frames: u64,
    eagain: u64,
    violation_status: u8,
}

#[derive(Deserialize)]
struct MailboxCase {
    p1: bool,
    p2: bool,
    p3: bool,
    t1: Option<i32>,
    t2: Option<i32>,
    overwritten: u64,
}

#[test]
fn golden_inbox_and_state_machines() {
    let v: InboxVectors = load_json("inbox_vectors.json");

    // SessionInbox
    let mut inbox = SessionInbox::default();
    let g1 = inbox.begin(1_000_000).unwrap();
    inbox.on_login_pin_required(g1);
    let s_pin = inbox.quick_snapshot();
    inbox.on_connected(g1);
    let s_wait = inbox.quick_snapshot();
    let ready_ok = inbox.decoded_frame_ready(g1);
    let s_stream = inbox.quick_snapshot();
    inbox.decode_started(1_200_000, 1_150_000);
    inbox.decode_finished(1_225_000);
    inbox.frame_decoded(1_230_000);
    inbox.decoder_backend(true, false);
    inbox.stream_profile(VideoProfile {
        width: 1280,
        height: 720,
        fps: 60,
        bitrate_kbps: 10_000,
        codec: Codec::H265,
    });
    inbox.invalidate();
    inbox.on_connected(g1);
    inbox.on_failed(g1, -5);
    let s_stop = inbox.quick_snapshot();
    inbox.finish_stop().unwrap();
    let s_idle = inbox.quick_snapshot();
    let g2 = inbox.begin(5_000_000).unwrap();
    inbox.on_failed(g2, 2004);
    let s_fail = inbox.quick_snapshot();
    inbox.finish_stop().unwrap();

    let si = &v.session_inbox;
    assert_eq!(g1, si.gen1);
    assert_eq!(g2, si.gen2);
    assert_eq!(s_pin.state as u8, si.state_pin);
    assert_eq!(s_wait.state as u8, si.state_wait);
    assert_eq!(ready_ok, si.ready_ok);
    assert_eq!(s_stream.state as u8, si.state_stream);
    assert_eq!(s_stop.state as u8, si.state_stop);
    assert_eq!(s_stop.stale_callbacks, si.stale_after_stop);
    assert_eq!(s_stop.decoded_frames, si.decoded_frames);
    assert_eq!(s_stop.hardware_decode, si.hw);
    assert_eq!(s_stop.decode_confirmed, si.confirmed);
    assert_eq!(s_idle.state as u8, si.state_idle);
    assert_eq!(s_fail.state as u8, si.state_fail);
    assert_eq!(s_fail.error_code, si.error_fail);

    // InputGate
    let mut gate = InputGate::new();
    gate.begin(1).unwrap();
    let cs = ControllerState {
        input_active: true,
        buttons: 0x1ffff,
        left_x: 1234,
        ..Default::default()
    };
    assert_eq!(gate.update(1, cs, 100), v.input_gate.u_unfocused);
    gate.set_focused(true);
    assert_eq!(gate.update(1, cs, 1_000_000), v.input_gate.u_ok);
    let fresh = gate.sample(1, 2_000_000);
    let stale = gate.sample(1, 2_000_001);
    assert_eq!(fresh.buttons, v.input_gate.fresh_buttons);
    assert_eq!(fresh.left_x, v.input_gate.fresh_lx);
    assert_eq!(stale.buttons, v.input_gate.stale_buttons);
    assert_eq!(stale.left_x, v.input_gate.stale_lx);

    // StreamRecovery
    let mut rec = StreamRecovery::new();
    rec.begin_attempt(0);
    rec.handshake_progress(20_000);
    assert_eq!(rec.poll(49_999, false, false, true, false) as u8, v.stream_recovery.hs_wait);
    assert_eq!(rec.poll(50_000, false, false, true, false) as u8, v.stream_recovery.hs_fail);
    assert_eq!(rec.poll(50_000, false, true, true, true) as u8, v.stream_recovery.startup_retry);
    rec.begin_attempt(50_000);
    assert_eq!(rec.frame(51_000), v.stream_recovery.rep0);
    assert_eq!(rec.poll(52_000, false, false, true, false) as u8, v.stream_recovery.kf1);
    assert_eq!(rec.poll(54_000, false, false, true, false) as u8, v.stream_recovery.kf2);
    assert_eq!(rec.poll(56_999, false, false, true, false) as u8, v.stream_recovery.wait);
    assert_eq!(rec.poll(57_000, false, false, true, false) as u8, v.stream_recovery.reconn);
    rec.begin_attempt(57_000);
    let mut rep1 = false;
    let mut ms = 57_500;
    while ms <= 88_500 {
        rep1 |= rec.frame(ms);
        ms += 500;
    }
    assert_eq!(rep1, v.stream_recovery.rep1);
    assert_eq!(rec.reconnects(), v.stream_recovery.reconnects);
    assert_eq!(rec.episode_retries(), v.stream_recovery.episode_retries);

    // PacketPump
    struct MockCodec {
        sends: VecDeque<SendStatus>,
        recvs: VecDeque<ReceiveStatus>,
    }
    impl PacketCodec<i32> for MockCodec {
        fn send(&mut self, _: &i32) -> SendStatus {
            self.sends.pop_front().unwrap()
        }
        fn receive(&mut self) -> ReceiveStatus {
            self.recvs.pop_front().unwrap()
        }
    }
    let mut pump = PacketPump::new();
    let mut mc = MockCodec {
        sends: VecDeque::from([SendStatus::NeedDrain, SendStatus::Accepted]),
        recvs: VecDeque::from([
            ReceiveStatus::Frame,
            ReceiveStatus::NeedInput,
            ReceiveStatus::Frame,
            ReceiveStatus::Frame,
            ReceiveStatus::NeedInput,
        ]),
    };
    pump.submit(42);
    assert_eq!(pump.step(&mut mc, 64) as u8, v.packet_pump.status1);
    assert_eq!(pump.stats().accepted, v.packet_pump.accepted);
    assert_eq!(pump.stats().frames, v.packet_pump.frames);
    assert_eq!(pump.stats().eagain, v.packet_pump.eagain);

    let mut pump2 = PacketPump::new();
    let mut mc2 = MockCodec {
        sends: VecDeque::from([SendStatus::NeedDrain]),
        recvs: VecDeque::from([ReceiveStatus::NeedInput]),
    };
    pump2.submit(7);
    assert_eq!(pump2.step(&mut mc2, 64) as u8, v.packet_pump.violation_status);

    // LatestMailbox
    let mut mb = LatestMailbox::new();
    mb.begin(1).unwrap();
    assert_eq!(mb.publish(MailboxEntry { generation: 1, sequence: 10, value: 100 }).0, v.latest_mailbox.p1);
    assert_eq!(mb.publish(MailboxEntry { generation: 1, sequence: 10, value: 200 }).0, v.latest_mailbox.p2);
    assert_eq!(mb.publish(MailboxEntry { generation: 1, sequence: 12, value: 300 }).0, v.latest_mailbox.p3);
    assert_eq!(mb.take().map(|e| e.value), v.latest_mailbox.t1);
    assert_eq!(mb.take().map(|e| e.value), v.latest_mailbox.t2);
    assert_eq!(mb.overwritten(), v.latest_mailbox.overwritten);
}

// ---------------------------------------------------------------------------
// 6. ProfileStore VRP v1/v2 binary format vectors
// ---------------------------------------------------------------------------
#[derive(Deserialize)]
struct ProfileVectors {
    encoded: Vec<ProfileEncCase>,
    decoded: Vec<ProfileDecCase>,
}

#[derive(Deserialize)]
struct ProfileEncCase {
    host: String,
    console_id: String,
    w: u32,
    h: u32,
    fps: u32,
    bitrate: u32,
    codec: u32,
    view_only: bool,
    account_id: String,
    reg_key: String,
    session_key: String,
    plain_hex: String,
}

#[derive(Deserialize)]
struct ProfileDecCase {
    label: String,
    plain_hex: String,
    ok: bool,
    err: u8,
    host: Option<String>,
    console_id: Option<String>,
    view_only: Option<bool>,
    w: Option<u32>,
    h: Option<u32>,
}

#[test]
fn golden_profile_vectors() {
    let v: ProfileVectors = load_json("profile_vectors.json");

    for c in &v.encoded {
        let mut creds = PairingCredentials::default();
        creds.account_id.copy_from_slice(&unhex(&c.account_id));
        creds.registration_key.copy_from_slice(&unhex(&c.reg_key));
        creds.session_key.copy_from_slice(&unhex(&c.session_key));
        let rec = ProfileRecord {
            host: c.host.clone(),
            console_id: c.console_id.clone(),
            video: VideoProfile {
                width: c.w,
                height: c.h,
                fps: c.fps,
                bitrate_kbps: c.bitrate,
                codec: Codec::from_u32(c.codec).unwrap(),
            },
            view_only: c.view_only,
            credentials: creds,
        };
        let encoded = encode_profile(&rec).unwrap();
        assert_eq!(to_hex(&encoded), c.plain_hex, "profile encode {}", c.host);
        let decoded = decode_profile(&encoded).unwrap();
        assert_eq!(decoded, rec);
    }

    for c in &v.decoded {
        let raw = unhex(&c.plain_hex);
        let res = decode_profile(&raw);
        assert_eq!(res.is_ok(), c.ok, "profile decode {}", c.label);
        match res {
            Ok(rec) => {
                assert_eq!(c.err, ProfileLoadError::None as u8);
                assert_eq!(Some(rec.host), c.host);
                assert_eq!(Some(rec.console_id), c.console_id);
                assert_eq!(Some(rec.view_only), c.view_only);
                assert_eq!(Some(rec.video.width), c.w);
                assert_eq!(Some(rec.video.height), c.h);
            }
            Err(e) => {
                assert_eq!(e as u8, c.err, "profile error {}", c.label);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 7. ControllerInput + OrientationTracker + PS5 Feedback Packet vectors
// ---------------------------------------------------------------------------
#[derive(Deserialize)]
struct ControllerPs5Vectors {
    controller_input: ControllerInputCase,
    orientation_steps: Vec<OrientStep>,
    feedback_state: Vec<FeedbackStateCase>,
    history_buttons: Vec<HistoryButtonCase>,
    history_touchpad: Vec<HistoryTouchCase>,
    history_record_packets: Vec<String>,
}

#[derive(Deserialize)]
struct ControllerInputCase {
    p1_buttons: u32,
    p1_lx: i16,
    p1_ly: i16,
    p1_rx: i16,
    p1_ry: i16,
    p1_l2: u8,
    p1_r2: u8,
    p1_t0: [i32; 3],
    p1_t1: [i32; 3],
    p2_t0: [i32; 3],
    p2_t1: [i32; 3],
    p1_motion_valid: bool,
    p1_motion_count: u8,
    p1_motion_ts: u64,
    p1_gyro_bits: [u32; 3],
    rumble_low: u16,
    rumble_high: u16,
    effect_hex: String,
    sdl_player: i32,
    haptics_quad: Vec<i16>,
}

#[derive(Deserialize)]
struct OrientStep {
    ts: u32,
    gx: u32,
    gy: u32,
    gz: u32,
    ax: u32,
    ay: u32,
    az: u32,
    ox: u32,
    oy: u32,
    oz: u32,
    ow: u32,
}

#[derive(Deserialize)]
struct FeedbackStateCase {
    gyro: [u32; 3],
    accel: [u32; 3],
    orient: [u32; 4],
    sticks: [i16; 4],
    v9: String,
    v12: String,
}

#[derive(Deserialize)]
struct HistoryButtonCase {
    button: u32,
    state: u8,
    ok: bool,
    hex: String,
}

#[derive(Deserialize)]
struct HistoryTouchCase {
    down: bool,
    id: u8,
    x: u16,
    y: u16,
    hex: String,
}

#[test]
fn golden_controller_and_ps5_packets() {
    let v: ControllerPs5Vectors = load_json("controller_ps5_vectors.json");
    let ci = &v.controller_input;

    // Reproduce the exact ControllerInput sequence using our pure Rust modules
    let mut tp = TouchpadTracker::new();
    tp.push_event(TouchpadEvent {
        kind: TouchpadEventKind::Down,
        touchpad: 0,
        finger: 0,
        x: 0.25,
        y: 0.5,
    });
    tp.push_event(TouchpadEvent {
        kind: TouchpadEventKind::Motion,
        touchpad: 0,
        finger: 0,
        x: 0.5,
        y: 0.75,
    });
    tp.push_event(TouchpadEvent {
        kind: TouchpadEventKind::Down,
        touchpad: 0,
        finger: 1,
        x: 1.2,
        y: -0.1,
    });

    let mut mp = MotionProcessor::new(true, true);
    assert!(mp.start_calibration());
    let mut state = ControllerState {
        input_active: true,
        buttons: buttons_mask([
            GamepadButton::South,
            GamepadButton::LeftShoulder,
            GamepadButton::Touchpad,
        ]),
        left_x: -12345,
        left_y: 23456,
        right_x: 1000,
        right_y: -500,
        l2: normalize_trigger(20_000),
        r2: normalize_trigger(32_767),
        ..Default::default()
    };
    mp.push_sensor_update(
        SensorKind::Accel,
        [0.0, STANDARD_GRAVITY, 0.0],
        1_000_000,
        &mut state,
    );
    for i in 0..120u64 {
        mp.push_sensor_update(
            SensorKind::Gyro,
            [0.02, -0.01, 0.005],
            1_000_000 + (i + 1) * 4_000_000,
            &mut state,
        );
    }
    assert!(!mp.is_calibrating());
    mp.push_sensor_update(SensorKind::Gyro, [0.42, -0.61, 0.005], 500_000_000, &mut state);
    state.touches = tp.poll([None, None]);
    mp.apply_latest(&mut state);
    apply_gyro_aim(&mut state, GyroAimMode::WhileL2, 1.5);
    let t2 = tp.poll([None, None]);

    assert_eq!(state.buttons, ci.p1_buttons);
    assert_eq!(state.left_x, ci.p1_lx);
    assert_eq!(state.left_y, ci.p1_ly);
    assert_eq!(state.right_x, ci.p1_rx);
    assert_eq!(state.right_y, ci.p1_ry);
    assert_eq!(state.l2, ci.p1_l2);
    assert_eq!(state.r2, ci.p1_r2);
    assert_eq!(
        [i32::from(state.touches[0].id), i32::from(state.touches[0].x), i32::from(state.touches[0].y)],
        ci.p1_t0
    );
    assert_eq!(
        [i32::from(state.touches[1].id), i32::from(state.touches[1].x), i32::from(state.touches[1].y)],
        ci.p1_t1
    );
    assert_eq!(
        [i32::from(t2[0].id), i32::from(t2[0].x), i32::from(t2[0].y)],
        ci.p2_t0
    );
    assert_eq!(
        [i32::from(t2[1].id), i32::from(t2[1].x), i32::from(t2[1].y)],
        ci.p2_t1
    );
    assert_eq!(state.motion_valid, ci.p1_motion_valid);
    assert_eq!(state.motion_sample_count, ci.p1_motion_count);
    assert_eq!(state.motion_timestamp_us, ci.p1_motion_ts);
    assert_eq!(
        [
            state.gyro[0].to_bits(),
            state.gyro[1].to_bits(),
            state.gyro[2].to_bits()
        ],
        ci.p1_gyro_bits
    );

    assert_eq!(scale_rumble(1, 1.5), ci.rumble_low);
    assert_eq!(scale_rumble(200, 1.5), ci.rumble_high);
    let effect = format_dualsense_triggers(
        &[2, 10, 20, 30, 40, 50, 60, 70, 80, 90, 100],
        &[6, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
    );
    assert_eq!(to_hex(&effect), ci.effect_hex);
    let mut lights = LightState::default();
    lights.apply_feedback(&ControllerFeedback {
        led: true,
        led_color: [10, 200, 255],
        player: true,
        player_index: 2,
        ..Default::default()
    });
    assert_eq!(lights.sdl_player_index(), Some(ci.sdl_player));
    assert_eq!(
        format_haptics_quad(&[1000, -1000, 30000, -30000], 1.25),
        ci.haptics_quad
    );

    // OrientationTracker bit-exact parity across 35 steps + u32 timestamp wrap
    let mut ot = OrientationTracker::new();
    let az = AccelNewZero::inactive(false);
    for (i, s) in v.orientation_steps.iter().enumerate() {
        ot.update(
            f32::from_bits(s.gx),
            f32::from_bits(s.gy),
            f32::from_bits(s.gz),
            f32::from_bits(s.ax),
            f32::from_bits(s.ay),
            f32::from_bits(s.az),
            &az,
            false,
            s.ts,
        );
        let mut out = ProtocolControllerState::idle();
        ot.apply_to_controller_state(&mut out);
        // Allow at most 1 ULP for MSVC vs Rust libm sqrt/FMA differences, check exact or <=1 ULP
        for (name, got, exp) in [
            ("ox", out.orient_x, f32::from_bits(s.ox)),
            ("oy", out.orient_y, f32::from_bits(s.oy)),
            ("oz", out.orient_z, f32::from_bits(s.oz)),
            ("ow", out.orient_w, f32::from_bits(s.ow)),
        ] {
            let ulp = got.to_bits().abs_diff(exp.to_bits());
            assert!(ulp <= 1, "orientation step {i} {name}: got {got} ({:08x}), exp {exp} ({:08x})", got.to_bits(), exp.to_bits());
        }
    }

    // PS5 feedback state v9 (25 B) & v12 (28 B) byte-for-byte parity
    for (i, c) in v.feedback_state.iter().enumerate() {
        let fs = FeedbackState {
            gyro_x: f32::from_bits(c.gyro[0]),
            gyro_y: f32::from_bits(c.gyro[1]),
            gyro_z: f32::from_bits(c.gyro[2]),
            accel_x: f32::from_bits(c.accel[0]),
            accel_y: f32::from_bits(c.accel[1]),
            accel_z: f32::from_bits(c.accel[2]),
            orient_x: f32::from_bits(c.orient[0]),
            orient_y: f32::from_bits(c.orient[1]),
            orient_z: f32::from_bits(c.orient[2]),
            orient_w: f32::from_bits(c.orient[3]),
            left_x: c.sticks[0],
            left_y: c.sticks[1],
            right_x: c.sticks[2],
            right_y: c.sticks[3],
        };
        assert_eq!(to_hex(&format_feedback_state_v9(&fs)), c.v9, "v9 case {i}");
        assert_eq!(to_hex(&format_feedback_state_v12(&fs)), c.v12, "v12 case {i}");
    }

    // History button events
    for c in &v.history_buttons {
        let ev = FeedbackHistoryEvent::encode_button(c.button, c.state);
        assert_eq!(ev.is_some(), c.ok);
        if let Some(ev) = ev {
            assert_eq!(to_hex(ev.as_bytes()), c.hex, "btn {} state {}", c.button, c.state);
        }
    }

    // History touchpad events
    for c in &v.history_touchpad {
        let ev = FeedbackHistoryEvent::encode_touchpad(c.down, c.id, c.x, c.y);
        assert_eq!(to_hex(ev.as_bytes()), c.hex);
    }

    // Ordered history recording + ring-buffer wraparound
    let mut hbuf = FeedbackHistoryBuffer::new(4);
    let st0 = ProtocolControllerState::idle();
    let mut st1 = st0;
    st1.buttons = protocol_buttons::CROSS | protocol_buttons::TOUCHPAD | protocol_buttons::L3;
    st1.l2_state = 120;
    st1.touches[0] = Touch { id: 1, x: 500, y: 300 };
    let mut st2 = st1;
    st2.buttons = protocol_buttons::CROSS | protocol_buttons::MOON;
    st2.touches[0].id = -1;
    st2.touches[1] = Touch { id: 2, x: 1500, y: 800 };
    st2.r2_state = 255;

    let mut packets = Vec::new();
    hbuf.record_state(&st0, &st1, |b| packets.push(to_hex(&b.format())));
    hbuf.record_state(&st1, &st2, |b| packets.push(to_hex(&b.format())));
    assert_eq!(packets, v.history_record_packets);
}
