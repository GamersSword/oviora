//! Unit and edge-case tests covering pure Rust helpers and invariants beyond the C++ golden vectors.

use oviora_remoteplay::controller::{
    CalibrationEvent, MotionProcessor, STANDARD_GRAVITY, TouchpadEvent,
    TouchpadEventKind, TouchpadTracker, TouchpadUpdate, format_dualsense_release_triggers,
};
use oviora_remoteplay::ps5_packet::{ControllerProtocolMapper, protocol_buttons};
use oviora_remoteplay::*;

#[test]
fn padded_bytes_padding_and_limit() {
    let data = [1u8, 2, 3, 4, 5];
    let p = PaddedBytes::copy(&data).unwrap();
    assert_eq!(p.len(), 5);
    assert_eq!(p.bytes(), &data);
    assert_eq!(p.as_padded_slice().len(), 5 + FFMPEG_INPUT_PADDING);
    assert!(p.padding_is_zero());

    // Mutated non-zero byte in 64-byte padding tail must be rejected by padding_is_zero() and VideoIngress
    let mut bad_storage = vec![0u8; 5 + FFMPEG_INPUT_PADDING];
    bad_storage[..5].copy_from_slice(&[0, 0, 0, 1, 0x67]);
    bad_storage[5 + 32] = 0x01;
    let bad = PaddedBytes::from_raw_parts(bad_storage, 5);
    assert!(!bad.padding_is_zero());

    let mut vi = VideoIngress::default();
    vi.begin(1).unwrap();
    let status = vi.push(
        VideoSample {
            generation: 1,
            kind: SampleKind::CodecConfig,
            codec: Codec::H264,
            payload: bad,
            width: 1920,
            height: 1080,
            arrival_100ns: 100,
            ..Default::default()
        },
        100,
    );
    assert_eq!(status, PushStatus::Malformed);

    // > 8 MiB payload rejected before allocation
    let big = vec![0u8; MAX_ENCODED_SAMPLE_BYTES + 1];
    assert!(PaddedBytes::copy(&big).is_err());
}

#[test]
fn sanitized_upstream_masks_secrets_dumps_and_ips() {
    assert_eq!(
        sanitized_upstream("01 a3 ff 02 b4 11 22 33 44 55 66 77 88 99 aa bb"),
        "[veri dökümü gizlendi]"
    );
    assert_eq!(
        sanitized_upstream(
            "StreamConnection warning while reaching host 192.168.1.42 with key=0123456789abcdef0123 and account=1234567890\tstatus"
        ),
        "StreamConnection warning while reaching host [ip] with key=[gizli] and account=[gizli] status"
    );
    let long = "z".repeat(250);
    assert_eq!(sanitized_upstream(&long).len(), 160);
}

#[test]
fn small_pure_helpers_validation_and_discovery() {
    assert!(valid_login_pin("1234"));
    assert!(valid_login_pin("00000000"));
    assert!(!valid_login_pin(""));
    assert!(!valid_login_pin("123456789"));
    assert!(!valid_login_pin("123a"));

    assert_eq!(hex_to_bytes("0aFf"), Some(vec![0x0a, 0xff]));
    assert_eq!(hex_to_bytes(""), None);
    assert_eq!(hex_to_bytes("abc"), None);
    assert_eq!(hex_to_bytes("zz"), None);

    let mut reg = [0u8; 16];
    reg[..8].copy_from_slice(b"0011aabb");
    assert_eq!(parse_wakeup_credential(&reg), Some(0x0011_aabb));
    reg[0] = b'z';
    assert_eq!(parse_wakeup_credential(&reg), None);

    assert_eq!(downstream_loss_permille(-0.5), 0);
    assert_eq!(downstream_loss_permille(0.0375), 38);
    assert_eq!(downstream_loss_permille(2.0), 1000);
    assert_eq!(downstream_loss_permille(f64::NAN), 0);

    // 192.168.1.55 / 24 -> 192.168.1.255
    assert_eq!(
        directed_broadcast_ipv4(0xc0a8_0137, 24),
        Some(0xc0a8_01ff)
    );
    // Loopback, link-local, zero, /0, /31 rejected
    assert_eq!(directed_broadcast_ipv4(0x7f00_0001, 8), None);
    assert_eq!(directed_broadcast_ipv4(0xa9fe_0102, 16), None);
    assert_eq!(directed_broadcast_ipv4(0, 24), None);
    assert_eq!(directed_broadcast_ipv4(0xc0a8_0137, 0), None);
    assert_eq!(directed_broadcast_ipv4(0xc0a8_0137, 31), None);

    assert!(is_migratable_profile_filename(
        "0123456789abcdef0123456789abcdef.dat"
    ));
    assert!(!is_migratable_profile_filename("remoteplay-profile.dat"));
    assert!(!is_migratable_profile_filename(
        "0123456789ABCDEF0123456789abcdef.dat"
    ));

    let rp_in_use = retry_policy_for_quit_reason(quit_reason::SESSION_REQUEST_RP_IN_USE);
    assert!(rp_in_use.automatic_retry_allowed);
    assert!(rp_in_use.startup_retry_allowed);
    let refused = retry_policy_for_quit_reason(quit_reason::SESSION_REQUEST_CONNECTION_REFUSED);
    assert!(!refused.automatic_retry_allowed);
    assert!(!refused.startup_retry_allowed);
}

#[test]
fn session_inbox_rolling_rates_and_p95() {
    let mut inbox = SessionInbox::default();
    let g = inbox.begin(1_000_000).unwrap();
    inbox.on_connected(g);

    let cfg = PaddedBytes::copy(&[0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xce]).unwrap();
    assert!(inbox.push_video(
        g,
        VideoSample {
            generation: g,
            kind: SampleKind::CodecConfig,
            codec: Codec::H264,
            payload: cfg,
            width: 1920,
            height: 1080,
            arrival_100ns: 1_100_000,
            ..Default::default()
        },
        1_100_000
    ));

    let idr = PaddedBytes::copy(&[0, 0, 0, 1, 0x65, 0x88, 0x01, 0x02, 0x03, 0x04]).unwrap(); // 10 bytes
    for i in 0..20i64 {
        let t = 11_000_000 + i * 100_000;
        assert!(inbox.push_video(
            g,
            VideoSample {
                generation: g,
                kind: SampleKind::AccessUnit,
                codec: Codec::H264,
                payload: idr.clone(),
                width: 1920,
                height: 1080,
                frames_lost: if i == 5 { 2 } else { 0 },
                reference_recovered: i == 5,
                arrival_100ns: t,
                ..Default::default()
            },
            t
        ));
        inbox.decode_started(t + 20_000, t); // 2.0 ms ingress wait
        inbox.decode_finished(t + 20_000 + (i + 1) * 10_000); // 1.0 .. 20.0 ms decode time
        inbox.frame_decoded(t + 20_000 + (i + 1) * 10_000);
    }

    let snap = inbox.snapshot(13_500_000);
    assert!(snap.rates_ready);
    assert_eq!(snap.received_fps, 20.0);
    assert_eq!(snap.decoded_fps, 20.0);
    assert!((snap.video_mbps - (20.0 * 10.0 * 8.0 / 1_000_000.0)).abs() < 1e-9);
    assert_eq!(snap.frames_lost, 2);
    assert_eq!(snap.reference_recovery_events, 1);
    // 20 decode times: 1.0..=20.0 ms -> mean = 10.5 ms, p95 index = ceil(20*95/100)-1 = 18 -> 19.0 ms
    assert!((snap.decode_mean_ms.unwrap() - 10.5).abs() < 1e-6);
    assert!((snap.decode_p95_ms.unwrap() - 19.0).abs() < 1e-6);
    assert!((snap.ingress_wait_mean_ms.unwrap() - 2.0).abs() < 1e-6);
}

#[test]
fn controller_edge_cases_and_protocol_mapper() {
    // Touchpad overflow after 16 distinct edges releases touches
    let mut tp = TouchpadTracker::new();
    for i in 0..16 {
        let kind = if i % 2 == 0 {
            TouchpadEventKind::Down
        } else {
            TouchpadEventKind::Up
        };
        assert_eq!(
            tp.push_event(TouchpadEvent {
                kind,
                touchpad: 0,
                finger: 0,
                x: 0.5,
                y: 0.5,
            }),
            TouchpadUpdate::Updated
        );
    }
    assert_eq!(
        tp.push_event(TouchpadEvent {
            kind: TouchpadEventKind::Down,
            touchpad: 0,
            finger: 0,
            x: 0.5,
            y: 0.5,
        }),
        TouchpadUpdate::QueueOverflowReleased
    );
    let released = tp.poll([None, None]);
    assert_eq!(released[0].id, -1);

    // Calibration timeout (> 10 s)
    let mut mp = MotionProcessor::new(true, true);
    assert!(mp.start_calibration());
    assert_eq!(mp.check_calibration_timeout(1_000_000, true), CalibrationEvent::None);
    assert_eq!(
        mp.check_calibration_timeout(101_000_001, true),
        CalibrationEvent::TimedOut
    );
    assert!(!mp.is_calibrating());

    // Release triggers payload
    let rel = format_dualsense_release_triggers();
    assert_eq!(rel[0], 0x0c);
    assert_eq!(rel[10], 5);
    assert_eq!(rel[21], 5);

    // ControllerProtocolMapper deduplicates repeated motion batches and resets on >100 ms gap
    let mut mapper = ControllerProtocolMapper::new();
    let mut st = ControllerState {
        input_active: true,
        buttons: buttons::CROSS | buttons::CIRCLE,
        l2: 100,
        r2: 200,
        motion_valid: true,
        gyro: [0.1, 0.2, 0.3],
        accel: [0.0, 1.0, 0.0],
        motion_timestamp_us: 10_000,
        ..Default::default()
    };
    st.motion_samples[0] = MotionSample {
        gyro: [0.1, 0.2, 0.3],
        accel: [0.0, 1.0, 0.0],
        timestamp_us: 6_000,
    };
    st.motion_sample_count = 1;

    let p1 = mapper.map_state(&st);
    assert_eq!(p1.buttons, protocol_buttons::CROSS | protocol_buttons::MOON);
    let p2 = mapper.map_state(&st); // same timestamp -> deduplicated, exact same orientation
    assert_eq!(p1, p2);

    // Non-finite motion values ignored safely
    st.gyro[0] = f32::NAN;
    st.motion_timestamp_us = 20_000;
    let p3 = mapper.map_state(&st);
    assert_eq!(p3.orient_w, p2.orient_w);

    // Verify 1 g accel constant matches SDL3
    assert!((STANDARD_GRAVITY - 9.80665).abs() < 1e-6);
}
