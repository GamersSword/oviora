//! Part 3 stream connection traces (`stream_trace_vectors.json`): the C stream connection
//! handlers on top of the C Takion receive loop, fed by a scripted console (handshake, BIG / BANG
//! with secp256k1 ECDH, StreamInfo, encrypted AV packets with FEC, pad info, rumble, trigger
//! effects, quality reports, DISCONNECT). The Rust `StreamConnection` replays the same datagrams
//! and must send the same datagrams and report the same events.

mod p3common;

use oviora_proto::ecdh::Ecdh;
use oviora_proto::rpcrypt::RpCrypt;
use oviora_proto::stream_connection::{
    StreamConnection, StreamConnectionConfig, StreamEndReason, StreamEvent,
};
use oviora_proto::takion::{DisableAudioVideo, TakionPhase};
use oviora_proto::types::{Codec, Target, VideoProfile, base64_encode};
use p3common::*;
use serde_json::Value;

fn event_token(ev: &StreamEvent) -> Option<String> {
    Some(match ev {
        StreamEvent::Connected => "CONN ".to_owned(),
        StreamEvent::Rumble {
            unknown,
            left,
            right,
        } => format!("R{unknown}.{left}.{right} "),
        StreamEvent::TriggerEffects {
            type_left,
            type_right,
            left,
            right,
        } => {
            format!(
                "TE{type_left}.{type_right}.{}.{} ",
                base64_encode(left),
                base64_encode(right)
            )
        }
        StreamEvent::MotionReset => "M ".to_owned(),
        StreamEvent::HapticIntensity(v) => format!("HI{v} "),
        StreamEvent::TriggerIntensity(v) => format!("TI{v} "),
        StreamEvent::LedColor(c) => format!("L{}.{}.{} ", c[0], c[1], c[2]),
        StreamEvent::PlayerIndex(p) => format!("P{p} "),
        StreamEvent::VideoConfig(p) => {
            format!("G{}x{}.{} ", p.width, p.height, hash_str(&p.header))
        }
        StreamEvent::VideoFrame { data, info } => format!(
            "V{}.{}.{}.{}x{}.{} ",
            info.frame_index,
            info.frames_lost,
            u8::from(info.reference_recovered),
            info.width,
            info.height,
            hash_str(data)
        ),
        StreamEvent::VideoFecFailure {
            frame_index,
            idr_request_sent,
        } => {
            format!("F{frame_index}.{} ", u8::from(*idr_request_sent))
        }
        StreamEvent::AudioHeader(h) => format!(
            "h{}.{}.{}.{}.{} ",
            h.channels, h.bits, h.rate, h.frame_size, h.unknown
        ),
        StreamEvent::AudioFrame(Some(b)) => format!("A{} ", hash_str(b)),
        StreamEvent::AudioFrame(None) => "A- ".to_owned(),
        StreamEvent::HapticsFrame(b) => format!("H{} ", hash_str(b)),
        StreamEvent::ConnectionQuality(_) => return None,
        StreamEvent::Finished(StreamEndReason::RemoteDisconnected(reason)) => format!("X{reason} "),
        StreamEvent::Finished(_) => "X ".to_owned(),
    })
}

fn target_of(v: u64) -> Target {
    match v {
        1_000_100 => Target::Ps5_1,
        1_000_000 => Target::Ps5Unknown,
        1000 => Target::Ps4_10,
        900 => Target::Ps4_9,
        _ => Target::Ps4_8,
    }
}

#[test]
fn golden_stream_connection_traces() {
    let v: Value = serde_json::from_str(include_str!("vectors/stream_trace_vectors.json")).unwrap();
    let mut frames = 0;
    for (idx, case) in v["traces"].as_array().unwrap().iter().enumerate() {
        let target = target_of(u64_of(&case["target"]));
        let handshake_key: [u8; 16] = b64(&case["handshake_key"]).try_into().unwrap();
        let nonce: [u8; 16] = b64(&case["nonce"]).try_into().unwrap();
        let morning: [u8; 16] = b64(&case["morning"]).try_into().unwrap();
        let codec = match u64_of(&case["codec"]) {
            0 => Codec::H264,
            1 => Codec::H265,
            _ => Codec::H265Hdr,
        };
        let config = StreamConnectionConfig {
            target,
            handshake_key,
            session_id: case["session_id"].as_str().unwrap().to_owned(),
            mtu_in: u64_of(&case["mtu_in"]) as u32,
            mtu_out: u64_of(&case["mtu_out"]) as u32,
            rtt_us: u64_of(&case["rtt_us"]),
            video_profile: VideoProfile {
                width: u64_of(&case["width"]) as u32,
                height: u64_of(&case["height"]) as u32,
                max_fps: u64_of(&case["max_fps"]) as u32,
                bitrate: u64_of(&case["bitrate"]) as u32,
                codec,
            },
            adaptive_resolution: u64_of(&case["adaptive"]) == 1,
            enable_dualsense: u64_of(&case["dualsense"]) == 1,
            enable_idr_on_fec_failure: u64_of(&case["idr"]) == 1,
            disable_audio_video: DisableAudioVideo::None,
            packet_loss_max: case["loss_max"].as_f64().unwrap(),
            psn: u64_of(&case["psn"]) == 1,
            tag_local: u64_of(&case["tag"]) as u32,
        };
        let rpcrypt = RpCrypt::init_auth(target, &nonce, &morning).unwrap();
        let ecdh =
            Ecdh::from_private_and_public_key(&b64(&case["priv"]), &b64(&case["pub"])).unwrap();
        let mut sc = StreamConnection::new(config, rpcrypt, ecdh).unwrap();

        let mut tx = String::new();
        let mut ev = String::new();
        let mut collect = |sc: &mut StreamConnection, tx: &mut String, ev: &mut String| {
            while let Some(d) = sc.poll_transmit() {
                if d.len() > 64 {
                    tx.push_str(&format!("{} ", hash_str(&d)));
                } else {
                    tx.push_str(&format!("{} ", base64_encode(&d)));
                }
            }
            while let Some(e) = sc.poll_event() {
                if matches!(e, StreamEvent::VideoFrame { .. }) {
                    frames += 1;
                }
                if let Some(t) = event_token(&e) {
                    ev.push_str(&t);
                }
            }
        };

        sc.start(u64_of(&case["t0"]));
        for item in case["items"].as_array().unwrap() {
            let a = item.as_array().unwrap();
            let time = u64_of(&a[0]);
            let kind = a[1].as_str().unwrap();
            match kind {
                "d" => {
                    let data = b64(&a[2]);
                    sc.on_datagram(&data, time);
                }
                "t" => sc.on_takion_timeout(time),
                _ => {}
            }
            if kind != "e" {
                while sc.takion().phase() == TakionPhase::Connected
                    && sc.takion().next_timeout_us().is_some_and(|d| d <= time)
                {
                    sc.on_takion_timeout(time);
                }
            }
            collect(&mut sc, &mut tx, &mut ev);
        }
        assert_eq!(
            tx,
            case["tx"].as_str().unwrap(),
            "stream trace {idx}: sent datagrams"
        );
        assert_eq!(
            ev,
            case["ev"].as_str().unwrap(),
            "stream trace {idx}: events"
        );

        let secret = case["secret"].as_str().unwrap();
        match sc.ecdh_secret() {
            Some(s) => assert_eq!(s.to_vec(), b64s(secret), "stream trace {idx}: ECDH secret"),
            None => assert!(secret.is_empty(), "stream trace {idx}: missing ECDH secret"),
        }

        let q: Vec<&str> = case["quality"].as_str().unwrap().split('|').collect();
        let cq = sc.connection_quality();
        assert_eq!(
            cq.target_bitrate.to_string(),
            q[0],
            "stream trace {idx}: quality"
        );
        assert_eq!(
            cq.upstream_bitrate.to_string(),
            q[1],
            "stream trace {idx}: quality"
        );
        assert_eq!(
            format!("{:08x}", cq.upstream_loss.to_bits()),
            q[2],
            "stream trace {idx}: quality"
        );
        assert_eq!(
            cq.rtt,
            q[3].parse::<f64>().unwrap(),
            "stream trace {idx}: rtt"
        );
        assert_eq!(cq.loss.to_string(), q[4], "stream trace {idx}: loss");
        assert_eq!(
            cq.measured_bitrate,
            q[5].parse::<f64>().unwrap(),
            "stream trace {idx}: measured bitrate"
        );
    }
    assert!(frames > 150, "{frames} frames");
}
