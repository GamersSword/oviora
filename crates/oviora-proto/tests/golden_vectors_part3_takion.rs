//! Part 3 Takion trace vectors (`takion_trace_vectors.json`): the C receive loop
//! (`takion_thread_func`) was driven by a scripted socket; each trace lists the datagrams /
//! timeouts / sends it got and everything it sent or reported, in order. The Rust machine replays
//! the same script and must produce the identical trace.

mod p3common;

use oviora_proto::congestion::TakionCongestionPacket;
use oviora_proto::feedback::FeedbackState;
use oviora_proto::rpcrypt::gkcrypt::GkCrypt;
use oviora_proto::takion::{
    DisableAudioVideo, TakionConfig, TakionEvent, TakionHandler, TakionMachine, TakionPhase,
};
use oviora_proto::types::base64_encode;
use p3common::*;
use serde_json::Value;

fn drain(t: &mut TakionMachine, trace: &mut String) {
    while let Some(tx) = t.poll_transmit() {
        if tx.len() > 64 {
            trace.push_str(&format!("T{} ", hash_str(&tx)));
        } else {
            trace.push_str(&format!("T{} ", base64_encode(&tx)));
        }
    }
}

struct Handler {
    trace: String,
    local: GkCrypt,
    remote: GkCrypt,
}

impl TakionHandler for Handler {
    fn on_takion_event(&mut self, t: &mut TakionMachine, event: TakionEvent) {
        drain(t, &mut self.trace);
        match event {
            TakionEvent::Connected => self.trace.push_str("C "),
            TakionEvent::Disconnect => self.trace.push_str("D "),
            TakionEvent::Data { data_type, payload } => {
                let shown = &payload[..payload.len().min(48)];
                self.trace.push_str(&format!(
                    "d{}:{}:{} ",
                    data_type as u8,
                    base64_encode(shown),
                    payload.len()
                ));
                if payload == b"SETCRYPT" {
                    t.set_crypt(self.local.clone(), self.remote.clone());
                }
            }
            TakionEvent::DataAck { seq_num } => self.trace.push_str(&format!("a{seq_num} ")),
            TakionEvent::Av(p) => self.trace.push_str(&format!(
                "v{}.{}.{}.{}.{}.{}.{}.{}.{}.{} ",
                u8::from(p.is_video),
                p.packet_index,
                p.frame_index,
                p.unit_index,
                p.units_in_frame_total,
                p.units_in_frame_fec,
                p.codec,
                u8::from(p.is_haptics),
                p.key_pos,
                hash_str(&p.data)
            )),
        }
    }
}

#[test]
fn golden_takion_traces() {
    let v: Value = serde_json::from_str(include_str!("vectors/takion_trace_vectors.json")).unwrap();
    let mut items_total = 0;
    for (idx, case) in v["traces"].as_array().unwrap().iter().enumerate() {
        let hk: [u8; 16] = b64(&case["hk"]).try_into().unwrap();
        let secret: [u8; 32] = b64(&case["secret"]).try_into().unwrap();
        let disable = match u64_of(&case["disable"]) {
            1 => DisableAudioVideo::Audio,
            2 => DisableAudioVideo::Video,
            3 => DisableAudioVideo::AudioVideo,
            _ => DisableAudioVideo::None,
        };
        let mut t = TakionMachine::new(TakionConfig {
            protocol_version: u64_of(&case["version"]) as u8,
            tag_local: u64_of(&case["tag"]) as u32,
            enable_crypt: u64_of(&case["crypt"]) == 1,
            disable_audio_video: disable,
            av_reorder_timeout_us: u64_of(&case["av_timeout"]) as u32,
        })
        .unwrap();
        let mut h = Handler {
            trace: String::new(),
            local: GkCrypt::new(2, &hk, &secret),
            remote: GkCrypt::new(3, &hk, &secret),
        };
        t.start(u64_of(&case["t0"]));
        for item in case["items"].as_array().unwrap() {
            let a = item.as_array().unwrap();
            let time = u64_of(&a[0]);
            let data = if a[2].as_str().unwrap().is_empty() {
                Vec::new()
            } else {
                b64(&a[2])
            };
            match a[1].as_str().unwrap() {
                "d" => t.on_datagram(&data, time, &mut h),
                "t" => t.on_timeout(time, &mut h),
                "e" => {
                    drain(&mut t, &mut h.trace);
                    t.close(&mut h);
                }
                "a" => {
                    drain(&mut t, &mut h.trace);
                    let p: Vec<u64> = a[3]
                        .as_str()
                        .unwrap()
                        .split('.')
                        .map(|x| x.parse().unwrap())
                        .collect();
                    match p[0] {
                        0 | 1 => {
                            let r = if p[0] == 0 {
                                t.send_message_data(p[1] as u8, p[2] as u16, &data, time / 1000)
                            } else {
                                t.send_message_data_cont(
                                    p[1] as u8,
                                    p[2] as u16,
                                    &data,
                                    time / 1000,
                                )
                            };
                            h.trace.push_str(if r.is_ok() { "s0 " } else { "s1 " });
                        }
                        2 => {
                            let pkt = TakionCongestionPacket {
                                word_0: 0,
                                received: p[3] as u16,
                                lost: (p[3] >> 16) as u16,
                            };
                            t.send_congestion(&pkt).unwrap();
                        }
                        3 => t
                            .send_feedback_history(p[3] as u16, (p[2] + 1) as u8, &data)
                            .unwrap(),
                        _ => {
                            let st = FeedbackState {
                                left_x: p[3] as u16 as i16,
                                orient_w: 1.0,
                                ..Default::default()
                            };
                            t.send_feedback_state(p[2] as u16, &st).unwrap();
                        }
                    }
                }
                other => panic!("unknown item {other}"),
            }
            // The C loop checks the video reorder deadline before waiting again (sends run inside
            // that wait, so they do not get a check of their own).
            let kind = a[1].as_str().unwrap();
            while kind != "a"
                && t.phase() == TakionPhase::Connected
                && t.next_timeout_us().is_some_and(|d| d <= time)
            {
                t.on_timeout(time, &mut h);
            }
            drain(&mut t, &mut h.trace);
            items_total += 1;
        }
        drain(&mut t, &mut h.trace);
        assert_eq!(
            h.trace,
            case["trace"].as_str().unwrap(),
            "takion trace {idx}"
        );
    }
    assert!(items_total > 1000);
}
