//! Part 3 unit-level golden vectors (`p3_units_vectors.json`): reorder queue, Takion send buffer,
//! packet stats + congestion control, feedback formats / history / feedback sender queue, Takion
//! MAC, congestion packets, v9/v12 AV parsing, sealed feedback / mic packets, DATA / DATA ACK.

mod p3common;

use oviora_proto::congestion::{
    CongestionControl, PacketStats, TakionCongestionPacket, parse_test_loss_windows,
};
use oviora_proto::feedback::{
    ControllerTouch, FeedbackHistoryBuffer, FeedbackHistoryEvent, FeedbackSender, FeedbackState,
    ProtocolControllerState, format_feedback_state_v12,
};
use oviora_proto::reorder::{DropStrategy, ReorderQueue, Seq16, Seq32, SeqWidth};
use oviora_proto::rpcrypt::gkcrypt::GkCrypt;
use oviora_proto::takion::send_buffer::TakionSendBuffer;
use oviora_proto::takion::{
    TAKION_COOKIE_SIZE, TAKION_MESSAGE_HEADER_SIZE, TakionAvPacket, TakionChunkType, TakionConfig,
    TakionEventQueue, TakionMachine, TakionPacketType, compute_packet_mac,
    encode_feedback_history_packet, encode_feedback_state_packet, format_congestion_packet,
    seal_mic_packet, write_message_header,
};
use oviora_proto::types::ProtoError;
use p3common::*;
use serde_json::Value;

fn units() -> Value {
    serde_json::from_str(include_str!("vectors/p3_units_vectors.json")).unwrap()
}

fn b64_opt(s: &str) -> Vec<u8> {
    if s.is_empty() { Vec::new() } else { b64s(s) }
}

fn gk(index: &Value, hk: &Value, secret: &Value) -> GkCrypt {
    let hk: [u8; 16] = b64(hk).try_into().unwrap();
    let secret: [u8; 32] = b64(secret).try_into().unwrap();
    GkCrypt::new(u64_of(index) as u8, &hk, &secret)
}

fn err_code(e: ProtoError) -> u32 {
    match e {
        ProtoError::BufferTooSmall => 1,
        _ => 2,
    }
}

// ---------------------------------------------------------------- reorder queue

fn run_reorder<W: SeqWidth>(q: &mut ReorderQueue<W, u64>, trace: &str) -> String {
    let mut out = String::new();
    for tok in trace.split(' ').filter(|t| !t.is_empty()) {
        let (op, _) = tok.split_once('>').unwrap();
        let mut drops = String::new();
        if let Some(rest) = op.strip_prefix('p') {
            let (seq, val) = rest.split_once('.').unwrap();
            out.push_str(&format!("{op}>"));
            q.push_with_drop(seq.parse().unwrap(), val.parse().unwrap(), |s, v| {
                drops.push_str(&format!("d{s}.{v}/"));
            });
            out.push_str(&drops);
        } else if op == "l" {
            out.push_str("l>");
            match q.pull() {
                Some((s, v)) => out.push_str(&format!("{s}.{v}")),
                None => out.push('-'),
            }
        } else if let Some(idx) = op.strip_prefix('k') {
            out.push_str(&format!("{op}>"));
            match q.peek(idx.parse().unwrap()) {
                Some((s, v)) => out.push_str(&format!("{s}.{v}")),
                None => out.push('-'),
            }
        } else if let Some(idx) = op.strip_prefix('x') {
            out.push_str(&format!("{op}>"));
            if let Some((s, v)) = q.drop_at(idx.parse().unwrap()) {
                out.push_str(&format!("d{s}.{v}/"));
            }
        } else if op == "F" {
            out.push_str("F>");
            for (s, v) in q.drain_all() {
                out.push_str(&format!("d{s}.{v}/"));
            }
            continue;
        }
        out.push_str(&format!("|{}|{} ", q.count(), q.begin()));
    }
    out
}

#[test]
fn golden_reorder_queue() {
    let v = units();
    let cases = v["reorder"].as_array().unwrap();
    for (idx, c) in cases.iter().enumerate() {
        let a = c.as_array().unwrap();
        let exp = u64_of(&a[1]) as usize;
        let start = u64_of(&a[2]);
        let begin_strategy = u64_of(&a[3]) == 1;
        let trace = a[4].as_str().unwrap();
        let got = if u64_of(&a[0]) == 32 {
            let mut q: ReorderQueue<Seq32, u64> = ReorderQueue::new(exp, start);
            if begin_strategy {
                q.set_drop_strategy(DropStrategy::Begin);
            }
            run_reorder(&mut q, trace)
        } else {
            let mut q: ReorderQueue<Seq16, u64> = ReorderQueue::new(exp, start);
            if begin_strategy {
                q.set_drop_strategy(DropStrategy::Begin);
            }
            run_reorder(&mut q, trace)
        };
        assert_eq!(got.trim_end(), trace.trim_end(), "reorder case {idx}");
    }
}

// ---------------------------------------------------------------- send buffer

#[test]
fn golden_send_buffer() {
    let v = units();
    for (idx, c) in v["send_buffer"].as_array().unwrap().iter().enumerate() {
        let a = c.as_array().unwrap();
        let mut sb = TakionSendBuffer::new(u64_of(&a[0]) as usize);
        let trace = a[1].as_str().unwrap();
        let mut out = String::new();
        for tok in trace.split(' ').filter(|t| !t.is_empty()) {
            let (op, _) = tok.split_once('>').unwrap();
            if let Some(rest) = op.strip_prefix('u') {
                let (seq, t) = rest.split_once('@').unwrap();
                let seq: u32 = seq.parse().unwrap();
                let t: u64 = t.parse().unwrap();
                let mut buf = seq.to_le_bytes().to_vec();
                buf.push(0xab);
                let code = match sb.push(seq, buf, t / 1000) {
                    Ok(()) => 0,
                    Err(ProtoError::BufferOverflow) => 1,
                    Err(_) => 2,
                };
                out.push_str(&format!("{op}>{code}"));
            } else if let Some(seq) = op.strip_prefix('a') {
                let acked = sb.ack(seq.parse().unwrap());
                let list: Vec<String> = acked.iter().map(u32::to_string).collect();
                out.push_str(&format!("{op}>{}", list.join(".")));
            } else if let Some(t) = op.strip_prefix("r@") {
                let (resent, _) = sb.poll_resends(t.parse::<u64>().unwrap() / 1000);
                let list: Vec<String> = resent
                    .iter()
                    .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]).to_string())
                    .collect();
                out.push_str(&format!("{op}>{}", list.join(".")));
            }
            let state: Vec<String> = sb
                .packets()
                .iter()
                .map(|p| format!("{}:{}", p.seq_num, p.tries))
                .collect();
            out.push_str(&format!("|{} ", state.join(".")));
        }
        assert_eq!(out.trim_end(), trace.trim_end(), "send buffer case {idx}");
    }
}

// ---------------------------------------------------------------- congestion control

#[test]
fn golden_congestion_control() {
    let v = units();
    let mut ticks = 0;
    for (idx, c) in v["congestion"].as_array().unwrap().iter().enumerate() {
        let a = c.as_array().unwrap();
        let env = a[0].as_str().unwrap();
        let mut stats = PacketStats::new();
        stats.set_seq_window(u64_of(&a[1]) as u16);
        let loss_max = a[5].as_f64().unwrap();
        let mut cc = CongestionControl::new(loss_max);
        cc.set_downstream_loss_permille(a[4].as_i64().unwrap() as i32);
        cc.set_test_windows(parse_test_loss_windows(env));
        let trace = a[6].as_str().unwrap();
        let mut out = String::new();
        for tok in trace.split([',', ' ']).filter(|t| !t.is_empty()) {
            if let Some(g) = tok.strip_prefix('g') {
                let (r, l) = g.split_once('.').unwrap();
                stats.push_generation(r.parse().unwrap(), l.parse().unwrap());
                out.push_str(tok);
                out.push(',');
            } else if let Some(s) = tok.strip_prefix('s') {
                stats.push_seq(s.parse().unwrap());
                out.push_str(tok);
                out.push(',');
            } else if tok.starts_with('=') {
                let p = cc.step(&mut stats);
                out.push_str(&format!("={}.{} ", p.received, p.lost));
                ticks += 1;
            }
        }
        assert_eq!(
            out.trim_end(),
            trace.trim_end(),
            "congestion case {idx} (env {env:?})"
        );
    }
    assert!(ticks > 300);
}

// ---------------------------------------------------------------- feedback

fn f32_hex(s: &str) -> f32 {
    f32::from_bits(u32::from_str_radix(s, 16).unwrap())
}

fn parse_ctrl(s: &str) -> ProtocolControllerState {
    let p: Vec<&str> = s.split('.').collect();
    let n = |i: usize| -> i64 { p[i].parse().unwrap() };
    let mut st = ProtocolControllerState::idle();
    st.buttons = u32::from_str_radix(p[0], 16).unwrap();
    st.l2_state = n(1) as u8;
    st.r2_state = n(2) as u8;
    st.left_x = n(3) as i16;
    st.left_y = n(4) as i16;
    st.right_x = n(5) as i16;
    st.right_y = n(6) as i16;
    st.touches[0] = ControllerTouch {
        id: n(7) as i8,
        x: n(8) as u16,
        y: n(9) as u16,
    };
    st.touches[1] = ControllerTouch {
        id: n(10) as i8,
        x: n(11) as u16,
        y: n(12) as u16,
    };
    let f: Vec<f32> = (13..23).map(|i| f32_hex(p[i])).collect();
    st.gyro_x = f[0];
    st.gyro_y = f[1];
    st.gyro_z = f[2];
    st.accel_x = f[3];
    st.accel_y = f[4];
    st.accel_z = f[5];
    st.orient_x = f[6];
    st.orient_y = f[7];
    st.orient_z = f[8];
    st.orient_w = f[9];
    st
}

fn feedback_state_from(floats: &str, sticks: [i64; 4]) -> FeedbackState {
    let f: Vec<f32> = floats.split('.').map(f32_hex).collect();
    FeedbackState {
        gyro_x: f[0],
        gyro_y: f[1],
        gyro_z: f[2],
        accel_x: f[3],
        accel_y: f[4],
        accel_z: f[5],
        orient_x: f[6],
        orient_y: f[7],
        orient_z: f[8],
        orient_w: f[9],
        left_x: sticks[0] as i16,
        left_y: sticks[1] as i16,
        right_x: sticks[2] as i16,
        right_y: sticks[3] as i16,
    }
}

#[test]
fn golden_feedback_formats() {
    let v = units();
    for (idx, c) in v["feedback_state"].as_array().unwrap().iter().enumerate() {
        let a = c.as_array().unwrap();
        let st = feedback_state_from(
            a[0].as_str().unwrap(),
            [
                a[1].as_i64().unwrap(),
                a[2].as_i64().unwrap(),
                a[3].as_i64().unwrap(),
                a[4].as_i64().unwrap(),
            ],
        );
        assert_eq!(
            format_feedback_state_v12(&st).to_vec(),
            b64(&a[5]),
            "feedback state {idx}"
        );
    }
    for (idx, c) in v["history_events"].as_array().unwrap().iter().enumerate() {
        let a = c.as_array().unwrap();
        if u64_of(&a[0]) == 0 {
            let ev = FeedbackHistoryEvent::encode_button(u64_of(&a[1]) as u32, u64_of(&a[2]) as u8);
            assert_eq!(ev.is_some(), u64_of(&a[3]) == 1, "history event {idx}");
            if let Some(ev) = ev {
                assert_eq!(
                    ev.as_bytes(),
                    b64_opt(a[4].as_str().unwrap()).as_slice(),
                    "history event {idx}"
                );
            }
        } else {
            let ev = FeedbackHistoryEvent::encode_touchpad(
                u64_of(&a[1]) == 1,
                u64_of(&a[2]) as u8,
                u64_of(&a[3]) as u16,
                u64_of(&a[4]) as u16,
            );
            assert_eq!(ev.as_bytes(), b64(&a[5]).as_slice(), "touch event {idx}");
        }
    }
    for (idx, c) in v["history_record"].as_array().unwrap().iter().enumerate() {
        let a = c.as_array().unwrap();
        let mut hb = FeedbackHistoryBuffer::new(u64_of(&a[0]) as usize);
        let mut prev = ProtocolControllerState::idle();
        for (step, tok) in a[1]
            .as_str()
            .unwrap()
            .split(' ')
            .filter(|t| !t.is_empty())
            .enumerate()
        {
            let (ctrl, res) = tok.split_once('>').unwrap();
            let now = parse_ctrl(ctrl);
            let rec = hb.record_state(&prev, &now, |_| {});
            let mut r = res.splitn(3, '.');
            assert_eq!(
                rec,
                r.next().unwrap() == "1",
                "history record {idx} step {step}"
            );
            assert_eq!(
                hb.len(),
                r.next().unwrap().parse::<usize>().unwrap(),
                "history record {idx} step {step}"
            );
            assert_eq!(
                hb.format(),
                b64_opt(r.next().unwrap()),
                "history record {idx} step {step}"
            );
            prev = now;
        }
    }
    for (idx, c) in v["feedback_sender"].as_array().unwrap().iter().enumerate() {
        let mut fs = FeedbackSender::new();
        let toks: Vec<&str> = c
            .as_str()
            .unwrap()
            .split(' ')
            .filter(|t| !t.is_empty())
            .collect();
        for (step, tok) in toks.iter().enumerate() {
            let (ctrl, res) = tok.split_once('>').unwrap();
            fs.set_controller_state(parse_ctrl(ctrl));
            let parts: Vec<&str> = res.split(':').collect();
            assert_eq!(
                fs.history_seq_num().to_string(),
                parts[0],
                "sender {idx} step {step}"
            );
            let q = fs.queued_history();
            assert_eq!(q.len().to_string(), parts[1], "sender {idx} step {step}");
            let mut h = FNV_INIT;
            for (seq, count, payload) in &q {
                h = fnv64_update(h, &[*seq as u8, (*seq >> 8) as u8, *count]);
                h = fnv64_update(h, payload);
            }
            assert_eq!(format!("{h:016x}"), parts[3], "sender {idx} step {step}");
            if step + 1 == toks.len() && !parts[2].is_empty() {
                let full: Vec<String> = q
                    .iter()
                    .map(|(s, n, p)| format!("{s}.{n}.{}", oviora_proto::types::base64_encode(p)))
                    .collect();
                assert_eq!(full.join("/"), parts[2], "sender {idx} final queue");
            }
        }
    }
}

// ---------------------------------------------------------------- takion units

#[test]
fn golden_takion_packet_mac() {
    let v = units();
    for (idx, c) in v["packet_mac"].as_array().unwrap().iter().enumerate() {
        let a = c.as_array().unwrap();
        let use_crypt = u64_of(&a[0]) == 1;
        let mut crypt = gk(&a[1], &a[2], &a[3]);
        for (call, tok) in a[4]
            .as_str()
            .unwrap()
            .split(' ')
            .filter(|t| !t.is_empty())
            .enumerate()
        {
            let (input, res) = tok.split_once('>').unwrap();
            let (buf_b64, key_pos) = input.rsplit_once('.').unwrap();
            let mut buf = b64_opt(buf_b64);
            let key_pos: u64 = key_pos.parse().unwrap();
            let got = compute_packet_mac(
                if use_crypt { Some(&mut crypt) } else { None },
                &mut buf,
                key_pos,
            );
            let r: Vec<&str> = res.split('.').collect();
            match got {
                Ok((mac, old)) => {
                    assert_eq!(r[0], "0", "mac case {idx} call {call}");
                    assert_eq!(buf, b64_opt(r[1]), "mac case {idx} call {call} buffer");
                    assert_eq!(mac.to_vec(), b64s(r[2]), "mac case {idx} call {call} mac");
                    assert_eq!(
                        old.to_vec(),
                        b64s(r[3]),
                        "mac case {idx} call {call} old mac"
                    );
                }
                Err(e) => assert_eq!(err_code(e).to_string(), r[0], "mac case {idx} call {call}"),
            }
        }
    }
    for (idx, c) in v["congestion_packet"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        let a = c.as_array().unwrap();
        let p = TakionCongestionPacket {
            word_0: u64_of(&a[0]) as u16,
            received: u64_of(&a[1]) as u16,
            lost: u64_of(&a[2]) as u16,
        };
        let key_pos = u64::from_str_radix(a[3].as_str().unwrap(), 16).unwrap();
        assert_eq!(
            format_congestion_packet(&p, key_pos).to_vec(),
            b64(&a[4]),
            "congestion packet {idx}"
        );
    }
}

#[test]
fn golden_takion_av_parse() {
    let v = units();
    let mut parsed = 0;
    for (idx, c) in v["av_parse"].as_array().unwrap().iter().enumerate() {
        let a = c.as_array().unwrap();
        let v12 = u64_of(&a[0]) == 12;
        let mut ks = oviora_proto::rpcrypt::gkcrypt::KeyState::new();
        for (pi, tok) in a[1]
            .as_str()
            .unwrap()
            .split(' ')
            .filter(|t| !t.is_empty())
            .enumerate()
        {
            let (input, res) = tok.split_once('>').unwrap();
            let buf = b64_opt(input);
            let got = if v12 {
                TakionAvPacket::parse_v12(&buf, &mut ks)
            } else {
                TakionAvPacket::parse_v9(&buf, &mut ks)
            };
            let line = match got {
                Ok(p) => {
                    parsed += 1;
                    format!(
                        "0.{}.{}.{}.{}.{}.{}.{}.{}.{}.{}.{}.{}.{}.{}",
                        p.packet_index,
                        p.frame_index,
                        u8::from(p.uses_nalu_info_structs),
                        u8::from(p.is_video),
                        u8::from(p.is_haptics),
                        p.unit_index,
                        p.units_in_frame_total,
                        p.units_in_frame_fec,
                        p.codec,
                        p.word_at_0x18,
                        p.adaptive_stream_index,
                        p.byte_at_0x2c,
                        p.key_pos,
                        oviora_proto::types::base64_encode(&p.data)
                    )
                }
                Err(e) => err_code(e).to_string(),
            };
            assert_eq!(line, res, "av parse case {idx} packet {pi}");
        }
    }
    assert!(parsed > 200);
}

fn parse_feedback_state_tok(s: &str) -> (u16, FeedbackState) {
    let p: Vec<&str> = s.splitn(2, '.').collect();
    let rest: Vec<&str> = p[1].split('.').collect();
    let floats = rest[..10].join(".");
    let sticks: Vec<i64> = rest[10..14].iter().map(|x| x.parse().unwrap()).collect();
    (
        p[0].parse().unwrap(),
        feedback_state_from(&floats, [sticks[0], sticks[1], sticks[2], sticks[3]]),
    )
}

#[test]
fn golden_takion_sealed_packets() {
    let v = units();
    for (idx, c) in v["sealed"].as_array().unwrap().iter().enumerate() {
        let a = c.as_array().unwrap();
        let version = u64_of(&a[0]) as u8;
        let mut key_pos = u64::from_str_radix(a[1].as_str().unwrap(), 16).unwrap();
        let mut crypt = gk(&a[2], &a[3], &a[4]);
        for (si, tok) in a[5]
            .as_str()
            .unwrap()
            .split(' ')
            .filter(|t| !t.is_empty())
            .enumerate()
        {
            let (input, res) = tok.split_once('>').unwrap();
            let got: Result<Vec<u8>, ProtoError> = if let Some(s) = input.strip_prefix('s') {
                let (seq, st) = parse_feedback_state_tok(s);
                encode_feedback_state_packet(version, seq, &st, Some(&mut crypt), &mut key_pos)
            } else if let Some(h) = input.strip_prefix('h') {
                let p: Vec<&str> = h.splitn(3, '.').collect();
                encode_feedback_history_packet(
                    p[0].parse().unwrap(),
                    p[1].parse().unwrap(),
                    &b64_opt(p[2]),
                    Some(&mut crypt),
                    &mut key_pos,
                )
            } else {
                let m = input.strip_prefix('m').unwrap();
                let (ps5, buf) = m.split_once('.').unwrap();
                let mut buf = b64s(buf);
                seal_mic_packet(&mut buf, ps5 == "1", &mut crypt, &mut key_pos).map(|_| buf)
            };
            let r: Vec<&str> = res.split('.').collect();
            match got {
                Ok(pkt) => {
                    assert_eq!(r[0], "0", "sealed case {idx} send {si}");
                    assert_eq!(pkt, b64s(r[1]), "sealed case {idx} send {si}");
                }
                Err(_) => assert_eq!(r[0], "1", "sealed case {idx} send {si}"),
            }
            assert_eq!(
                key_pos.to_string(),
                r[2],
                "sealed case {idx} send {si} key pos"
            );
        }
    }
}

fn connected_takion(tag_local: u32, tag_remote: u32) -> TakionMachine {
    let mut t = TakionMachine::new(TakionConfig {
        protocol_version: 12,
        tag_local,
        ..Default::default()
    })
    .unwrap();
    let mut ev = TakionEventQueue::default();
    t.start(1_000_000);
    let mut ack = vec![0u8; 1 + TAKION_MESSAGE_HEADER_SIZE + 0x10 + TAKION_COOKIE_SIZE];
    ack[0] = TakionPacketType::Control as u8;
    write_message_header(
        &mut ack[1..],
        tag_local,
        0,
        TakionChunkType::InitAck as u8,
        0,
        0x10 + TAKION_COOKIE_SIZE,
    )
    .unwrap();
    let pl = &mut ack[1 + TAKION_MESSAGE_HEADER_SIZE..];
    pl[0..4].copy_from_slice(&tag_remote.to_be_bytes());
    pl[8..10].copy_from_slice(&100u16.to_be_bytes());
    pl[10..12].copy_from_slice(&100u16.to_be_bytes());
    t.on_datagram(&ack, 1_001_000, &mut ev);
    let mut cack = vec![0u8; 1 + TAKION_MESSAGE_HEADER_SIZE];
    write_message_header(
        &mut cack[1..],
        tag_local,
        0,
        TakionChunkType::CookieAck as u8,
        0,
        0,
    )
    .unwrap();
    t.on_datagram(&cack, 1_002_000, &mut ev);
    while t.poll_transmit().is_some() {}
    t
}

#[test]
fn golden_takion_data_send() {
    let v = units();
    for (idx, c) in v["data_send"].as_array().unwrap().iter().enumerate() {
        let a = c.as_array().unwrap();
        let crypt = u64_of(&a[0]) == 1;
        let mut t = connected_takion(u64_of(&a[2]) as u32, u64_of(&a[1]) as u32);
        if crypt {
            let local = gk(&a[4], &a[5], &a[6]);
            let remote = local.clone();
            t.set_crypt(local, remote);
        }
        for (si, tok) in a[7]
            .as_str()
            .unwrap()
            .split(' ')
            .filter(|tk| !tk.is_empty())
            .enumerate()
        {
            let (input, res) = tok.split_once('>').unwrap();
            let got = if let Some(ack) = input.strip_prefix('a') {
                t.send_message_data_ack(ack.parse().unwrap()).map(|()| 0)
            } else {
                let cont = input.starts_with('c');
                let p: Vec<&str> = input[1..].splitn(3, '.').collect();
                let flags: u8 = p[0].parse().unwrap();
                let channel: u16 = p[1].parse().unwrap();
                let payload = b64_opt(p[2]);
                if cont {
                    t.send_message_data_cont(flags, channel, &payload, 5000)
                } else {
                    t.send_message_data(flags, channel, &payload, 5000)
                }
            };
            let r: Vec<&str> = res.split('.').collect();
            assert_eq!(
                if got.is_ok() { "0" } else { "1" },
                r[0],
                "data send case {idx} send {si}"
            );
            let tx = t.poll_transmit();
            match tx {
                Some(pkt) => assert_eq!(pkt, b64s(r[1]), "data send case {idx} send {si}"),
                None => assert!(
                    r[1].is_empty(),
                    "data send case {idx} send {si}: nothing sent"
                ),
            }
            assert_eq!(
                t.key_pos_local().to_string(),
                r[2],
                "data send case {idx} send {si} key pos"
            );
            assert_eq!(
                t.seq_num_local().to_string(),
                r[3],
                "data send case {idx} send {si} seq num"
            );
        }
    }
}
