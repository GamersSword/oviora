//! What a PS5 answers to different ways of asking for the ctrl login (nobody is signed in on it):
//! `login_probe <profile id> <case>...` with OVIORA_RP_PROFILES. No stream is started and no button is sent.
//! Cases: `plain`, `login` (type 0x5 at once), `relogin` (after the refusal), or `Header=value` changes of the request.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use oviora_proto::ctrl::{CtrlConfig, CtrlEvent, CtrlMachine, CtrlPhase};
use oviora_proto::rpcrypt::RpCrypt;
use oviora_proto::session::{build_did, decode_session_nonce, format_session_request};
use oviora_proto::types::{Codec, Target, VideoProfile};

fn head(s: &mut TcpStream) -> std::io::Result<String> {
    let (mut out, mut b) = (Vec::new(), [0u8]);
    while !out.ends_with(b"\r\n\r\n") && s.read(&mut b)? > 0 {
        out.push(b[0]);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn try_case(t: &oviora_rp::LanTarget, case: &str) -> std::io::Result<()> {
    let open = || -> std::io::Result<TcpStream> {
        let s = TcpStream::connect_timeout(&format!("{}:{}", t.host, t.ports.session).parse().unwrap(), Duration::from_secs(4))?;
        s.set_read_timeout(Some(Duration::from_secs(4)))?;
        Ok(s)
    };
    let mut s = open()?;
    s.write_all(&format_session_request(Target::Ps5_1, &t.host, t.ports.session, &t.regist_key).unwrap())?;
    let h = head(&mut s)?;
    // The PS5 serves one connection at a time
    drop(s);
    std::thread::sleep(Duration::from_millis(30));
    let field = |n: &str| h.lines().find_map(|l| l.strip_prefix(n).map(|v| v.trim().to_owned()));
    let Some(nonce) = field("RP-Nonce:") else {
        println!("  session refused: {:?}", field("RP-Application-Reason:"));
        return Ok(());
    };
    let crypt = RpCrypt::init_auth(Target::Ps5_1, &decode_session_nonce(&nonce).unwrap(), &t.morning).unwrap();
    let mut m = CtrlMachine::new(
        CtrlConfig {
            target: Target::Ps5_1,
            host: t.host.clone(),
            port: t.ports.session,
            regist_key: t.regist_key,
            did: build_did(&[0x5a; 16]),
            video_profile: VideoProfile { width: 1280, height: 720, max_fps: 30, bitrate: 4000, codec: Codec::H265 },
            video_profile_auto_downgrade: true,
            enable_keyboard: false,
            enable_dualsense: true,
            is_rudp: false,
        },
        crypt,
    );
    let mut req = String::from_utf8(m.start_http_upgrade()).unwrap();
    if let Some((name, value)) = case.split_once('=') {
        let at = req.find(&format!("{name}: ")).expect("header");
        let end = at + req[at..].find("\r\n").unwrap();
        req.replace_range(at..end, &format!("{name}: {value}"));
    }
    while m.poll_transmit().is_some() {}
    let mut s = open()?;
    s.write_all(req.as_bytes())?;
    s.set_read_timeout(Some(Duration::from_millis(100)))?;
    let (t0, mut asked, mut again) = (Instant::now(), false, false);
    let mut buf = [0u8; 4096];
    while t0.elapsed() < Duration::from_secs(4) {
        match s.read(&mut buf) {
            Ok(0) => {
                println!("  {:.2} closed by the PS5", t0.elapsed().as_secs_f32());
                break;
            }
            Ok(n) => {
                println!("  {:.2} {} bytes{}", t0.elapsed().as_secs_f32(), n, if n >= 8 && buf[0] == 0 { format!(", type {:#x}", u16::from_be_bytes([buf[4], buf[5]])) } else { String::new() });
                m.feed_bytes(&buf[..n], t0.elapsed().as_millis() as u64);
            }
            Err(_) => {}
        }
        if matches!(m.phase(), CtrlPhase::Running) && case == "login" && !asked {
            asked = true;
            let _ = m.queue_message(0x5, &[]);
            println!("  {:.2} login asked", t0.elapsed().as_secs_f32());
        }
        while let Some(e) = m.poll_event() {
            match e {
                CtrlEvent::SessionId { fallback, .. } => println!("  {:.2} SESSION ID (made up: {fallback})", t0.elapsed().as_secs_f32()),
                CtrlEvent::LoginResult(r) => {
                    println!("  {:.2} login result {r:?}", t0.elapsed().as_secs_f32());
                    if case == "relogin" && !again {
                        again = true;
                        let _ = m.queue_message(0x5, &[]);
                    }
                }
                CtrlEvent::LoginPinRequested { .. } => println!("  {:.2} PIN asked", t0.elapsed().as_secs_f32()),
                _ => {}
            }
        }
        while let Some(d) = m.poll_transmit() {
            s.write_all(&d)?;
        }
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = std::env::var_os("OVIORA_RP_PROFILES").expect("OVIORA_RP_PROFILES").into();
    let dir: std::path::PathBuf = dir;
    let all = oviora_rp::profile::load_all(&dir);
    let c = all.iter().find(|c| c.id == args[0]).expect("pairing");
    for case in &args[1..] {
        println!("== {case}");
        if let Err(e) = try_case(&c.lan_target(), case) {
            println!("  {e}");
        }
        std::thread::sleep(Duration::from_millis(2500));
    }
}
