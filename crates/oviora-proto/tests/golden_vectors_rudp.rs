//! Part 5: PSN RUDP against the real C `rudp.c` / `rudpsendbuffer.c`.
//!
//! The harness (`proto-harness/p5-rudp`) ran the unmodified C files on the part 4 virtual-time fiber
//! simulation (fake UDP socket and clock, the resend thread as a fiber) against a scripted console,
//! with ctrl.c's RUDP receive branch transcribed as the ctrl loop. Each trace holds every datagram
//! the console sent (with its microsecond), every app action, every result and every datagram the C
//! client sent. [`Rudp`] gets the same input at the same microsecond and must send the same bytes at
//! the same times and report the same results. Codec vectors cover parsing and every builder.

use oviora_proto::rudp::{
    PsnHttpResponse, Rudp, RudpError, RudpEvent, RudpExpect, RudpFrame, RudpRequest, RudpSend,
    build_ack_message, build_cookie_message, build_ctrl_message, build_init_message,
    build_session_message, build_switch_to_stream_message, parse_message, psn_http_response,
};
use serde_json::{Value, json};

fn vectors() -> Value {
    let s = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/rudp_vectors.json"))
        .expect("rudp_vectors.json");
    serde_json::from_str(&s).expect("json")
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

fn to_hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn u(v: &Value) -> u64 {
    v.as_u64().unwrap()
}

fn frame_json(f: &RudpFrame) -> Value {
    json!({
        "size": f.size, "type": f.packet_type, "subtype": f.subtype, "rc": f.remote_counter,
        "data": to_hex(&f.data),
    })
}

fn err_code(r: Result<(), RudpError>) -> i32 {
    match r {
        Ok(()) => 0,
        Err(e) => e.chiaki_code(),
    }
}

#[test]
fn rudp_parse_vectors() {
    let v = vectors();
    let list = v["parse"].as_array().unwrap();
    assert!(list.len() >= 400);
    for (i, c) in list.iter().enumerate() {
        let frames = parse_message(&hex(c["in"].as_str().unwrap())).expect("parse");
        let got: Vec<Value> = frames.iter().map(frame_json).collect();
        assert_eq!(Value::Array(got), c["frames"], "parse vector {i}");
    }
}

#[test]
fn rudp_build_vectors() {
    let v = vectors();
    let list = v["build"].as_array().unwrap();
    assert!(list.len() >= 120);
    for (i, c) in list.iter().enumerate() {
        let counter = u(&c["counter"]) as u16;
        let header = u(&c["header"]) as u32;
        let buf = c.get("buf").map(|b| hex(b.as_str().unwrap())).unwrap_or_default();
        let rc = c.get("rc").map(|r| u(r) as u16).unwrap_or(0);
        let kind = c["kind"].as_str().unwrap();
        let r: Result<Vec<u8>, RudpError> = match kind {
            "init" => Ok(build_init_message(counter, header)),
            "cookie" => build_cookie_message(counter, header, &buf),
            "session" => build_session_message(counter, rc, &buf),
            "ack" => Ok(build_ack_message(counter, rc)),
            "ctrl" => build_ctrl_message(counter, &buf),
            "switch" => {
                let rand: [u8; 16] = hex(c["rand"].as_str().unwrap()).try_into().unwrap();
                Ok(build_switch_to_stream_message(counter, &rand))
            }
            k => panic!("kind {k}"),
        };
        let err = match &r {
            Ok(_) => 0,
            Err(e) => e.chiaki_code(),
        };
        assert_eq!(i64::from(err), c["err"].as_i64().unwrap(), "build {i} {kind} err");
        let out = r.ok().map(|d| to_hex(&d));
        assert_eq!(out.as_deref(), c["out"].as_str(), "build {i} {kind}");
        let after = if err == 0 && kind != "ack" { counter.wrapping_add(1) } else { counter };
        assert_eq!(u64::from(after), u(&c["counter_after"]), "build {i} counter");
    }
}

#[derive(Default)]
struct Replay {
    rudp: Option<Rudp>,
    http_rc: Option<u16>,
    tx: Vec<Value>,
    events: Vec<Value>,
}

impl Replay {
    fn rudp(&mut self) -> &mut Rudp {
        self.rudp.as_mut().unwrap()
    }

    fn collect(&mut self, t: u64) {
        let Some(r) = self.rudp.as_mut() else { return };
        while let Some(d) = r.poll_transmit() {
            self.tx.push(json!({ "t": t, "d": to_hex(&d) }));
        }
        while let Some(e) = r.poll_event() {
            let ev = match e {
                RudpEvent::RequestDone(res) => match self.http_rc.take() {
                    Some(rc) => match res {
                        Ok(f) => match psn_http_response(&f, 512) {
                            Ok(PsnHttpResponse { received, header_size, remote_counter }) => json!({
                                "t": t, "ev": "http", "err": 0, "rc": remote_counter,
                                "header_size": header_size, "received": to_hex(&received),
                            }),
                            Err(e) => {
                                let rc = if e == RudpError::BufTooSmall { rc } else { f.remote_counter };
                                json!({ "t": t, "ev": "http", "err": e.chiaki_code(), "rc": rc })
                            }
                        },
                        Err(e) => json!({ "t": t, "ev": "http", "err": e.chiaki_code(), "rc": rc }),
                    },
                    None => match res {
                        Ok(f) => json!({ "t": t, "ev": "req", "err": 0, "frame": frame_json(&f) }),
                        Err(e) => json!({ "t": t, "ev": "req", "err": e.chiaki_code() }),
                    },
                },
                RudpEvent::CtrlData(b) => json!({ "t": t, "ev": "ctrl", "bytes": to_hex(&b) }),
                RudpEvent::Finish => json!({ "t": t, "ev": "finish" }),
                RudpEvent::CtrlRecvFailed => json!({ "t": t, "ev": "ctrl_failed", "why": "recv" }),
                RudpEvent::ResendGaveUp { seq_num } => json!({ "t": t, "ev": "gaveup", "seq": seq_num }),
            };
            self.events.push(ev);
        }
    }

    fn action(&mut self, a: &Value) {
        let t = u(&a["t"]);
        self.collect(t);
        let buf = a.get("buf").map(|b| hex(b.as_str().unwrap())).unwrap_or_default();
        let rc = a.get("rc").map(|r| u(r) as u16).unwrap_or(0);
        match a["op"].as_str().unwrap() {
            op @ ("init" | "reset") => {
                let (r1, r2) = (u(&a["r1"]) as u32, u(&a["r2"]) as u32);
                if op == "init" {
                    self.rudp = Some(Rudp::new(r1, r2));
                } else {
                    self.rudp().reset_counter_header(r1, r2);
                }
                assert_eq!(u64::from(self.rudp().local_counter()), u(&a["counter"]));
                assert_eq!(u64::from(self.rudp().header()), u(&a["header"]));
            }
            "request" => {
                let send = match a["send"].as_str().unwrap() {
                    "init" => RudpSend::Init,
                    "cookie" => RudpSend::Cookie(buf),
                    "session" => RudpSend::Session { remote_counter: rc, payload: buf },
                    "ack" => RudpSend::Ack { remote_counter: rc },
                    s => panic!("send {s}"),
                };
                let expect = match a["expect"].as_str().unwrap() {
                    "init_response" => RudpExpect::InitResponse,
                    "cookie_response" => RudpExpect::CookieResponse,
                    "ctrl" => RudpExpect::CtrlMessage,
                    "finish" => RudpExpect::Finish,
                    s => panic!("expect {s}"),
                };
                let req = RudpRequest {
                    send,
                    expect,
                    min_data_size: u(&a["min"]) as usize,
                    tries: u(&a["tries"]) as usize,
                };
                self.rudp().start_request(req, t).unwrap();
            }
            "http" => {
                self.http_rc = Some(rc);
                self.rudp().start_request(RudpRequest::session(rc, buf), t).unwrap();
            }
            "ack" => self.rudp().send_ack(rc),
            "ack_packet" => {
                let c = u(&a["counter"]) as u16;
                self.rudp().ack_packet(c);
            }
            "ctrl_start" => self.rudp().start_ctrl(t),
            "ctrl_send" => {
                let r = self.rudp().send_ctrl_message(&buf, t);
                // the C ctrl loop reports the send before it reads again
                self.collect_tx_only(t);
                if r == Err(RudpError::Disconnected) {
                    // the C ctrl thread has ended: the queued message is never sent
                    return;
                }
                self.events.push(json!({ "t": t, "ev": "send_ctrl", "err": err_code(r) }));
            }
            "switch" => {
                let rand: [u8; 16] = hex(a["rand"].as_str().unwrap()).try_into().unwrap();
                let r = self.rudp().send_switch_to_stream_connection(&rand, t);
                self.events.push(json!({ "t": t, "ev": "switch", "err": err_code(r) }));
            }
            "check" => {
                let r = self.rudp();
                let sb: Vec<Value> = r.send_buffer().packets().iter().map(|p| json!([p.seq_num, p.tries])).collect();
                let counter = r.local_counter();
                self.events.push(json!({ "t": t, "ev": "state", "counter": counter, "sendbuf": sb }));
            }
            "stop" => {
                self.rudp().stop_ctrl();
                self.rudp().close();
            }
            op => panic!("op {op}"),
        }
        self.collect(t);
    }

    fn collect_tx_only(&mut self, t: u64) {
        let r = self.rudp.as_mut().unwrap();
        while let Some(d) = r.poll_transmit() {
            self.tx.push(json!({ "t": t, "d": to_hex(&d) }));
        }
    }
}

fn run_trace(tr: &Value) {
    let name = tr["name"].as_str().unwrap();
    let actions = tr["actions"].as_array().unwrap();
    let inbound = tr["inbound"].as_array().unwrap();
    let mut rp = Replay::default();
    let (mut ai, mut ii) = (0, 0);
    loop {
        let ta = actions.get(ai).map(|a| u(&a["t"]));
        let tin = inbound.get(ii).map(|a| u(&a["t"]));
        let tto = rp.rudp.as_ref().and_then(Rudp::poll_timeout);
        let tnet = match (tin, tto) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        match (tnet, ta) {
            (Some(n), a) if a.is_none_or(|a| n <= a) => {
                if tin == Some(n) {
                    assert_ne!(tto, Some(n), "{name}: datagram and timeout at the same time");
                    let d = hex(inbound[ii]["d"].as_str().unwrap());
                    ii += 1;
                    if let Some(r) = rp.rudp.as_mut() {
                        r.handle_datagram(&d, n);
                    }
                } else {
                    rp.rudp().handle_timeout(n);
                }
                rp.collect(n);
            }
            (_, Some(_)) => {
                rp.action(&actions[ai]);
                ai += 1;
            }
            (None, None) => break,
            _ => unreachable!(),
        }
    }
    let want_tx = tr["tx"].as_array().unwrap();
    for (i, (g, w)) in rp.tx.iter().zip(want_tx.iter()).enumerate() {
        assert_eq!(g, w, "{name}: datagram {i}");
    }
    assert_eq!(rp.tx.len(), want_tx.len(), "{name}: datagram count");
    let want_ev = tr["events"].as_array().unwrap();
    for (i, (g, w)) in rp.events.iter().zip(want_ev.iter()).enumerate() {
        assert_eq!(g, w, "{name}: event {i}");
    }
    assert_eq!(rp.events.len(), want_ev.len(), "{name}: event count");
}

#[test]
fn rudp_traces() {
    let v = vectors();
    let traces = v["traces"].as_array().unwrap();
    assert_eq!(traces.len(), 6);
    for tr in traces {
        run_trace(tr);
    }
}

#[test]
fn rudp_init_cookie_helper() {
    let f = RudpFrame { size: 0xC012, packet_type: 0xD000, subtype: 0xD0, data: (0..10).collect(), remote_counter: 2 };
    assert_eq!(oviora_proto::rudp::init_response_cookie(&f).unwrap(), vec![8, 9]);
}
