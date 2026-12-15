// SPDX-License-Identifier: GPL-3.0-only

//! 1:1 port of the pure (network- and WebRTC-free) tests from `apps/oviora-gecit/tests_main.cpp`.
//! Same inputs, same expected outputs.

use oviora_gecit::capacity::{CapacityEstimator, ConnectStage, web_connect_stage};
use oviora_gecit::config::{
    GatewayConfig, is_valid_ip_address, is_valid_node_name, parse_gateway_ini_text,
};
use oviora_gecit::php_client::{capacity_body, request_headers, state_body};
use oviora_gecit::protocol::{
    BrowserStatsReport, ControllerState, GwJob, GwStartJob, KontrolIncomingType,
    KumandaParseResult, KumandaSeqTracker, button, find_quality_step, lower_quality_step,
    make_kontrol_idr_json, make_kontrol_net_json, make_kontrol_quality_json,
    make_kontrol_rumble_json, make_kontrol_suggest_json, normalize_start_codec,
    normalize_start_video, parse_gw_poll_response, parse_kontrol_message, parse_kumanda_packet,
    quality_label_for,
};
use oviora_gecit::relay_cache::{
    H264RelayCache, RemoteplayCodec, VideoCodec, VideoRelayCache, parse_h264_sps, parse_h265_sps,
    parse_h265_vps, parse_video_codec, scan_access_unit, scan_h264_access_unit,
    split_annex_b_frames, to_remoteplay_codec,
};
use serde_json::Value;
use std::path::Path;

#[allow(clippy::too_many_arguments)]
fn make_type1_packet(
    seq: u8,
    buttons: u16,
    lx: i16,
    ly: i16,
    rx: i16,
    ry: i16,
    l2: u8,
    r2: u8,
) -> [u8; 14] {
    let mut buf = [0u8; 14];
    buf[0] = 1;
    buf[1] = seq;
    buf[2..4].copy_from_slice(&buttons.to_le_bytes());
    buf[4..6].copy_from_slice(&lx.to_le_bytes());
    buf[6..8].copy_from_slice(&ly.to_le_bytes());
    buf[8..10].copy_from_slice(&rx.to_le_bytes());
    buf[10..12].copy_from_slice(&ry.to_le_bytes());
    buf[12] = l2;
    buf[13] = r2;
    buf
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i + 1 < bytes.len() {
        let pair = &hex[i..i + 2];
        out.push(u8::from_str_radix(pair, 16).expect("valid hex pair"));
        i += 2;
    }
    out
}

fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out
}

/// Port of `testKumandaBinaryParsing()` (`tests_main.cpp:73-140`).
#[test]
fn test_kumanda_binary_parsing() {
    let mut tracker = KumandaSeqTracker::new();
    let mut state = ControllerState::default();

    // 1. Valid type 1 packet with negative sticks and PS + Cross buttons
    let p1 = make_type1_packet(
        254,
        (button::CROSS | button::PS) as u16,
        -32768,
        32767,
        -1234,
        5678,
        200,
        99,
    );
    assert_eq!(
        parse_kumanda_packet(&p1, &mut tracker, &mut state),
        KumandaParseResult::UpdatedState
    );
    assert!(state.input_active);
    assert_eq!(state.buttons, button::CROSS | button::PS);
    assert_eq!(state.left_x, -32768);
    assert_eq!(state.left_y, 32767);
    assert_eq!(state.right_x, -1234);
    assert_eq!(state.right_y, 5678);
    assert_eq!(state.l2, 200);
    assert_eq!(state.r2, 99);

    // 2. Sequence 8-bit wraparound: 254 -> 255 -> 0 -> 1 accepted
    let p2 = make_type1_packet(255, button::CIRCLE as u16, 0, 0, 0, 0, 0, 0);
    assert_eq!(
        parse_kumanda_packet(&p2, &mut tracker, &mut state),
        KumandaParseResult::UpdatedState
    );
    assert_eq!(state.buttons, button::CIRCLE);

    let p3 = make_type1_packet(0, button::TRIANGLE as u16, 10, 20, 30, 40, 1, 2);
    assert_eq!(
        parse_kumanda_packet(&p3, &mut tracker, &mut state),
        KumandaParseResult::UpdatedState
    );
    assert_eq!(state.buttons, button::TRIANGLE);

    let p4 = make_type1_packet(1, button::SQUARE as u16, 100, -100, 0, 0, 255, 0);
    assert_eq!(
        parse_kumanda_packet(&p4, &mut tracker, &mut state),
        KumandaParseResult::UpdatedState
    );
    assert_eq!(state.buttons, button::SQUARE);

    // 3. Stale / duplicate sequences rejected and state untouched
    let dup = make_type1_packet(1, 0, 0, 0, 0, 0, 0, 0);
    assert_eq!(
        parse_kumanda_packet(&dup, &mut tracker, &mut state),
        KumandaParseResult::StaleSeq
    );
    assert_eq!(state.buttons, button::SQUARE);

    let old_wrap = make_type1_packet(255, 0, 0, 0, 0, 0, 0, 0);
    assert_eq!(
        parse_kumanda_packet(&old_wrap, &mut tracker, &mut state),
        KumandaParseResult::StaleSeq
    );
    assert_eq!(state.buttons, button::SQUARE);

    let too_far = make_type1_packet(1u8.wrapping_add(128), 0, 0, 0, 0, 0, 0, 0);
    assert_eq!(
        parse_kumanda_packet(&too_far, &mut tracker, &mut state),
        KumandaParseResult::StaleSeq
    );

    // 4. Malformed type 1 lengths
    let short_t1 = [1u8; 13];
    let long_t1 = [1u8; 15];
    let bad_type = [9u8, 0, 0];
    assert_eq!(
        parse_kumanda_packet(&[], &mut tracker, &mut state),
        KumandaParseResult::Invalid
    );
    assert_eq!(
        parse_kumanda_packet(&short_t1, &mut tracker, &mut state),
        KumandaParseResult::Invalid
    );
    assert_eq!(
        parse_kumanda_packet(&long_t1, &mut tracker, &mut state),
        KumandaParseResult::Invalid
    );
    assert_eq!(
        parse_kumanda_packet(&bad_type, &mut tracker, &mut state),
        KumandaParseResult::Invalid
    );

    // 5. Type 2 touchpad packets: n=2, n=0, and malformed
    let t2_two: [u8; 12] = [
        2, 2, 3, 0x00, 0x04, 0x20, 0x01, // id=3, x=1024, y=288
        7, 0xFF, 0x0F, 0xFF, 0x07, // id=7, x=4095 (clamped to 1919), y=2047 (clamped to 941)
    ];
    assert_eq!(
        parse_kumanda_packet(&t2_two, &mut tracker, &mut state),
        KumandaParseResult::UpdatedTouches
    );
    assert_eq!(state.buttons, button::SQUARE); // gamepad state preserved
    assert_eq!(state.touches[0].id, 3);
    assert_eq!(state.touches[0].x, 1024);
    assert_eq!(state.touches[0].y, 288);
    assert_eq!(state.touches[1].id, 7);
    assert_eq!(state.touches[1].x, 1919);
    assert_eq!(state.touches[1].y, 941);

    let t2_release: [u8; 2] = [2, 0];
    assert_eq!(
        parse_kumanda_packet(&t2_release, &mut tracker, &mut state),
        KumandaParseResult::UpdatedTouches
    );
    assert_eq!(state.touches[0].id, -1);
    assert_eq!(state.touches[1].id, -1);

    let t2_bad_count: [u8; 17] = [2, 3, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 2, 0, 0, 0, 0];
    let t2_trunc: [u8; 5] = [2, 1, 0, 1, 2];
    assert_eq!(
        parse_kumanda_packet(&t2_bad_count, &mut tracker, &mut state),
        KumandaParseResult::Invalid
    );
    assert_eq!(
        parse_kumanda_packet(&t2_trunc, &mut tracker, &mut state),
        KumandaParseResult::Invalid
    );
}

/// Port of `testH264RelayCache()` (`tests_main.cpp:142-199`).
#[test]
fn test_h264_relay_cache() {
    let mut cache = H264RelayCache::default();
    let sps_pps: Vec<u8> = vec![
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xE0, 0x1F, 0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C,
        0x80,
    ];
    let p_slice: Vec<u8> = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24];
    let idr_slice: Vec<u8> = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21];

    // P-frame before config and IDR must be dropped
    assert!(cache.process_access_unit(&p_slice, false, false).is_none());
    assert!(cache.waiting_for_idr());

    // IDR without cached SPS/PPS must wait
    assert!(cache.process_access_unit(&idr_slice, true, false).is_none());

    // Cache SPS/PPS
    cache.set_config(&sps_pps);
    assert!(cache.has_config());

    // IDR gets SPS/PPS prepended
    let first_out = cache
        .process_access_unit(&idr_slice, true, false)
        .expect("IDR with cached config");
    assert!(!cache.waiting_for_idr());
    assert_eq!(first_out.len(), sps_pps.len() + idr_slice.len());
    assert_eq!(&first_out[..sps_pps.len()], sps_pps.as_slice());
    assert_eq!(&first_out[sps_pps.len()..], idr_slice.as_slice());

    // Following P-frame goes out as-is (without SPS/PPS)
    let p_out = cache
        .process_access_unit(&p_slice, false, false)
        .expect("P-frame");
    assert_eq!(p_out, p_slice);

    // Loss no longer freezes: lost/recovered frames are forwarded and counted
    let lossy_out = cache
        .process_access_unit(&p_slice, false, true)
        .expect("lossy P-frame");
    assert_eq!(lossy_out, p_slice);
    assert!(!cache.waiting_for_idr());
    assert_eq!(cache.lossy_frames_forwarded(), 1);
    assert!(cache.process_access_unit(&p_slice, false, false).is_some());

    // Explicit keyframe requirement still gates
    cache.require_keyframe();
    assert!(cache.process_access_unit(&p_slice, false, false).is_none());
    let next_idr_out = cache
        .process_access_unit(&idr_slice, true, false)
        .expect("next IDR");
    assert_eq!(next_idr_out.len(), sps_pps.len() + idr_slice.len());

    // Annex-B file splitter test
    let mut stream = Vec::new();
    stream.extend_from_slice(&sps_pps);
    stream.extend_from_slice(&idr_slice);
    stream.extend_from_slice(&p_slice);
    let split = split_annex_b_frames(&stream, VideoCodec::H264);
    assert_eq!(split.len(), 2);
    assert!(split[0].is_idr);
    assert_eq!(split[0].config_bytes, sps_pps);
    assert_eq!(split[0].frame_bytes, idr_slice);
    assert!(!split[1].is_idr);
    assert!(split[1].config_bytes.is_empty());
    assert_eq!(split[1].frame_bytes, p_slice);
}

/// Port of pure part of `testContractJsonAndIni()` (`tests_main.cpp:201-276`).
/// (The SDP payload-type negotiation lines 277-294 depend on `rtc::Description` / libdatachannel.)
#[test]
fn test_contract_json_and_ini() {
    let poll_json = r#"{
        "last": 42,
        "jobs": [
            {
                "type": "start",
                "wsid": "0123456789abcdef0123456789abcdef",
                "psn": {
                    "duid": "0011223344556677",
                    "account_id": "AQAAAAAAAAA=",
                    "token": "secret-rp-token",
                    "nickname": "PS5-Oda"
                },
                "video": {
                    "width": 1920,
                    "height": 1080,
                    "fps": 60,
                    "kbps": 15000,
                    "codec": "h264"
                }
            },
            {
                "type": "signal",
                "wsid": "0123456789abcdef0123456789abcdef",
                "data": {"type": "offer", "sdp": "v=0..."}
            },
            {
                "type": "stop",
                "wsid": "0123456789abcdef0123456789abcdef",
                "reason": "user"
            },
            {
                "type": "start",
                "wsid": "../bad-wsid",
                "psn": {"duid": "x", "account_id": "y", "token": "z"}
            }
        ]
    }"#;

    let parsed = parse_gw_poll_response(poll_json).expect("valid poll response");
    assert_eq!(parsed.last, 42);
    assert_eq!(parsed.jobs.len(), 3); // invalid wsid rejected

    match &parsed.jobs[0] {
        GwJob::Start(start) => {
            assert_eq!(start.psn_token, "secret-rp-token");
            assert_eq!(start.width, 1920);
            assert_eq!(start.fps, 60);
        }
        other => panic!("expected Start job, got {other:?}"),
    }
    match &parsed.jobs[1] {
        GwJob::Signal(sig) => {
            assert_eq!(sig.wsid, "0123456789abcdef0123456789abcdef");
            assert_eq!(sig.data.get("type").and_then(Value::as_str), Some("offer"));
        }
        other => panic!("expected Signal job, got {other:?}"),
    }
    match &parsed.jobs[2] {
        GwJob::Stop(stop) => {
            assert_eq!(stop.reason, "user");
        }
        other => panic!("expected Stop job, got {other:?}"),
    }

    assert_eq!(
        parse_kontrol_message(r#"{"t":"idr"}"#, None),
        KontrolIncomingType::Idr
    );
    assert_eq!(
        parse_kontrol_message(r#"{"t":"bye"}"#, None),
        KontrolIncomingType::Bye
    );
    assert_eq!(
        parse_kontrol_message(r#"{"t":"other"}"#, None),
        KontrolIncomingType::Unknown
    );
    assert_eq!(
        parse_kontrol_message("not json", None),
        KontrolIncomingType::Unknown
    );
    assert_eq!(
        make_kontrol_rumble_json(12, 240),
        r#"{"l":12,"r":240,"t":"rumble"}"#
    );
    assert_eq!(make_kontrol_idr_json(), r#"{"t":"idr"}"#);

    let mut cfg = GatewayConfig::default();
    let ini = "api=http://127.0.0.1:9000/api.php\n\
               anahtar_dosyasi=..\\gizli\\test.key\n\
               udp=51000-51050\n\
               stun=stun:stun.example.org:3478\n\
               en_cok_oturum=8\n";
    assert!(parse_gateway_ini_text(ini, Path::new(r"C:\srv\gecit"), &mut cfg).is_ok());
    assert_eq!(cfg.api_url, "http://127.0.0.1:9000/api.php");
    assert_eq!(cfg.key_file_path, Path::new(r"C:\srv\gizli\test.key"));
    assert_eq!(cfg.udp_begin, 51000);
    assert_eq!(cfg.udp_end, 51050);
    assert_eq!(cfg.max_sessions, 8);
    assert_eq!(cfg.stun_servers, vec!["stun:stun.example.org:3478"]);

    let mut bad_cfg = GatewayConfig::default();
    assert!(parse_gateway_ini_text("udp=80-90\n", Path::new(r"C:\srv"), &mut bad_cfg).is_err());
}

/// Port of pure part of `testSpsAndProfileSelection()` (`tests_main.cpp:305-329`).
/// (The Chrome/Safari offer selection lines 330-352 depend on `rtc::Description` / libdatachannel.)
#[test]
fn test_sps_and_au_scan() {
    // SPS of the e2e test stream (x264 High@4.0, 1920x1080 coded as 1088 + cropping).
    let sps = hex_bytes("67640028acd940780227e5c05a80808120000003002000000781e30632c");
    let info = parse_h264_sps(&sps).expect("valid H.264 SPS");
    assert_eq!(info.profile_idc, 0x64);
    assert_eq!(info.constraint_flags, 0x00);
    assert_eq!(info.level_idc, 0x28);
    assert_eq!(info.width, 1920);
    assert_eq!(info.height, 1080);
    assert!(parse_h264_sps(&hex_bytes("68ce3c80")).is_none()); // PPS is not an SPS

    let cb_sps = hex_bytes("6742e01f");
    let cb_info = parse_h264_sps(&cb_sps).expect("truncated SPS keeps profile triple");
    assert_eq!(cb_info.profile_idc, 0x42);
    assert_eq!(cb_info.constraint_flags, 0xE0);
    assert_eq!(cb_info.width, 0);

    // Access unit scan stops at the first slice and finds the SPS.
    let mut au = vec![0u8, 0, 0, 1];
    au.extend_from_slice(&sps);
    au.extend_from_slice(&[
        0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, 0, 0, 1, 0x65, 0x88, 0x84,
    ]);
    let scan = scan_h264_access_unit(&au);
    assert!(scan.has_slice && scan.idr);
    assert_eq!(scan.sps, sps.as_slice());

    let p = [0u8, 0, 1, 0x41, 0x9A];
    let p_scan = scan_h264_access_unit(&p);
    assert!(p_scan.has_slice && !p_scan.idr && p_scan.sps.is_empty());
}

/// Port of `testKontrolV2AndQualityLadder()` (`tests_main.cpp:435-478`).
#[test]
fn test_kontrol_v2_and_quality_ladder() {
    let mut st = BrowserStatsReport::default();
    assert_eq!(
        parse_kontrol_message(
            r#"{"t":"stats","loss":0.03,"jitter_ms":12.5,"fps":59.8,"decode_ms":4}"#,
            Some(&mut st)
        ),
        KontrolIncomingType::Stats
    );
    assert_eq!(st.loss, 0.03);
    assert_eq!(st.jitter_ms, 12.5);
    assert_eq!(st.fps, 59.8);
    assert_eq!(st.decode_ms, 4.0);

    assert_eq!(
        parse_kontrol_message(r#"{"t":"stats","loss":7,"fps":"x"}"#, Some(&mut st)),
        KontrolIncomingType::Stats
    );
    assert_eq!(st.loss, -1.0);
    assert_eq!(st.fps, -1.0);
    assert_eq!(st.jitter_ms, -1.0);

    assert_eq!(
        parse_kontrol_message(&" ".repeat(5000), None),
        KontrolIncomingType::Unknown
    );

    assert_eq!(
        make_kontrol_net_json(12345, 42, 0.01234),
        r#"{"kbps":12345,"loss":0.012,"rtt_ms":42,"t":"net"}"#
    );
    assert_eq!(
        make_kontrol_suggest_json("720p60"),
        r#"{"q":"720p60","t":"suggest"}"#
    );
    assert_eq!(
        make_kontrol_quality_json("720p60", "ag"),
        r#"{"q":"720p60","t":"quality","why":"ag"}"#
    );

    assert_eq!(find_quality_step("720p30").map(|s| s.kbps), Some(6000));
    assert!(find_quality_step("4k").is_none());
    assert_eq!(
        lower_quality_step("1080p60").map(|s| s.label),
        Some("720p60")
    );
    assert_eq!(
        lower_quality_step("1080p30").map(|s| s.label),
        Some("720p30")
    );
    assert_eq!(
        lower_quality_step("720p60").map(|s| s.label),
        Some("540p60")
    );
    assert_eq!(
        lower_quality_step("720p30").map(|s| s.label),
        Some("540p60")
    );
    assert!(lower_quality_step("540p60").is_none());
    assert_eq!(quality_label_for(1920, 1080, 60), "1080p60");
    assert_eq!(quality_label_for(1280, 720, 30), "720p30");
    assert_eq!(quality_label_for(960, 540, 30), "540p60");

    let mut j = GwStartJob::default();
    j.quality = "540p60".to_string();
    j.width = 1920;
    j.height = 1080;
    j.fps = 60;
    j.bitrate_kbps = 15000;
    let step = normalize_start_video(&mut j);
    assert_eq!(step.label, "540p60");
    assert_eq!(j.width, 960);
    assert_eq!(j.height, 540);
    assert_eq!(j.fps, 60);
    assert_eq!(j.bitrate_kbps, 5000);

    // v1 job: only `video`, odd values snap to the nearest preset
    let mut k = GwStartJob::default();
    k.width = 1366;
    k.height = 768;
    k.fps = 50;
    k.bitrate_kbps = 200_000;
    let _ = normalize_start_video(&mut k);
    assert_eq!(k.width, 1280);
    assert_eq!(k.height, 720);
    assert_eq!(k.fps, 60);
    assert_eq!(k.bitrate_kbps, 100_000);
    assert_eq!(k.quality, "720p60");

    let mut m = GwStartJob::default();
    m.quality = "720p30".to_string();
    m.width = 1280;
    m.height = 720;
    m.fps = 30;
    m.bitrate_kbps = 7000;
    normalize_start_video(&mut m);
    assert_eq!(m.bitrate_kbps, 7000); // server-side kbps wins when `video` matches label

    let poll = r#"{"jobs":[{"type":"start","wsid":"0123456789abcdef0123456789abcdef","quality":"720p30",
        "psn":{"duid":"00","account_id":"AQAAAAAAAAA=","token":"t"},"video":{"width":1280,"height":720,"fps":30,"kbps":6000,"quality":5}}]}"#;
    let mut parsed = parse_gw_poll_response(poll).expect("valid poll");
    assert_eq!(parsed.jobs.len(), 1);
    let GwJob::Start(start) = parsed.jobs.remove(0) else {
        panic!("expected Start job");
    };
    assert_eq!(start.quality, "720p30");
    let moved = start;
    assert_eq!(moved.quality, "720p30");
}

/// Port of pure part of `testHevcPassthrough()` (`tests_main.cpp:517-610`).
/// (The SDP selection/fmtp/PeerConnection lines 611-719 depend on `WebRtcGatewaySession` / libdatachannel.)
#[test]
fn test_hevc_passthrough_pure() {
    // Real encoder output: x265 1080p60 Main, NVENC 720p Main, x265 720p Main 10.
    let x265_vps = hex_bytes("40010c01ffff01600000030090000003000003007bba0240");
    let x265_sps = hex_bytes(
        "42010101600000030090000003000003007ba003c08010e596ea4932bc05a020000003002000000781",
    );
    let x265_pps = hex_bytes("4401c172b46240");
    let nvenc_sps = hex_bytes(
        "420101016000000300900000030000030078a00280802e1f13965d29084645fd0c0404000003000400000300f1801779440002dc6c0000f42404",
    );
    let main10_sps = hex_bytes(
        "420101022000000300900000030000030078a00280802d1365959a4932bc05a020000003002000000781",
    );

    let sps = parse_h265_sps(&x265_sps).expect("valid x265 SPS");
    assert_eq!(sps.profile_space, 0);
    assert_eq!(sps.profile_idc, 1);
    assert_eq!(sps.tier_flag, 0);
    assert_eq!(sps.level_idc, 123);
    assert_eq!(sps.width, 1920);
    assert_eq!(sps.height, 1080); // 1088 coded, conformance window
    assert_eq!(sps.bit_depth_luma, 8);

    let vps = parse_h265_vps(&x265_vps).expect("valid x265 VPS");
    assert_eq!(vps.profile_idc, 1);
    assert_eq!(vps.level_idc, 123);
    assert_eq!(vps.width, 0);

    let nv = parse_h265_sps(&nvenc_sps).expect("valid NVENC SPS");
    assert_eq!(nv.profile_idc, 1);
    assert_eq!(nv.level_idc, 120);
    assert_eq!(nv.width, 1280);
    assert_eq!(nv.height, 720);

    let m10 = parse_h265_sps(&main10_sps).expect("valid Main 10 SPS");
    assert_eq!(m10.profile_idc, 2);
    assert_eq!(m10.bit_depth_luma, 10);
    assert_eq!(m10.width, 1280);
    assert_eq!(m10.height, 720);

    assert!(parse_h265_sps(&x265_pps).is_none());
    assert!(parse_h265_sps(&x265_vps).is_none());
    assert!(parse_h265_vps(&x265_sps).is_none());
    assert!(parse_h265_sps(&hex_bytes("67640028acd9")).is_none()); // H.264 SPS
    assert!(parse_h265_sps(&hex_bytes("4201")).is_none()); // Truncated

    let idr_nal: [u8; 5] = [0x28, 0x01, 0xAF, 0x15, 0x08]; // IDR_N_LP (20)
    let idr_radl: [u8; 4] = [0x26, 0x01, 0xAF, 0x15]; // IDR_W_RADL (19)
    let cra_nal: [u8; 4] = [0x2A, 0x01, 0xAF, 0x15]; // CRA (21): not a clean entry
    let p_nal: [u8; 5] = [0x02, 0x01, 0xD0, 0x09, 0x7E]; // TRAIL_R (1)
    let p_nal2: [u8; 5] = [0x02, 0x01, 0xD0, 0x11, 0xFF];
    let config = annex_b(&[&x265_vps, &x265_sps, &x265_pps]);
    let idr_au = annex_b(&[&idr_nal]);
    let p_au = annex_b(&[&p_nal]);

    // Access unit scan
    let with_ps = annex_b(&[&x265_vps, &x265_sps, &x265_pps, &idr_nal]);
    let scan = scan_access_unit(&with_ps, VideoCodec::H265);
    assert!(scan.has_slice && scan.idr);
    assert_eq!(scan.sps, x265_sps.as_slice());
    assert_eq!(scan.vps, x265_vps.as_slice());
    assert!(scan_access_unit(&annex_b(&[&idr_radl]), VideoCodec::H265).idr);
    assert!(!scan_access_unit(&annex_b(&[&cra_nal]), VideoCodec::H265).idr);
    let p_scan = scan_access_unit(&p_au, VideoCodec::H265);
    assert!(p_scan.has_slice && !p_scan.idr && p_scan.sps.is_empty() && p_scan.vps.is_empty());
    assert!(!scan_access_unit(&p_au, VideoCodec::H264).idr);

    // Cache: VPS/SPS/PPS go in front of every IDR
    let mut cache = VideoRelayCache::new(VideoCodec::H265);
    assert!(cache.process_access_unit(&p_au, false, false).is_none());
    assert!(cache.process_access_unit(&idr_au, true, false).is_none());
    cache.set_config(&p_au); // Not a config: ignored
    assert!(!cache.has_config());
    cache.set_config(&config);
    assert!(cache.has_config());
    let out = cache
        .process_access_unit(&idr_au, true, false)
        .expect("IDR with cached HEVC config");
    assert_eq!(out.len(), config.len() + idr_au.len());
    assert_eq!(&out[..config.len()], config.as_slice());
    let p_out = cache
        .process_access_unit(&p_au, false, true)
        .expect("lossy P-frame");
    assert_eq!(p_out, p_au);
    assert_eq!(cache.lossy_frames_forwarded(), 1);
    let in_band = cache
        .process_access_unit(&with_ps, true, false)
        .expect("in-band parameter sets unchanged");
    assert_eq!(in_band, with_ps);
    cache.set_codec(VideoCodec::H264);
    assert!(!cache.has_config());
    assert!(cache.waiting_for_idr());
    assert_eq!(cache.codec(), VideoCodec::H264);

    // Splitter: parameter sets once, IDR, two P frames
    let mut stream = config.clone();
    stream.extend_from_slice(&idr_au);
    stream.extend_from_slice(&p_au);
    let p2 = annex_b(&[&p_nal2]);
    stream.extend_from_slice(&p2);
    let split = split_annex_b_frames(&stream, VideoCodec::H265);
    assert_eq!(split.len(), 3);
    assert!(split[0].is_idr && split[0].config_bytes == config && split[0].frame_bytes == idr_au);
    assert!(!split[1].is_idr && split[1].config_bytes.is_empty() && split[1].frame_bytes == p_au);
    assert!(!split[2].is_idr && split[2].frame_bytes == p2);

    // Codec names / start job
    assert_eq!(parse_video_codec("h265"), Some(VideoCodec::H265));
    assert_eq!(parse_video_codec("HEVC"), Some(VideoCodec::H265));
    assert_eq!(parse_video_codec("h264"), Some(VideoCodec::H264));
    assert_eq!(parse_video_codec("vp9"), None);
    assert_eq!(to_remoteplay_codec(VideoCodec::H265), RemoteplayCodec::H265);
    assert_eq!(normalize_start_codec("H265"), "h265");
    assert_eq!(normalize_start_codec("hevc"), "h265");
    assert_eq!(normalize_start_codec("av1"), "h264");

    let poll = parse_gw_poll_response(
        r#"{"jobs":[
            {"type":"start","wsid":"aa","psn":{"duid":"d","account_id":"a","token":"t"},"video":{"codec":"h265"}},
            {"type":"start","wsid":"bb","psn":{"duid":"d","account_id":"a","token":"t"},"video":{"codec":null}},
            {"type":"start","wsid":"cc","psn":{"duid":"d","account_id":"a","token":"t"}}]}"#,
    )
    .expect("valid codec poll");
    assert_eq!(poll.jobs.len(), 3);
    let codecs: Vec<&str> = poll
        .jobs
        .iter()
        .map(|j| match j {
            GwJob::Start(s) => s.codec.as_str(),
            _ => panic!("expected Start"),
        })
        .collect();
    assert_eq!(codecs, vec!["h265", "h264", "h264"]);
}

/// Port of `testRemovedIzletInputsIgnored()` (`tests_main.cpp:723-748`).
#[test]
fn test_removed_izlet_inputs_ignored() {
    let poll = r#"{
        "last": 100,
        "jobs": [
            {"type":"izlet_start","yid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","video":{"codec":"h265"}},
            {"type":"izle_join","yid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","iid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"},
            {"type":"signal","yid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","data":{"type":"offer","sdp":"v=0"}},
            {"type":"signal","iid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","data":{"candidate":"cand","mid":"0"}},
            {"type":"izle_leave","iid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","reason":"bye"},
            {"type":"izlet_stop","yid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","reason":"owner"},
            {"type":"signal","wsid":"0123456789abcdef0123456789abcdef","yid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
             "data":{"type":"offer","sdp":"v=0"}}
        ]
    }"#;
    let parsed = parse_gw_poll_response(poll).expect("valid poll");
    assert_eq!(parsed.last, 100);
    assert_eq!(parsed.jobs.len(), 1);
    match &parsed.jobs[0] {
        GwJob::Signal(sig) => assert_eq!(sig.wsid, "0123456789abcdef0123456789abcdef"),
        other => panic!("expected Signal, got {other:?}"),
    }

    let mut cfg = GatewayConfig::default();
    assert!(
        parse_gateway_ini_text(
            "en_cok_izleyici_mbps=700\nen_cok_oturum=12\n",
            Path::new(r"C:\srv"),
            &mut cfg
        )
        .is_ok()
    );
    assert_eq!(cfg.max_sessions, 12);
}

/// Port of `testCapacityEstimator()` (`tests_main.cpp:813-879`).
#[test]
fn test_capacity_estimator() {
    assert_eq!(CapacityEstimator::reserve_kbps(10000), 12000);
    assert_eq!(CapacityEstimator::reserve_kbps(15000), 18000);
    assert_eq!(CapacityEstimator::reserve_kbps(5000), 6000);

    assert!(!CapacityEstimator::session_congested(100, 50, 0.0)); // +50 ms: not yet
    assert!(CapacityEstimator::session_congested(140, 50, 0.0)); // +90 ms
    assert!(!CapacityEstimator::session_congested(500, 300, 0.0));
    assert!(CapacityEstimator::session_congested(601, 300, 0.0)); // twice its best
    assert!(CapacityEstimator::session_congested(-1, -1, 0.2)); // heavy loss
    assert!(!CapacityEstimator::session_congested(-1, -1, -1.0)); // nothing known

    let mut est = CapacityEstimator::new(1_000_000, 40);
    let r = est.report();
    assert_eq!(r.cap_kbps, 700_000);
    assert_eq!(r.max_sessions, 40);
    assert_eq!(r.used_kbps, 0);
    assert_eq!(r.measured_up_kbps, 0);
    assert!(!r.saturated);

    // Three sessions at 10 Mbit/s each for 5 s: 30000 kbps out, nothing suffers
    let five_sec_30m: u64 = 30_000 * 1000 / 8 * 5;
    est.tick(5.0, five_sec_30m, None, 36_000, 3, 0);
    let r = est.report();
    assert_eq!(r.measured_up_kbps, 30_000);
    assert_eq!(r.used_kbps, 36_000);
    assert_eq!(r.sessions, 3);
    assert_eq!(r.cap_kbps, 700_000);
    assert!(!r.saturated);
    assert_eq!(r.nic_up_kbps, 0);

    // The window keeps ~10 s: an idle tick halves the average, two more push the busy one out
    est.tick(5.0, 0, None, 36_000, 3, 0);
    assert_eq!(est.report().measured_up_kbps, 15_000);
    est.tick(5.0, 0, None, 36_000, 3, 0);
    est.tick(5.0, 0, None, 36_000, 3, 0);
    assert_eq!(est.report().measured_up_kbps, 0);

    // One of three suffering (weak home line) is not a full server line
    est.tick(5.0, five_sec_30m, None, 36_000, 3, 1);
    assert!(!est.report().saturated);
    assert_eq!(est.report().cap_kbps, 700_000);

    // Two of three suffering: line is full at what went out; budget = 0.9 * output * 0.7
    est.tick(5.0, five_sec_30m, None, 36_000, 3, 2);
    let r = est.report();
    assert!(r.saturated);
    assert_eq!(est.clean_kbps(), Some(27_000)); // window: 30000 kbps over 10 s
    assert_eq!(r.cap_kbps, 18_900);

    // Clean again: grows back 10% per tick until port speed (then no measured limit)
    est.tick(5.0, five_sec_30m, None, 36_000, 3, 0);
    assert!(!est.report().saturated);
    assert_eq!(est.clean_kbps(), Some(29_701));
    for _ in 0..200 {
        if est.clean_kbps().is_none() {
            break;
        }
        est.tick(5.0, five_sec_30m, None, 36_000, 3, 0);
    }
    assert_eq!(est.clean_kbps(), None);
    assert_eq!(est.report().cap_kbps, 700_000);

    // Card near port speed is a full line too
    let mut small = CapacityEstimator::new(100_000, 40);
    let five_sec_95m: u64 = 95_000 * 1000 / 8 * 5;
    small.tick(5.0, five_sec_30m, Some(five_sec_95m), 36_000, 3, 0);
    let r = small.report();
    assert_eq!(r.nic_up_kbps, 95_000);
    assert!(r.saturated);
    assert_eq!(small.clean_kbps(), Some(85_500));
    assert_eq!(r.cap_kbps, 59_850);

    // Too short a tick changes nothing but the counts
    small.tick(0.01, 999_999_999, None, 0, 0, 0);
    assert_eq!(small.report().used_kbps, 0);
    assert_eq!(small.report().nic_up_kbps, 95_000);

    // gecit.ini: uplink_kbps and the session ceiling
    let mut cfg = GatewayConfig::default();
    assert!(
        parse_gateway_ini_text(
            "uplink_kbps=500000\nen_cok_oturum=120\n",
            Path::new(r"C:\srv\gecit"),
            &mut cfg
        )
        .is_ok()
    );
    assert_eq!(cfg.uplink_kbps, 500_000);
    assert_eq!(cfg.max_sessions, 120);

    let defaults = GatewayConfig::default();
    assert_eq!(defaults.uplink_kbps, 1_000_000);
    assert_eq!(defaults.max_sessions, 40);

    let mut bad = GatewayConfig::default();
    assert!(parse_gateway_ini_text("uplink_kbps=10\n", Path::new(r"C:\srv"), &mut bad).is_err());
    assert!(parse_gateway_ini_text("en_cok_oturum=0\n", Path::new(r"C:\srv"), &mut bad).is_err());
}

/// Port of pure part of `testNodeConfigAndHeaders()` (`tests_main.cpp:999-1033`, plus pure
/// `gw_capacity` body verification corresponding to lines 1060-1075).
/// (The `QTcpServer` HTTP loopback and `QSslSocket::supportsSsl()` checks require Qt/network.)
#[test]
fn test_node_config_and_headers() {
    {
        let mut cfg = GatewayConfig::default();
        assert!(
            parse_gateway_ini_text(
                "api=https://oviora.tr/api.php\ndugum=ist-2\ngenel_adres=203.0.113.7\n",
                Path::new(r"C:\srv\gecit"),
                &mut cfg
            )
            .is_ok()
        );
        assert_eq!(cfg.node_name, "ist-2");
        assert_eq!(cfg.public_address, "203.0.113.7");
        assert!(cfg.api_uses_tls());
    }
    {
        let mut cfg = GatewayConfig::default();
        assert!(
            parse_gateway_ini_text(
                "api=http://127.0.0.1:8090/api.php\n",
                Path::new(r"C:\srv"),
                &mut cfg
            )
            .is_ok()
        );
        assert_eq!(cfg.node_name, "ana");
        assert!(cfg.public_address.is_empty());
        assert!(!cfg.api_uses_tls());
    }
    for bad in [
        "dugum=Ist-2\n",
        "dugum=../x\n",
        "dugum=-a\n",
        "dugum=a_b\n",
        "dugum=\n",
        "dugum=abcdefghijabcdefghijabcdefghijabc\n",
        "genel_adres=300.1.1.1\n",
        "genel_adres=1.2.3\n",
        "genel_adres=example.org\n",
        "genel_adres=01.2.3.4\n",
        "api=ftp://x/api.php\n",
    ] {
        let mut cfg = GatewayConfig::default();
        assert!(
            parse_gateway_ini_text(bad, Path::new(r"C:\srv"), &mut cfg).is_err(),
            "expected error for {bad:?}"
        );
    }

    assert!(is_valid_node_name("a"));
    assert!(is_valid_node_name("ana"));
    assert!(is_valid_node_name("abcdefghijabcdefghijabcdefghijab"));
    assert!(is_valid_ip_address("2001:db8::1"));
    assert!(is_valid_ip_address("::ffff:192.0.2.1"));
    assert!(!is_valid_ip_address("2001::db8::1"));
    {
        let mut cfg = GatewayConfig::default();
        assert!(
            parse_gateway_ini_text("genel_adres=2001:db8::7\n", Path::new(r"C:\srv"), &mut cfg)
                .is_ok()
        );
        assert_eq!(cfg.public_address, "2001:db8::7");
    }

    let h = request_headers("k", "ist-2");
    assert!(h.iter().any(|(n, v)| *n == "X-Oviora-Gecit" && v == "k"));
    assert!(
        h.iter()
            .any(|(n, v)| *n == "X-Oviora-Dugum" && v == "ist-2")
    );

    // Pure equivalent of the `gw_capacity` body checked over loopback in `tests_main.cpp:1060-1075`.
    let rep = oviora_gecit::capacity::CapacityReport {
        cap_kbps: 70_000,
        max_sessions: 40,
        ..Default::default()
    };
    let body = capacity_body(&rep, "203.0.113.7");
    assert!(body.contains(r#""addr":"203.0.113.7""#));
    assert!(body.contains(r#""a":"gw_capacity""#));
}

/// Port of pure part of `testConnectStages()` (`tests_main.cpp:1086-1100`).
/// (The `QTcpServer` + `GatewaySessionManager` mock source thread loop requires Qt/network/WebRTC.)
#[test]
fn test_connect_stages_pure() {
    assert!(web_connect_stage(ConnectStage::Idle as i32).is_empty());
    assert_eq!(web_connect_stage(ConnectStage::PsnReach as i32), "psn");
    assert_eq!(web_connect_stage(ConnectStage::PsnPunch as i32), "uyandir");
    assert_eq!(web_connect_stage(ConnectStage::Opening as i32), "baglanti");
    assert_eq!(web_connect_stage(ConnectStage::PsnData as i32), "baglanti");
    assert_eq!(web_connect_stage(ConnectStage::Connected as i32), "goruntu");
    assert!(web_connect_stage(99).is_empty());
    assert!(web_connect_stage(-1).is_empty());

    let with_stage: Value =
        serde_json::from_str(&state_body("abc", "baglaniyor", "", "uyandir")).expect("valid json");
    assert_eq!(with_stage["a"], "gw_state");
    assert_eq!(with_stage["wsid"], "abc");
    assert_eq!(with_stage["state"], "baglaniyor");
    assert_eq!(with_stage["error"], "");
    assert_eq!(with_stage["stage"], "uyandir");

    let plain: Value =
        serde_json::from_str(&state_body("abc", "hata", "PS5 akışı sonlandırdı.", ""))
            .expect("valid json");
    assert!(plain.get("stage").is_none());
    assert_eq!(plain["error"], "PS5 akışı sonlandırdı.");
}
