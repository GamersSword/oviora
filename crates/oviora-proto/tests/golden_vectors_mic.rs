//! Microphone golden vectors (`mic_vectors.json`, generator
//! `06-test/rust/proto-harness/p7-mic`): the unmodified `audiosender.c` on top of the unmodified
//! `chiaki_takion_send_mic_packet`, fed random Opus frames (mostly 40 bytes, some other sizes that
//! must be dropped), compared datagram for datagram with [`AudioSender`] + [`seal_mic_packet`].

mod p3common;

use oviora_proto::audio_sender::AudioSender;
use oviora_proto::rpcrypt::gkcrypt::GkCrypt;
use oviora_proto::takion::seal_mic_packet;
use p3common::*;
use serde_json::Value;

fn b64_opt(s: &str) -> Vec<u8> {
    if s.is_empty() { Vec::new() } else { b64s(s) }
}

#[test]
fn mic_sender_matches_c() {
    let v: Value = serde_json::from_str(include_str!("vectors/mic_vectors.json")).unwrap();
    let cases = v["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 48);
    let mut packets = 0usize;
    let mut dropped = 0usize;
    let mut seal_failed = 0usize;
    for (idx, c) in cases.iter().enumerate() {
        let ps5 = u64_of(&c[0]) == 1;
        let start_index = u64_of(&c[1]) as u16;
        let mut key_pos = u64::from_str_radix(c[2].as_str().unwrap(), 16).unwrap();
        let hk: [u8; 16] = b64(&c[4]).try_into().unwrap();
        let secret: [u8; 32] = b64(&c[5]).try_into().unwrap();
        let mut crypt = GkCrypt::new(u64_of(&c[3]) as u8, &hk, &secret);
        let mut sender = AudioSender::new(ps5);
        sender.set_frame_index(start_index);
        for (fi, step) in c[6]
            .as_str()
            .unwrap()
            .split(' ')
            .filter(|t| !t.is_empty())
            .enumerate()
        {
            let (input, out) = step.split_once('>').unwrap();
            let r: Vec<&str> = out.split('.').collect();
            let opus = b64_opt(input);
            match sender.opus_data(&opus) {
                // A key position at the end of the range fails the seal: C logs it, sends
                // nothing and still advances the frame index.
                Some(mut pkt) => match seal_mic_packet(&mut pkt, ps5, &mut crypt, &mut key_pos) {
                    Ok(_) => {
                        assert_eq!(pkt, b64s(r[0]), "case {idx} frame {fi}");
                        packets += 1;
                    }
                    Err(_) => {
                        assert!(r[0].is_empty(), "case {idx} frame {fi}: C sent a packet");
                        seal_failed += 1;
                    }
                },
                None => {
                    assert!(r[0].is_empty(), "case {idx} frame {fi}: C sent a packet");
                    dropped += 1;
                }
            }
            assert_eq!(sender.frame_index().to_string(), r[1], "case {idx} frame {fi} index");
            assert_eq!(key_pos.to_string(), r[2], "case {idx} frame {fi} key pos");
        }
    }
    assert!(packets > 150, "{packets} packets");
    assert!(dropped > 5, "{dropped} dropped");
    eprintln!("mic vectors: {packets} packets, {dropped} dropped frames, {seal_failed} key overflows");
}
