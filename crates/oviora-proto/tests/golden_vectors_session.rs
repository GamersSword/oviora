//! Part 4a: whole LAN sessions against the real C `session_thread_func`.
//!
//! The harness (`proto-harness/p4`) ran the unmodified session, ctrl, Senkusha, Takion, send
//! buffer, congestion and feedback threads as fibers in virtual time against a scripted console;
//! each trace holds every byte the console sent (with its time), every app action and everything
//! the C client sent, closed and reported. Here [`SessionMachine`] gets the same input at the same
//! microsecond and must send the same bytes on every connection at the same times and report the
//! same events and quit reason.

mod p3common;

use std::sync::{Arc, Mutex};

use oviora_proto::feedback::{ControllerTouch, ProtocolControllerState};
use oviora_proto::session_machine::{
    RpChannel, SessionConfig, SessionEvent, SessionIo, SessionMachine, SessionRandom,
};
use oviora_proto::stream_connection::StreamEvent;
use oviora_proto::takion::DisableAudioVideo;
use oviora_proto::types::{Codec, ProtoError, VideoProfile, base64_encode};
use oviora_proto::Ecdh;
use p3common::{b64, b64s, hash_str, u64_of};
use serde_json::Value;

fn splitmix(s: &mut u64) -> u64 {
    *s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *s;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The harness' `chiaki_random_32` / `chiaki_random_bytes_crypt` and its fixed ECDH key.
struct TraceRandom {
    s32: u64,
    sb: u64,
    ecdh_priv: Vec<u8>,
}

impl SessionRandom for TraceRandom {
    fn next_u32(&mut self) -> u32 {
        (splitmix(&mut self.s32) >> 32) as u32
    }

    fn fill_bytes(&mut self, out: &mut [u8]) {
        for chunk in out.chunks_mut(8) {
            let v = splitmix(&mut self.sb).to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }

    fn new_ecdh(&mut self) -> Result<Ecdh, ProtoError> {
        Ecdh::from_private_key(&self.ecdh_priv)
    }
}

fn channel_of(name: &str) -> RpChannel {
    let n = |s: &str| s[1..].parse::<u8>().unwrap();
    match name.as_bytes()[0] {
        b's' => RpChannel::SessionRequest(n(name)),
        b'c' => RpChannel::Ctrl(n(name)),
        b'k' => RpChannel::Senkusha,
        b't' => RpChannel::Stream,
        _ => panic!("unknown channel {name}"),
    }
}

fn arr16(v: &Value) -> [u8; 16] {
    b64(v).try_into().unwrap()
}

fn config_of(cfg: &Value) -> SessionConfig {
    SessionConfig {
        host: cfg["host"].as_str().unwrap().to_owned(),
        ps5: cfg["ps5"].as_bool().unwrap(),
        regist_key: arr16(&cfg["regist_key"]),
        morning: arr16(&cfg["morning"]),
        video_profile: VideoProfile {
            width: u64_of(&cfg["width"]) as u32,
            height: u64_of(&cfg["height"]) as u32,
            max_fps: u64_of(&cfg["fps"]) as u32,
            bitrate: u64_of(&cfg["bitrate"]) as u32,
            codec: Codec::from_raw(u64_of(&cfg["codec"]) as u32).unwrap(),
        },
        video_profile_auto_downgrade: cfg["auto_downgrade"].as_bool().unwrap(),
        enable_keyboard: cfg["keyboard"].as_bool().unwrap(),
        enable_dualsense: cfg["dualsense"].as_bool().unwrap(),
        packet_loss_max: cfg["loss_max"].as_f64().unwrap(),
        enable_idr_on_fec_failure: cfg["idr_on_fec"].as_bool().unwrap(),
        adaptive_resolution: cfg["adaptive"].as_bool().unwrap(),
        psn_port: None,
        disable_audio_video: DisableAudioVideo::None,
    }
}

fn pad_of(v: &Value) -> ProtocolControllerState {
    let a: Vec<f64> = v.as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect();
    let mut s = ProtocolControllerState::idle();
    s.buttons = a[0] as u32;
    s.l2_state = a[1] as u8;
    s.r2_state = a[2] as u8;
    s.left_x = a[3] as i16;
    s.left_y = a[4] as i16;
    s.right_x = a[5] as i16;
    s.right_y = a[6] as i16;
    s.touches[0] = ControllerTouch {
        id: a[7] as i8,
        x: a[8] as u16,
        y: a[9] as u16,
    };
    s.touches[1] = ControllerTouch {
        id: a[10] as i8,
        x: a[11] as u16,
        y: a[12] as u16,
    };
    s.gyro_x = a[13] as f32;
    s.gyro_y = a[14] as f32;
    s.gyro_z = a[15] as f32;
    s.accel_x = a[16] as f32;
    s.accel_y = a[17] as f32;
    s.accel_z = a[18] as f32;
    s.orient_x = a[19] as f32;
    s.orient_y = a[20] as f32;
    s.orient_z = a[21] as f32;
    s.orient_w = a[22] as f32;
    s
}

/// C's event strings (`harness_p4.c`); `None` for Rust-only events.
fn event_str(e: &SessionEvent) -> Option<String> {
    Some(match e {
        SessionEvent::LoginPinRequest { pin_incorrect } => format!("pin{}", u8::from(*pin_incorrect)),
        SessionEvent::DisplayRestricted(b) => format!("D{}", u8::from(*b)),
        SessionEvent::Quit { reason, reason_str } => {
            format!("Q{}|{}", *reason as i32, reason_str.clone().unwrap_or_default())
        }
        SessionEvent::Stream(s) => match s {
            StreamEvent::Connected => "conn".to_owned(),
            StreamEvent::Rumble {
                unknown,
                left,
                right,
            } => format!("R{unknown}.{left}.{right}"),
            StreamEvent::TriggerEffects {
                type_left,
                type_right,
                left,
                right,
            } => format!(
                "TE{type_left}.{type_right}.{}.{}",
                base64_encode(left),
                base64_encode(right)
            ),
            StreamEvent::MotionReset => "M".to_owned(),
            StreamEvent::HapticIntensity(v) => format!("HI{v}"),
            StreamEvent::TriggerIntensity(v) => format!("TI{v}"),
            StreamEvent::LedColor(c) => format!("L{}.{}.{}", c[0], c[1], c[2]),
            StreamEvent::PlayerIndex(p) => format!("P{p}"),
            StreamEvent::VideoConfig(p) => format!("G{}x{}.{}", p.width, p.height, hash_str(&p.header)),
            StreamEvent::VideoFrame { data, info } => format!(
                "V{}.{}.{}.{}x{}.{}",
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
            } => format!("F{frame_index}.{}", u8::from(*idr_request_sent)),
            StreamEvent::AudioHeader(h) => format!(
                "h{}.{}.{}.{}.{}",
                h.channels, h.bits, h.rate, h.frame_size, h.unknown
            ),
            StreamEvent::AudioFrame(Some(b)) => format!("A{}", hash_str(b)),
            StreamEvent::AudioFrame(None) => "A-".to_owned(),
            StreamEvent::HapticsFrame(b) => format!("H{}", hash_str(b)),
            StreamEvent::ConnectionQuality(_) | StreamEvent::Finished(_) => return None,
        },
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Tx {
    t: u64,
    ch: String,
    data: Option<Vec<u8>>, // None = close
}

fn tx_str(tx: &Tx) -> String {
    match &tx.data {
        None => format!("{} {} !", tx.t, tx.ch),
        Some(d) if d.len() > 96 => format!("{} {} {}", tx.t, tx.ch, hash_str(d)),
        Some(d) => format!("{} {} {}", tx.t, tx.ch, base64_encode(d)),
    }
}

struct Recorder {
    tx: Vec<Tx>,
    ev: Vec<(u64, String)>,
    quit: bool,
}

impl Recorder {
    fn pump(&mut self, m: &mut SessionMachine, now: u64) {
        while let Some(io) = m.poll_io() {
            match io {
                SessionIo::Open { .. } | SessionIo::PunchData | SessionIo::SwitchToStream => {}
                SessionIo::Send { channel, data } => {
                    let ch = channel.name();
                    if !channel.is_udp()
                        && let Some(last) = self.tx.last_mut()
                        && last.t == now
                        && last.ch == ch
                        && let Some(d) = last.data.as_mut()
                    {
                        // The harness joins TCP sends of one instant on one connection.
                        d.extend_from_slice(&data);
                        continue;
                    }
                    self.tx.push(Tx {
                        t: now,
                        ch,
                        data: Some(data),
                    });
                }
                SessionIo::Close { channel } => self.tx.push(Tx {
                    t: now,
                    ch: channel.name(),
                    data: None,
                }),
            }
        }
        while let Some(e) = m.poll_event() {
            if matches!(e, SessionEvent::Quit { .. }) {
                self.quit = true;
            }
            if let Some(s) = event_str(&e) {
                self.ev.push((now, s));
            }
        }
    }
}

enum Input<'a> {
    In(&'a Vec<Value>),
    Act(&'a Vec<Value>),
}

fn run_trace(trace: &Value) -> Result<(), String> {
    let name = trace["name"].as_str().unwrap();
    let rng = TraceRandom {
        s32: u64_of(&trace["seed32"]),
        sb: u64_of(&trace["seedb"]),
        ecdh_priv: b64(&trace["ecdh_priv"]),
    };
    let mut m = SessionMachine::new(config_of(&trace["cfg"]), Arc::new(Mutex::new(Box::new(rng))));
    let mut rec = Recorder {
        tx: Vec::new(),
        ev: Vec::new(),
        quit: false,
    };

    // Inbound items and app actions in time order (inbound first at equal times).
    let mut inputs: Vec<(u64, u8, usize, Input)> = Vec::new();
    for (i, it) in trace["in"].as_array().unwrap().iter().enumerate() {
        let a = it.as_array().unwrap();
        inputs.push((u64_of(&a[0]), 0, i, Input::In(a)));
    }
    for (i, it) in trace["act"].as_array().unwrap().iter().enumerate() {
        let a = it.as_array().unwrap();
        inputs.push((u64_of(&a[0]), 1, i, Input::Act(a)));
    }
    inputs.sort_by_key(|(t, k, i, _)| (*t, *k, *i));

    let start = u64_of(&trace["start_us"]);
    m.start(start);
    rec.pump(&mut m, start);
    let mut idx = 0;
    let end_us = u64_of(&trace["end_us"]);
    while !rec.quit {
        let next_in = inputs.get(idx).map(|x| x.0);
        let next_dl = m.next_deadline_us();
        let tick = match (next_dl, next_in) {
            (Some(d), Some(i)) => d <= i,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if tick {
            let d = next_dl.unwrap();
            if d > end_us + 60_000_000 {
                break;
            }
            m.on_tick(d);
            rec.pump(&mut m, d);
            continue;
        }
        let (t, _, _, input) = &inputs[idx];
        let t = *t;
        idx += 1;
        match input {
            Input::In(a) => {
                let ch = channel_of(a[1].as_str().unwrap());
                let data = b64s(a[3].as_str().unwrap());
                match a[2].as_str().unwrap() {
                    "c" => m.on_connected(ch, t),
                    "r" => m.on_connect_failed(ch, true, t),
                    "x" => m.on_tcp_closed(ch, t),
                    "d" if ch.is_udp() => m.on_udp_datagram(ch, &data, t),
                    "d" => m.on_tcp_data(ch, &data, t),
                    k => panic!("unknown inbound kind {k}"),
                }
            }
            Input::Act(a) => match a[1].as_str().unwrap() {
                "pad" => m.set_controller_state(pad_of(&a[2]), t),
                "idr" => m.request_idr(t),
                "loss" => m.set_downstream_loss_permille(u64_of(&a[2]) as i32),
                "stop" => m.stop(t),
                "pin" => m.set_login_pin(a[2].as_str().unwrap().as_bytes(), t),
                k => panic!("unknown action {k}"),
            },
        }
        rec.pump(&mut m, t);
    }

    // Compare per connection (the C threads interleave connections freely) and events in order.
    let expected_tx: Vec<Tx> = trace["tx"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| {
            let a = x.as_array().unwrap();
            let d = a[2].as_str().unwrap();
            Tx {
                t: u64_of(&a[0]),
                ch: a[1].as_str().unwrap().to_owned(),
                data: if d == "!" { None } else { Some(d.as_bytes().to_vec()) },
            }
        })
        .collect();
    let mut channels: Vec<String> = expected_tx.iter().map(|t| t.ch.clone()).collect();
    channels.extend(rec.tx.iter().map(|t| t.ch.clone()));
    channels.sort();
    channels.dedup();
    for ch in &channels {
        let exp: Vec<String> = expected_tx
            .iter()
            .filter(|t| &t.ch == ch)
            .map(|t| match &t.data {
                None => format!("{} {} !", t.t, t.ch),
                Some(d) => format!("{} {} {}", t.t, t.ch, String::from_utf8_lossy(d)),
            })
            .collect();
        let got: Vec<String> = rec.tx.iter().filter(|t| &t.ch == ch).map(tx_str).collect();
        if exp != got {
            let i = exp.iter().zip(&got).take_while(|(a, b)| a == b).count();
            return Err(format!(
                "{name}: channel {ch} differs at item {i} (expected {} items, got {})\n  expected: {:?}\n  got:      {:?}",
                exp.len(),
                got.len(),
                &exp[i.saturating_sub(1)..(i + 3).min(exp.len())],
                &got[i.saturating_sub(1)..(i + 3).min(got.len())]
            ));
        }
    }
    let exp_ev: Vec<String> = trace["ev"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| {
            let a = x.as_array().unwrap();
            format!("{} {}", u64_of(&a[0]), a[1].as_str().unwrap())
        })
        .collect();
    let got_ev: Vec<String> = rec.ev.iter().map(|(t, s)| format!("{t} {s}")).collect();
    if exp_ev != got_ev {
        let i = exp_ev.iter().zip(&got_ev).take_while(|(a, b)| a == b).count();
        return Err(format!(
            "{name}: events differ at {i} (expected {}, got {})\n  expected: {:?}\n  got:      {:?}",
            exp_ev.len(),
            got_ev.len(),
            &exp_ev[i.saturating_sub(1)..(i + 3).min(exp_ev.len())],
            &got_ev[i.saturating_sub(1)..(i + 3).min(got_ev.len())]
        ));
    }
    // Senkusha / ctrl results the stream connection used.
    let info = &trace["info"];
    if rec.ev.iter().any(|(_, s)| s == "conn") {
        let (mtu_in, mtu_out, rtt) = m.network_probe();
        let got = (mtu_in as u64, mtu_out as u64, rtt);
        let exp = (u64_of(&info["mtu_in"]), u64_of(&info["mtu_out"]), u64_of(&info["rtt_us"]));
        if got != exp {
            return Err(format!("{name}: senkusha result {got:?} != {exp:?}"));
        }
        if m.session_id().unwrap_or_default() != info["session_id"].as_str().unwrap() {
            return Err(format!("{name}: session id differs"));
        }
    }
    Ok(())
}

#[test]
fn golden_session_traces() {
    let text = include_str!("vectors/session_trace_vectors.json");
    let v: Value = serde_json::from_str(text).unwrap();
    let only = std::env::var("SESSION_TRACE").ok();
    let mut failures = Vec::new();
    let mut ran = 0;
    for trace in v["traces"].as_array().unwrap() {
        let name = trace["name"].as_str().unwrap();
        if only.as_deref().is_some_and(|o| o != name) {
            continue;
        }
        ran += 1;
        if let Err(e) = run_trace(trace) {
            failures.push(e);
        }
    }
    assert!(ran > 0);
    assert!(
        failures.is_empty(),
        "{} of {ran} session traces differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
