//! PSN holepunch probe: signs in with a copied Rust-app data folder (read only), leases the first PS5
//! the account can play over PSN, then runs the holepunch steps the C++ app runs before the session:
//! create, create_offer, start, punch_hole(ctrl). Leaves the PSN session and the lease at the end.
//!
//! `psn-probe [--data-dir <dir>] [--duid <hex>] [--version <release>]`

use std::sync::Arc;
use std::time::{Duration, Instant};

use oviora_platform::{PlatformService, ServiceConfig};
use oviora_rp::psn::msg::hex_to_bytes;
use oviora_rp::psn::direct::DirectPsn;
use oviora_rp::psn::session::{HolepunchSession, PortType, Transport};

fn arg(name: &str) -> Option<String> {
    let a: Vec<String> = std::env::args().collect();
    a.iter().position(|x| x == name).and_then(|i| a.get(i + 1).cloned())
}

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(run());
}

async fn run() {
    let t0 = Instant::now();
    let log: oviora_rp::psn::session::LogFn = Arc::new(move |s: &str| println!("[{:7.2}] {s}", t0.elapsed().as_secs_f64()));
    let dir = arg("--data-dir").unwrap_or_else(|| r"E:\claude\Project-Oviora\06-test\rust\platform-canli".into());
    let mut cfg = ServiceConfig::new(std::path::Path::new(&dir));
    cfg.installed_version = arg("--version");
    cfg.read_only = true;
    cfg.messaging = false;
    cfg.update_checks = false;
    cfg.discord = false;
    let svc = PlatformService::start(cfg).expect("service");
    let mut consoles = Vec::new();
    for _ in 0..60 {
        let s = svc.snapshot();
        if let Some(a) = &s.account {
            // PSN-playable PS5s (own and shared): "available", host = the owner's user name
            consoles = a.available.clone();
            if !consoles.is_empty() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    log(&format!("signed in: {} console(s)", consoles.len()));
    for c in &consoles {
        let v = |k: &str| c.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
        log(&format!("  {} duid …{} state {}", v("name"), v("duid").chars().rev().take(6).collect::<String>(), c.as_object().map(|o| o.iter().filter(|(k, _)| !matches!(k.as_str(), "duid" | "name")).map(|(k, v)| format!("{k}={}", v.to_string().chars().take(24).collect::<String>())).collect::<Vec<_>>().join(" ")).unwrap_or_default()));
        log(&format!("    duid length {}", v("duid").len()));
    }
    // --fetch <file with addresses>: can the app's own client reach them?
    if let Some(file) = arg("--fetch") {
        let client = reqwest::Client::builder().timeout(Duration::from_secs(10)).redirect(reqwest::redirect::Policy::none()).build().unwrap();
        for url in std::fs::read_to_string(file).unwrap().lines() {
            match client.get(url).send().await {
                Ok(a) => log(&format!("fetch: {url} {}", a.status())),
                Err(e) => log(&format!("fetch: {url} {:?}", e.without_url())),
            }
        }
        return;
    }
    // --avatar: what the server says about the PSN picture (its host, never the whole address)
    if std::env::args().any(|a| a == "--avatar") {
        match svc.ask("avatar_psn", Default::default()).await {
            Ok(v) => {
                let url = v.get("url").and_then(|u| u.as_str()).unwrap_or_default().to_owned();
                let host = url.split('/').take(3).collect::<Vec<_>>().join("/");
                log(&format!("avatar: {host} …{} ({} letters)", &url[url.rfind('.').unwrap_or(0)..].chars().take(5).collect::<String>(), url.len()));
                let client = reqwest::Client::builder().timeout(Duration::from_secs(20)).redirect(reqwest::redirect::Policy::none()).build().unwrap();
                match client.get(&url).send().await {
                    Ok(a) => log(&format!("avatar: answer {} {:?}", a.status(), a.headers().get("content-type"))),
                    Err(e) => log(&format!("avatar: failed {:?}", e.without_url())),
                }
                if let Some(file) = arg("--url-file") {
                    std::fs::write(file, url).unwrap();
                }
            }
            Err(e) => log(&format!("avatar: refused: {e}")),
        }
        return;
    }
    let want = arg("--duid");
    let pick = consoles.iter().find(|c| {
        let duid = c.get("duid").and_then(|v| v.as_str()).unwrap_or("");
        let host = c.get("host").and_then(|v| v.as_str()).unwrap_or("");
        !duid.is_empty() && !host.is_empty() && want.as_deref().is_none_or(|w| duid.ends_with(w))
    });
    let Some(c) = pick else {
        log("no PS5 with a PSN duid on this account");
        return;
    };
    let host = c.get("host").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let duid = c.get("duid").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    log(&format!("leasing {} ({}…)", c.get("name").and_then(|v| v.as_str()).unwrap_or("?"), &duid[..8]));
    let lease = match svc.connect_to(&host, &duid).await {
        Ok(l) => l,
        Err(e) => {
            log(&format!("lease failed: {e}"));
            return;
        }
    };
    let transport = if lease.relay_sid.is_empty() {
        log("own PS5: direct PSN with the lease's token");
        Transport::Direct(DirectPsn::new(&lease.psn_token))
    } else {
        log("shared PS5: PSN through the Oviora relay");
        Transport::Relay(svc.psn_relay(&lease.relay_sid))
    };
    let mut duid_b = [0u8; 32];
    log(&format!("the lease's console id is {}", if lease.duid == duid { "the row's" } else { "another one than the row's" }));
    hex_to_bytes(&lease.duid, &mut duid_b);
    let mut hp = HolepunchSession::new(transport, log.clone());
    let r = async {
        log("create…");
        hp.create().await?;
        log(&format!("created (online id {})", hp.online_id));
        hp.create_offer().await?;
        log(&format!("offer ready (STUN increment {}, random {})", hp.stun_allocation_increment, hp.stun_random_allocation));
        hp.start(&duid_b).await?;
        log("console joined, customData1 received");
        hp.punch_hole(PortType::Ctrl).await?;
        log(&format!("CTRL HOLE PUNCHED: console {}:{}", hp.ps_ip, hp.ctrl_port));
        Ok::<(), oviora_rp::psn::session::HpError>(())
    }
    .await;
    if let Err(e) = r {
        log(&format!("FAILED: {e}"));
        hp.fini().await;
        svc.end_session().await;
        return;
    }
    // The session over PSN (RUDP regist, session request, ctrl, data hole, Senkusha, stream)
    use base64::Engine as _;
    let acc = base64::engine::general_purpose::STANDARD.decode(lease.account_id.as_bytes()).unwrap_or_default();
    let mut account = [0u8; 8];
    if acc.len() == 8 {
        account.copy_from_slice(&acc);
    } else {
        log("account id is not 8 bytes of base64");
    }
    let seconds: u64 = arg("--seconds").and_then(|s| s.parse().ok()).unwrap_or(15);
    let mut sp = oviora_rp::StreamProfile::default();
    sp.resolution = oviora_rp::Resolution::P720;
    let session = match oviora_rp::RemotePlaySession::connect_psn(hp, account, sp) {
        Ok(s) => s,
        Err(e) => {
            log(&format!("connect_psn: {e}"));
            svc.end_session().await;
            return;
        }
    };
    let (mut frames, mut audio) = (0u64, 0u64);
    let t_start = Instant::now();
    let mut stop_sent = false;
    loop {
        if !stop_sent && t_start.elapsed() > Duration::from_secs(seconds + 40) {
            session.send(oviora_rp::RpInput::Stop);
            stop_sent = true;
        }
        let ev = match session.events().recv_timeout(Duration::from_millis(200)) {
            Ok(e) => e,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => break,
        };
        match ev {
            oviora_rp::RpEvent::VideoFrame { width, height, keyframe, .. } => {
                frames += 1;
                if frames == 1 {
                    log(&format!("FIRST FRAME {width}x{height} key={keyframe}"));
                }
                if frames % 120 == 0 {
                    log(&format!("frames={frames} audio={audio}"));
                }
                if frames >= seconds * 60 && !stop_sent {
                    session.send(oviora_rp::RpInput::Stop);
                    stop_sent = true;
                }
            }
            oviora_rp::RpEvent::Audio { .. } | oviora_rp::RpEvent::AudioPacket(_) => audio += 1,
            oviora_rp::RpEvent::Haptics(_) | oviora_rp::RpEvent::ConnectionQuality { .. } => {}
            oviora_rp::RpEvent::Closed { reason, reason_str } => {
                log(&format!("closed: {reason:?} {}", reason_str.unwrap_or_default()));
                break;
            }
            other => log(&format!("{other:?}")),
        }
    }
    log(&format!("total frames={frames} audio={audio}"));
    drop(session);
    tokio::time::sleep(Duration::from_secs(4)).await;
    svc.end_session().await;
    log("done");
}
