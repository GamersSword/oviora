//! LAN session probe with one of Oviora's saved pairings.
//!
//! `rp-probe list` prints the pairings; `rp-probe <profile id or host> [seconds] [--out video.h265]
//! [--wav audio.raw] [--res 720] [--fps 30] [--h264]` connects, prints every stage and a summary
//! each second, writes the access units (Annex-B) and PCM if asked, then stops and prints the quit
//! reason. Keys are never printed.

use std::io::Write;
use std::time::{Duration, Instant};

use oviora_rp::{Codec, RemotePlaySession, Resolution, RpEvent, RpInput, StreamProfile, profile};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = std::env::var_os("OVIORA_RP_PROFILES")
        .map(Into::into)
        .or_else(profile::default_dir)
        .expect("LOCALAPPDATA");
    let consoles = profile::load_all(&dir);
    if args.is_empty() || args[0] == "list" {
        println!("{} pairing(s) in {}", consoles.len(), dir.display());
        for c in &consoles {
            println!(
                "  {}  host={}  console={}  {}x{}@{} {} kbps",
                c.id, c.host, c.console_id, c.video.width, c.video.height, c.video.fps, c.video.bitrate_kbps
            );
        }
        return;
    }
    let want = &args[0];
    let Some(console) = consoles.iter().find(|c| &c.id == want || &c.host == want) else {
        eprintln!("no pairing {want}");
        std::process::exit(2);
    };
    let seconds: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(20);
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let mut out = opt("--out").map(|p| std::fs::File::create(p).expect("--out"));
    let mut wav = opt("--wav").map(|p| std::fs::File::create(p).expect("--wav"));
    let mut sp = StreamProfile::default();
    if let Some(r) = opt("--res") {
        sp.resolution = match r.as_str() {
            "360" => Resolution::P360,
            "540" => Resolution::P540,
            "720" => Resolution::P720,
            _ => Resolution::P1080,
        };
    }
    if let Some(f) = opt("--fps") {
        sp.fps = f.parse().unwrap_or(60);
    }
    if args.iter().any(|a| a == "--h264") {
        sp.codec = Codec::H264;
    }
    println!("connecting to {} ({}) {:?}", console.host, console.id, sp);
    let t0 = Instant::now();
    let session = RemotePlaySession::connect(console.lan_target(), sp).expect("connect");
    let (mut frames, mut keyframes, mut lost, mut bytes, mut audio, mut last_print) = (0u64, 0u64, 0i64, 0u64, 0u64, 0u64);
    let mut stop_sent = false;
    let mut first_frame: Option<Duration> = None;
    loop {
        if !stop_sent && t0.elapsed() >= Duration::from_secs(seconds) {
            println!("[{:6.2}] stop", t0.elapsed().as_secs_f64());
            session.send(RpInput::Stop);
            stop_sent = true;
        }
        let ev = match session.events().recv_timeout(Duration::from_millis(200)) {
            Ok(ev) => ev,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => break,
        };
        let t = t0.elapsed().as_secs_f64();
        match ev {
            RpEvent::VideoFrame { data, keyframe, frames_lost, width, height, .. } => {
                frames += 1;
                keyframes += u64::from(keyframe);
                lost += i64::from(frames_lost);
                bytes += data.len() as u64;
                if first_frame.is_none() {
                    first_frame = Some(t0.elapsed());
                    println!("[{t:6.2}] first frame {width}x{height} keyframe={keyframe}");
                }
                if let Some(f) = out.as_mut() {
                    let _ = f.write_all(&data);
                }
            }
            RpEvent::VideoConfig { codec, width, height, data } => {
                println!("[{t:6.2}] video config {codec:?} {width}x{height} ({} bytes)", data.len());
                if let Some(f) = out.as_mut() {
                    let _ = f.write_all(&data);
                }
            }
            RpEvent::Audio { pcm, .. } => {
                audio += 1;
                if let Some(f) = wav.as_mut() {
                    let b: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
                    let _ = f.write_all(&b);
                }
            }
            RpEvent::AudioPacket(_) => audio += 1,
            RpEvent::Haptics(_) | RpEvent::ConnectionQuality { .. } => {}
            RpEvent::Closed { reason, reason_str } => {
                println!("[{t:6.2}] closed: {reason:?} {}", reason_str.unwrap_or_default());
                break;
            }
            other => println!("[{t:6.2}] {other:?}"),
        }
        let s = t0.elapsed().as_secs();
        if s > last_print && frames > 0 {
            last_print = s;
            println!(
                "[{s:4}s] frames={frames} key={keyframes} lost={lost} video={:.2} Mbit/s audio_frames={audio}",
                bytes as f64 * 8.0 / 1e6 / first_frame.map_or(1.0, |f| (t0.elapsed() - f).as_secs_f64().max(0.001))
            );
        }
    }
    println!("total: frames={frames} key={keyframes} lost={lost} bytes={bytes} audio_frames={audio}");
    session.stop_and_join();
}
