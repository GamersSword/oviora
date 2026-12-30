//! Walks through the PS5's menus for the pictures of the guides: `ps5_gez <profile id> <folder>`.
//! Commands are read from `<folder>/komut.txt` as they are appended, one a line: `up down left right x o options ps
//! ` (one press each), `stop`, and any other name: the picture as `<folder>/<name>.png` (ffmpeg, 1920 x 1080).

use std::process::Command;
use std::time::{Duration, Instant};

use oviora_proto::feedback::{ProtocolControllerState, controller_buttons as B};
use oviora_rp::{Codec, RemotePlaySession, RpEvent, RpInput, StreamProfile, profile};

fn button(name: &str) -> Option<u32> {
    Some(match name {
        "x" => B::CROSS,
        "o" => B::MOON,
        "left" => B::DPAD_LEFT,
        "right" => B::DPAD_RIGHT,
        "up" => B::DPAD_UP,
        "down" => B::DPAD_DOWN,
        "options" => B::OPTIONS,
        "ps" => B::PS,
        _ => return None,
    })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = std::env::var_os("OVIORA_RP_PROFILES").expect("OVIORA_RP_PROFILES");
    let folder = std::path::PathBuf::from(&args[1]);
    let c = profile::load_all(std::path::Path::new(&dir)).into_iter().find(|c| c.id == args[0]).expect("pairing");
    let sp = StreamProfile { fps: 30, codec: Codec::H264, bitrate_kbps: 25_000, ..StreamProfile::default() };
    let s = RemotePlaySession::connect(c.lan_target(), sp).expect("connect");
    let (began, mut done, mut live) = (Instant::now(), 0usize, false);
    let mut held: Option<Instant> = None;
    let mut next = Instant::now();
    let mut config = Vec::new();
    let mut shot: Option<(String, Vec<u8>, u32)> = None;
    loop {
        match s.events().recv_timeout(Duration::from_millis(20)) {
            Ok(RpEvent::VideoConfig { data, .. }) => config = data,
            Ok(RpEvent::VideoFrame { data, keyframe, .. }) => {
                if let Some((name, video, frames)) = shot.as_mut()
                    && (keyframe || *frames > 0)
                {
                    if keyframe {
                        *video = config.clone();
                        *frames = 0;
                    }
                    video.extend_from_slice(&data);
                    *frames += 1;
                    // The frames after a key frame make it sharp
                    if *frames >= 45 {
                        let raw = folder.join("kare.h264");
                        std::fs::write(&raw, &*video).unwrap();
                        let ok = Command::new("ffmpeg")
                            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
                            .arg(&raw)
                            .args(["-update", "1"])
                            .arg(folder.join(format!("{name}.png")))
                            .status()
                            .is_ok_and(|x| x.success());
                        println!("[{:.1}] saved {name}: {ok}", began.elapsed().as_secs_f32());
                        shot = None;
                    }
                }
                if !live {
                    live = true;
                    println!("[{:.1}] picture", began.elapsed().as_secs_f32());
                }
            }
            Ok(RpEvent::Closed { reason, reason_str }) => {
                println!("closed {reason:?} {}", reason_str.unwrap_or_default());
                break;
            }
            Ok(RpEvent::Stage(st)) => println!("[{:.1}] {st:?}", began.elapsed().as_secs_f32()),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            _ => {}
        }
        if held.is_some_and(|t| t.elapsed() > Duration::from_millis(90)) {
            held = None;
            next = Instant::now() + Duration::from_millis(350);
            s.send(RpInput::Controller(ProtocolControllerState::default()));
        }
        if live && held.is_none() && shot.is_none() && Instant::now() >= next {
            let text = std::fs::read_to_string(folder.join("komut.txt")).unwrap_or_default();
            let Some(cmd) = text.lines().nth(done) else {
                next = Instant::now() + Duration::from_millis(100);
                continue;
            };
            done += 1;
            println!("[{:.1}] {cmd}", began.elapsed().as_secs_f32());
            if cmd == "stop" {
                s.send(RpInput::Stop);
            } else if let Some(buttons) = button(cmd.trim()) {
                s.send(RpInput::Controller(ProtocolControllerState { buttons, ..ProtocolControllerState::default() }));
                held = Some(Instant::now());
            } else if !cmd.trim().is_empty() {
                std::thread::sleep(Duration::from_millis(700));
                s.send(RpInput::RequestIdr);
                shot = Some((cmd.trim().to_owned(), Vec::new(), 0));
            }
        }
    }
    s.stop_and_join();
}
