//! Part 3 media golden vectors (`media_vectors.json`): frames split into units with FEC parity,
//! lost / duplicated / reordered, through the video receiver (frame processor, FEC recovery,
//! reference frame repair, corrupt frame / IDR requests); audio and haptics packets through the
//! audio receiver's jitter buffer. The traces were recorded from the C receivers.

mod p3common;

use oviora_proto::audio_receiver::{AudioHeader, AudioOutput, AudioReceiver};
use oviora_proto::congestion::PacketStats;
use oviora_proto::fec::fec_encode;
use oviora_proto::takion::TakionAvPacket;
use oviora_proto::types::{Codec, ProtoError};
use oviora_proto::video_receiver::{
    StreamVideoProfile, VideoFrameInfo, VideoReceiver, VideoReceiverHost,
};
use p3common::*;
use serde_json::Value;

fn media() -> Value {
    serde_json::from_str(include_str!("vectors/media_vectors.json")).unwrap()
}

/// Same unit layout as the C harness: 2-byte padding count + data, FEC parity after.
fn build_units(payload: &[u8], unit: usize, m: usize) -> (usize, Vec<u8>, Vec<usize>) {
    let chunk = unit - 2;
    let k = payload.len().div_ceil(chunk).max(1);
    let mut units = vec![0u8; (k + m) * unit];
    let mut sizes = vec![0usize; k + m];
    for i in 0..k {
        let off = i * chunk;
        let n = (payload.len() - off.min(payload.len())).min(chunk);
        let ds = n + 2;
        let pad = (unit - ds) as u16;
        units[i * unit..i * unit + 2].copy_from_slice(&pad.to_be_bytes());
        units[i * unit + 2..i * unit + 2 + n].copy_from_slice(&payload[off..off + n]);
        sizes[i] = ds;
    }
    if m > 0 {
        fec_encode(&mut units, unit, unit, k, m).unwrap();
    }
    for s in sizes.iter_mut().skip(k) {
        *s = unit;
    }
    (k, units, sizes)
}

struct Host {
    out: String,
    decisions: std::vec::IntoIter<bool>,
}

impl VideoReceiverHost for Host {
    fn send_corrupt_frame(&mut self, start: u16, end: u16) -> Result<(), ProtoError> {
        self.out.push_str(&format!("C{start}-{end} "));
        Ok(())
    }

    fn send_idr_request(&mut self) -> Result<(), ProtoError> {
        self.out.push_str("I ");
        Ok(())
    }

    fn video_config(&mut self, profile: &StreamVideoProfile) {
        self.out.push_str(&format!(
            "G{}x{}.{} ",
            profile.width,
            profile.height,
            hash_str(&profile.header)
        ));
    }

    fn video_frame(&mut self, frame: &[u8], info: &VideoFrameInfo) -> bool {
        let ok = self
            .decisions
            .next()
            .expect("more frames than in the C trace");
        self.out.push_str(&format!(
            "V{}.{}.{}.{}x{}.{}={} ",
            info.frame_index,
            info.frames_lost,
            u8::from(info.reference_recovered),
            info.width,
            info.height,
            hash_str(frame),
            u8::from(ok)
        ));
        ok
    }

    fn video_fec_failure(&mut self, frame_index: i32, idr_request_sent: bool) {
        self.out
            .push_str(&format!("F{frame_index}.{} ", u8::from(idr_request_sent)));
    }
}

#[test]
fn golden_video_receiver_traces() {
    let v = media();
    let mut frames_total = 0;
    for (idx, case) in v["video"].as_array().unwrap().iter().enumerate() {
        let codec = if u64_of(&case["h265"]) == 1 {
            Codec::H265
        } else {
            Codec::H264
        };
        let seed = u64::from_str_radix(case["seed"].as_str().unwrap(), 16).unwrap();
        let expected = case["trace"].as_str().unwrap();
        let decisions: Vec<bool> = expected
            .split(' ')
            .filter(|t| t.starts_with('V'))
            .map(|t| t.ends_with("=1"))
            .collect();
        let mut host = Host {
            out: String::new(),
            decisions: decisions.into_iter(),
        };
        let mut vr = VideoReceiver::new(codec, u64_of(&case["idr"]) == 1);
        let mut stats = PacketStats::new();
        let profiles: Vec<StreamVideoProfile> = case["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| StreamVideoProfile {
                width: u64_of(&p[0]) as u32,
                height: u64_of(&p[1]) as u32,
                header: b64(&p[2]),
            })
            .collect();
        vr.stream_info(profiles);

        let mut t: u64 = 10_000_000;
        let mut prev_frame: u16 = 0;
        for (fi, frame) in case["frames"].as_array().unwrap().iter().enumerate() {
            let f = frame.as_array().unwrap();
            let frame_index = u64_of(&f[0]) as u16;
            let adaptive = u64_of(&f[1]) as u8;
            let mut payload = b64(&f[2]);
            let filler = u64_of(&f[3]) as usize;
            let unit = u64_of(&f[4]) as usize;
            let m = u64_of(&f[5]) as usize;
            let mut fr = Rng::new(seed ^ (fi as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let mut fill = vec![0u8; filler];
            fr.fill(&mut fill);
            payload.extend_from_slice(&fill);
            let (k, units, sizes) = build_units(&payload, unit, m);

            host.out.push_str(&format!("#{frame_index} "));
            for tok in f[6].as_str().unwrap().split('.').filter(|s| !s.is_empty()) {
                let pkt = if tok == "s0" {
                    TakionAvPacket {
                        frame_index: prev_frame,
                        unit_index: 0,
                        units_in_frame_total: 2,
                        units_in_frame_fec: 1,
                        is_video: true,
                        adaptive_stream_index: adaptive,
                        data: vec![0, 0, 1, 2],
                        ..Default::default()
                    }
                } else {
                    let u: usize = tok.parse().unwrap();
                    TakionAvPacket {
                        frame_index,
                        unit_index: u as u16,
                        units_in_frame_total: (k + m) as u16,
                        units_in_frame_fec: m as u16,
                        is_video: true,
                        adaptive_stream_index: adaptive,
                        data: units[u * unit..u * unit + sizes[u]].to_vec(),
                        ..Default::default()
                    }
                };
                vr.av_packet(&pkt, Some(&mut stats), t / 1000, &mut host);
                if tok != "s0" {
                    t += 150;
                }
            }
            prev_frame = frame_index;
            t += 16_667;
            frames_total += 1;
        }
        let (rec, lost) = stats.get(false);
        host.out
            .push_str(&format!("S{rec}.{lost}.{}", vr.frames_lost_total()));
        assert_eq!(host.out, expected, "video trace {idx}");
    }
    assert!(frames_total > 500);
}

#[test]
fn golden_audio_receiver_traces() {
    let v = media();
    for (idx, case) in v["audio"].as_array().unwrap().iter().enumerate() {
        let haptics = u64_of(&case["haptics"]) == 1;
        let mut rng = Rng::new(u64::from_str_radix(case["seed"].as_str().unwrap(), 16).unwrap());
        let mut out = String::new();
        let mut ar = AudioReceiver::new();
        let mut stats = PacketStats::new();
        let header = AudioHeader {
            channels: 2,
            bits: 16,
            rate: 48000,
            frame_size: 480,
            unknown: 1,
        };
        let sink = |o: AudioOutput, out: &mut String| match o {
            AudioOutput::Header(h) => out.push_str(&format!(
                "h{}.{}.{}.{}.{} ",
                h.channels, h.bits, h.rate, h.frame_size, h.unknown
            )),
            AudioOutput::Frame(Some(b)) => out.push_str(&format!("A{} ", hash_str(&b))),
            AudioOutput::Frame(None) => out.push_str("A- "),
            AudioOutput::Haptics(b) => out.push_str(&format!("H{} ", hash_str(&b))),
        };
        {
            let mut outs = Vec::new();
            ar.stream_info(&header, &mut |o| outs.push(o));
            for o in outs {
                sink(o, &mut out);
            }
        }
        let mut n = 0;
        for tok in case["packets"]
            .as_str()
            .unwrap()
            .split(' ')
            .filter(|t| !t.is_empty())
        {
            let mut outs = Vec::new();
            if tok == "R" {
                ar.stream_info(&header, &mut |o| outs.push(o));
            } else {
                let p: Vec<u64> = tok.split('.').map(|x| x.parse().unwrap()).collect();
                let mut data = vec![0u8; p[4] as usize];
                rng.fill(&mut data);
                let pkt = TakionAvPacket {
                    codec: p[0] as u8,
                    frame_index: p[1] as u16,
                    units_in_frame_total: p[2] as u16,
                    units_in_frame_fec: p[3] as u16,
                    is_haptics: haptics,
                    data,
                    ..Default::default()
                };
                out.push_str(&format!("#{n} "));
                n += 1;
                ar.av_packet(
                    &pkt,
                    if haptics { None } else { Some(&mut stats) },
                    &mut |o| outs.push(o),
                );
            }
            for o in outs {
                sink(o, &mut out);
            }
        }
        let (rec, lost) = stats.get(false);
        out.push_str(&format!("S{rec}.{lost}.{}", ar.concealed_frames()));
        assert_eq!(out, case["trace"].as_str().unwrap(), "audio trace {idx}");
    }
}
