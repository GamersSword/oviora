//! Unit & behavioral integration tests for update, server, discord, messaging, and relay logic.

use std::collections::{HashMap, HashSet};

use oviora_platform::discord::{
    ActivityReplyOutcome, DISCORD_MAX_FRAME_LEN, DiscordState, FlushPlan, FrameDecoder, FrameError,
    IncomingEvent, Opcode, encode_frame_bytes, encode_frame_json, encode_pong,
    parse_incoming_frame, parse_term_list_titles,
};
use oviora_platform::messaging::{
    DeliveryStatus, DeviceKey, IncomingEnvelope, KEEP_PER_FRIEND, KeyStore, Message, MessageState,
    SenderIdentity, UNDECRYPTABLE_TEXT, build_direct_send_request, build_group_send_request,
    conv_key, decrypt_one, encrypt_for_with, prepare_outgoing_text, typing_key,
};
use oviora_platform::relay::{
    PsnRelayHttpRequest, PsnRelayPollState, parse_http_reply, parse_open_reply,
};
use oviora_platform::server::{
    AuthRequest, InviteResult, PlatformErrorCode, SessionRecord, StoredSecret,
    action_failure_title, build_request_body, evaluate_cert_pin, evaluate_network_test,
    format_dpapi_secret, format_invite_result, group_send_should_retry, http_status_turkish,
    is_events_unsupported, is_groups_unsupported, is_migrated_setting_key,
    lease_should_retry_on_conflict, normalize_report_kind, parse_account_view,
    parse_connection_code, parse_event, parse_groups_view, parse_server_answer,
    parse_server_update_reply, parse_session_poll, parse_stored_secret, running_title_id,
    secret_needs_upgrade, splice_secret_into_request, turkish_error_message, validate_npsso,
};
use oviora_platform::update::{
    HistoryEntry, Manifest, ManifestFile, VersionRelation, ZipEntry, compare_versions,
    compute_update_diff, extract_update_files, filter_component_files, format_update_retry_text,
    is_safe_manifest_path, merge_release_notes, parse_github_latest_release,
    resolve_installed_version, should_block_github_api, should_reject_older_release,
    update_retry_delay_secs, verify_downloaded_file, zip_directory, zip_entry_data,
    zip_entry_range, zip_tail_range,
};
use oviora_platform::util::{sha256_hex, to_base64};
use serde_json::{Map, Value, json};

// ---------------------------------------------------------------- Update tests

#[test]
fn update_version_rules_and_floor() {
    assert_eq!(
        resolve_installed_version("2026.12.01-1000", Some("2026.12.09-2126\n")),
        "2026.12.09-2126"
    );
    assert_eq!(
        resolve_installed_version("2026.12.09-2126", Some("2026.12.01-1000")),
        "2026.12.09-2126"
    );
    assert_eq!(
        resolve_installed_version("2026.12.01-1000", Some("not-a-version")),
        "2026.12.01-1000"
    );

    assert_eq!(
        compare_versions("2026.12.09-2126", "2026.12.07-1933"),
        VersionRelation::Newer
    );
    assert_eq!(
        compare_versions("2026.12.09-2126", "2026.12.09-2126"),
        VersionRelation::Same
    );
    assert_eq!(
        compare_versions("2026.12.01-0000", "2026.12.09-2126"),
        VersionRelation::Older
    );

    assert!(should_reject_older_release("2026.12.01-0000", "2026.12.09-2126"));
    assert!(!should_reject_older_release("2026.12.09-2126", "2026.12.09-2126"));
    assert!(!should_reject_older_release("2026.12.01-0000", ""));
}

#[test]
fn update_path_guard_diff_components_and_github_assets() {
    assert!(is_safe_manifest_path("Oviora.exe"));
    assert!(is_safe_manifest_path("qml/Oviora/Main.qml"));
    assert!(!is_safe_manifest_path(""));
    assert!(!is_safe_manifest_path("../evil.dll"));
    assert!(!is_safe_manifest_path("a\\b.dll"));
    assert!(!is_safe_manifest_path("C:foo.dll"));
    assert!(!is_safe_manifest_path("/etc/passwd"));

    let manifest = Manifest {
        version: "2026.12.10-1200".to_string(),
        notes: " Ana not ".to_string(),
        files: vec![
            ManifestFile { path: "Oviora.exe".into(), sha256: "h_new_exe".into(), size: 1000 },
            ManifestFile { path: "Yakamoz.exe".into(), sha256: "h_old_starter".into(), size: 100 },
            ManifestFile { path: "keep.dll".into(), sha256: "h_same".into(), size: 200 },
            ManifestFile { path: "staged.dll".into(), sha256: "h_staged".into(), size: 300 },
            ManifestFile { path: "runtime/nvidia-vfg/nvngx.dll".into(), sha256: "h_vfg".into(), size: 400 },
            ManifestFile { path: "runtime/experimental/nr-ampere/nr.dll".into(), sha256: "h_nr".into(), size: 500 },
            ManifestFile { path: "../escape.dll".into(), sha256: "bad".into(), size: 10 },
        ],
        history: vec![
            HistoryEntry { version: "2026.12.10-1200".into(), notes: "same as offered".into(), android_sha256: None },
            HistoryEntry { version: "2026.12.09-1000".into(), notes: "Ara sürüm".into(), android_sha256: None },
            HistoryEntry { version: "2026.12.08-1000".into(), notes: "   ".into(), android_sha256: None },
            HistoryEntry { version: "2026.12.07-1000".into(), notes: "Kurulu sürüm".into(), android_sha256: None },
        ],
        android: None,
    };

    let merged = merge_release_notes(&manifest.version, &manifest.notes, &manifest.history, "2026.12.07-1000");
    assert_eq!(merged.count, 2);
    assert_eq!(merged.notes, "Ana not\n\n2026.12.09-1000 sürümünde:\nAra sürüm");

    let extracted = extract_update_files(&manifest, None);
    assert_eq!(extracted.len(), 6); // ../escape.dll dropped

    let vfg_files = filter_component_files(&manifest, "vfg");
    assert_eq!(vfg_files.len(), 1);
    assert_eq!(vfg_files[0].path, "runtime/nvidia-vfg/nvngx.dll");

    let app_hashes = HashMap::from([
        ("Oviora.exe".into(), "h_old_exe".into()),
        ("keep.dll".into(), "h_same".into()),
        ("Oviora.exe.eski".into(), "old".into()),
        ("Yakamoz.exe".into(), "starter".into()),
    ]);
    let stage_hashes = HashMap::from([("staged.dll".into(), "h_staged".into())]);
    let installed_components = HashSet::from(["vfg".to_string()]);
    let prev_paths = vec!["Oviora.exe".into(), "removed_old.dll".into(), "keep.dll".into()];

    let diff = compute_update_diff(
        &extracted,
        &app_hashes,
        &stage_hashes,
        true,
        &installed_components,
        Some(&prev_paths),
    );
    let dl_paths: Vec<&str> = diff.to_download.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(dl_paths, vec!["Oviora.exe", "runtime/nvidia-vfg/nvngx.dll"]);
    assert_eq!(diff.total_download_bytes, 1400);
    assert_eq!(diff.already_staged, vec!["staged.dll"]);
    assert_eq!(diff.to_delete_old, vec!["Oviora.exe.eski", "Yakamoz.exe"]);
    assert_eq!(diff.removed_from_manifest, vec!["removed_old.dll"]);

    // GitHub zip entry matching rejects missing or wrong-size entries
    let gh_entries = HashMap::from([(
        "Oviora/Oviora.exe".to_string(),
        ZipEntry { offset: 0, csize: 500, size: 1000, method: 8 },
    ), (
        "Oviora/keep.dll".to_string(),
        ZipEntry { offset: 600, csize: 100, size: 999, method: 8 }, // size mismatch!
    )]);
    let gh_files = extract_update_files(&manifest, Some(&gh_entries));
    assert_eq!(gh_files.len(), 1);
    assert_eq!(gh_files[0].path, "Oviora.exe");
    assert_eq!(gh_files[0].csize, 500);

    // GitHub latest release JSON parsing
    let gh_json = br#"{"assets":[
        {"name":"Oviora-2026.12.09.apk","browser_download_url":"https://github.com/a.apk","size":40000000},
        {"name":"Oviora-2026.12.09.zip","browser_download_url":"https://github.com/a.zip","size":123456}
    ]}"#;
    let asset = parse_github_latest_release(gh_json).unwrap();
    assert_eq!(asset.url, "https://github.com/a.zip");
    assert_eq!(asset.size, 123456);
    assert!(should_block_github_api(403));
    assert!(should_block_github_api(429));
    assert!(!should_block_github_api(500));

    assert_eq!(zip_tail_range(100_000), Some((34_000, 99_999)));
    assert_eq!(zip_tail_range(500), Some((0, 499)));
    assert_eq!(zip_tail_range(10), None);
    assert_eq!(
        zip_entry_range(&ZipEntry { offset: 100, csize: 200, size: 300, method: 8 }, 500),
        Some((100, 499))
    );
    assert!(zip_directory(&[0u8; 10]).is_none());
    assert!(zip_entry_data(&[0u8; 20], &ZipEntry::default()).is_none());

    assert_eq!(update_retry_delay_secs(1), 10);
    assert_eq!(update_retry_delay_secs(6), 10);
    assert_eq!(update_retry_delay_secs(7), 60);
    assert_eq!(
        format_update_retry_text("Güncelleme indirilemedi.", 7),
        "Güncelleme indirilemedi. 60 saniye sonra yeniden denenecek."
    );
    assert!(verify_downloaded_file(b"abc", 3, &sha256_hex(b"abc")));
    assert!(!verify_downloaded_file(b"abc", 4, &sha256_hex(b"abc")));
}

// ---------------------------------------------------------------- Server API tests

#[test]
fn server_connection_code_pinning_secret_format_and_requests() {
    assert!(parse_connection_code("WRONG-PREFIX").is_none());
    // v != 3 rejected
    let bad_v = format!("YAKAMOZ-SUNUCU-{}", to_base64(br#"{"v":2,"srv":"https://a.tr"}"#));
    assert!(parse_connection_code(&bad_v).is_none());
    // http:// rejected
    let bad_http = format!("YAKAMOZ-SUNUCU-{}", to_base64(br#"{"v":3,"srv":"http://a.tr"}"#));
    assert!(parse_connection_code(&bad_http).is_none());

    // Pinning: empty pin never ignores errors and never aborts
    let empty_pin = evaluate_cert_pin("", b"cert");
    assert!(!empty_pin.ignore_ssl_errors && !empty_pin.abort_on_encrypted);
    let wrong_pin = evaluate_cert_pin("0000", b"cert");
    assert!(!wrong_pin.ignore_ssl_errors && wrong_pin.abort_on_encrypted);

    // SecretStore format
    assert_eq!(parse_stored_secret(""), StoredSecret::Empty);
    assert_eq!(parse_stored_secret("plain-tok"), StoredSecret::Plain("plain-tok".into()));
    let formatted = format_dpapi_secret(&[1, 2, 3, 4]);
    assert_eq!(formatted, "dpapi1:AQIDBA==");
    assert_eq!(parse_stored_secret(&formatted), StoredSecret::DpapiV1(vec![1, 2, 3, 4]));
    assert!(secret_needs_upgrade("plain-tok", true));
    assert!(!secret_needs_upgrade(&formatted, true));
    assert!(!secret_needs_upgrade("", true));
    assert!(!secret_needs_upgrade("plain-tok", false));

    let sess = SessionRecord {
        server_url: "https://oviora.tr/api.php".into(),
        token: "tok".into(),
        user_name: "ali".into(),
    };
    assert_eq!(sess.account_status(), "active");
    assert!(sess.signed_in());
    assert!(is_migrated_setting_key("token"));
    assert!(is_migrated_setting_key("notify_message"));
    assert!(!is_migrated_setting_key("other_key"));

    // Request envelope + token override + secret splice
    let body = build_request_body("me", Map::new(), "2026.12.09-2126", Some("secret_tok"));
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["a"], "me");
    assert_eq!(parsed["client"], "win:2026.12.09-2126");
    assert_eq!(parsed["token"], "secret_tok");

    // AuthRequest keeps explicit empty token so build_request_body does not inject old token
    let auth = AuthRequest::new(" ali ", "pass123", "https://oviora.tr/davet/Ab12-Cd34");
    assert_eq!(auth.user, "ali");
    assert_eq!(auth.invite.as_deref(), Some("AB12CD34"));
    let auth_map = serde_json::to_value(&auth).unwrap().as_object().unwrap().clone();
    let auth_body = build_request_body("login", auth_map, "2026.12.09-2126", Some("old_tok"));
    let auth_parsed: Value = serde_json::from_slice(&auth_body).unwrap();
    assert_eq!(auth_parsed["token"], "");

    // NPSSO validation & splice
    assert!(validate_npsso(1, true, b"AbCdEf0123456789-_."));
    assert!(!validate_npsso(0, true, b"AbCdEf0123456789"));
    assert!(!validate_npsso(1, false, b"AbCdEf0123456789"));
    assert!(!validate_npsso(1, true, b"short"));
    assert!(!validate_npsso(1, true, b"has\"quote0123456789"));
    let spliced = splice_secret_into_request(
        &build_request_body("psn_wide_link", Map::from_iter([("psn_link".into(), json!(2))]), "2026.12.09-2126", Some("tok")),
        "npsso",
        b"my_npsso_cookie_12345",
    )
    .unwrap();
    let spliced_val: Value = serde_json::from_slice(&spliced).unwrap();
    assert_eq!(spliced_val["npsso"], "my_npsso_cookie_12345");
    assert_eq!(spliced_val["psn_link"], 2);
}

#[test]
fn server_answers_models_events_and_network_test() {
    // Error JSON attaches http_status, flags relogin/update_required
    let ans = parse_server_answer(
        r#"{"error":"Oturum kapandı","relogin":true,"update_required":true}"#.as_bytes(),
        401,
        Some("Host closed"),
        true,
    );
    assert!(ans.relogin);
    assert!(ans.update_required);
    assert_eq!(ans.error.as_deref(), Some("Oturum kapandı"));
    assert_eq!(ans.json["http_status"], 401);

    // Transport error when JSON has no "error"
    let net_err = parse_server_answer(b"", 0, Some("Connection refused"), true);
    assert_eq!(
        net_err.error.as_deref(),
        Some("Sunucuya ulaşılamadı (Connection refused)")
    );
    assert_eq!(
        turkish_error_message(&PlatformErrorCode::UpdateSignatureRejected),
        "Güncellemenin imzası doğrulanamadı, kurulmadı."
    );
    assert_eq!(http_status_turkish(426), "Devam etmek için Oviora'yı güncellemelisin.");
    assert_eq!(action_failure_title("group_remove", true), "Gruptan ayrılınamadı");
    assert_eq!(action_failure_title("group_remove", false), "Gruptan çıkarılamadı");
    assert!(is_groups_unsupported(404, false));
    assert!(!is_groups_unsupported(404, true));
    assert!(is_events_unsupported(&json!({"error":"unknown"}).as_object().unwrap().clone()));
    assert!(lease_should_retry_on_conflict(409, false));
    assert!(!lease_should_retry_on_conflict(409, true));
    assert!(group_send_should_retry(&json!({"not_member":true}).as_object().unwrap().clone(), false));

    // AccountView legacy single-PSN fallback + friend presence fallback + running_title_id
    let acc_json = json!({
        "user": "ali",
        "psn": true,
        "psn_account": "ACC123",
        "consoles": [{"duid": "D1", "app": {"title_id": "PPSA01234"}}],
        "friends": [{"name": "mehmet", "online": true}]
    });
    let acc = parse_account_view(&acc_json).unwrap();
    assert_eq!(acc.psn_links.len(), 1);
    assert_eq!(acc.psn_links[0].id, 0);
    assert_eq!(acc.psn_links[0].consoles, 1);
    assert_eq!(acc.psn_links_max, 1);
    assert_eq!(acc.friends[0].presence.state, "online");
    assert_eq!(running_title_id("d1", &HashMap::new(), &acc).as_deref(), Some("PPSA01234"));
    assert_eq!(
        running_title_id("D1", &HashMap::from([("d1".into(), "CUSA99999".into())]), &acc).as_deref(),
        Some("CUSA99999")
    );

    // GroupsView playing counter excludes me
    let groups = parse_groups_view(&json!({
        "groups": [{
            "id": 7,
            "name": "Ekip",
            "members": [
                {"name": "ali", "me": true, "presence": {"state": "playing"}},
                {"name": "ayse", "me": false, "presence": {"state": "playing"}},
                {"name": "can", "me": false, "online": true}
            ]
        }]
    }))
    .unwrap();
    assert_eq!(groups.groups_max, 20);
    assert_eq!(groups.groups[0].playing, 1);
    assert_eq!(groups.groups[0].members[2].presence.state, "online");

    // Server update reply preferring newer GitHub zip
    let upd = parse_server_update_reply(&json!({
        "none": false,
        "version": "2026.12.08-1000",
        "github": {"version": "2026.12.09-2126", "zip": "https://github.com/GamersSword/oviora/releases/download/v/Oviora.zip", "size": 50000}
    }));
    assert!(upd.github.is_some());

    // Session poll 10/5/1 minute warnings fire once each
    let mut warned = 0;
    let p1 = parse_session_poll(&json!({"remaining_s": 580, "rest_on_end": true}), "mehmet", &mut warned);
    assert_eq!(p1.warning_minute_mark, Some(10));
    assert!(p1.rest_on_end);
    let p2 = parse_session_poll(&json!({"remaining_s": 500}), "mehmet", &mut warned);
    assert_eq!(p2.warning_minute_mark, None);
    let p3 = parse_session_poll(&json!({"remaining_s": 290}), "mehmet", &mut warned);
    assert_eq!(p3.warning_minute_mark, Some(5));
    let p4 = parse_session_poll(&json!({"remaining_s": 45}), "mehmet", &mut warned);
    assert_eq!(p4.warning_minute_mark, Some(1));

    // Invite feedback
    assert!(format_invite_result(&InviteResult { from: "ayse".into(), status: "friends".into() }).is_some());
    assert!(format_invite_result(&InviteResult { from: "".into(), status: "unknown".into() }).is_none());

    // Events (nested data fallback, pending ask freshness, timestamp normalization)
    let ev = parse_event(
        &json!({
            "type": "lease_ask",
            "t": 1_795_100_000,
            "data": {"guest": "can", "console": "Salon PS5", "duid": "DUID1"}
        }),
        1_795_100_100_000,
    )
    .unwrap();
    assert_eq!(ev.title, "Bağlanma isteği");
    assert_eq!(ev.at_ms, 1_795_100_000_000);
    assert_eq!(ev.pending_ask.as_ref().unwrap().key, "lease_ask/can/DUID1");

    // Network test verdict & advice
    let net_bad = evaluate_network_test("wifi", Some("2,4 GHz"), Some(40), &[100.0, 150.0, 110.0, 160.0], 1);
    assert_eq!(net_bad.rtt_ms, 150);
    assert_eq!(net_bad.advice.len(), 5);
    assert_eq!(net_bad.verdict, "Akışı etkileyebilecek şeyler var:");

    let net_good = evaluate_network_test("cable", None, None, &[20.0, 22.0, 21.0, 20.0], 0);
    assert!(net_good.advice.is_empty());
    assert_eq!(net_good.verdict, "Bağlantın oyun için uygun görünüyor.");
    assert_eq!(normalize_report_kind("ses"), "ses");
    assert_eq!(normalize_report_kind("unknown"), "diger");
}

// ---------------------------------------------------------------- Discord IPC tests

#[test]
fn discord_frame_decoder_events_and_state_machine() {
    let mut dec = FrameDecoder::new();
    let ping = encode_frame_bytes(Opcode::Ping as i32, b"hello");
    let pong = encode_pong(b"hello");
    assert_eq!(parse_incoming_frame(Opcode::Ping as i32, b"hello"), IncomingEvent::Ping { payload: b"hello".to_vec() });
    assert_eq!(parse_incoming_frame(Opcode::Pong as i32, &pong[8..]), IncomingEvent::Pong);

    // Feed split chunks
    dec.push(&ping[..5]);
    assert_eq!(dec.next_frame().unwrap(), None);
    dec.push(&ping[5..]);
    let f = dec.next_frame().unwrap().unwrap();
    assert_eq!(f.op, Opcode::Ping as i32);
    assert_eq!(f.body, b"hello");

    // Malformed > 1 MiB length rejected
    let mut bad = Vec::new();
    bad.extend_from_slice(&1i32.to_le_bytes());
    bad.extend_from_slice(&((DISCORD_MAX_FRAME_LEN as i32) + 1).to_le_bytes());
    dec.push(&bad);
    assert!(matches!(dec.next_frame(), Err(FrameError::MalformedLength(_))));
    dec.clear();

    // READY reply parsing
    let ready_frame = encode_frame_json(
        Opcode::Frame,
        &json!({
            "cmd": "DISPATCH",
            "evt": "READY",
            "data": {
                "v": 1,
                "config": {"api_endpoint": "//discord.com/api", "cdn_host": "cdn.discordapp.com", "environment": "production"},
                "user": {"id": "123"}
            }
        }),
    );
    dec.push(&ready_frame);
    let rf = dec.next_frame().unwrap().unwrap();
    match parse_incoming_frame(rf.op, &rf.body) {
        IncomingEvent::Ready(info) => {
            assert_eq!(info.v, 1);
            assert_eq!(info.cdn_host, "cdn.discordapp.com");
            assert!(info.has_user);
        }
        other => panic!("expected Ready, got {other:?}"),
    }

    // State machine: rate limiting + status_display_type fallback
    let mut st = DiscordState {
        ready: true,
        playing: true,
        ..Default::default()
    };
    st.input.game = "Astro Bot".into();
    st.input.started_ms = 10_000;
    let first = st.plan_flush(10_000, 1234, "n1");
    assert!(matches!(first, FlushPlan::Send { cleared: false, .. }));
    assert_eq!(st.plan_flush(11_000, 1234, "n2"), FlushPlan::NoChange);

    // Change game within 4s gap -> WaitMs
    st.input.game = "GTA VI".into();
    assert_eq!(st.plan_flush(11_500, 1234, "n2"), FlushPlan::WaitMs(2500));

    // Older Discord refuses SET_ACTIVITY with status_display_type -> disables display_type & resets last_send_ms
    assert_eq!(
        st.on_set_activity_reply("n1", false),
        ActivityReplyOutcome::RetryWithoutDisplayType
    );
    assert!(!st.input.display_type);
    let retry = st.plan_flush(11_500, 1234, "n3");
    assert!(matches!(retry, FlushPlan::Send { cleared: false, .. }));
    assert_eq!(
        st.on_set_activity_reply("n3", true),
        ActivityReplyOutcome::Answered { ok: true, cleared: false }
    );

    // Term list game parsing
    let titles = parse_term_list_titles(br#"{"game":"Elden Ring","titleIds":["ppsa04610","CUSA18723"]}"#);
    assert_eq!(
        titles,
        vec![
            ("PPSA04610".into(), "Elden Ring".into()),
            ("CUSA18723".into(), "Elden Ring".into()),
        ]
    );
}

// ---------------------------------------------------------------- Messaging tests

#[test]
fn messaging_e2e_roundtrip_tofu_reads_and_local_store() {
    let (a_priv, a_pub) = oviora_crypto::keygen().unwrap();
    let (a2_priv, a2_pub) = oviora_crypto::keygen().unwrap();
    let (b_priv, b_pub) = oviora_crypto::keygen().unwrap();
    let (_b_new_priv, b_new_pub) = oviora_crypto::keygen().unwrap();

    let mut ks_a = KeyStore::default();
    let ingest1 = ks_a.ingest_e2e_keys(
        &json!({
            "keys": {
                "Alice": [
                    {"device": "dev-a1", "pub": to_base64(&a_pub)},
                    {"device": "dev-a2", "pub": to_base64(&a2_pub)}
                ],
                "Bob": [
                    {"device": "dev-b1", "pub": to_base64(&b_pub)}
                ]
            }
        }),
        "alice",
    );
    assert!(ingest1.trusted_changed && ingest1.keys_changed);
    assert!(!ks_a.key_changed.get("bob").copied().unwrap_or(false));

    // Direct message send: encrypts for Bob's device + Alice's other device (skips dev-a1!)
    let sender_a = SenderIdentity {
        priv_key: &a_priv,
        user: "alice",
        device_id: "dev-a1",
    };
    let req = build_direct_send_request(
        sender_a,
        "Bob",
        "0000000000000042",
        &prepare_outgoing_text("  Selam Bob!  "),
        1_795_103_023_000,
        &ks_a,
    )
    .unwrap();
    assert_eq!(req.items.len(), 1);
    assert_eq!(req.self_items.len(), 1);
    assert_eq!(req.self_items[0].device, "dev-a2");

    // Bob decrypts his copy
    let mut ks_b = KeyStore::default();
    ks_b.ingest_e2e_keys(
        &json!({"keys": {"alice": [{"device": "dev-a1", "pub": to_base64(&a_pub)}]}}),
        "bob",
    );
    let env_for_bob = IncomingEnvelope {
        id: 10,
        from: "alice".into(),
        to: "Bob".into(),
        from_device: "dev-a1".into(),
        mid: req.mid.clone(),
        group: 0,
        eph: req.items[0].eph.clone(),
        nonce: req.items[0].nonce.clone(),
        ct: req.items[0].ct.clone(),
        at: 1_795_103_023,
    };
    let dec_bob = decrypt_one(&env_for_bob, &b_priv, "bob", &ks_b).unwrap();
    assert_eq!(dec_bob.text, "Selam Bob!");
    assert!(!dec_bob.mine);
    assert_eq!(dec_bob.peer, "alice");

    // Alice's second device decrypts self_items copy
    let env_for_a2 = IncomingEnvelope {
        id: 11,
        from: "alice".into(),
        to: "Bob".into(),
        from_device: "dev-a1".into(),
        mid: req.mid.clone(),
        group: 0,
        eph: req.self_items[0].eph.clone(),
        nonce: req.self_items[0].nonce.clone(),
        ct: req.self_items[0].ct.clone(),
        at: 1_795_103_023,
    };
    let dec_a2 = decrypt_one(&env_for_a2, &a2_priv, "alice", &ks_a).unwrap();
    assert!(dec_a2.mine);
    assert_eq!(dec_a2.peer, "Bob");
    assert_eq!(dec_a2.text, "Selam Bob!");

    // Group send attaches "user" and caps member devices at 8
    let mut ten_devs = Vec::new();
    for i in 0..10 {
        ten_devs.push(json!({"device": format!("d{i}"), "pub": to_base64(&b_pub)}));
    }
    ks_a.ingest_e2e_keys(&json!({"keys": {"crowd": ten_devs}}), "alice");
    let greq = build_group_send_request(
        sender_a,
        5,
        &["crowd".into()],
        "gmid1",
        "Grup selam",
        1_795_103_025_000,
        &ks_a,
    )
    .unwrap();
    assert_eq!(greq.items.len(), 8);
    assert_eq!(greq.items[0].user.as_deref(), Some("crowd"));

    // TOFU key change detection + confirm_keys
    ks_a.ingest_e2e_keys(
        &json!({"keys": {"bob": [{"device": "dev-b1", "pub": to_base64(&b_new_pub)}]}}),
        "alice",
    );
    assert!(ks_a.key_changed.get("bob").copied().unwrap_or(false));
    ks_a.confirm_keys("Bob");
    assert!(!ks_a.key_changed.get("bob").copied().unwrap_or(false));

    // Deterministic encrypt_for_with
    let bob_dev = DeviceKey {
        device: "dev-b1".into(),
        pub_key: b_pub,
    };
    let det = encrypt_for_with(&a_priv, &bob_dev, &a2_priv, &[7u8; 12], b"hi", b"aad", None).unwrap();
    assert_eq!(det.device, "dev-b1");

    // MessageState: fetch, undecryptable fallback, reads, unread, delivery status, typing
    let mut st = MessageState::default();
    let bad_env = IncomingEnvelope {
        id: 12,
        from: "alice".into(),
        to: "bob".into(),
        from_device: "unknown-dev".into(),
        mid: "mid-bad".into(),
        group: 0,
        eph: env_for_bob.eph.clone(),
        nonce: env_for_bob.nonce.clone(),
        ct: env_for_bob.ct.clone(),
        at: 1_795_103_024,
    };
    let res = st.apply_fetched_messages(
        &[env_for_bob.clone(), bad_env],
        &b_priv,
        "bob",
        &ks_b,
        "",
        None,
    );
    assert!(res.messages_changed);
    assert_eq!(res.notifications.len(), 1); // bad_env has sat=0 so no toast
    assert_eq!(st.messages[1].text, UNDECRYPTABLE_TEXT);
    assert!(st.messages[1].failed);

    st.recompute_unread("");
    assert_eq!(st.unread_total(), 1);
    assert_eq!(st.unread_count.get("alice"), Some(&1));

    let (saved, read_req) = st.mark_open_read(0, "Alice", true);
    assert!(saved);
    assert_eq!(read_req.unwrap().upto, 1_795_103_023);
    st.recompute_unread(&conv_key(0, "Alice"));
    assert_eq!(st.unread_total(), 0);

    // Apply typing & peer_read
    let st_res = st.apply_fetch_state(
        &json!({
            "reads_last": 99,
            "reads": [
                {"reader": "alice", "group": 0, "upto": 200},
                {"reader": "can", "group": 5, "upto": 300}
            ],
            "typing": [
                {"group": 0, "user": "Alice"},
                {"group": 5, "user": "Can"}
            ]
        }),
        "bob",
        10_000,
    );
    assert!(st_res.reads_changed && st_res.typing_changed);
    assert!(st.typing_until.contains_key(&typing_key(0, "Alice")));
    assert!(st.typing_until.contains_key(&typing_key(5, "Can")));
    assert!(st.expire_typing(17_000));
    assert!(st.typing_until.is_empty());

    let my_msg = Message {
        id: 50,
        mid: "m50".into(),
        peer: "Alice".into(),
        group: 0,
        mine: true,
        text: "ok".into(),
        at: 150_000,
        sat: 150,
        failed: false,
    };
    assert_eq!(st.delivery_status(&my_msg, 0), Some(DeliveryStatus::Read));
    let my_group_msg = Message {
        id: 51,
        mid: "m51".into(),
        peer: "bob".into(),
        group: 5,
        mine: true,
        text: "hey".into(),
        at: 250_000,
        sat: 250,
        failed: false,
    };
    assert_eq!(
        st.delivery_status(&my_group_msg, 3),
        Some(DeliveryStatus::SeenBy { seen: 1, total: 3 })
    );

    // Local store roundtrip + KEEP_PER_FRIEND truncation + in-flight sending -> failed on load
    let mut big = MessageState::default();
    for i in 0..(KEEP_PER_FRIEND + 25) {
        big.messages.push(Message {
            id: (i + 1) as i64,
            mid: format!("m{i}"),
            peer: "alice".into(),
            group: 0,
            mine: false,
            text: format!("msg {i}"),
            at: (i as i64) * 1000,
            sat: i as i64,
            failed: false,
        });
    }
    // Add an in-flight sending message (mine=true, id=0, failed=false)
    big.messages.push(Message {
        id: 0,
        mid: "inflight".into(),
        peer: "bob".into(),
        group: 0,
        mine: true,
        text: "sending".into(),
        at: 999_999_000,
        sat: 0,
        failed: false,
    });
    let serialized = big.serialize_local_store("me", &ks_a).unwrap();
    let mut loaded = MessageState::default();
    let mut loaded_ks = KeyStore::default();
    assert!(!loaded.load_local_store(&serialized, "other_user", &mut loaded_ks));
    assert!(loaded.load_local_store(&serialized, "me", &mut loaded_ks));
    assert_eq!(loaded.messages.len(), KEEP_PER_FRIEND + 1);
    let inflight = loaded.messages.iter().find(|m| m.mid == "inflight").unwrap();
    assert!(inflight.failed);
}

// ---------------------------------------------------------------- PSN Relay tests

#[test]
fn relay_requests_replies_and_poll_state_machine() {
    let req = PsnRelayHttpRequest::new("sid1", "session_start", Some(""), Some("payload"));
    let v = serde_json::to_value(&req).unwrap();
    assert!(v.get("session_id").is_none());
    assert_eq!(v["body"], "payload");

    let hr = parse_http_reply(&json!({"status": 200, "body": "ok"}), "").unwrap();
    assert_eq!(hr.status, 200);
    assert_eq!(hr.body, "ok");
    assert!(parse_http_reply(&json!({"body": "no status"}), "").is_none());
    assert!(parse_http_reply(&json!({"status": 200}), "timeout").is_none());

    assert!(parse_open_reply(&json!({"ok": true}), ""));
    assert!(!parse_open_reply(&json!({"ok": true}), "err"));
    assert!(!parse_open_reply(&json!({"ok": false}), ""));

    let mut poll = PsnRelayPollState::default();
    // 3 consecutive transport failures without "state" -> 3rd triggers 1s sleep
    let o1 = poll.handle_reply(&json!({}), "timeout", 5, 100);
    assert_eq!(o1.code, 0);
    assert!(o1.should_log_warn && !o1.should_sleep_1s);
    let o2 = poll.handle_reply(&json!({}), "timeout", 5, 100);
    assert!(!o2.should_log_warn && !o2.should_sleep_1s);
    let o3 = poll.handle_reply(&json!({}), "timeout", 5, 100);
    assert!(o3.should_sleep_1s);

    // Server answers open with events -> failures reset, last advances, code=1
    let o4 = poll.handle_reply(
        &json!({
            "state": "open",
            "events": [{"id": 10, "data": "ev1"}, {"id": 12, "data": "ev2"}],
            "last": 15
        }),
        "",
        5,
        200,
    );
    assert_eq!(o4.code, 1);
    assert_eq!(o4.events, vec!["ev1", "ev2"]);
    assert_eq!(o4.last, 15);
    assert_eq!(poll.failures, 0);

    // Server answers closed WITH error -> code=-1 (not treated as transient failure!)
    let o5 = poll.handle_reply(&json!({"state": "closed"}), "session expired", 15, 50);
    assert_eq!(o5.code, -1);
    assert!(o5.should_log_ended);
    assert!(!o5.should_sleep_1s);
}

#[test]
fn server_all_event_types_and_legacy_message_store() {
    let now = 1_795_100_000_000i64;
    let events = vec![
        (json!({"type": "friend_request", "from": "ali", "t": 1_795_099_000}), "Arkadaşlık isteği", "ali seni arkadaş olarak eklemek istiyor."),
        (json!({"type": "friend_accepted", "by": "ayse"}), "Arkadaşlık kabul edildi", "ayse isteğini kabul etti."),
        (json!({"type": "share_granted", "owner": "can", "console": "Salon"}), "Yeni PS5 paylaşımı", "can, Salon adlı PS5'ini seninle paylaştı."),
        (json!({"type": "session_started", "guest": "ece", "console": "PS5"}), "PS5'inde oturum başladı", "ece, PS5 adlı PS5'inde oynamaya başladı."),
        (json!({"type": "play_invite", "owner": "burak", "console": "Oda"}), "PS5 boş, gel oyna", "burak, Oda adlı PS5'ine seni çağırıyor."),
        (json!({"type": "console_free", "owner": "burak", "console": "Oda"}), "PS5 boşaldı", "Oda (burak) artık boşta, bağlanabilirsin."),
        (json!({"type": "group_added", "by": "ali", "group_name": "Ekip"}), "Yeni grup", "ali seni Ekip grubuna ekledi."),
        (json!({"type": "extend_ask", "guest": "can", "console": "PS5", "sid": "S1", "t": now - 1000}), "Ek süre isteği", "can, PS5 adlı PS5'inde ek süre istiyor."),
        (json!({"type": "lease_answer", "owner": "ali", "ok": true}), "İzin verildi", "ali bağlanmana izin verdi."),
        (json!({"type": "lease_answer", "owner": "ali", "ok": 0}), "İzin verilmedi", "ali bu sefer izin vermedi."),
        (json!({"type": "extend_answer", "owner": "ali", "ok": "1", "minutes": 30}), "Ek süre verildi", "ali sana 30 dakika daha verdi."),
        (json!({"type": "session_rule", "guest": "can", "console": "PS5", "reason": "game"}), "Oturum kapandı", "can, izin vermediğin bir oyunu açtığı için PS5 oturumu kapandı."),
        (json!({"type": "session_rule", "guest": "can", "console": "PS5", "reason": "time"}), "Oturum kapandı", "can için verdiğin süre doldu; PS5 oturumu kapandı."),
        (json!({"type": "kicked", "by": "ali", "console": "PS5"}), "Oturumdan çıkarıldın", "ali seni PS5 adlı PS5'ten çıkardı."),
    ];
    for (ev, exp_title, exp_text) in events {
        let parsed = parse_event(&ev, now).expect("event parsed");
        assert_eq!(parsed.title, exp_title);
        assert_eq!(parsed.text, exp_text);
    }
    // Custom text override and unknown type
    let custom = parse_event(&json!({"type": "kicked", "by": "a", "console": "b", "text": "Özel metin"}), now).unwrap();
    assert_eq!(custom.text, "Özel metin");
    assert!(parse_event(&json!({"type": "unknown_future_event"}), now).is_none());

    // Old lease_ask (>10 min old) does not create pending_ask
    let old_ask = parse_event(
        &json!({"type": "lease_ask", "guest": "can", "console": "PS5", "duid": "D1", "t": now - 15 * 60 * 1000}),
        now,
    )
    .unwrap();
    assert!(old_ask.pending_ask.is_none());

    // Network test with empty RTTs
    let net_down = evaluate_network_test("cable", None, None, &[], 8);
    assert_eq!(net_down.rtt_ms, 0);
    assert_eq!(net_down.advice.len(), 1);
    assert!(net_down.advice[0].contains("ulaşılamadı"));

    // Legacy mesajlar.dat without "reads" marks all received messages as read and synthesizes sat = at / 1000
    let legacy_json = json!({
        "user": "ali",
        "last": 7,
        "trusted": {},
        "messages": [
            {"id": 5, "mid": "m5", "peer": "Ayse", "mine": false, "text": "eski", "at": 1_700_000_000_000i64},
            {"id": 6, "mid": "m6", "peer": "Ayse", "mine": true, "text": "benim", "at": 1_700_000_005_000i64}
        ]
    })
    .to_string();
    let mut st = MessageState::default();
    let mut ks = KeyStore::default();
    assert!(st.load_local_store(&legacy_json, "Ali", &mut ks));
    assert_eq!(st.messages[0].sat, 1_700_000_000);
    assert_eq!(st.messages[1].sat, 0);
    assert_eq!(st.my_read.get("ayse"), Some(&1_700_000_000));
    assert_eq!(st.unread_total(), 0);
}

#[test]
fn discord_close_error_and_idle_clear() {
    assert_eq!(
        parse_incoming_frame(Opcode::Close as i32, br#"{"code":4000}"#),
        IncomingEvent::Close { code: 4000 }
    );
    assert_eq!(
        parse_incoming_frame(Opcode::Frame as i32, br#"{"cmd":"SUBSCRIBE","evt":"ERROR","data":{"code":5000}}"#),
        IncomingEvent::Error { cmd: "SUBSCRIBE".into(), code: 5000 }
    );
    assert_eq!(parse_incoming_frame(99, b"{}"), IncomingEvent::Ignored);

    let mut st = DiscordState {
        ready: true,
        playing: true,
        ..Default::default()
    };
    st.input.game = "Hades".into();
    assert!(matches!(st.plan_flush(10_000, 1, "n1"), FlushPlan::Send { cleared: false, .. }));
    st.playing = false;
    assert!(matches!(st.plan_flush(15_000, 1, "n2"), FlushPlan::Send { cleared: true, .. }));
    st.on_disconnected();
    assert!(!st.ready);
    assert!(st.sent.is_none());
}

