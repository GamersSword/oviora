//! "Oyna" for a PS5 on this network: the Rust session (oviora-rp) with one of the installed app's
//! pairings, its pictures and sound pushed into the engine (`oviora_engine_stream_*`), the engine's
//! IDR requests sent back. One session at a time.

use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use oviora_input::ControllerInput;
use windows_sys::Win32::UI::WindowsAndMessaging::{GA_ROOTOWNER, GetAncestor, GetForegroundWindow};

use oviora_rp::{
    Codec as RpCodec, QuitReason, RemotePlaySession, Resolution, RpEvent, RpInput, RpSender, SessionStage,
    StreamProfile, profile,
};


use crate::engine::{self, EngineError, EngineHandle, SampleKind};

/// The running session's input (stop, IDR, later the controller), with its number.
static CURRENT: Mutex<Option<(u64, RpSender)>> = Mutex::new(None);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// The main window: the controller only drives the console while Oviora is in front.
static MAIN_WINDOW: AtomicIsize = AtomicIsize::new(0);
/// Feedback events (rumble, triggers, lights, haptics) for the controller thread.
static FEEDBACK: OnceLock<Mutex<Sender<Option<RpEvent>>>> = OnceLock::new();

pub fn set_main_window(hwnd: isize) {
    MAIN_WINDOW.store(hwnd, Ordering::Relaxed);
}

fn focused() -> bool {
    let main = MAIN_WINDOW.load(Ordering::Relaxed);
    // SAFETY: plain window queries; a stale handle only compares unequal
    main != 0 && unsafe { GetAncestor(GetForegroundWindow(), GA_ROOTOWNER) } as isize == main
}

/// The controller thread (SDL wants one thread for its gamepads): started with the first session,
/// it reads the pad every 4 ms like the C++ input loop and sends the state to the running session.
fn controller_thread() -> &'static Mutex<Sender<Option<RpEvent>>> {
    FEEDBACK.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = std::thread::Builder::new().name("oviora-kumanda".into()).spawn(move || controller_loop(rx));
        Mutex::new(tx)
    })
}

fn controller_loop(feedback: Receiver<Option<RpEvent>>) {
    let mut pad = ControllerInput::new();
    pad.start(0);
    let mut streaming = false;
    let mut next = Instant::now();
    loop {
        let focus = focused();
        // Feedback first (None: the session ended, let go of the effects)
        loop {
            match feedback.try_recv() {
                Ok(Some(ev)) => {
                    pad.apply_feedback(&ev, focus);
                }
                Ok(None) => pad.release_effects(),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        let sender = CURRENT.lock().unwrap().as_ref().map(|(_, s)| s.clone());
        let state = pad.poll_protocol(focus);
        match sender {
            Some(s) => {
                streaming = true;
                s.send(RpInput::Controller(state));
            }
            None if streaming => {
                streaming = false;
                pad.release_effects();
            }
            None => {}
        }
        // 4 ms while streaming; idle the pad scan otherwise
        next += Duration::from_millis(if streaming { 4 } else { 50 });
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
}

fn send_feedback(ev: Option<RpEvent>) {
    if let Some(tx) = FEEDBACK.get() {
        let _ = tx.lock().unwrap().send(ev);
    }
}

/// The engine asked for a key frame (decoder recovery).
pub fn request_idr() {
    if let Some((_, s)) = CURRENT.lock().unwrap().as_ref() {
        s.send(RpInput::RequestIdr);
    }
}

/// Ctrl+O → "Dinlenmeye al": the console goes into rest mode (the stream then ends).
pub fn goto_bed() {
    if let Some((_, s)) = CURRENT.lock().unwrap().as_ref() {
        s.send(RpInput::GotoBed);
    }
}

/// Ctrl+O → "Ek süre iste": asks the PS5's owner for more time (the lease's session on the server).
pub fn ask_more_time(status: StatusFn) {
    let Some((svc, rt)) = PLATFORM.lock().unwrap().clone() else {
        status("Sunucuya bağlı değil".into(), true);
        return;
    };
    rt.spawn(async move {
        match svc.ask_more_time().await {
            Ok(()) => status("Ek süre istendi".into(), false),
            Err(e) => status(format!("Ek süre istenemedi: {e}"), true),
        }
    });
}

/// Ends the running session (the window closed, the user left the stream).
pub fn stop() {
    cancel_psn();
    if let Some((_, s)) = CURRENT.lock().unwrap().take() {
        s.send(RpInput::Stop);
    }
}

// mic: begin
/// The session the console was told about the microphone in (`MicConnect` goes once per session).
static MIC_CONNECTED: AtomicU64 = AtomicU64::new(0);

/// The running session's number, if any.
fn current_id() -> Option<u64> {
    CURRENT.lock().unwrap().as_ref().map(|(id, _)| *id)
}

/// Whether the microphone goes to the running session now.
pub fn mic_on() -> bool {
    current_id().is_some_and(crate::mic::running_for)
}

/// Ctrl+O → Mikrofon: switches the computer's microphone to the PS5 on or off (`device` is the
/// "micDevice" setting, "" = Windows' default). On: the capture opens first, then the console is
/// told (connect once per session, then "unmute"); off: "mute", then the capture closes.
pub fn set_mic(on: bool, device: &str) -> Result<(), String> {
    let id = current_id().ok_or("Yayın yok")?;
    if on {
        // CURRENT is not held here: the capture thread takes it for every frame
        crate::mic::start(id, device.to_owned())?;
        if let Some((cur, s)) = CURRENT.lock().unwrap().as_ref()
            && *cur == id
        {
            if MIC_CONNECTED.swap(id, Ordering::SeqCst) != id {
                s.send(RpInput::MicConnect);
            }
            s.send(RpInput::MicToggle(true));
        }
    } else {
        if let Some((cur, s)) = CURRENT.lock().unwrap().as_ref()
            && *cur == id
        {
            s.send(RpInput::MicToggle(false));
        }
        crate::mic::stop();
    }
    Ok(())
}

/// One 40-byte Opus microphone frame for session `id`; false when that session is gone (the
/// capture then ends).
pub fn push_mic_opus(id: u64, frame: Vec<u8>) -> bool {
    match CURRENT.lock().unwrap().as_ref() {
        Some((cur, s)) if *cur == id => {
            s.send(RpInput::MicOpus(frame));
            true
        }
        _ => false,
    }
}
// mic: end

/// What the stream page shows while connecting and after the end.
pub type StatusFn = Box<dyn Fn(String, bool) + Send + Sync>;

/// The stream the settings ask for (Ayarlar → Yayın: home and internet apart), as session profile
/// and engine description.
fn chosen_stream(internet: bool) -> (StreamProfile, engine::StreamDesc) {
    let st = crate::prefs::stream_settings(internet);
    let (resolution, width, height) = match st.resolution_height {
        0..=540 => (Resolution::P540, 960, 540),
        541..=720 => (Resolution::P720, 1280, 720),
        _ => (Resolution::P1080, 1920, 1080),
    };
    let codec = if st.hdr { RpCodec::H265Hdr } else if st.codec_h265 { RpCodec::H265 } else { RpCodec::H264 };
    let fps = if st.fps <= 30 { 30 } else { 60 };
    let bitrate_kbps = st.bitrate_kbps.clamp(1000, 100_000);
    let sp = StreamProfile { resolution, fps, bitrate_kbps, codec, ..StreamProfile::default() };
    let desc = engine::StreamDesc {
        codec: match codec {
            RpCodec::H264 => engine::Codec::H264,
            RpCodec::H265 => engine::Codec::H265,
            RpCodec::H265Hdr => engine::Codec::H265Hdr,
        },
        width,
        height,
        fps,
        bitrate_kbps,
        decode: engine::Decode::Auto,
        smoothing: false,
        high_quality_sampling: true,
    };
    (sp, desc)
}

/// Connects to the PS5 at `address` with the pairing the installed app saved for it.
pub fn start_lan(engine: EngineHandle, address: &str, status: StatusFn) -> Result<(), String> {
    stop();
    // The Rust app's own pairings first, then the installed app's (read only)
    let mut consoles = Vec::new();
    for dir in [crate::pair::own_dir(), profile::default_dir()].into_iter().flatten() {
        consoles.extend(profile::load_all(&dir));
    }
    let console = consoles
        .iter()
        .find(|c| c.host == address)
        .ok_or_else(|| "Bu PS5 için kayıtlı eşleştirme yok (önce Oviora'da kaydet)".to_owned())?;
    let (sp, desc) = chosen_stream(false);
    engine.open_stream(&desc).map_err(|e| format!("motor akışı açamadı: {e}"))?;
    let session = RemotePlaySession::connect(console.lan_target(), sp).map_err(|e| e.to_string())?;
    controller_thread();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    *CURRENT.lock().unwrap() = Some((id, session.sender()));
    std::thread::Builder::new()
        .name("oviora-stream".into())
        .spawn(move || pump(id, session, engine, status))
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn stage_text(s: SessionStage) -> Option<&'static str> {
    Some(match s {
        SessionStage::SessionRequest => "PS5'e bağlanılıyor…",
        SessionStage::Ctrl => "Oturum açılıyor…",
        SessionStage::LoginPin => "PS5 giriş PIN'i istiyor",
        SessionStage::Senkusha => "Bağlantı ölçülüyor…",
        SessionStage::StreamConnect => "Yayın başlatılıyor…",
        SessionStage::Streaming => return None,
        SessionStage::Finished => return None,
    })
}

/// A key frame the engine could not take yet (decoder still attaching): pushed again first.
struct Held {
    data: Vec<u8>,
    width: u32,
    height: u32,
    frame_index: u16,
}

fn pump(id: u64, session: RemotePlaySession, engine: EngineHandle, status: StatusFn) {
    let mut held: Option<Held> = None;
    let mut rtt_ms = -1.0;
    for ev in session.events().iter() {
        match ev {
            RpEvent::Stage(s) => {
                psn_log(&format!("stage {s:?}"));
                if let Some(t) = stage_text(s) {
                    status(t.to_owned(), false);
                }
            }
            RpEvent::NetworkProbe { rtt_us, .. } => {
                psn_log(&format!("network probe rtt {rtt_us} us"));
                rtt_ms = rtt_us as f64 / 1000.0;
            }
            RpEvent::Connected => {
                let _ = engine.stream_connected();
                // Ayarlar → Ses → "Yayın başlarken mikrofon açık"
                let (start, device) = crate::prefs::mic_settings();
                if start && let Err(e) = set_mic(true, &device) {
                    psn_log(&format!("mikrofon: {e}"));
                }
                status(String::new(), false);
            }
            RpEvent::VideoConfig { width, height, data, .. } => {
                let _ = engine.push_video(&data, SampleKind::CodecConfig, width, height, 0, 0, 0);
            }
            RpEvent::VideoFrame { data, frame_index, frames_lost, reference_recovered, keyframe, width, height } => {
                if let Some(h) = held.take()
                    && engine.push_video(&h.data, SampleKind::AccessUnit, h.width, h.height, 0, engine::VIDEO_WIRE_INDEX_VALID, h.frame_index)
                        .is_err_and(|e| matches!(e, EngineError::NotReady))
                {
                    held = Some(h);
                }
                let mut flags = engine::VIDEO_WIRE_INDEX_VALID;
                if reference_recovered {
                    flags |= engine::VIDEO_REFERENCE_RECOVERED;
                }
                let r = engine.push_video(&data, SampleKind::AccessUnit, width, height, frames_lost, flags, frame_index);
                if r.is_err_and(|e| matches!(e, EngineError::NotReady)) && keyframe {
                    held = Some(Held { data, width, height, frame_index });
                }
            }
            RpEvent::Audio { pcm, channels, rate } => {
                let _ = engine.push_audio(&pcm, channels, rate, 0);
            }
            RpEvent::ConnectionQuality { measured_bitrate_mbps, .. } => {
                let _ = engine.stream_set_link(&engine::Link {
                    ready: true,
                    microphone_on: mic_on(),
                    packet_loss: 0.0,
                    measured_mbps: measured_bitrate_mbps,
                    rtt_ms,
                });
            }
            ev @ (RpEvent::Rumble { .. }
            | RpEvent::TriggerEffects { .. }
            | RpEvent::LedColor(_)
            | RpEvent::PlayerIndex(_)
            | RpEvent::HapticIntensity(_)
            | RpEvent::TriggerIntensity(_)
            | RpEvent::MotionReset
            | RpEvent::Haptics(_)) => send_feedback(Some(ev)),
            RpEvent::LoginPinRequest { pin_incorrect } => {
                psn_log(&format!("login pin requested (incorrect before: {pin_incorrect})"));
                status(if pin_incorrect { "PIN yanlış, yeniden gir".into() } else { "PS5 giriş PIN'i istiyor".into() }, false);
                let tx = session.sender();
                let _ = slint::invoke_from_event_loop(move || {
                    crate::dialogs::keyboard("", move |r| match r {
                        Some(pin) if !pin.trim().is_empty() => tx.send(RpInput::LoginPin(pin.trim().to_owned())),
                        _ => tx.send(RpInput::Stop),
                    });
                });
            }
            // The console's on-screen keyboard: our text field, sent back on accept
            RpEvent::KeyboardOpen { text, .. } => {
                let tx = session.sender();
                let _ = slint::invoke_from_event_loop(move || {
                    crate::dialogs::keyboard(&text, move |r| match r {
                        Some(t) => {
                            tx.send(RpInput::KeyboardText(t));
                            tx.send(RpInput::KeyboardAccept);
                        }
                        None => tx.send(RpInput::KeyboardReject),
                    });
                });
            }
            RpEvent::Closed { reason, reason_str } => {
                psn_log(&format!("closed {reason:?} {}", reason_str.clone().unwrap_or_default()));
                if reason.is_error() {
                    let _ = engine.stream_failed(reason as i32);
                    let mut t = reason.description().to_owned();
                    if reason == QuitReason::SessionRequestRpInUse {
                        t = "PS5'te Remote Play şu an başka bir cihazda açık".into();
                    }
                    if let Some(s) = reason_str.filter(|s| !s.is_empty()) {
                        t = format!("{t} ({s})");
                    }
                    status(t, true);
                } else {
                    let _ = engine.close();
                    status("Yayın bitti".into(), false);
                }
                break;
            }
            _ => {}
        }
    }
    send_feedback(None);
    let mut cur = CURRENT.lock().unwrap();
    // A newer session may have replaced this one already
    if cur.as_ref().is_some_and(|(cur_id, _)| *cur_id == id) {
        *cur = None;
    }
}

// ---- PSN ("Oyna" on a PS5 reached over the internet)

/// The platform service and its runtime (set once by main): leases and PSN go through them.
static PLATFORM: Mutex<Option<(oviora_platform::PlatformService, tokio::runtime::Handle)>> = Mutex::new(None);
/// "Vazgeç" while the PSN connection is being set up (before a session exists).
static PSN_CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_platform(service: Option<oviora_platform::PlatformService>, rt: tokio::runtime::Handle) {
    *PLATFORM.lock().unwrap() = service.map(|s| (s, rt));
}

/// Connects to a PS5 over PSN: lease from the Oviora server (own PS5: the PSN token, a friend's:
/// the server's relay), the holepunch steps, then the session over PSN into the engine.
pub fn start_psn(engine: EngineHandle, host: &str, duid: &str, status: StatusFn) -> Result<(), String> {
    stop();
    PSN_CANCEL.store(false, Ordering::SeqCst);
    let (svc, rt) = PLATFORM.lock().unwrap().clone().ok_or("Sunucuya bağlı değil")?;
    let (sp, desc) = chosen_stream(true);
    engine
        .open_stream(&desc)
        .map_err(|e| format!("motor akışı açamadı: {e}"))?;
    controller_thread();
    let (host, duid) = (host.to_owned(), duid.to_owned());
    rt.spawn(async move {
        use oviora_rp::psn::session::{HolepunchSession, PortType, Transport};
        status("Konsol ayrılıyor…".into(), false);
        let lease = match svc.connect_to(&host, &duid).await {
            Ok(l) => l,
            Err(e) => {
                let _ = engine.stream_failed(QuitReason::SessionRequestUnknown as i32);
                status(if e == "cancelled" { "Vazgeçildi".into() } else { e }, true);
                return;
            }
        };
        let log: oviora_rp::psn::session::LogFn = std::sync::Arc::new(|s: &str| psn_log(s));
        let mut duid_b = [0u8; 32];
        oviora_rp::psn::msg::hex_to_bytes(&duid, &mut duid_b);
        let cancelled = || PSN_CANCEL.load(Ordering::SeqCst);
        // The punch sometimes times out right after the console ended another stream: one fresh retry
        let mut attempt = 0;
        let hp = loop {
            attempt += 1;
            let transport = if lease.relay_sid.is_empty() {
                Transport::Direct(oviora_rp::psn::direct::DirectPsn::new(&lease.psn_token))
            } else {
                Transport::Relay(svc.psn_relay(&lease.relay_sid))
            };
            psn_log(&format!("--- PSN connect (attempt {attempt})"));
            let mut hp = HolepunchSession::new(transport, log.clone());
            let steps = async {
                status("PSN'e bağlanılıyor…".into(), false);
                hp.create().await?;
                if cancelled() {
                    return Err(oviora_rp::psn::session::HpError::Canceled);
                }
                status("Adres bulunuyor…".into(), false);
                hp.create_offer().await?;
                if cancelled() {
                    return Err(oviora_rp::psn::session::HpError::Canceled);
                }
                status("PS5 çağrılıyor…".into(), false);
                hp.start(&duid_b).await?;
                status("Bağlantı açılıyor…".into(), false);
                hp.punch_hole(PortType::Ctrl).await?;
                Ok(())
            }
            .await;
            let Err(e) = steps else { break hp };
            hp.fini().await;
            if attempt < 2 && !cancelled() && matches!(e, oviora_rp::psn::session::HpError::HostUnreach) {
                status("Bağlantı açılamadı, yeniden deneniyor…".into(), false);
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }
            svc.end_session().await;
            let _ = engine.stream_failed(QuitReason::PsnDataConnectionFailed as i32);
            let text = match e {
                oviora_rp::psn::session::HpError::Canceled => "Vazgeçildi".to_owned(),
                oviora_rp::psn::session::HpError::HostDown => "PS5 cevap vermedi (kapalı ya da internete bağlı değil)".to_owned(),
                oviora_rp::psn::session::HpError::HostUnreach => "PS5'e ulaşılamadı (ağ deliği açılamadı)".to_owned(),
                other => format!("PSN bağlantısı kurulamadı ({other})"),
            };
            status(text, true);
            return;
        };
        use base64::Engine as _;
        let acc = base64::engine::general_purpose::STANDARD.decode(lease.account_id.as_bytes()).unwrap_or_default();
        let mut account = [0u8; 8];
        if acc.len() == 8 {
            account.copy_from_slice(&acc);
        }
        let session = match RemotePlaySession::connect_psn(hp, account, sp) {
            Ok(s) => s,
            Err(e) => {
                svc.end_session().await;
                status(e.to_string(), true);
                return;
            }
        };
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        *CURRENT.lock().unwrap() = Some((id, session.sender()));
        let _ = tokio::task::spawn_blocking(move || pump(id, session, engine, status)).await;
        svc.end_session().await;
    });
    Ok(())
}

/// Vazgeç / leaving the stream page while a PSN connection is being set up.
pub fn cancel_psn() {
    PSN_CANCEL.store(true, Ordering::SeqCst);
}

/// `<exe>\logs\oviora-rs-psn.log`: the PSN connect steps and the session's stages (no secrets).
pub fn psn_log(line: &str) {
    use std::io::Write;
    static T0: OnceLock<Instant> = OnceLock::new();
    let t = T0.get_or_init(Instant::now).elapsed().as_secs_f64();
    let dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("logs")));
    if let Some(dir) = dir {
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("oviora-rs-psn.log")) {
            let _ = writeln!(f, "[{t:8.2}] {line}");
        }
    }
}
