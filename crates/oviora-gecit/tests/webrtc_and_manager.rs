// SPDX-License-Identifier: GPL-3.0-only

//! Port of the WebRTC, SDP, RTCP, RTP, manager, and HTTP/TLS tests from
//! `apps/oviora-gecit/tests_main.cpp`, plus `str0m` 0.26 H.264/H.265/Opus/DataChannel/PLI/NACK
//! verification and `VideoPacer` tests.

use oviora_gecit::capacity::CapacityReport;
use oviora_gecit::config::GatewayConfig;
use oviora_gecit::manager::{GatewaySessionManager, PhpGatewayClient, tls_backend_available};
use oviora_gecit::protocol::{GwJob, GwSignalJob, GwStartJob, GwStopJob};
use oviora_gecit::relay_cache::{
    H264SpsInfo, VideoCodec, parse_h264_sps, parse_h265_sps, scan_access_unit,
};
use oviora_gecit::session::{
    SdpMediaSection, VideoPacer, WebRtcGatewaySession, WebRtcSessionCallbacks, candidate_ufrag,
    h265_answer_fmtp, h265_level_id_for, parse_rtcp_feedback, sdp_ice_ufrag,
    select_h264_payload_type, select_h265_payload_type, select_opus_payload_type,
};
use oviora_gecit::video_source::set_mock_owner_exit_delay_for_test;

use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn hex_bytes(hex: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(hex.len() / 2);
    let mut i = 0;
    while i + 1 < hex.len() {
        out.push(u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex"));
        i += 2;
    }
    out
}

fn rtcp_header(count_or_fmt: u8, pt: u8, total_len: usize) -> Vec<u8> {
    let words = (total_len / 4 - 1) as u16;
    vec![0x80 | count_or_fmt, pt, (words >> 8) as u8, words as u8]
}

fn put_be32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_be_bytes());
}

/// Port of `testContractJsonAndIni` SDP payload-type selection (`tests_main.cpp:277-294`)
/// and `testSpsAndProfileSelection` Chrome/Safari offers (`tests_main.cpp:330-352`).
#[test]
fn test_sdp_codec_and_profile_selection() {
    let mut v = SdpMediaSection::new("video", "0");
    v.add_vp8(96);
    v.add_h264(
        102,
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"),
    );
    v.add_h264(
        104,
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"),
    );
    v.add_h264(
        106,
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f"),
    );
    assert_eq!(select_h264_payload_type(&v, None), Some(106));

    let mut a = SdpMediaSection::new("audio", "1");
    a.add_pcmu(0);
    a.add_opus(111);
    assert_eq!(select_opus_payload_type(&a), Some(111));

    let mut v265 = SdpMediaSection::new("video", "0");
    v265.add_h264(96, None);
    v265.add_h265(98, None);
    assert_eq!(select_h265_payload_type(&v265, None), Some(98));

    let sps = hex_bytes("67640028acd940780227e5c05a80808120000003002000000781e30632c");
    let info = parse_h264_sps(&sps).expect("High SPS");
    let cb_info = parse_h264_sps(&hex_bytes("6742e01f")).expect("CB SPS");

    let mut chrome = SdpMediaSection::new("video", "0");
    chrome.add_h264(
        102,
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"),
    );
    chrome.add_h264(
        103,
        Some("level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42001f"),
    );
    chrome.add_h264(
        104,
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"),
    );
    chrome.add_h264(
        108,
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d001f"),
    );
    chrome.add_h264(
        112,
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64001f"),
    );
    chrome.add_h264(
        114,
        Some("level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=64001f"),
    );
    chrome.add_h264(
        116,
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=f4001f"),
    );
    assert_eq!(select_h264_payload_type(&chrome, Some(info)), Some(112));
    assert_eq!(select_h264_payload_type(&chrome, None), Some(112));
    assert_eq!(select_h264_payload_type(&chrome, Some(cb_info)), Some(104));
    let main_sps = H264SpsInfo {
        profile_idc: 0x4D,
        constraint_flags: 0x40,
        level_idc: 0x2A,
        width: 1280,
        height: 720,
    };
    assert_eq!(select_h264_payload_type(&chrome, Some(main_sps)), Some(108));

    let mut safari = SdpMediaSection::new("video", "0");
    safari.add_h264(
        96,
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f"),
    );
    safari.add_h264(
        97,
        Some("level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=640c1f"),
    );
    safari.add_h264(
        98,
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"),
    );
    assert_eq!(select_h264_payload_type(&safari, Some(info)), Some(96));
    assert_eq!(select_h264_payload_type(&safari, Some(cb_info)), Some(98));
}

/// Port of `testRtcpFeedbackParsing()` (`tests_main.cpp:366-433`).
#[test]
fn test_rtcp_feedback_parsing() {
    const VIDEO: u32 = 0x5649_4431;
    const OTHER: u32 = 0x1122_3344;

    // PLI (PT 206 FMT 1)
    let mut pli = rtcp_header(1, 206, 12);
    put_be32(&mut pli, 1);
    put_be32(&mut pli, VIDEO);
    let fb = parse_rtcp_feedback(&pli, VIDEO);
    assert_eq!(fb.plis, 1);
    assert_eq!(fb.firs, 0);
    assert_eq!(parse_rtcp_feedback(&pli, OTHER).plis, 0);

    // Modern FIR (RFC 5104: PT 206 FMT 4)
    let mut fir = rtcp_header(4, 206, 20);
    put_be32(&mut fir, 1);
    put_be32(&mut fir, 0);
    put_be32(&mut fir, VIDEO);
    put_be32(&mut fir, 0x0700_0000);
    let fb = parse_rtcp_feedback(&fir, VIDEO);
    assert_eq!(fb.firs, 1);
    assert_eq!(fb.plis, 0);
    assert_eq!(parse_rtcp_feedback(&fir, OTHER).firs, 0);

    // Legacy FIR (PT 196)
    let mut legacy = rtcp_header(0, 196, 8);
    put_be32(&mut legacy, VIDEO);
    assert_eq!(parse_rtcp_feedback(&legacy, VIDEO).firs, 1);

    // Compound: RR + NACK (PID + 3 bits in BLP) + REMB
    let mut compound = rtcp_header(1, 201, 32);
    put_be32(&mut compound, 1);
    put_be32(&mut compound, VIDEO);
    put_be32(&mut compound, 0x4000_0010); // fraction lost 64/256
    put_be32(&mut compound, 1000);
    put_be32(&mut compound, 90);
    put_be32(&mut compound, 0xAABB_CCDD);
    put_be32(&mut compound, 0x0001_0000);
    let mut nack = rtcp_header(1, 205, 16);
    put_be32(&mut nack, 1);
    put_be32(&mut nack, VIDEO);
    put_be32(&mut nack, (500u32 << 16) | 0x0007u32);
    compound.extend_from_slice(&nack);
    let mut remb = rtcp_header(15, 206, 24);
    put_be32(&mut remb, 1);
    put_be32(&mut remb, 0);
    remb.extend_from_slice(b"REMB");
    remb.extend_from_slice(&[1, 3u8 << 2, 0x13, 0x88]); // 5000 << 3 = 40000 bps
    put_be32(&mut remb, VIDEO);
    compound.extend_from_slice(&remb);

    let fb = parse_rtcp_feedback(&compound, VIDEO);
    assert!(fb.has_report);
    assert_eq!(fb.fraction_lost, 0.25);
    assert_eq!(fb.jitter, 90);
    assert_eq!(fb.last_sr, 0xAABB_CCDD);
    assert_eq!(fb.delay_since_sr, 0x0001_0000);
    assert_eq!(fb.nacked_packets, 4);
    assert_eq!(fb.remb_bps, Some(40_000));
    assert_eq!(fb.plis, 0);
    assert_eq!(fb.firs, 0);

    // Truncated / garbage input never reads out of bounds.
    let fb = parse_rtcp_feedback(&compound[..20], VIDEO);
    assert!(!fb.has_report);
    assert_eq!(parse_rtcp_feedback(&[0xFF, 0xFF], VIDEO).plis, 0);

    // ICE ufrag helpers.
    assert_eq!(
        sdp_ice_ufrag("v=0\r\na=ice-ufrag:AbC1\r\na=ice-pwd:x\r\n"),
        "AbC1"
    );
    assert!(sdp_ice_ufrag("v=0\r\n").is_empty());
    assert_eq!(
        candidate_ufrag(
            "candidate:1 1 udp 2122260223 10.0.0.2 5000 typ host generation 0 ufrag AbC1 network-id 1"
        ),
        "AbC1"
    );
    assert!(candidate_ufrag("candidate:1 1 udp 2122260223 10.0.0.2 5000 typ host").is_empty());
}

/// Port of `testSessionLifecycle()` (`tests_main.cpp:480-514`).
#[test]
fn test_session_lifecycle() {
    let mut cfg = GatewayConfig::default();
    cfg.stun_servers.clear();
    cfg.udp_begin = 51200;
    cfg.udp_end = 51300;

    let ended = Arc::new(AtomicUsize::new(0));
    let ended_cb = Arc::clone(&ended);
    let cb = WebRtcSessionCallbacks {
        on_disconnected: Some(Arc::new(move |_| {
            ended_cb.fetch_add(1, Ordering::Relaxed);
        })),
        ..Default::default()
    };

    {
        let s = WebRtcGatewaySession::new("0123456789abcdef0123456789abcdef", &cfg, cb);
        assert!(!s.is_video_ready());
        assert!(!s.send_video_frame(&[0, 0, 0, 1, 0x65, 0x88]));
        let st = s.stats();
        assert!(!st.connected && !st.in_grace && st.reconnects == 0);

        let sdp1 = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0\r\n\
            m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\n\
            a=ice-ufrag:aaaa\r\na=ice-pwd:aaaaaaaaaaaaaaaaaaaaaaaa\r\n\
            a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n\
            a=setup:actpass\r\na=sctp-port:5000\r\n";
        assert!(
            s.handle_remote_signal(&json!({"type": "offer", "sdp": sdp1}))
                .is_ok()
        );

        let sdp2 = sdp1.replace("ice-ufrag:aaaa", "ice-ufrag:bbbb");
        assert!(
            s.handle_remote_signal(&json!({
                "candidate": "candidate:1 1 udp 1 127.0.0.1 9 typ host ufrag bbbb",
                "mid": "0"
            }))
            .is_ok()
        );
        assert!(
            s.handle_remote_signal(&json!({"type": "offer", "sdp": sdp2}))
                .is_ok()
        );
        let st = s.stats();
        assert_eq!(st.reconnects, 1);
        assert!(st.in_grace);

        s.close();
        assert!(
            s.handle_remote_signal(&json!({"type": "offer", "sdp": sdp1}))
                .is_err()
        );
    }
    assert_eq!(ended.load(Ordering::Relaxed), 0);
}

/// Port of `testHevcPassthrough()` SDP selection + live `WebRtcGatewaySession` offer->answer
/// (`tests_main.cpp:611-719`).
#[test]
fn test_hevc_sdp_and_codec_decision() {
    let x265_sps = hex_bytes(
        "42010101600000030090000003000003007ba003c08010e596ea4932bc05a020000003002000000781",
    );
    let main10_sps = hex_bytes(
        "420101022000000300900000030000030078a00280802d1365959a4932bc05a020000003002000000781",
    );
    let sps = parse_h265_sps(&x265_sps).expect("x265 SPS");
    let m10 = parse_h265_sps(&main10_sps).expect("Main10 SPS");

    let mut chrome = SdpMediaSection::new("video", "0");
    chrome.add_h264(
        96,
        Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64001f"),
    );
    chrome.add_h265(
        98,
        Some("level-id=180;profile-id=2;tier-flag=0;tx-mode=SRST"),
    );
    chrome.add_h265(
        100,
        Some("level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST"),
    );
    assert_eq!(select_h265_payload_type(&chrome, None), Some(100));
    assert_eq!(select_h265_payload_type(&chrome, Some(sps)), Some(100));
    assert_eq!(select_h265_payload_type(&chrome, Some(m10)), Some(98));

    let mut only10 = SdpMediaSection::new("video", "0");
    only10.add_h265(98, Some("profile-id=2"));
    assert_eq!(select_h265_payload_type(&only10, Some(sps)), Some(98));

    let mut mrst = SdpMediaSection::new("video", "0");
    mrst.add_h265(98, Some("profile-id=1;tx-mode=MRST"));
    assert_eq!(select_h265_payload_type(&mrst, None), None);

    let mut safari = SdpMediaSection::new("video", "0");
    safari.add_h264(96, None);
    safari.add_h265(104, None);
    assert_eq!(select_h265_payload_type(&safari, None), Some(104));

    let mut no_hevc = SdpMediaSection::new("video", "0");
    no_hevc.add_h264(96, None);
    assert_eq!(select_h265_payload_type(&no_hevc, None), None);

    assert_eq!(h265_level_id_for(1920, 1080, 60, 15000), 123);
    assert_eq!(h265_level_id_for(1920, 1080, 30, 10000), 120);
    assert_eq!(h265_level_id_for(1280, 720, 60, 10000), 120);
    assert_eq!(h265_level_id_for(1280, 720, 30, 6000), 93);
    assert_eq!(h265_level_id_for(960, 540, 60, 5000), 93);
    assert_eq!(h265_level_id_for(1920, 1080, 60, 30000), 153);
    assert_eq!(
        h265_answer_fmtp(
            &["level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST".into()],
            123
        ),
        "level-id=123;profile-id=1;tier-flag=0;tx-mode=SRST"
    );
    assert_eq!(
        h265_answer_fmtp(&["profile-id=1".into()], 120),
        "profile-id=1;level-id=120"
    );
    assert_eq!(
        h265_answer_fmtp(&["level-id=180; profile-id=1".into()], 0),
        "level-id=180;profile-id=1"
    );

    let mut cfg = GatewayConfig::default();
    cfg.stun_servers.clear();
    cfg.udp_begin = 51310;
    cfg.udp_end = 51400;

    let offer_h265 = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0 1\r\n\
        m=video 9 UDP/TLS/RTP/SAVPF 96 98 100\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=recvonly\r\na=rtcp-mux\r\n\
        a=ice-ufrag:aaaa\r\na=ice-pwd:aaaaaaaaaaaaaaaaaaaaaaaa\r\n\
        a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n\
        a=setup:actpass\r\n\
        a=rtpmap:96 H264/90000\r\na=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64001f\r\n\
        a=rtcp-fb:96 nack pli\r\n\
        a=rtpmap:98 H265/90000\r\na=fmtp:98 level-id=180;profile-id=2;tier-flag=0;tx-mode=SRST\r\n\
        a=rtpmap:100 H265/90000\r\na=fmtp:100 level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST\r\n\
        a=rtcp-fb:100 nack\r\na=rtcp-fb:100 nack pli\r\na=rtcp-fb:100 ccm fir\r\na=rtcp-fb:100 transport-cc\r\n\
        m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:1\r\n\
        a=ice-ufrag:aaaa\r\na=ice-pwd:aaaaaaaaaaaaaaaaaaaaaaaa\r\n\
        a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n\
        a=setup:actpass\r\na=sctp-port:5000\r\n";

    let mut offer_h264 = offer_h265.replace(" 96 98 100\r\n", " 96\r\n");
    for drop in [
        "a=rtpmap:98 H265/90000\r\na=fmtp:98 level-id=180;profile-id=2;tier-flag=0;tx-mode=SRST\r\n",
        "a=rtpmap:100 H265/90000\r\na=fmtp:100 level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST\r\n",
        "a=rtcp-fb:100 nack\r\na=rtcp-fb:100 nack pli\r\na=rtcp-fb:100 ccm fir\r\na=rtcp-fb:100 transport-cc\r\n",
    ] {
        offer_h264 = offer_h264.replace(drop, "");
    }

    let run_offer =
        |wanted: VideoCodec, offer: &str, timeout_first: bool| -> (VideoCodec, String) {
            let answer_slot = Arc::new(Mutex::new(String::new()));
            let answer_cb = Arc::clone(&answer_slot);
            let cb = WebRtcSessionCallbacks {
                on_local_signal: Some(Arc::new(move |j| {
                    if let Ok(v) = serde_json::from_str::<Value>(&j)
                        && v.get("type").and_then(Value::as_str) == Some("answer")
                    {
                        *answer_cb.lock().unwrap() = v
                            .get("sdp")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                    }
                })),
                ..Default::default()
            };
            let s = WebRtcGatewaySession::new("0123456789abcdef0123456789abcdee", &cfg, cb);
            s.set_requested_video_codec(wanted);
            s.set_video_profile_hint(1920, 1080, 60, 15000);
            assert!(s.video_codec().is_none());
            if timeout_first {
                assert_eq!(
                    s.wait_for_video_codec(Duration::from_millis(30)),
                    VideoCodec::H264
                );
            }
            s.handle_remote_signal(&json!({"type": "offer", "sdp": offer}))
                .expect("offer accepted");
            let codec = s.video_codec().expect("codec locked");
            assert_eq!(s.wait_for_video_codec(Duration::ZERO), codec);
            let other = if codec == VideoCodec::H264 {
                VideoCodec::H265
            } else {
                VideoCodec::H264
            };
            assert_eq!(s.lock_video_codec(other), codec);
            s.close();
            let ans = answer_slot.lock().unwrap().clone();
            (codec, ans)
        };

    let (c, answer) = run_offer(VideoCodec::H265, offer_h265, false);
    assert_eq!(c, VideoCodec::H265);
    assert!(answer.contains("a=rtpmap:100 H265/90000"), "{answer}");
    assert!(
        answer.contains("a=fmtp:100 level-id=123;profile-id=1;tier-flag=0;tx-mode=SRST"),
        "{answer}"
    );
    assert!(!answer.contains("H264/90000"));
    assert!(!answer.contains("a=rtpmap:98 "));
    assert!(!answer.contains("transport-cc"));
    assert!(answer.contains("a=rtcp-fb:100 nack pli"), "{answer}");

    let (c, answer) = run_offer(VideoCodec::H265, &offer_h264, false);
    assert_eq!(c, VideoCodec::H264);
    assert!(answer.contains("a=rtpmap:96 H264/90000"));
    assert!(!answer.contains("H265"));

    let (c, answer) = run_offer(VideoCodec::H264, offer_h265, false);
    assert_eq!(c, VideoCodec::H264);
    assert!(answer.contains("a=rtpmap:96 H264/90000"));
    assert!(!answer.contains("H265"));

    let (c, answer) = run_offer(VideoCodec::H265, offer_h265, true);
    assert_eq!(c, VideoCodec::H264);
    assert!(answer.contains("a=rtpmap:96 H264/90000"));
    assert!(!answer.contains("H265"));
}

/// Port of `testRtpPacketizerRoundTrip()` (`tests_main.cpp:751-810`) + full `str0m` 0.26
/// verification: H.264 (>1800B FU-A), H.265 (>1800B FU + AP VPS/SPS/PPS), Opus, DataChannel
/// ("kumanda" binary & "kontrol" JSON), PLI/FIR, and NACK (1024 cache) end-to-end between two
/// sans-IO `str0m::Rtc` peers.
#[test]
fn test_str0m_h264_h265_opus_dc_pli_nack_round_trip() {
    use str0m::media::{Direction, Frequency, KeyframeRequestKind, MediaKind, MediaTime};
    use str0m::net::{Protocol, Receive};
    use str0m::{Candidate, Event, Input, Output, Rtc, RtcConfig};

    let provider = Arc::new(str0m::crypto::from_feature_flags());

    let run_codec_round_trip = |is_h265: bool, annex_b: &[u8]| {
        let mut now = Instant::now();
        let addr_a = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40001);
        let addr_b = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40002);

        let mut cfg_a = RtcConfig::new()
            .set_crypto_provider(Arc::clone(&provider))
            .set_send_buffer_video(1024)
            .clear_codecs()
            .enable_opus(true, false);
        let mut cfg_b = RtcConfig::new()
            .set_crypto_provider(Arc::clone(&provider))
            .clear_codecs()
            .enable_opus(true, false);
        if is_h265 {
            cfg_a = cfg_a.enable_h265(true);
            cfg_b = cfg_b.enable_h265(true);
        } else {
            cfg_a = cfg_a.enable_h264(true);
            cfg_b = cfg_b.enable_h264(true);
        }

        let mut browser = cfg_b.build(now);
        let mut gateway = cfg_a.build(now);
        browser.add_local_candidate(Candidate::host(addr_b, "udp").unwrap());
        gateway.add_local_candidate(Candidate::host(addr_a, "udp").unwrap());

        let mut change = browser.sdp_api();
        let vid_mid = change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let aud_mid = change.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
        let kumanda_id = change.add_channel("kumanda".to_string());
        let kontrol_id = change.add_channel("kontrol".to_string());
        let (offer, pending) = change.apply().unwrap();
        let answer = gateway.sdp_api().accept_offer(offer).unwrap();
        browser.sdp_api().accept_answer(pending, answer).unwrap();

        #[derive(Default)]
        struct LoopState {
            connected_gw: bool,
            connected_br: bool,
            br_kumanda_open: bool,
            br_kontrol_open: bool,
            sent_dc: bool,
            gw_kumanda: Option<str0m::channel::ChannelId>,
            gw_kontrol: Option<str0m::channel::ChannelId>,
            got_kumanda_bin: bool,
            got_kontrol_json: bool,
            got_pli: bool,
            got_fir: bool,
            got_audio: bool,
            reassembled_video: Vec<u8>,
            sent_media: bool,
            dropped_one_rtp: bool,
            total_rtp_packets_from_gw: usize,
        }
        let mut st = LoopState::default();

        let step = |st: &mut LoopState,
                    from: &mut Rtc,
                    to: &mut Rtc,
                    from_addr: SocketAddr,
                    to_addr: SocketAddr,
                    now: Instant,
                    is_from_gw: bool| {
            loop {
                match from.poll_output().unwrap() {
                    Output::Timeout(_) => break,
                    Output::Transmit(tx) => {
                        // Drop one video RTP packet on the wire to prove NACK/RTX recovery works!
                        if is_from_gw
                            && st.sent_media
                            && tx.contents.len() > 200
                            && (tx.contents[0] >> 6) == 2
                            && !(192..=223).contains(&tx.contents[1])
                        {
                            st.total_rtp_packets_from_gw += 1;
                            if !st.dropped_one_rtp && st.total_rtp_packets_from_gw == 2 {
                                st.dropped_one_rtp = true;
                                continue;
                            }
                        }
                        if let Ok(contents) = tx.contents.as_ref().try_into() {
                            let _ = to.handle_input(Input::Receive(
                                now,
                                Receive {
                                    proto: Protocol::Udp,
                                    source: from_addr,
                                    destination: to_addr,
                                    contents,
                                },
                            ));
                        }
                    }
                    Output::Event(ev) => match ev {
                        Event::Connected => {
                            if is_from_gw {
                                st.connected_gw = true;
                            } else {
                                st.connected_br = true;
                            }
                        }
                        Event::ChannelOpen(id, label) => {
                            if is_from_gw {
                                if label == "kumanda" {
                                    st.gw_kumanda = Some(id);
                                } else if label == "kontrol" {
                                    st.gw_kontrol = Some(id);
                                }
                            } else if label == "kumanda" {
                                st.br_kumanda_open = true;
                            } else if label == "kontrol" {
                                st.br_kontrol_open = true;
                            }
                        }
                        Event::ChannelData(cd) if is_from_gw => {
                            if Some(cd.id) == st.gw_kumanda && cd.binary && cd.data == [1, 7, 0xFF]
                            {
                                st.got_kumanda_bin = true;
                            }
                            if Some(cd.id) == st.gw_kontrol
                                && !cd.binary
                                && cd.data == br#"{"t":"idr"}"#
                            {
                                st.got_kontrol_json = true;
                            }
                        }
                        Event::KeyframeRequest(req) if is_from_gw => match req.kind {
                            KeyframeRequestKind::Pli => st.got_pli = true,
                            KeyframeRequestKind::Fir => st.got_fir = true,
                        },
                        Event::MediaData(md) if !is_from_gw => {
                            if md.mid == vid_mid {
                                if st.reassembled_video.is_empty() {
                                    st.reassembled_video = md.data.to_vec();
                                }
                            } else if md.mid == aud_mid && !md.data.is_empty() {
                                st.got_audio = true;
                            }
                        }
                        _ => {}
                    },
                }
            }
        };

        for tick in 0..250 {
            now += Duration::from_millis(15);
            let _ = browser.handle_input(Input::Timeout(now));
            let _ = gateway.handle_input(Input::Timeout(now));
            step(
                &mut st,
                &mut browser,
                &mut gateway,
                addr_b,
                addr_a,
                now,
                false,
            );
            step(
                &mut st,
                &mut gateway,
                &mut browser,
                addr_a,
                addr_b,
                now,
                true,
            );

            if st.br_kumanda_open && st.br_kontrol_open && !st.sent_dc {
                st.sent_dc = true;
                if let Some(mut ch) = browser.channel(kumanda_id) {
                    let _ = ch.write(true, &[1, 7, 0xFF]);
                }
                if let Some(mut ch) = browser.channel(kontrol_id) {
                    let _ = ch.write(false, br#"{"t":"idr"}"#);
                }
            }

            if st.connected_gw && st.connected_br && !st.sent_media {
                st.sent_media = true;
                // Send large video IDR frame (>1800B forcing FU-A/FU) + Opus audio packet.
                if let Some(writer) = gateway.writer(vid_mid) {
                    let pt = writer.payload_params().next().unwrap().pt();
                    writer
                        .write(pt, now, MediaTime::from_90khz(90_000), annex_b)
                        .expect("video write 1");
                }
                if let Some(writer) = gateway.writer(aud_mid) {
                    let pt = writer.payload_params().next().unwrap().pt();
                    writer
                        .write(
                            pt,
                            now,
                            MediaTime::new(960, Frequency::FORTY_EIGHT_KHZ),
                            &[0xFCu8, 0xFF, 0xFE][..],
                        )
                        .expect("audio write");
                }
            }

            // Request PLI and FIR on separate ticks once media has flowed.
            if st.sent_media
                && tick == 30
                && let Some(mut writer) = browser.writer(vid_mid)
            {
                let _ = writer.request_keyframe(None, KeyframeRequestKind::Pli);
            }
            if st.sent_media
                && tick == 45
                && let Some(mut writer) = browser.writer(vid_mid)
            {
                let _ = writer.request_keyframe(None, KeyframeRequestKind::Fir);
            }

            if st.sent_media && tick == 50 {
                // Send a second frame so any NACK-recovered IDR releases cleanly.
                if let Some(writer) = gateway.writer(vid_mid) {
                    let pt = writer.payload_params().next().unwrap().pt();
                    let p_frame: &[u8] = if is_h265 {
                        &[0, 0, 0, 1, 0x02, 0x01, 0xD0, 0x09, 0x7E]
                    } else {
                        &[0, 0, 0, 1, 0x41, 0x9A, 0x24]
                    };
                    let _ = writer.write(pt, now, MediaTime::from_90khz(93_000), p_frame);
                }
            }

            if !st.reassembled_video.is_empty()
                && st.got_audio
                && st.got_kumanda_bin
                && st.got_kontrol_json
                && st.got_pli
                && st.got_fir
            {
                break;
            }
        }

        assert!(st.connected_gw && st.connected_br, "ICE+DTLS must connect");
        assert!(
            st.total_rtp_packets_from_gw >= 3,
            "large IDR must fragment into >=3 RTP packets (got {})",
            st.total_rtp_packets_from_gw
        );
        assert!(st.dropped_one_rtp, "NACK drop injection must trigger");
        assert!(st.got_kumanda_bin, "kumanda binary DC failed");
        assert!(st.got_kontrol_json, "kontrol JSON DC failed");
        assert!(st.got_pli, "PLI keyframe request not received");
        assert!(st.got_fir, "FIR keyframe request not received");
        assert!(st.got_audio, "Opus audio not received");
        assert!(
            !st.reassembled_video.is_empty(),
            "video frame not reassembled"
        );
        let scan = scan_access_unit(
            &st.reassembled_video,
            if is_h265 {
                VideoCodec::H265
            } else {
                VideoCodec::H264
            },
        );
        assert!(
            scan.has_slice
                && scan.idr
                && !scan.sps.is_empty()
                && (!is_h265 || !scan.vps.is_empty()),
            "reassembled IDR missing slice/SPS/VPS (is_h265={is_h265}, len={})",
            st.reassembled_video.len()
        );
    };

    // Large H.264 SPS + PPS + IDR (> 1800 bytes -> FU-A)
    let mut h264_frame = vec![
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xE0, 0x1F, 0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C,
        0x80, 0x00, 0x00, 0x00, 0x01, 0x65,
    ];
    h264_frame.resize(h264_frame.len() + 1800, 0xAB);
    run_codec_round_trip(false, &h264_frame);

    // Large H.265 VPS + SPS + PPS + IDR_W_RADL (> 1800 bytes -> FU + AP)
    let mut h265_frame = vec![
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01, 0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01,
        0x02, 0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xC1, 0x72, 0x00, 0x00, 0x00, 0x01, 0x26, 0x01,
        0xAA, 0xBB,
    ];
    h265_frame.resize(h265_frame.len() + 1800, 0xCD);
    run_codec_round_trip(true, &h265_frame);
}

/// Port of `testManagerCapacityReport()` (`tests_main.cpp:972-996`).
#[test]
fn test_manager_capacity_report() {
    let mut cfg = GatewayConfig::default();
    cfg.api_url = "http://127.0.0.1:9/api.php".to_string();
    cfg.gateway_key = "test-key-not-secret-0123456789abcdef".to_string();
    cfg.stun_servers.clear();
    cfg.max_sessions = 33;
    cfg.uplink_kbps = 200_000;

    let php = Arc::new(PhpGatewayClient::new(&cfg).expect("php client"));
    let nonexistent = std::env::temp_dir().join("oviora_gecit_rs_yok.h264");
    let manager = GatewaySessionManager::new(&cfg, php, Some(&nonexistent));
    let r = manager.capacity_report();
    assert_eq!(r.cap_kbps, 140_000);
    assert_eq!(r.max_sessions, 33);
    assert_eq!(r.used_kbps, 0);
    assert_eq!(r.sessions, 0);

    // Orphan signal and stop are silently dropped.
    manager.handle_jobs(vec![
        GwJob::Signal(GwSignalJob {
            wsid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            data: json!({"type": "offer", "sdp": "v=0"}),
        }),
        GwJob::Stop(GwStopJob {
            wsid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            reason: String::new(),
        }),
    ]);
    assert_eq!(manager.active_count(), 0);
    assert!(manager.shutdown_all(Duration::from_secs(2)));
}

/// Port of `testNonBlockingStop()` (`tests_main.cpp:882-969`).
#[test]
fn test_non_blocking_stop() {
    let h264 = std::env::temp_dir().join("oviora_gecit_rs_test_stop.h264");
    let bytes: &[u8] = &[
        0, 0, 0, 1, 0x67, 0x42, 0xC0, 0x1F, 0x8C, 0x8D, 0x40, 0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80,
        0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x33, 0xFF, 0x10, 0x20,
    ];
    std::fs::write(&h264, bytes).expect("write temp h264");

    let mut cfg = GatewayConfig::default();
    cfg.api_url = "http://127.0.0.1:9/api.php".to_string();
    cfg.gateway_key = "test-key-not-secret-0123456789abcdef".to_string();
    cfg.stun_servers.clear();
    cfg.max_sessions = 40;
    cfg.uplink_kbps = 1_000_000;

    let php = Arc::new(PhpGatewayClient::new(&cfg).expect("php client"));
    {
        let manager = GatewaySessionManager::new(&cfg, php, Some(&h264));
        set_mock_owner_exit_delay_for_test(Duration::from_millis(1500));

        let wsid = "0123456789abcdef0123456789abcdef".to_string();
        let mut start = GwStartJob::default();
        start.wsid = wsid.clone();
        start.width = 1280;
        start.height = 720;
        start.fps = 60;
        start.bitrate_kbps = 10_000;
        manager.handle_jobs(vec![GwJob::Start(start)]);
        assert_eq!(manager.active_count(), 1);

        // Wait for one 5-second stats tick so the session's reservation enters the capacity report.
        std::thread::sleep(Duration::from_millis(5300));
        let rep = manager.capacity_report();
        assert_eq!(rep.used_kbps, 12_000);
        assert_eq!(rep.sessions, 1);
        assert_eq!(rep.cap_kbps, 700_000);
        assert_eq!(rep.max_sessions, 40);

        let t0 = Instant::now();
        manager.handle_jobs(vec![GwJob::Stop(GwStopJob {
            wsid,
            reason: "user".to_string(),
        })]);
        let ms = t0.elapsed().as_millis();
        assert!(ms < 500, "stop blocked for {ms} ms");
        assert_eq!(manager.active_count(), 0);
        assert_eq!(manager.pending_stops(), 1);

        // Wait for background reaper to collect the lingering thread.
        let deadline = Instant::now() + Duration::from_secs(5);
        while manager.pending_stops() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(manager.pending_stops(), 0);

        // Second session, then bounded shutdown.
        let mut start2 = GwStartJob::default();
        start2.wsid = "fedcba9876543210fedcba9876543210".to_string();
        start2.bitrate_kbps = 15_000;
        manager.handle_jobs(vec![GwJob::Start(start2)]);
        assert_eq!(manager.active_count(), 1);
        set_mock_owner_exit_delay_for_test(Duration::from_millis(300));
        assert!(manager.shutdown_all(Duration::from_secs(5)));
        assert_eq!(manager.active_count(), 0);
        assert_eq!(manager.pending_stops(), 0);
        set_mock_owner_exit_delay_for_test(Duration::ZERO);
    }
    let _ = std::fs::remove_file(&h264);
}

/// Port of `testNodeConfigAndHeaders()` HTTP listener + TLS check (`tests_main.cpp:1034-1080`).
#[test]
fn test_http_headers_and_tls_backend() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind tcp");
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(String::new()));
    let seen_srv = Arc::clone(&seen);

    let srv = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut tmp = [0u8; 2048];
            while let Ok(n) = stream.read(&mut tmp) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    && buf[pos + 4..].contains(&b'}')
                {
                    break;
                }
            }
            *seen_srv.lock().unwrap() = String::from_utf8_lossy(&buf).into_owned();
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
            );
        }
    });

    let mut cfg = GatewayConfig::default();
    cfg.api_url = format!("http://127.0.0.1:{port}/api.php");
    cfg.gateway_key = "dugum-test-anahtari-0123456789abcdef".to_string();
    cfg.node_name = "ist-2".to_string();
    cfg.public_address = "203.0.113.7".to_string();

    {
        let php = PhpGatewayClient::new(&cfg).expect("php client");
        let rep = CapacityReport {
            cap_kbps: 70_000,
            max_sessions: 40,
            ..Default::default()
        };
        php.send_capacity(&rep);
        let until = Instant::now() + Duration::from_secs(5);
        while !seen.lock().unwrap().contains("\"addr\"") && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = srv.join();

    let req = seen.lock().unwrap().to_ascii_lowercase();
    assert!(req.contains("x-oviora-dugum: ist-2\r\n"), "{req}");
    assert!(
        req.contains("x-oviora-gecit: dugum-test-anahtari-0123456789abcdef\r\n"),
        "{req}"
    );
    assert!(req.contains("\"addr\":\"203.0.113.7\""), "{req}");
    assert!(req.contains("\"a\":\"gw_capacity\""), "{req}");
    assert!(tls_backend_available());
}

/// Port of `testConnectStages()` HTTP listener + mock source (`tests_main.cpp:1101-1165`).
#[test]
fn test_connect_stages_over_http() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind tcp");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let bodies_srv = Arc::clone(&bodies);
    let stop_srv = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_srv_t = Arc::clone(&stop_srv);

    let srv = std::thread::spawn(move || {
        while !stop_srv_t.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 2048];
                    while let Ok(n) = stream.read(&mut tmp) {
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                            && buf[pos + 4..].contains(&b'}')
                        {
                            let body = String::from_utf8_lossy(&buf[pos + 4..]).into_owned();
                            bodies_srv.lock().unwrap().push(body);
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
                            );
                            break;
                        }
                    }
                }
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    });

    let h264 = std::env::temp_dir().join("oviora_gecit_rs_test_stage.h264");
    let bytes: &[u8] = &[
        0, 0, 0, 1, 0x67, 0x42, 0xC0, 0x1F, 0x8C, 0x8D, 0x40, 0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80,
        0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x33, 0xFF, 0x10, 0x20,
    ];
    std::fs::write(&h264, bytes).expect("write temp h264");

    let mut cfg = GatewayConfig::default();
    cfg.api_url = format!("http://127.0.0.1:{port}/api.php");
    cfg.gateway_key = "test-key-not-secret-0123456789abcdef".to_string();
    cfg.stun_servers.clear();
    cfg.max_sessions = 40;
    cfg.uplink_kbps = 1_000_000;

    {
        let php = Arc::new(PhpGatewayClient::new(&cfg).expect("php client"));
        let manager = GatewaySessionManager::new(&cfg, php, Some(&h264));
        let mut start = GwStartJob::default();
        start.wsid = "00112233445566778899aabbccddeeff".to_string();
        start.bitrate_kbps = 6000;
        manager.handle_jobs(vec![GwJob::Start(start)]);

        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            let has_goruntu = bodies
                .lock()
                .unwrap()
                .iter()
                .any(|b| b.contains("\"stage\":\"goruntu\""));
            if has_goruntu {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(manager.shutdown_all(Duration::from_secs(5)));
    }
    stop_srv.store(true, Ordering::Relaxed);
    let _ = srv.join();
    let _ = std::fs::remove_file(&h264);

    let mut stages = Vec::new();
    for line in bodies.lock().unwrap().iter() {
        if let Ok(v) = serde_json::from_str::<Value>(line)
            && v.get("a").and_then(Value::as_str) == Some("gw_state")
            && let Some(st) = v.get("stage").and_then(Value::as_str)
        {
            assert_eq!(v.get("state").and_then(Value::as_str), Some("baglaniyor"));
            assert_eq!(
                v.get("wsid").and_then(Value::as_str),
                Some("00112233445566778899aabbccddeeff")
            );
            stages.push(st.to_string());
        }
    }
    stages.sort();
    assert_eq!(stages, vec!["baglanti", "goruntu", "psn", "uyandir"]);
}

/// Unit test for `VideoPacer` burst, rate pacing, 40 ms max hold, and deterministic loss injection.
#[test]
fn test_video_pacer_burst_and_max_delay() {
    let t0 = Instant::now();
    let dest = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000);
    let mut pacer = VideoPacer::new(true, 0, t0);

    // 12,000 B burst -> 10 packets of 1200 B leave immediately; 11th queues.
    let mut immediate = 0usize;
    for _ in 0..15 {
        if pacer.push(dest, vec![0u8; 1200], t0).is_some() {
            immediate += 1;
        }
    }
    assert_eq!(immediate, 10);
    assert!(!pacer.is_empty());

    // After 1 ms at min rate 2 MB/s (~2000 B refilled), 2 more packets drain.
    let d1 = pacer.drain_due(t0 + Duration::from_millis(1));
    assert!(!d1.is_empty() && d1.len() <= 3);

    // After 40 ms max delay, everything remaining drains regardless of budget.
    let d2 = pacer.drain_due(t0 + Duration::from_millis(45));
    assert_eq!(immediate + d1.len() + d2.len(), 15);
    assert!(pacer.is_empty());

    // Deterministic 50% loss injection drops roughly half of 200 packets.
    let mut lossy = VideoPacer::new(false, 500, t0);
    let mut kept = 0usize;
    for _ in 0..200 {
        if lossy.push(dest, vec![0u8; 100], t0).is_some() {
            kept += 1;
        }
    }
    assert!((70..=130).contains(&kept), "kept={kept}");
}
