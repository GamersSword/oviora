//! Golden vectors for `oviora_proto::holepunch`, produced by running the real chiaki-ng holepunch.c /
//! stun.h (Oviora fork, unmodified, #included into a harness with faked curl / sockets / time:
//! 06-test/rust/proto-harness/p6-holepunch). Byte strings in the file are latin-1 JSON strings.

use oviora_proto::holepunch::jsonc::{self, Json};
use oviora_proto::holepunch::message::*;
use oviora_proto::holepunch::psn::*;
use oviora_proto::holepunch::punch::*;
use oviora_proto::holepunch::stun::*;
use oviora_proto::holepunch::*;
use serde_json::Value;

fn vectors() -> Value {
    let s = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/holepunch_vectors.json")).unwrap();
    serde_json::from_str(&s).unwrap()
}

fn b(v: &Value) -> Vec<u8> {
    v.as_str().unwrap().chars().map(|c| {
        assert!((c as u32) < 256);
        c as u32 as u8
    }).collect()
}
fn s(v: &Value) -> String {
    String::from_utf8(b(v)).unwrap()
}
fn os(v: &Value) -> Option<String> {
    if v.is_null() { None } else { Some(s(v)) }
}
fn i(v: &Value) -> i64 {
    v.as_i64().unwrap()
}
fn u(v: &Value) -> u64 {
    v.as_u64().unwrap()
}
fn arr<const N: usize>(v: &Value) -> [u8; N] {
    b(v).try_into().unwrap()
}
fn err_code<T>(r: &Result<T, HpError>) -> i64 {
    match r {
        Ok(_) => 0,
        Err(e) => e.code() as i64,
    }
}

fn jdump(j: &Json, out: &mut String) {
    match j {
        Json::Null => out.push('n'),
        Json::Bool(true) => out.push('t'),
        Json::Bool(false) => out.push('f'),
        Json::Int(v) => out.push_str(&format!("i{v}")),
        Json::UInt(v) => out.push_str(&format!("u{v}")),
        Json::Double(d) => {
            if d.is_nan() {
                out.push_str("dnan")
            } else {
                out.push_str(&format!("d{:016x}", d.to_bits()))
            }
        }
        Json::Str(sv) => {
            out.push('s');
            for c in sv {
                out.push_str(&format!("{c:02x}"));
            }
        }
        Json::Array(a) => {
            out.push('[');
            for (k, e) in a.iter().enumerate() {
                if k > 0 {
                    out.push(',');
                }
                jdump(e, out);
            }
            out.push(']');
        }
        Json::Object(o) => {
            out.push('{');
            for (k, (key, val)) in o.iter().enumerate() {
                if k > 0 {
                    out.push(',');
                }
                for c in key {
                    out.push_str(&format!("{c:02x}"));
                }
                out.push(':');
                jdump(val, out);
            }
            out.push('}');
        }
    }
}
fn dump(j: &Option<Json>) -> Option<String> {
    j.as_ref().map(|j| {
        let mut o = String::new();
        jdump(j, &mut o);
        o
    })
}

fn cand(v: &Value) -> Candidate {
    Candidate {
        ctype: CandidateType::from_i32(i(&v["type"]) as i32).unwrap(),
        addr: s(&v["addr"]),
        addr_mapped: s(&v["addr_mapped"]),
        port: i(&v["port"]) as u16,
        port_mapped: i(&v["port_mapped"]) as u16,
    }
}

fn conn_request(v: &Value) -> ConnectionRequest {
    ConnectionRequest {
        sid: u(&v["sid"]) as u32,
        peer_sid: u(&v["peer_sid"]) as u32,
        skey: arr(&v["skey"]),
        nat_type: i(&v["nat_type"]) as u8,
        candidates: v["candidates"].as_array().unwrap().iter().map(cand).collect(),
        default_route_mac_addr: arr(&v["default_route_mac_addr"]),
        local_hashed_id: arr(&v["local_hashed_id"]),
    }
}

#[test]
fn hex_vectors() {
    let v = vectors();
    for c in v["hex_to_bytes"].as_array().unwrap() {
        let max = i(&c["max_len"]) as usize;
        let mut out = vec![0xAAu8; max];
        let r = hex_to_bytes(&b(&c["input"]), &mut out);
        assert_eq!(err_code(&r), i(&c["err"]), "{c}");
        assert_eq!(out, b(&c["out"]), "{c}");
    }
    for c in v["bytes_to_hex"].as_array().unwrap() {
        assert_eq!(bytes_to_hex(&b(&c["bytes"])), s(&c["hex"]));
    }
}

#[test]
fn misc_vectors() {
    let v = vectors();
    for c in v["uuidv4"].as_array().unwrap() {
        assert_eq!(random_uuidv4(msvc_rand(u(&c["seed"]) as u32)), s(&c["uuid"]));
    }
    for c in v["duid"].as_array().unwrap() {
        let r = generate_client_device_uid(&arr(&c["random"]), i(&c["out_size_in"]) as usize);
        assert_eq!(err_code(&r), i(&c["err"]));
        if let Ok((d, size)) = r {
            assert_eq!(Some(d), os(&c["duid"]));
            assert_eq!(size as i64, i(&c["out_size"]));
        }
    }
    for c in v["remove_substring"].as_array().unwrap() {
        assert_eq!(remove_substring(&b(&c["input"]), &b(&c["sub"])), b(&c["out"]));
    }
    for c in v["headers"].as_array().unwrap() {
        assert_eq!(make_oauth2_header(&s(&c["input"])), s(&c["oauth"]));
        assert_eq!(make_session_id_header(&s(&c["input"])), s(&c["session_id"]));
    }
    for c in v["identity"].as_array().unwrap() {
        let rnd = b(&c["random"]);
        let r32 = u32::from_le_bytes(rnd[0..4].try_into().unwrap());
        let id = SessionIdentity::new(msvc_rand(u(&c["seed"]) as u32), r32, &rnd[4..56].try_into().unwrap());
        assert_eq!(id.pushctx_id, s(&c["pushctx_id"]));
        assert_eq!(id.sid_local as i64, i(&c["sid_local"]));
        assert_eq!(id.hashed_id_local.to_vec(), b(&c["hashed_id_local"]));
        assert_eq!(id.data1.to_vec(), b(&c["data1"]));
        assert_eq!(id.data2.to_vec(), b(&c["data2"]));
    }
}

#[test]
fn serialize_vectors() {
    let v = vectors();
    for c in v["serialize"].as_array().unwrap() {
        let msg = SessionMessage {
            action: SessionMessageAction::from_u32(u(&c["action"]) as u32),
            req_id: i(&c["req_id"]) as u16,
            error: i(&c["error"]) as u16,
            conn_request: Some(conn_request(&c["conn_request"])),
        };
        let out = session_message_serialize(&msg, u(&c["account_id"]));
        assert_eq!(Some(out.clone()), os(&c["out"]));
        assert_eq!(out.len() as i64, i(&c["out_len"]));
        let short = short_message_serialize(&msg);
        assert_eq!(short, s(&c["short_out"]));
        assert_eq!(short.len() as i64, i(&c["short_out_len"]));
    }
}

#[test]
fn json_vectors() {
    let v = vectors();
    for c in v["json"].as_array().unwrap() {
        let input = b(&c["input"]);
        assert_eq!(dump(&jsonc::parse_ex(&input)), os(&c["parse_ex"]), "parse_ex {:?}", String::from_utf8_lossy(&input));
        assert_eq!(dump(&jsonc::parse_cstr(&input)), os(&c["parse"]), "parse {:?}", String::from_utf8_lossy(&input));
    }
}

fn check_message(m: &SessionMessage, e: &Value) {
    assert_eq!(m.action as i64, i(&e["action"]));
    assert_eq!(m.req_id as i64, i(&e["req_id"]));
    assert_eq!(m.error as i64, i(&e["error"]));
    if e["conn_request"].is_null() {
        assert!(m.conn_request.is_none());
    } else {
        assert_eq!(m.conn_request.as_ref().unwrap(), &conn_request(&e["conn_request"]));
    }
}

#[test]
fn session_message_parse_vectors() {
    let v = vectors();
    for c in v["session_message_parse"].as_array().unwrap() {
        let n = b(&c["notification"]);
        let json = jsonc::parse_ex(&n).unwrap_or(Json::Null);
        let payload = session_message_get_payload(&json);
        assert_eq!(dump(&payload), os(&c["payload"]), "{}", String::from_utf8_lossy(&n));
        if let (Some(p), Some(_)) = (payload, c.get("err")) {
            let r = session_message_parse(&p);
            assert_eq!(err_code(&r), i(&c["err"]), "{}", String::from_utf8_lossy(&n));
            if let Ok(m) = r {
                check_message(&m, &c["message"]);
            }
        }
    }
}

#[test]
fn customdata_and_notification_vectors() {
    let v = vectors();
    for c in v["customdata1"].as_array().unwrap() {
        let r = decode_customdata1(&b(&c["input"]));
        assert_eq!(err_code(&r), i(&c["err"]), "{c}");
        if let Ok(o) = r {
            assert_eq!(o.to_vec(), b(&c["out"]));
        }
    }
    for c in v["notification_type"].as_array().unwrap() {
        let j = jsonc::parse_cstr(&b(&c["input"])).unwrap();
        assert_eq!(parse_notification_type(&j) as i64, i(&c["type"]));
    }
}

fn check_requests(reqs: &[PsnRequest], exp: &Value, relay: bool) {
    let e = exp.as_array().unwrap();
    assert_eq!(reqs.len(), e.len());
    for (r, x) in reqs.iter().zip(e) {
        assert_eq!(r.url, s(&x["url"]));
        let h: Vec<String> = x["headers"].as_array().unwrap().iter().map(s).collect();
        assert_eq!(r.headers, h);
        assert_eq!(r.body, os(&x["body"]));
        assert_eq!(r.method == Method::Delete, x["method"].as_str() == Some("DELETE"));
        assert_eq!(r.timeout_secs as i64, i(&x["timeout"]));
        if relay {
            assert_eq!(r.relay_op.map(String::from), os(&x["op"]));
            assert_eq!(os(&x["relay_body"]), r.body);
        }
    }
}

const OAUTH: &str = "Authorization: Bearer FAKE-TOKEN-0123456789";

#[test]
fn push_payload_vectors() {
    let v = vectors();
    for c in v["push_payload"].as_array().unwrap() {
        let sid = s(&c["session_id"]);
        let out = handle_push_payload(&b(&c["event"]), u(&c["state"]) as u32, &sid);
        assert_eq!(out.keep_reading, c["keep"].as_bool().unwrap(), "{c}");
        match &out.notification {
            Some(n) => {
                assert_eq!(n.ntype as i64, i(&c["queued_type"]));
                assert_eq!(dump(&Some(n.json.clone())), os(&c["queued_json"]));
            }
            None => assert!(c["queued_type"].is_null()),
        }
        let reqs = c["requests"].as_array().unwrap();
        match out.auto_ack {
            None => assert!(reqs.is_empty()),
            Some(id) => {
                let r = session_message_request(OAUTH, &sid, 1234567890123456789, &core::array::from_fn(|k| 0xA0 + k as u8), ConsoleType::Ps5, &ack_message(id), true);
                check_requests(&[r], &c["requests"], true);
                assert_eq!(relay_session_id(&sid).map(String::from), os(&reqs[0]["sid"]));
            }
        }
    }
}

#[test]
fn http_vectors() {
    let v = vectors();
    for c in v["http_create_session"].as_array().unwrap() {
        let req = create_session_request(OAUTH, &s(&c["pushctx_id"]));
        check_requests(&[req], &c["requests"], true);
        let status = i(&c["status"]) as i32;
        let mut r = relay_status_result(status).map(|_| ());
        let mut created = None;
        if r.is_ok() {
            match parse_create_session_response(&os(&c["response"]).unwrap_or_default().into_bytes()) {
                Ok(cs) => created = Some(cs),
                Err(e) => r = Err(e),
            }
        }
        assert_eq!(err_code(&r), i(&c["err"]), "{c}");
        if let Some(cs) = created {
            assert_eq!(cs.session_id, s(&c["session_id"]));
            assert_eq!(Some(cs.session_id_header), os(&c["session_id_header"]));
            assert_eq!(cs.account_id, u(&c["account_id"]));
        }
    }
    for c in v["http_check_session"].as_array().unwrap() {
        let sid = s(&c["session_id"]);
        let req = check_session_request(OAUTH, &make_session_id_header(&sid), c["view"].as_bool().unwrap());
        check_requests(&[req], &c["requests"], true);
        let mut r = relay_status_result(i(&c["status"]) as i32);
        if r.is_ok() {
            r = parse_check_session_response(&b(&c["response"]));
        }
        assert_eq!(err_code(&r), i(&c["err"]));
    }
    for c in v["http_start_session"].as_array().unwrap() {
        let ct = if i(&c["console_type"]) == 0 { ConsoleType::Ps4 } else { ConsoleType::Ps5 };
        let req = start_session_request(OAUTH, u(&c["account_id"]), &s(&c["session_id"]), &arr(&c["data1"]), &arr(&c["data2"]), &arr(&c["console_uid"]), ct);
        check_requests(&[req], &c["requests"], true);
        assert_eq!(err_code(&relay_status_result(i(&c["status"]) as i32)), i(&c["err"]));
    }
    for (k, c) in v["http_send_session_message"].as_array().unwrap().iter().enumerate() {
        let ct = if i(&c["console_type"]) == 0 { ConsoleType::Ps4 } else { ConsoleType::Ps5 };
        let short = c["short"].as_bool().unwrap();
        let req = ConnectionRequest {
            sid: 4660,
            peer_sid: 22136,
            nat_type: 2,
            local_hashed_id: core::array::from_fn(|n| 9 + 9 * n as u8),
            candidates: vec![
                Candidate::new(CandidateType::Stun, "198.51.100.1", "0.0.0.0", 50000, 0),
                Candidate::new(CandidateType::Local, "192.168.0.2", "0.0.0.0", 50000, 0),
            ],
            ..Default::default()
        };
        let msg = SessionMessage {
            action: if short { SessionMessageAction::Result } else { SessionMessageAction::Offer },
            req_id: k as u16 + 1,
            error: 0,
            conn_request: Some(req),
        };
        let sid = s(&c["session_id"]);
        let r = session_message_request(OAUTH, &sid, u(&c["account_id"]), &arr(&c["console_uid"]), ct, &msg, short);
        check_requests(&[r], &c["requests"], true);
        assert_eq!(relay_session_id(&sid).map(String::from), os(&c["requests"][0]["sid"]));
    }
    for c in v["delete_session"].as_array().unwrap() {
        let sid = s(&c["session_id"]);
        check_requests(&[delete_session_request(OAUTH, &sid)], &c["requests"], true);
        assert_eq!(err_code(&relay_status_result(i(&c["status"]) as i32)), i(&c["err"]));
    }
    for c in v["ps4_wakeup"].as_array().unwrap() {
        let reqs = c["requests"].as_array().unwrap();
        let profile = ps4_profile_request(OAUTH);
        check_requests(&[profile], &Value::Array(vec![reqs[0].clone()]), false);
        let code1 = i(&c["code1"]);
        let code2 = i(&c["code2"]);
        let err = i(&c["err"]);
        if code1 >= 400 {
            assert_eq!(err, HpError::HttpNonOk.code() as i64);
            continue;
        }
        let r = ps4_wakeup_request(OAUTH, &b(&c["profile_response"]), &s(&c["online_id"]), &s(&c["session_id"]), &arr(&c["data1"]), &arr(&c["data2"]));
        match r {
            Err(e) => assert_eq!(e.code() as i64, err, "{c}"),
            Ok(w) => {
                check_requests(&[w], &Value::Array(vec![reqs[1].clone()]), false);
                assert_eq!(err, if code2 >= 400 { HpError::HttpNonOk.code() as i64 } else { 0 });
            }
        }
    }
    for c in v["list_devices"].as_array().unwrap() {
        let ct = if c["ps5"].as_bool().unwrap() { ConsoleType::Ps5 } else { ConsoleType::Ps4 };
        let req = list_devices_request("FAKE-TOKEN", ct);
        if let Ok(rq) = &req {
            check_requests(std::slice::from_ref(rq), &c["requests"], false);
        }
        let r = req.and_then(|_| parse_device_list(&b(&c["response"]), ct));
        assert_eq!(err_code(&r), i(&c["err"]), "{c}");
        if let Ok(devs) = r {
            let e = c["devices"].as_array().unwrap();
            assert_eq!(devs.len(), e.len());
            for (d, x) in devs.iter().zip(e) {
                assert_eq!(d.name.to_vec(), b(&x["name"]));
                assert_eq!(d.uid.to_vec(), b(&x["uid"]));
                assert_eq!(d.remoteplay_enabled, x["remoteplay"].as_bool().unwrap());
            }
        }
    }
    for c in v["ws_fqdn"].as_array().unwrap() {
        check_requests(&[ws_fqdn_request(OAUTH)], &c["requests"], false);
        let r = parse_ws_fqdn(&b(&c["response"]));
        assert_eq!(err_code(&r), i(&c["err"]));
        if let Ok(f) = r {
            assert_eq!(Some(f), os(&c["fqdn"]));
        }
    }
    for c in v["stun_servers"].as_array().unwrap() {
        let (list, e) = parse_stun_host_list(&b(&c["response"]));
        assert_eq!(e.map(|e| e.code() as i64).unwrap_or(0), i(&c["err"]), "{c}");
        let x = c["servers"].as_array().unwrap();
        assert_eq!(list.len(), x.len(), "{c}");
        for (a, y) in list.iter().zip(x) {
            assert_eq!(a.host, s(&y["host"]));
            assert_eq!(a.port as i64, i(&y["port"]));
        }
    }
}

#[test]
fn stun_vectors() {
    let v = vectors();
    for c in v["stun_parse"].as_array().unwrap() {
        let req: [u8; 20] = arr(&c["request"]);
        let r = parse_binding_response(&b(&c["response"]), &req);
        match (i(&c["result"]), r) {
            (1, StunResponse::Mapped { addr, port }) => {
                assert_eq!(Some(addr), os(&c["addr"]), "{c}");
                assert_eq!(port as i64, i(&c["port"]));
            }
            (0, StunResponse::OtherTransaction) | (-1, StunResponse::Invalid) => {}
            (e, r) => panic!("{} expected {e}, got {r:?}", c["name"]),
        }
    }
    for c in v["stun_allocation"].as_array().unwrap() {
        let last = os(&c["last_good_host"]).map(|h| (h, i(&c["last_good_port"]) as u16));
        let extra: Vec<StunServer> = c["extra"].as_array().unwrap().iter().map(|x| StunServer { host: s(&x["host"]), port: i(&x["port"]) as u16 }).collect();
        let names = stun_target_names(last.as_ref().map(|(h, p)| (h.as_str(), *p)), &extra, true);
        let queried: Vec<String> = c["queried"].as_array().unwrap().iter().map(s).collect();
        let answers = c["answers"].as_array().unwrap();
        // every name resolves to a distinct fake address: the query order is the name order
        let expected_names: Vec<String> = names.iter().map(|(h, p)| format!("{h}:{p}")).collect();
        assert_eq!(&expected_names[..queried.len()], &queried[..]);
        let mut results = Vec::new();
        for (k, _) in queried.iter().enumerate() {
            match answers.get(k) {
                Some(a) if i(&a["kind"]) != 0 => results.push((s(&a["addr"]), i(&a["port"]) as u16)),
                _ => results.push((String::new(), 0)),
            }
        }
        let r = stun_allocation_from_results(&results);
        assert_eq!(r.is_some(), c["ok"].as_bool().unwrap(), "{c}");
        if let Some(a) = r {
            assert_eq!(Some(a.addr), os(&c["addr"]), "{c}");
            assert_eq!(a.port as i64, i(&c["port"]), "{c}");
            assert_eq!(a.increment as i64, i(&c["increment"]), "{c}");
            assert_eq!(a.random, c["random"].as_bool().unwrap(), "{c}");
        } else {
            assert_eq!(i(&c["increment"]), -1);
        }
        let lr: [u8; 20] = arr(&c["last_request"]);
        if !queried.is_empty() {
            assert_eq!(build_binding_request(lr[8..20].try_into().unwrap()), lr);
        }
    }
}

#[test]
fn punch_vectors() {
    let v = vectors();
    let ids = |c: &Value| PunchIds {
        hashed_id_local: arr(&c["hashed_id_local"]),
        hashed_id_console: arr(&c["hashed_id_console"]),
        sid_local: i(&c["sid_local"]) as u16,
        sid_console: i(&c["sid_console"]) as u16,
    };
    for c in v["punch_request"].as_array().unwrap() {
        let p = build_request(&ids(c), &arr(&c["request_id"]));
        assert_eq!(p.to_vec(), b(&c["packet"]));
        assert_eq!(classify_packet(&p, &arr(&c["request_id"])), PunchPacket::Request);
    }
    for c in v["punch_response"].as_array().unwrap() {
        let cd = Candidate::new(CandidateType::Static, &s(&c["addr"]), "0.0.0.0", i(&c["port"]) as u16, 0);
        let r = build_response(&ids(c), &arr(&c["request"]), &cd);
        assert_eq!(err_code(&r), i(&c["err"]), "{c}");
        if let Ok(p) = r {
            assert_eq!(p.to_vec(), b(&c["packet"]), "{c}");
        }
    }
    for c in v["followup"].as_array().unwrap() {
        let cd = Candidate::new(CandidateType::Stun, &s(&c["addr"]), "0.0.0.0", i(&c["port"]) as u16, 0);
        let recv = c["received"].as_array().unwrap();
        let lens = c["received_len"].as_array().unwrap();
        let mut sent = Vec::new();
        let mut consumed = 0;
        let mut answered = false;
        let mut result: Result<(), HpError> = Ok(());
        let mut done = false;
        for (p, l) in recv.iter().zip(lens) {
            consumed += 1;
            let data = b(p);
            match followup_action(&data, (i(l) as usize).min(88)) {
                FollowupAction::Respond => {
                    answered = true;
                    sent.push(build_response(&ids(c), &data[..88].try_into().unwrap(), &cd).unwrap().to_vec());
                }
                FollowupAction::Ignore => {}
                FollowupAction::Fail(e) => {
                    result = Err(e);
                    done = true;
                    break;
                }
            }
        }
        if !done {
            result = followup_timeout_result(answered);
        }
        assert_eq!(err_code(&result), i(&c["err"]), "{c}");
        assert_eq!(consumed, i(&c["consumed"]));
        let exp: Vec<Vec<u8>> = c["sent"].as_array().unwrap().iter().map(b).collect();
        assert_eq!(sent, exp);
    }
    for c in v["select_mapping"].as_array().unwrap() {
        let local = [cand(&c["local0"]), cand(&c["local1"])];
        let mut sel = Candidate::new(CandidateType::from_i32(i(&c["type"]) as i32).unwrap(), &s(&c["addr"]), "garbage", 0, 77);
        sel.port = cand(&c["result"]).port;
        assert_eq!(finalize_selected_candidate(&sel, &local), cand(&c["result"]), "{c}");
    }
}

#[test]
fn offer_vectors() {
    let v = vectors();
    for c in v["offer_candidates"].as_array().unwrap() {
        let x = &c["input"];
        let gw = match i(&x["gw_status"]) {
            1 => GatewayStatus::Unknown,
            2 => GatewayStatus::Found,
            _ => GatewayStatus::NotFound,
        };
        let input = OfferInput {
            local_port: i(&x["local_port"]) as u16,
            local_addr: s(&x["local_addr"]),
            gw_status: gw,
            gw_lan_ip: s(&x["gw_lan_ip"]),
            upnp_mapping_ok: x["upnp_mapping_ok"].as_bool().unwrap(),
            upnp_external_addr: if x["upnp_external_ok"].as_bool().unwrap() { Some(s(&x["upnp_external_addr"])) } else { None },
            stun: if x["stun_ok"].as_bool().unwrap() { Some((s(&x["stun_addr"]), i(&x["stun_port"]) as u16)) } else { None },
            stun_allocation_increment: i(&x["stun_allocation_increment"]) as i32,
            stun_random_allocation: x["stun_random_allocation"].as_bool().unwrap(),
            force_port_guessing: x["force_port_guessing"].as_bool().unwrap(),
            port_guessing_count: i(&x["port_guessing_count"]) as usize,
            ipv6_enabled: x["ipv6_enabled"].as_bool().unwrap(),
            ipv6_stun: if x["ipv6_stun_ok"].as_bool().unwrap() { Some((s(&x["ipv6_stun_addr"]), i(&x["ipv6_stun_port"]) as u16)) } else { None },
        };
        let r = build_offer_candidates(&input);
        assert_eq!(err_code(&r), i(&c["err"]), "{c}");
        if let Ok(o) = r {
            let exp: Vec<Candidate> = c["candidates"].as_array().unwrap().iter().map(cand).collect();
            assert_eq!(o.candidates, exp, "{c}");
            assert_eq!(o.local_candidates[0], cand(&c["local0"]));
            assert_eq!(o.local_candidates[1], cand(&c["local1"]));
            assert_eq!(o.client_local_ip, s(&c["client_local_ip"]));
            assert_eq!(o.stun_allocation_increment as i64, i(&c["stun_allocation_increment"]));
            assert_eq!(o.stun_random_allocation, c["stun_random_allocation"].as_bool().unwrap());
        }
    }
}
