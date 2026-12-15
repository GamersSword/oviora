// SPDX-License-Identifier: GPL-3.0-only

//! Additional unit tests covering edge cases, file loading, environment tunables,
//! pure PHP payload builders, zeroize/redaction, and malformed inputs.

use oviora_gecit::capacity::{
    CapacityReport, FailureContext, map_failure_message, web_connect_stage_rank,
};
use oviora_gecit::config::{
    ConfigError, GatewayConfig, GatewayEnv, is_valid_ip_address, load_gateway_config,
    parse_gateway_ini_text,
};
use oviora_gecit::php_client::{
    PhpClientError, capacity_body, parse_poll_response, poll_backoff_ms, poll_body,
    request_headers, signal_body, stats_body,
};
use oviora_gecit::protocol::{
    GwStartJob, ProtocolError, is_valid_wsid, make_kontrol_error_json, make_kontrol_net_json,
    make_kontrol_state_json, parse_gw_poll_response, short_wsid,
};
use oviora_gecit::relay_cache::{
    RemoteplayCodec, VideoCodec, inspect_annex_b, is_hevc_path, parse_h264_sps, parse_h265_sps,
    video_codec_name,
};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

#[test]
fn ini_bom_comments_sections_and_errors() {
    let mut cfg = GatewayConfig::default();
    let ini = "\u{FEFF}# comment\r\n; another\r\n[gecit]\r\nstun = a, , b \r\n";
    parse_gateway_ini_text(ini, Path::new(r"C:\srv\gecit"), &mut cfg).expect("valid ini");
    assert_eq!(cfg.stun_servers, vec!["a", "b"]);
    assert_eq!(cfg.key_file_path, Path::new(r"C:\srv\gizli\gecit.key"));

    let mut bad = GatewayConfig::default();
    let err = parse_gateway_ini_text(
        "api=http://127.0.0.1/api.php\nnot_a_pair\n",
        Path::new(r"C:\srv"),
        &mut bad,
    )
    .expect_err("line 2 invalid");
    assert_eq!(err, ConfigError::InvalidLine(2));
    assert_eq!(err.to_string(), "gecit.ini gecersiz satir #2");

    // Sign-prefixed integers must be rejected (matches C++ std::from_chars).
    assert_eq!(
        parse_gateway_ini_text("en_cok_oturum=+10\n", Path::new(r"C:\srv"), &mut bad),
        Err(ConfigError::InvalidMaxSessions)
    );
    assert_eq!(
        parse_gateway_ini_text("udp=50100-50000\n", Path::new(r"C:\srv"), &mut bad),
        Err(ConfigError::InvalidUdpRange)
    );
    assert_eq!(
        parse_gateway_ini_text("api=\n", Path::new(r"C:\srv"), &mut bad),
        Err(ConfigError::EmptyApi)
    );
    assert_eq!(
        parse_gateway_ini_text("anahtar_dosyasi=\n", Path::new(r"C:\srv"), &mut bad),
        Err(ConfigError::EmptyKeyFilePath)
    );

    // Triple colon in IPv6 rejected just like C++ `find("::", dbl + 1)`.
    assert!(!is_valid_ip_address(":::1"));
    assert!(!is_valid_ip_address("1.2.3."));
    assert!(is_valid_ip_address("0.0.0.0"));
}

#[test]
fn load_gateway_config_from_temp_files() {
    let tmp = std::env::temp_dir().join(format!("oviora_gecit_cfg_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let exe_dir = tmp.join("gecit");
    let secret_dir = tmp.join("gizli");
    std::fs::create_dir_all(&exe_dir).unwrap();
    std::fs::create_dir_all(&secret_dir).unwrap();

    let key_path = secret_dir.join("gecit.key");
    std::fs::write(&key_path, "  my-test-key-123  \r\n").unwrap();

    // Missing INI uses defaults and loads default relative key file.
    let missing_ini = exe_dir.join("missing.ini");
    let mut cfg = load_gateway_config(&missing_ini, &exe_dir, true).expect("load with defaults");
    assert_eq!(cfg.gateway_key, "my-test-key-123");
    assert!(format!("{cfg:?}").contains("[REDACTED]"));
    assert!(!format!("{cfg:?}").contains("my-test-key-123"));
    cfg.wipe_key();
    assert!(cfg.gateway_key.is_empty());

    // Empty key file fails with KeyFileEmpty.
    std::fs::write(&key_path, "   \r\n\t ").unwrap();
    assert_eq!(
        load_gateway_config(&missing_ini, &exe_dir, true).unwrap_err(),
        ConfigError::KeyFileEmpty
    );

    // require_key_file = false succeeds even when key file does not exist.
    let _ = std::fs::remove_file(&key_path);
    assert_eq!(
        load_gateway_config(&missing_ini, &exe_dir, true).unwrap_err(),
        ConfigError::KeyFileOpenFailed
    );
    let ok = load_gateway_config(&missing_ini, &exe_dir, false).expect("no key required");
    assert!(ok.gateway_key.is_empty());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn gateway_env_parsing() {
    assert_eq!(GatewayEnv::from_lookup(|_| None), GatewayEnv::default());

    let map: HashMap<&str, &str> = HashMap::from([
        ("OVIORA_GECIT_PACING", "0"),
        ("OVIORA_GECIT_PLAYOUT_DELAY", "kapali"),
        ("OVIORA_GECIT_PS5_KAYIP_KANCASI", "1"),
        ("OVIORA_GECIT_TEST_KAYIP", "999"),
        ("OVIORA_GECIT_TEST_KARE_ATLA", "1"),
        ("OVIORA_GECIT_RTC_DEBUG", "1"),
        ("OVIORA_GECIT_TEST_COKME", "1"),
    ]);
    let env = GatewayEnv::from_lookup(|k| map.get(k).map(|v| (*v).to_string()));
    assert!(!env.pacing);
    assert!(!env.playout_delay);
    assert!(env.congestion_hook);
    assert_eq!(env.test_loss_permille, 500);
    assert_eq!(env.test_drop_frame_every, 2);
    assert!(env.rtc_debug);
    assert!(env.test_crash);

    let map2: HashMap<&str, &str> = HashMap::from([("OVIORA_GECIT_PLAYOUT_DELAY", "30,10")]);
    let env2 = GatewayEnv::from_lookup(|k| map2.get(k).map(|v| (*v).to_string()));
    assert!(env2.playout_delay);
    assert_eq!(env2.playout_min, 30);
    assert_eq!(env2.playout_max, 30);
}

#[test]
fn protocol_extra_edge_cases() {
    assert_eq!(
        make_kontrol_state_json("canli"),
        r#"{"s":"canli","t":"state"}"#
    );
    assert_eq!(make_kontrol_error_json("err"), r#"{"m":"err","t":"error"}"#);
    assert_eq!(
        make_kontrol_net_json(-5, -1, f64::NAN),
        r#"{"kbps":0,"loss":0.0,"rtt_ms":-1,"t":"net"}"#
    );

    assert!(is_valid_wsid("0123456789abcdef-_"));
    assert!(!is_valid_wsid(""));
    assert!(!is_valid_wsid(&"a".repeat(65)));
    assert_eq!(short_wsid("0123456789abcdef"), "01234567");
    assert_eq!(short_wsid("abc"), "abc");

    // Unexpected field types drop the whole poll reply (matching C++ nlohmann try/catch).
    assert_eq!(
        parse_gw_poll_response("[]").unwrap_err(),
        ProtocolError::NotJsonObject
    );
    assert_eq!(
        parse_gw_poll_response(r#"{"jobs":{}}"#).unwrap_err(),
        ProtocolError::JobsNotArray
    );
    assert_eq!(
        parse_gw_poll_response(r#"{"jobs":[{"type":123}]}"#).unwrap_err(),
        ProtocolError::UnexpectedFieldType
    );
    assert_eq!(
        parse_gw_poll_response(
            r#"{"jobs":[{"type":"start","wsid":"aa","psn":{"duid":"d","account_id":"a","token":"t"},"video":{"width":"bad"}}]}"#
        )
        .unwrap_err(),
        ProtocolError::UnexpectedFieldType
    );

    // Token redaction and zeroize.
    let mut job = GwStartJob::default();
    job.psn_token = "super-secret".to_string();
    assert!(format!("{job:?}").contains("[REDACTED]"));
    assert!(!format!("{job:?}").contains("super-secret"));
    job.wipe_token();
    assert!(job.psn_token.is_empty());
}

#[test]
fn php_client_pure_builders() {
    let h_empty_node = request_headers("secret", "");
    assert_eq!(
        h_empty_node,
        vec![
            ("X-Oviora-Gecit", "secret".to_string()),
            ("User-Agent", "OvioraGecit/1".to_string()),
        ]
    );

    assert_eq!(poll_body(42), r#"{"a":"gw_poll","after":42}"#);
    assert_eq!(
        signal_body("ws1", r#"{"type":"answer","sdp":"v=0"}"#).unwrap(),
        r#"{"a":"gw_signal","data":{"sdp":"v=0","type":"answer"},"wsid":"ws1"}"#
    );
    assert_eq!(
        signal_body("ws1", "{not json"),
        Err(PhpClientError::InvalidSignalJson)
    );

    let stats_no_codec: Value =
        serde_json::from_str(&stats_body("ws1", 8000, 59.9, 14, 0.01, "")).unwrap();
    assert_eq!(stats_no_codec["a"], "gw_stats");
    assert!(stats_no_codec.get("codec").is_none());

    let stats_h265: Value =
        serde_json::from_str(&stats_body("ws1", 8000, 59.9, 14, 0.01, "h265")).unwrap();
    assert_eq!(stats_h265["codec"], "h265");

    let cap: Value = serde_json::from_str(&capacity_body(
        &CapacityReport {
            cap_kbps: 700_000,
            used_kbps: 18_000,
            measured_up_kbps: 15_000,
            nic_up_kbps: 20_000,
            sessions: 1,
            max_sessions: 40,
            saturated: false,
        },
        "198.51.100.2",
    ))
    .unwrap();
    assert_eq!(cap["a"], "gw_capacity");
    assert_eq!(cap["addr"], "198.51.100.2");
    assert_eq!(cap["cap_kbps"], 700_000);
    assert_eq!(cap["used_kbps"], 18_000);
    assert_eq!(cap["measured_up_kbps"], 15_000);
    assert_eq!(cap["nic_up_kbps"], 20_000);
    assert_eq!(cap["sessions"], 1);
    assert_eq!(cap["max_sessions"], 40);

    assert_eq!(poll_backoff_ms(1), 300);
    assert_eq!(poll_backoff_ms(5), 1500);
    assert_eq!(poll_backoff_ms(10), 2000);
    assert_eq!(poll_backoff_ms(-3), 0);

    let parsed = parse_poll_response(r#"{"last":7,"jobs":[]}"#).unwrap();
    assert_eq!(parsed.last, 7);
    assert!(parsed.jobs.is_empty());
}

#[test]
fn capacity_stage_ranks_and_failure_messages() {
    assert_eq!(web_connect_stage_rank("psn"), Some(1));
    assert_eq!(web_connect_stage_rank("uyandir"), Some(2));
    assert_eq!(web_connect_stage_rank("baglanti"), Some(3));
    assert_eq!(web_connect_stage_rank("goruntu"), Some(4));
    assert_eq!(web_connect_stage_rank(""), None);

    assert_eq!(
        map_failure_message(FailureContext {
            login_pin_required: true,
            ..Default::default()
        }),
        "PS5 oturum PIN kodu istiyor."
    );
    assert_eq!(
        map_failure_message(FailureContext {
            application_reason: 0x8010_8b12,
            ..Default::default()
        }),
        "Bu PSN hesabında PS5 Uzaktan Oynatma kapalı."
    );
    assert_eq!(
        map_failure_message(FailureContext {
            last_quit_reason: 12,
            ..Default::default()
        }),
        "PS5 akışı sonlandırdı."
    );
}

#[test]
fn relay_cache_extra_helpers() {
    assert_eq!(video_codec_name(VideoCodec::H264), "h264");
    assert_eq!(video_codec_name(VideoCodec::H265), "h265");
    assert!(is_hevc_path(Path::new("stream.H265")));
    assert!(is_hevc_path(Path::new("stream.hevc")));
    assert!(!is_hevc_path(Path::new("stream.h264")));

    // Invalid leading non-zero byte before start code fails Annex-B inspection.
    assert!(!inspect_annex_b(&[0xFF, 0, 0, 1, 0x65], RemoteplayCodec::H264).valid);
    // Forbidden zero bit set fails inspection.
    assert!(!inspect_annex_b(&[0, 0, 1, 0x85], RemoteplayCodec::H264).valid);
    // Crafted malformed SPS never panics.
    let _ = parse_h264_sps(&[0x67, 100, 0, 40, 0, 0, 0, 0, 0]);
    let _ = parse_h265_sps(&[0x42, 0x01, 0xFF, 0xFF, 0xFF, 0xFF]);
}
