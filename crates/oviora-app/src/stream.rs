//! "Oyna" for a PS5 on this network: the Rust session (oviora-rp) with one of the installed app's
//! pairings, its pictures and sound pushed into the engine (`oviora_engine_stream_*`), the engine's
//! IDR requests sent back. One session at a time.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use oviora_input::ControllerInput;
use windows_sys::Win32::UI::WindowsAndMessaging::{GA_ROOTOWNER, GetAncestor, GetForegroundWindow};

use oviora_rp::{
    Codec as RpCodec, QuitReason, RemotePlaySession, Resolution, RpEvent, RpInput, RpSender, SessionStage,
    StreamProfile,
};


use crate::engine::{self, EngineError, EngineHandle, SampleKind};

/// The running session's input (stop, IDR, later the controller), with its number.
static CURRENT: Mutex<Option<(u64, RpSender)>> = Mutex::new(None);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Each start and stop takes a new turn. What an older turn still does in the background (its session closing, its
/// PSN steps) may not touch the engine or the status any more: they belong to the newer one.
static TURN: AtomicU64 = AtomicU64::new(0);
/// The turn being set up or running; 0: none.
static LIVE: AtomicU64 = AtomicU64::new(0);
/// Turns whose background work is not over yet (the console not told goodbye, the lease not given back).
static WORKING: Mutex<u32> = Mutex::new(0);
static WORK_DONE: Condvar = Condvar::new();

/// When our last session ended. The PS5 counts it as running for some seconds more (3 to 26 s were seen) and refuses
/// a new one meanwhile.
static LAST_END: Mutex<Option<Instant>> = Mutex::new(None);
/// How long a refused connection is tried again: after our own session, and when somebody else may be playing
const BUSY_OURS: Duration = Duration::from_secs(45);
const BUSY_OTHERS: Duration = Duration::from_secs(12);
const BUSY_PAUSE: Duration = Duration::from_millis(1500);
/// The PS5 is on, nobody is signed in on it (its user selection is on the TV): it refuses the login until somebody
/// is. Asked again every SIGN_IN_PAUSE, for SIGN_IN_WAIT
const SIGN_IN_PAUSE: Duration = Duration::from_millis(2000);
const SIGN_IN_WAIT: Duration = Duration::from_secs(300);
pub const SIGN_IN_LINE: &str = "PS5'te hesabını seçmen bekleniyor…";

/// How a session ended, for the one that started it
#[derive(Clone, Copy, PartialEq, Debug)]
enum End {
    Over,
    /// The PS5 is in use and there is patience left
    Busy,
    /// Nobody is signed in on the PS5
    SignedOut,
}

/// Which stage lines are news: a try after another one says nothing new until it gets further
#[derive(Clone, Copy, PartialEq)]
enum Try {
    First,
    Busy,
    SignIn,
}

/// The patience for a PS5 that says it is in use, `since_ours` after our own last session (None: there was none)
fn busy_patience(since_ours: Option<Duration>) -> (Duration, &'static str) {
    match since_ours {
        Some(d) if d < BUSY_OURS => (BUSY_OURS, "PS5 önceki oturumu kapatıyor, birazdan bağlanacak…"),
        _ => (BUSY_OTHERS, "PS5 meşgul, yeniden deneniyor…"),
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Turn(u64);

impl Turn {
    fn begin() -> Turn {
        let t = TURN.fetch_add(1, Ordering::SeqCst) + 1;
        LIVE.store(t, Ordering::SeqCst);
        Turn(t)
    }

    fn stale(self) -> bool {
        TURN.load(Ordering::SeqCst) != self.0
    }

    /// Over by itself (ended or failed)
    fn over(self) {
        let _ = LIVE.compare_exchange(self.0, 0, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// The status line, silent once the turn is stale
    fn status(self, status: StatusFn) -> StatusFn {
        Box::new(move |text, failed| {
            if !self.stale() {
                status(text, failed);
            }
        })
    }
}

/// Counts a turn's background work while it lives
struct Work;

impl Work {
    fn start() -> Work {
        *WORKING.lock().unwrap() += 1;
        Work
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        *WORKING.lock().unwrap() -= 1;
        WORK_DONE.notify_all();
    }
}

/// A stream is being set up or runs.
pub fn active() -> bool {
    LIVE.load(Ordering::SeqCst) != 0
}

/// Waits until at most `others` turns still work in the background; false when `limit` ran out.
fn wait_quiet(others: u32, limit: Duration) -> bool {
    let (_g, r) = WORK_DONE.wait_timeout_while(WORKING.lock().unwrap(), limit, |n| *n > others).unwrap();
    !r.timed_out()
}

/// Leaving the program: the console hears the goodbye and the lease goes back before the process ends.
pub fn finish(limit: Duration) {
    stop();
    wait_quiet(0, limit);
}

/// The main window: the controller only drives the console while Oviora is in front.
static MAIN_WINDOW: AtomicIsize = AtomicIsize::new(0);
/// Feedback events (rumble, triggers, lights, haptics) for the controller thread.
/// The PS5 says its screen can't be shown over remote play (some apps' protected content)
static RESTRICTED: AtomicBool = AtomicBool::new(false);
pub fn display_restricted() -> bool {
    RESTRICTED.load(Ordering::Relaxed)
}

/// The pad in use, for the stream menu and Kumandalar; None without one
static PAD: Mutex<Option<oviora_input::controller::Capabilities>> = Mutex::new(None);
pub fn pad_info() -> Option<oviora_input::controller::Capabilities> {
    PAD.lock().unwrap().clone()
}

/// Kumandalar reads the pad without a stream too
pub fn watch_pads() {
    controller_thread();
}

/// Kumandalar → Jiroskop → "Ayarla": measured while the pad lies still
static CALIBRATE: AtomicBool = AtomicBool::new(false);
pub fn calibrate_pad() {
    CALIBRATE.store(true, Ordering::Relaxed);
    controller_thread();
}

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
    let mut settings = 0;
    let mut told: Option<Instant> = None;
    loop {
        if let Some(s) = crate::game_input::pad_setup(&mut settings) {
            pad.set_legacy_pads(s.legacy_pads);
            pad.set_feedback_scale(s.rumble, s.haptics);
            pad.set_gyro_aim(s.gyro, s.gyro_sens);
        }
        let front = focused();
        let focus = crate::game_input::pad_reads(front);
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
        let mut state = pad.poll(focus);
        if CALIBRATE.swap(false, Ordering::Relaxed) && pad.calibrate() {
            told = None;
        }
        if told.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
            told = Some(Instant::now());
            let c = pad.capabilities();
            *PAD.lock().unwrap() = c.connected.then_some(c);
        }
        match sender {
            Some(s) => {
                streaming = true;
                if crate::game_input::tick(&mut state, front) {
                    let _ = slint::invoke_from_event_loop(crate::stream_page::toggle_menu);
                }
                // "Yalnız izle": the game is played with the PS5's own pad
                if !crate::game_input::view_only() {
                    s.send(RpInput::Controller(pad.map_to_protocol(&state)));
                }
            }
            None if streaming => {
                streaming = false;
                pad.release_effects();
            }
            None => crate::game_input::set_pad_pressed(&state),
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

/// The failure as the connecting screen says it (connecting.rs translates it); the protocol's own text otherwise
fn quit_text(reason: QuitReason) -> String {
    match reason {
        QuitReason::SessionRequestConnectionRefused => "PS5 bağlantıyı kabul etmedi. Dinlenme modundaysa ya da yeni açılıyorsa birkaç saniye sonra yeniden dene.",
        QuitReason::SessionRequestRpInUse => "PS5 şu an başka bir cihazda kullanılıyor. Oradaki bağlantıyı kapatıp yeniden bağlan.",
        QuitReason::SessionRequestRpCrash => "PS5'te Remote Play çöktü. PS5'i yeniden başlatıp dene.",
        QuitReason::SessionRequestRpVersionMismatch => "PS5'in Remote Play sürümü uyuşmadı. PS5'in sistem yazılımını güncelle.",
        QuitReason::CtrlConnectionRefused => "PS5 oturumu açmayı reddetti. Konsolu yeniden kaydetmen gerekebilir.",
        QuitReason::CtrlConnectFailed => "PS5'e bağlanılamadı. Konsolun açık ve aynı ağda olduğunu kontrol et.",
        QuitReason::StreamConnectionRemoteDisconnected => "PS5 yayını kesti.",
        QuitReason::PsnRegistFailed => "PSN üzerinden konsol kaydı başarısız oldu.",
        QuitReason::PsnDataConnectionFailed => "PS5 internet üzerinden görüntü bağlantısını açmadı.",
        QuitReason::PsnCtrlLoginRejected => "PS5 girişi kabul etmedi. PS5 hesap seçme ekranındaysa hesabını seçip yeniden dene.",
        _ => return reason.description().to_owned(),
    }
    .to_owned()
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
    TURN.fetch_add(1, Ordering::SeqCst);
    LIVE.store(0, Ordering::SeqCst);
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

/// The console of the last stream, as its own stream settings know it
static CONSOLE: Mutex<String> = Mutex::new(String::new());
pub fn console() -> String {
    CONSOLE.lock().unwrap().clone()
}

/// The stream the settings ask for (Ayarlar → Yayın: home and internet apart), as session profile
/// and engine description.
fn chosen_stream(internet: bool, console: &str) -> (StreamProfile, engine::StreamDesc) {
    *CONSOLE.lock().unwrap() = console.to_owned();
    let st = crate::prefs::stream_settings_for_console(internet, Some(console));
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
/// `pairing`: the saved pairing's id (one PS5 can have several, one per PSN account); "": the first one at `address`
pub fn start_lan(engine: EngineHandle, address: &str, pairing: &str, status: StatusFn) -> Result<(), String> {
    stop();
    let consoles = crate::pair::pairings();
    let console = consoles
        .iter()
        .map(|p| &p.console)
        .find(|c| !pairing.is_empty() && c.id == pairing)
        .or_else(|| consoles.iter().map(|p| &p.console).find(|c| c.host.eq_ignore_ascii_case(address)))
        .ok_or_else(|| "Bu PS5 için kayıtlı eşleştirme yok (önce Oviora'da kaydet)".to_owned())?;
    let (sp, desc) = chosen_stream(false, if console.console_id.is_empty() { &console.host } else { &console.console_id });
    engine.open_stream(&desc).map_err(|e| format!("motor akışı açamadı: {e}"))?;
    // Which one of a PS5's pairings (each belongs to one user on it); no name or key
    let same: Vec<_> = consoles.iter().filter(|p| !p.console.console_id.is_empty() && p.console.console_id == console.console_id).collect();
    psn_log(&format!(
        "home connection, pairing {} of {} of this PS5",
        same.iter().position(|p| p.console.id == console.id).map_or(1, |i| i + 1),
        same.len().max(1)
    ));
    let mut target = console.lan_target();
    // Found on the network under another address than it was registered with
    if !address.is_empty() {
        target.host = address.to_owned();
    }
    controller_thread();
    let turn = Turn::begin();
    let status = turn.status(status);
    status(stage_text(SessionStage::SessionRequest).unwrap_or_default().to_owned(), false);
    let work = Work::start();
    std::thread::Builder::new()
        .name("oviora-stream".into())
        .spawn(move || {
            let _work = work;
            // The PS5 refuses a new connection while the last one is still closing
            let mut closing = false;
            if !wait_quiet(1, Duration::from_millis(20)) {
                closing = !wait_quiet(1, Duration::from_secs(4));
                std::thread::sleep(Duration::from_secs(1));
            }
            if turn.stale() {
                return;
            }
            let ended = if closing { Some(Duration::ZERO) } else { LAST_END.lock().unwrap().map(|t| t.elapsed()) };
            let (patience, line) = busy_patience(ended);
            let mut until = Instant::now() + patience;
            let mut again = Try::First;
            let mut signed_out: Option<Instant> = None;
            loop {
                let session = match RemotePlaySession::connect(target.clone(), sp.clone()) {
                    Ok(s) => s,
                    Err(e) => {
                        status(e.to_string(), true);
                        break;
                    }
                };
                let end = run(turn, session, engine.clone(), &status, again, Some(until));
                if end == End::Over || turn.stale() {
                    break;
                }
                let pause = if end == End::SignedOut {
                    let since = *signed_out.get_or_insert_with(|| {
                        psn_log("nobody is signed in on the PS5: waiting for it");
                        // As from rest mode, where the PS5 signs this account in by itself; one that is on may ignore it
                        if let Ok(c) = oviora_proto::discovery::wakeup_credential_from_regist_key(&target.regist_key) {
                            crate::pair::wake(&target.host, c);
                        }
                        Instant::now()
                    });
                    if since.elapsed() >= SIGN_IN_WAIT {
                        let _ = engine.stream_failed(QuitReason::PsnCtrlLoginRejected as i32);
                        status("PS5'te hesap seçilmedi. PS5'te hesabını seçip yeniden bağlan.".into(), true);
                        break;
                    }
                    status(SIGN_IN_LINE.to_owned(), false);
                    again = Try::SignIn;
                    // It may count this try as running for a moment
                    until = Instant::now() + BUSY_OURS;
                    SIGN_IN_PAUSE
                } else {
                    psn_log("the PS5 is still in use: once more");
                    if again != Try::SignIn {
                        status(line.to_owned(), false);
                        again = Try::Busy;
                    }
                    BUSY_PAUSE
                };
                let next = Instant::now() + pause;
                while Instant::now() < next && !turn.stale() {
                    std::thread::sleep(Duration::from_millis(50));
                }
                if turn.stale() {
                    break;
                }
            }
            turn.over();
        })
        .map_err(|e| {
            turn.over();
            e.to_string()
        })?;
    Ok(())
}

/// Makes `session` the current one and follows it to its end. `End::Busy`: the PS5 is in use, and before `patience`
/// ends that is not told yet (try again). `again`: what kind of try this is.
fn run(turn: Turn, session: RemotePlaySession, engine: EngineHandle, status: &StatusFn, again: Try, patience: Option<Instant>) -> End {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    {
        let mut cur = CURRENT.lock().unwrap();
        // Checked under the lock: `stop` takes its turn first, then what is here
        if turn.stale() {
            session.sender().send(RpInput::Stop);
        } else {
            *cur = Some((id, session.sender()));
        }
    }
    pump(turn, id, session, engine, status, again, patience)
}

impl Try {
    fn tells(self, s: SessionStage) -> bool {
        match self {
            Try::First => true,
            Try::Busy => !matches!(s, SessionStage::SessionRequest),
            Try::SignIn => !matches!(s, SessionStage::SessionRequest | SessionStage::Ctrl),
        }
    }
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

fn pump(
    turn: Turn,
    id: u64,
    session: RemotePlaySession,
    engine: EngineHandle,
    status: &StatusFn,
    again: Try,
    patience: Option<Instant>,
) -> End {
    let mut end = End::Over;
    let mut began = false;
    let mut held: Option<Held> = None;
    let mut rtt_ms = -1.0;
    RESTRICTED.store(false, Ordering::Relaxed);
    for ev in session.events().iter() {
        // Left: only its end is waited for (the engine may already play the next stream)
        if turn.stale() && !matches!(ev, RpEvent::Closed { .. }) {
            continue;
        }
        match ev {
            RpEvent::Stage(s) => {
                psn_log(&format!("stage {s:?}"));
                if let Some(t) = stage_text(s).filter(|_| again.tells(s)) {
                    status(t.to_owned(), false);
                }
            }
            RpEvent::NetworkProbe { rtt_us, .. } => {
                psn_log(&format!("network probe rtt {rtt_us} us"));
                rtt_ms = rtt_us as f64 / 1000.0;
            }
            RpEvent::Connected => {
                began = true;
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
            RpEvent::ConnectionQuality { measured_bitrate_mbps, packet_loss, .. } => {
                let _ = engine.stream_set_link(&engine::Link {
                    ready: true,
                    microphone_on: mic_on(),
                    packet_loss: packet_loss.clamp(0.0, 1.0),
                    measured_mbps: measured_bitrate_mbps,
                    rtt_ms,
                });
            }
            RpEvent::DisplayRestricted(on) => RESTRICTED.store(on, Ordering::Relaxed),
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
                if began {
                    *LAST_END.lock().unwrap() = Some(Instant::now());
                }
                if turn.stale() {
                    break;
                }
                if matches!(reason, QuitReason::SessionRequestRpInUse) && patience.is_some_and(|t| Instant::now() < t) {
                    end = End::Busy;
                    break;
                }
                // Over PSN each try is a connection of its own: that one is told
                if matches!(reason, QuitReason::PsnCtrlLoginRejected) && patience.is_some() {
                    end = End::SignedOut;
                    break;
                }
                if reason.is_error() {
                    let _ = engine.stream_failed(reason as i32);
                    let mut t = quit_text(reason);
                    if let Some(s) = reason_str.filter(|s| !s.is_empty() && !matches!(reason, QuitReason::SessionRequestRpInUse)) {
                        t = format!("{t} ({s})");
                    }
                    status(t, true);
                } else {
                    let _ = engine.close();
                    status("Yayın bitti".into(), false);
                    let _ = slint::invoke_from_event_loop(move || {
                        if !turn.stale() {
                            crate::stream_page::ended();
                        }
                    });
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
    end
}

// ---- PSN ("Oyna" on a PS5 reached over the internet)

/// The platform service and its runtime (set once by main): leases and PSN go through them.
static PLATFORM: Mutex<Option<(oviora_platform::PlatformService, tokio::runtime::Handle)>> = Mutex::new(None);
/// One PSN connection at a time: the last one gives its lease back before the next asks for one.
static PSN_LINE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Resolves once `turn` is stale ("Vazgeç" while the PSN connection is being set up).
async fn left(turn: Turn) {
    while !turn.stale() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub fn set_platform(service: Option<oviora_platform::PlatformService>, rt: tokio::runtime::Handle) {
    *PLATFORM.lock().unwrap() = service.map(|s| (s, rt));
}

/// Connects to a PS5 over PSN: lease from the Oviora server (own PS5: the PSN token, a friend's:
/// the server's relay), the holepunch steps, then the session over PSN into the engine.
pub fn start_psn(engine: EngineHandle, host: &str, duid: &str, status: StatusFn) -> Result<(), String> {
    stop();
    let (svc, rt) = PLATFORM.lock().unwrap().clone().ok_or("Sunucuya bağlı değil")?;
    let (sp, desc) = chosen_stream(true, duid);
    engine
        .open_stream(&desc)
        .map_err(|e| format!("motor akışı açamadı: {e}"))?;
    controller_thread();
    let (host, duid) = (host.to_owned(), duid.to_owned());
    let turn = Turn::begin();
    let status = turn.status(status);
    let work = Work::start();
    rt.spawn(async move {
        let _work = work;
        let _line = PSN_LINE.lock().await;
        if !turn.stale() {
            connect_psn(turn, svc, engine, host, duid, sp, status).await;
            turn.over();
        }
    });
    Ok(())
}

/// A PS5's device id on PSN: 64 hex digits.
fn console_uid(duid: &str) -> Option<[u8; 32]> {
    let mut b = [0u8; 32];
    (duid.len() == 64 && oviora_rp::psn::msg::hex_to_bytes(duid, &mut b)).then_some(b)
}

/// Whether a failed PSN connection is tried once more from the start. `called`: the console was already asked to join.
fn psn_worth_retry(e: &oviora_rp::psn::session::HpError, called: bool) -> bool {
    use oviora_rp::psn::session::HpError;
    match e {
        HpError::HostUnreach => true,
        HpError::Network(_) | HpError::Timeout | HpError::Unknown(_) => !called,
        HpError::HttpNonOk(status) => !called && *status >= 500,
        HpError::Canceled | HpError::HostDown | HpError::Refused(_) => false,
    }
}

/// What the user reads; the details are in the log.
fn psn_error_text(e: oviora_rp::psn::session::HpError, called: bool) -> String {
    use oviora_rp::psn::session::HpError;
    match e {
        HpError::Canceled => "Vazgeçildi",
        HpError::HostDown => "PS5 cevap vermedi (kapalı ya da internete bağlı değil)",
        HpError::Timeout if called => "PS5 cevap vermedi (kapalı ya da internete bağlı değil)",
        HpError::HostUnreach => "PS5'e ulaşılamadı (ağ deliği açılamadı)",
        HpError::Refused(why) => return why,
        HpError::Network(_) | HpError::Timeout if !called => "Sunucuya ulaşılamadı. İnternetini kontrol edip yeniden dene.",
        HpError::Network(_) | HpError::Timeout => "PS5 ile bağlantı kurulamadı. Yeniden dene.",
        HpError::HttpNonOk(_) | HpError::Unknown(_) => "PSN şu an cevap vermiyor. Biraz sonra yeniden dene.",
    }
    .to_owned()
}

async fn connect_psn(
    turn: Turn,
    svc: oviora_platform::PlatformService,
    engine: EngineHandle,
    host: String,
    duid: String,
    sp: StreamProfile,
    status: StatusFn,
) {
    use oviora_rp::psn::session::{HolepunchSession, PortType, Transport};
    status("Konsol ayrılıyor…".into(), false);
    let lease = match svc.connect_to(&host, &duid).await {
        Ok(l) => l,
        Err(e) => {
            if !turn.stale() {
                let _ = engine.stream_failed(QuitReason::SessionRequestUnknown as i32);
            }
            status(if e == "cancelled" { "Vazgeçildi".into() } else { e }, true);
            return;
        }
    };
    let log: oviora_rp::psn::session::LogFn = std::sync::Arc::new(|s: &str| psn_log(s));
    // The PS5's own id comes with the lease. `duid` is the row's: a PS5 on a second PSN account has a stand-in there
    // (p<account>-<hash>), and Sony knows no console of that name (404)
    let Some(duid_b) = console_uid(&lease.duid).or_else(|| console_uid(&duid)) else {
        svc.end_session().await;
        let _ = engine.stream_failed(QuitReason::PsnDataConnectionFailed as i32);
        status("Sunucu bu PS5'in kimliğini vermedi. \"PS5 listemi yenile\"ye basıp yeniden dene.".into(), true);
        return;
    };
    let cancelled = || turn.stale();
    if cancelled() {
        svc.end_session().await;
        return;
    }
    // One fresh retry: the punch sometimes times out right after the console ended another stream, and a request lost
    // on the way before the console was called leaves nothing behind
    let mut attempt = 0;
    let hp = loop {
        attempt += 1;
        let transport = if lease.relay_sid.is_empty() {
            Transport::Direct(oviora_rp::psn::direct::DirectPsn::new(&lease.psn_token))
        } else {
            Transport::Relay(svc.psn_relay(&lease.relay_sid))
        };
        psn_log(&format!("--- PSN connect (attempt {attempt})"));
        let mut called = false;
        let mut hp = HolepunchSession::new(transport, log.clone());
        let steps = async {
            status("PSN'e bağlanılıyor…".into(), false);
            tokio::select! {
                r = hp.create() => r?,
                _ = left(turn) => return Err(oviora_rp::psn::session::HpError::Canceled),
            }
            if cancelled() {
                return Err(oviora_rp::psn::session::HpError::Canceled);
            }
            status("Adres bulunuyor…".into(), false);
            tokio::select! {
                r = hp.create_offer() => r?,
                _ = left(turn) => return Err(oviora_rp::psn::session::HpError::Canceled),
            }
            if cancelled() {
                return Err(oviora_rp::psn::session::HpError::Canceled);
            }
            status("PS5 çağrılıyor…".into(), false);
            called = true;
            tokio::select! {
                r = hp.start(&duid_b) => r?,
                _ = left(turn) => return Err(oviora_rp::psn::session::HpError::Canceled),
            }
            status("Bağlantı açılıyor…".into(), false);
            tokio::select! {
                r = hp.punch_hole(PortType::Ctrl) => r?,
                _ = left(turn) => return Err(oviora_rp::psn::session::HpError::Canceled),
            }
            Ok(())
        }
        .await;
        let Err(e) = steps else { break hp };
        psn_log(&format!("failed: {e}"));
        hp.fini().await;
        if attempt < 2 && !cancelled() && psn_worth_retry(&e, called) {
            status("Bağlantı açılamadı, yeniden deneniyor…".into(), false);
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            continue;
        }
        svc.end_session().await;
        if cancelled() {
            return;
        }
        let _ = engine.stream_failed(QuitReason::PsnDataConnectionFailed as i32);
        status(psn_error_text(e, called), true);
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
    let _ = tokio::task::spawn_blocking(move || run(turn, session, engine, &status, Try::First, None)).await;
    svc.end_session().await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_psn_connection() {
        use oviora_rp::psn::session::HpError::*;
        // Lost on the way before the console was called: again
        assert!(psn_worth_retry(&Network("request create".into()), false));
        assert!(psn_worth_retry(&HttpNonOk(503), false));
        // The console was called, or the answer stays the same: not again
        for (e, called) in [(Network("x".into()), true), (Timeout, true), (HttpNonOk(403), false), (Refused("x".into()), false), (Canceled, false)] {
            assert!(!psn_worth_retry(&e, called), "{e}");
        }
        // No internals in what the user reads; the server's own sentence as it is
        for called in [false, true] {
            for e in [Network("request create".into()), Timeout, HttpNonOk(500), Unknown("create json".into()), HostDown, HostUnreach] {
                let text = psn_error_text(e, called);
                assert!(!text.contains(['"', '{']) && !text.contains("create") && !text.contains("500"), "{text}");
            }
        }
        assert_eq!(psn_error_text(Refused("Bu oturum artık geçerli değil".into()), false), "Bu oturum artık geçerli değil");
    }

    #[test]
    fn only_a_real_console_id_goes_to_sony() {
        assert_eq!(console_uid(&"0a".repeat(32)), Some([10u8; 32]));
        // The row of a PS5 on a second PSN account, and nothing at all
        assert_eq!(console_uid("p5-0123456789abcdef0123456789abcdef"), None);
        assert_eq!(console_uid(""), None);
    }

    #[test]
    fn a_busy_ps5_gets_time() {
        // Just left: long, and said to be our own session
        let (long, ours) = busy_patience(Some(Duration::from_secs(3)));
        assert_eq!(long, BUSY_OURS);
        assert!(ours.contains("önceki oturumu"));
        // Nobody of ours was there lately: short, and nothing claimed
        for since in [None, Some(Duration::from_secs(600))] {
            let (short, others) = busy_patience(since);
            assert_eq!(short, BUSY_OTHERS);
            assert!(!others.contains("önceki oturumu"));
        }
    }
}
