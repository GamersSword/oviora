// Oviora's desktop app in Rust: the interface in Slint (software renderer) around the C++ video engine's own
// child window (engine.rs, cargo feature `engine`, cmake/OvioraRustApp.cmake). Slint items over the picture (the
// stream menu, the statistics) are cut out of that window's region, as the Qt app's syncVideoCovers does.
// Without the feature a GDI test pattern (video.rs) stands in; with it the pattern is never shown.
// Switches for tests: --test-video <file> (--test-settings <json>: the engine's settings it starts with), --shots <prefix> (pictures of this window, PrintWindow on our own
// HWND), --stats <file> (measurements; --exit closes after them), --exit-after <s>, --size <w>x<h>,
// --play-lan <address>, --play-psn, --save-frame <path> <ms>, --home-shots, --menu-shots, --dialog-shots,
// --settings-shots, --pro-shots <prefix>.
// The home is bound to the platform service (live.rs): --data-dir <path> (default: default_data_dir()),
// --read-only (a copied session: nothing written, no messaging key, no update check, no Discord),
// --client-version <YYYY.MM.DD-HHMM>, --server-code <YAKAMOZ-SUNUCU-...>.
#![windows_subsystem = "windows"]

#[cfg(feature = "engine")]
mod engine;
// The keyboard, the mouse and the pad's settings on a running stream
#[cfg(feature = "engine")]
mod game_input;
#[cfg(feature = "engine")]
mod backdrop;
mod applying;
mod cards;
mod game;
// The statistics, the notices and the cards over the game
mod folders;
mod glass;
mod menu_glass;
mod guide;
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
mod i18n;
#[cfg(feature = "engine")]
mod keep;
#[cfg(feature = "engine")]
mod shortcuts;
mod lan;
mod live;
mod notices;
// diyalog: pairing, the generic dialogs, the chat page and the connecting screen
mod chat;
mod connecting;
mod dialogs;
mod home_dialogs;
mod pair;
mod psn_web;
mod qr;
// ayarlar: settings store and Slint Prefs bridge
mod prefs;
mod profile;
// pro: the Pro panel (Ctrl+O picture/sound inspector)
mod pad_page;
mod pro;
mod settings;
mod shot;
// ctrl-o: the stream menu (Ctrl+O) and İstatistikler
mod stream_menu;
#[cfg(feature = "engine")]
mod phone;
mod snow;
#[cfg(feature = "engine")]
mod stream;
#[cfg(feature = "engine")]
mod stats;
mod stream_page;
// mic: the computer's microphone to the PS5 (WASAPI capture, Opus)
#[cfg(feature = "engine")]
mod mic;
// altyazi: in-game subtitle OCR, translation and layered Win32 overlay
mod subtitle;
// paket: the updater's chip, install and "Bu sürümde"
mod takeover;
mod update;
#[cfg(not(feature = "engine"))]
mod video;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::ComponentHandle;
use windows_sys::Win32::Foundation::{FILETIME, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows_sys::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

slint::include_modules!();

/// The picture's rectangle: physical, client-relative
static VIDEO_RECT: Mutex<(i32, i32, i32, i32)> = Mutex::new((0, 0, 0, 0));

fn hwnd_of(w: &slint::Window) -> Option<HWND> {
    let handle = w.window_handle();
    match handle.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
        _ => None,
    }
}

fn ms_since_process_start() -> f64 {
    unsafe {
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u, mut now) = (z, z, z, z, z);
        GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
        GetSystemTimePreciseAsFileTime(&mut now);
        let f = |t: FILETIME| ((t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64) as f64;
        (f(now) - f(c)) / 10_000.0
    }
}

fn memory_mb() -> (f64, f64) {
    unsafe {
        let mut m: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        m.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        GetProcessMemoryInfo(GetCurrentProcess(), &mut m as *mut _ as *mut _, m.cb);
        (m.WorkingSetSize as f64 / 1048576.0, m.PrivateUsage as f64 / 1048576.0)
    }
}

unsafe extern "system" fn main_subclass(h: HWND, m: u32, w: WPARAM, l: LPARAM, _id: usize, _data: usize) -> LRESULT {
    #[cfg(feature = "engine")]
    if let Some(r) = {
        let rect = *VIDEO_RECT.lock().unwrap();
        // Our own full screen covers the monitor with no frame; the interface's flag is not reachable from here
        let fullscreen = unsafe { GetWindowLongPtrW(h, GWL_STYLE) } as u32 & WS_CAPTION != WS_CAPTION;
        game_input::window_message(h, m, w, l, rect, fullscreen)
    } {
        return r;
    }
    if let Some(r) = stream_page::window_message(m, l) {
        return r;
    }
    unsafe { DefSubclassProc(h, m, w, l) }
}

/// What fills the video area: the engine's own child window, or the GDI stand-in
enum Picture {
    #[cfg(not(feature = "engine"))]
    Pattern { child: HWND, renderer: video::Renderer },
    #[cfg(feature = "engine")]
    Engine(engine::Engine),
    /// The engine did not start: "Oyna" tries again and says so
    #[cfg(feature = "engine")]
    Missing,
}

impl Picture {
    fn hwnd(&self) -> HWND {
        match self {
            #[cfg(not(feature = "engine"))]
            Picture::Pattern { child, .. } => *child,
            #[cfg(feature = "engine")]
            Picture::Engine(e) => e.video_hwnd() as HWND,
            #[cfg(feature = "engine")]
            Picture::Missing => std::ptr::null_mut(),
        }
    }

    fn place(&self, rect: (i32, i32, i32, i32), visible: bool) {
        match self {
            #[cfg(not(feature = "engine"))]
            Picture::Pattern { child, .. } => unsafe {
                if visible {
                    SetWindowPos(*child, HWND_TOP, rect.0, rect.1, rect.2, rect.3, SWP_NOACTIVATE | SWP_SHOWWINDOW);
                } else {
                    ShowWindow(*child, SW_HIDE);
                }
            },
            #[cfg(feature = "engine")]
            Picture::Engine(e) => {
                if visible {
                    let _ = e.set_bounds(rect.0, rect.1, rect.2, rect.3);
                }
                let _ = e.set_visible(visible);
            }
            #[cfg(feature = "engine")]
            Picture::Missing => {}
        }
    }
}

/// What the running stream reported: the session (stream.rs) and the engine (its notifier thread) write it, the UI
/// timers read it
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
#[derive(Default)]
struct EngineReport {
    stats: Option<EngineStatsLite>,
    /// The session's line and whether it ended with an error
    status: String,
    failed: bool,
    /// The engine's own
    engine_status: String,
    engine_failed: bool,
    transport: i32,
    /// The engine's newest stream, and the last one that is over: what still arrives from it is not ours
    engine_session: u64,
    over_session: u64,
    log: Vec<String>,
}

/// The PS5 is connected and the first picture is being decoded (also a stage of connecting.rs's bar)
const PREPARING: &str = "Görüntü hazırlanıyor…";

impl EngineReport {
    /// Before a new stream and after leaving one: nothing of the last one is left
    fn begin(&mut self) {
        self.over_session = self.engine_session;
        self.stats = None;
        self.status.clear();
        self.failed = false;
        self.engine_status.clear();
        self.engine_failed = false;
    }

    /// The engine reports on `session`; false: a stream that is over
    #[cfg(feature = "engine")]
    fn takes(&mut self, session: u64) -> bool {
        self.engine_session = self.engine_session.max(session);
        session > self.over_session
    }

    /// The session's error says more than the engine's
    fn line(&self) -> (String, bool) {
        if self.failed {
            (self.status.clone(), true)
        } else if self.engine_failed {
            (self.engine_status.clone(), true)
        } else if !self.status.is_empty() {
            (self.status.clone(), false)
        } else if !self.engine_status.is_empty() {
            // The engine's own line is a technical one ("giriş 1920×1080 / taban …"): for the log, not for the page
            (PREPARING.to_owned(), false)
        } else {
            // Nobody said anything yet: no stage's line, the bar would jump there
            ("Bağlanılıyor…".to_owned(), false)
        }
    }

    fn shows_picture(&self) -> bool {
        !self.failed && !self.engine_failed && self.stats.is_some_and(|s| s.frames > 0)
    }
}

#[cfg_attr(not(feature = "engine"), allow(dead_code))]
#[derive(Clone, Copy, Default)]
struct EngineStatsLite {
    transport: i32,
    source: (u32, u32),
    output: (u32, u32),
    source_fps: f64,
    present_fps: f64,
    present_low1_fps: f64,
    frames: u64,
    late_ms: f64,
    position_s: f64,
    decode_mean_ms: f64,
    /// A PS5 stream (not a file), with its line's figures
    remote: bool,
    received_fps: f64,
    loss: f64,
    rtt_ms: f64,
    hdr: bool,
    sr: bool,
    fg: bool,
    /// Changed settings are being built beside the picture
    applying: bool,
    vram: (u64, u64),
}

struct Native {
    main: HWND,
    picture: Picture,
    // The engine's window stays hidden until its first presented frame (it is blank while the GPU starts)
    picture_ready: bool,
    last_rect: (i32, i32, i32, i32, bool),
    /// The holes the region was built with; None: to be built again
    last_holes: Option<Vec<(i32, i32, i32, i32, i32)>>,
    region_sets: u64,
}

impl Native {
    /// The GDI pattern needs no first frame
    fn stand_in(&self) -> bool {
        cfg!(not(feature = "engine"))
    }

    /// The child follows the "video" item; Slint items over it (covers) become holes in its region
    fn sync(&mut self, app: &AppWindow) {
        let s = app.window().scale_factor();
        let px = |v: f32| (v * s).round() as i32;
        let visible = app.get_video_visible() && self.picture_ready;

        let rect = (px(app.get_video_x()), px(app.get_video_y()), px(app.get_video_w()), px(app.get_video_h()), visible);
        if rect != self.last_rect {
            self.last_rect = rect;
            *VIDEO_RECT.lock().unwrap() = (rect.0, rect.1, rect.2, rect.3);
            self.picture.place((rect.0, rect.1, rect.2, rect.3), visible);
            // The region is sized to the rectangle: rebuild it even when the holes stay put
            self.last_holes = None;
        }
        if !visible {
            return;
        }
        let mut holes = Vec::new();
        // ctrl-o: without the glass (glass.rs) the stream menu is cut out of the picture
        if app.get_smenu_shown() && !app.get_glass_live() {
            holes.push((px(app.get_smenu_x()), px(app.get_smenu_y()), px(app.get_smenu_w()), px(app.get_smenu_h()), 0));
        }
        for hole in holes.iter_mut() {
            hole.0 -= rect.0;
            hole.1 -= rect.1;
        }
        if self.last_holes.as_ref() == Some(&holes) {
            return;
        }
        unsafe {
            let region = CreateRectRgn(0, 0, rect.2, rect.3);
            for &(x, y, w, h, d) in &holes {
                let cut = CreateRoundRectRgn(x, y, x + w + 1, y + h + 1, d, d);
                CombineRgn(region, region, cut, RGN_DIFF);
                DeleteObject(cut as _);
            }
            if SetWindowRgn(self.picture.hwnd(), region, 1) == 0 {
                DeleteObject(region as _);
            }
        }
        self.last_holes = Some(holes);
        self.region_sets += 1;
    }
}

// ayarlar: engine handle lookup for settings application
#[cfg(feature = "engine")]
fn engine_handle(native: &Rc<RefCell<Option<Native>>>) -> Option<engine::EngineHandle> {
    match native.borrow().as_ref().map(|n| &n.picture) {
        Some(Picture::Engine(e)) => Some(e.handle()),
        _ => None,
    }
}

fn arg_after(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

/// The data folder without --data-dir: the installed app (Oviora.exe, or a folder the Qt app already used)
/// keeps the Qt app's runtime_local folder, so an update keeps the login, settings and history; other copies
/// (test folders, oviora-rs.exe) use their own runtime_local_rs folder.
pub fn default_data_dir() -> PathBuf {
    let dir = exe_dir();
    let packaged = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().eq_ignore_ascii_case("Oviora")))
        .unwrap_or(false);
    if packaged || dir.join("runtime_local").join("platform.ini").is_file() {
        dir.join("runtime_local")
    } else {
        dir.join("runtime_local_rs")
    }
}

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)).unwrap_or_else(|| PathBuf::from("."))
}

/// Starts the engine: its log in <exe>\logs, presets/session data in <exe>\runtime_local (the engine's default)
#[cfg(feature = "engine")]
fn start_engine(main: HWND, rect: (i32, i32, i32, i32), report: &Arc<Mutex<EngineReport>>) -> Option<engine::Engine> {
    let logs = exe_dir().join("logs");
    let _ = std::fs::create_dir_all(&logs);
    let log_path = logs.join("oviora-rs-engine.log");
    let push = |report: &Arc<Mutex<EngineReport>>, line: String| {
        stream::psn_log(&line);
        report.lock().unwrap().log.push(line);
    };
    if let Err(e) = engine::global_init(log_path.to_str(), false, None) {
        push(report, format!("engine global init failed: {e}"));
        return None;
    }
    let sink_report = report.clone();
    let sink: engine::EventSink = Box::new(move |ev| {
        // altyazi: deliver region samples straight to the OCR worker without locking EngineReport
        if let engine::Event::SubtitleSample(sample) = ev {
            subtitle::push_sample(sample.into());
            return;
        }
        if let engine::Event::BackdropSample(sample) = ev {
            backdrop::push(sample);
            return;
        }
        let mut r = sink_report.lock().unwrap();
        match ev {
            engine::Event::SubtitleSample(_) | engine::Event::BackdropSample(_) => unreachable!(),
            engine::Event::State { session_id, transport, failed, status } => {
                r.log.push(format!("state session={session_id} transport={transport} failed={failed} status={status}"));
                if r.takes(session_id) {
                    r.transport = transport;
                    r.engine_failed = failed;
                    r.engine_status = i18n::text(&status);
                }
            }
            engine::Event::Stats(s) => {
                if !r.takes(s.session_id) {
                    return;
                }
                r.stats = Some(EngineStatsLite {
                    transport: s.transport,
                    source: (s.source_width, s.source_height),
                    output: (s.output_width, s.output_height),
                    source_fps: s.source_fps,
                    present_fps: s.present_fps,
                    present_low1_fps: s.present_low1_fps,
                    frames: s.frames,
                    late_ms: s.late_ms,
                    position_s: s.position_s,
                    decode_mean_ms: s.decode_mean_ms,
                    remote: s.remote_play != 0,
                    received_fps: s.remote_received_fps,
                    loss: s.remote_packet_loss,
                    rtt_ms: s.remote_rtt_ms,
                    hdr: s.video_hdr_active != 0,
                    sr: s.sr_active != 0,
                    fg: s.fg_active != 0,
                    applying: s.applying != 0,
                    vram: (s.vram_usage_mib, s.vram_budget_mib),
                });
            }
            engine::Event::FrameSaved(path) => r.log.push(format!("frame saved: {path}")),
            engine::Event::IdrRequest => {
                r.log.push("engine asks for an IDR".into());
                stream::request_idr();
            }
        }
    });
    match engine::Engine::create(main as *mut _, rect, None, 250, sink) {
        Ok(e) => {
            push(report, format!("engine created, log {}", log_path.display()));
            Some(e)
        }
        Err(err) => {
            push(report, format!("engine create failed: {err}"));
            None
        }
    }
}

/// "Oyna" and "yeniden bağlan": the one way into a stream
struct Player {
    app: slint::Weak<AppWindow>,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    native: Rc<RefCell<Option<Native>>>,
    report: Arc<Mutex<EngineReport>>,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    settings: Rc<settings::SettingsHandle>,
    /// The console played last (the menu's "Kaliteyi düşür ve yeniden bağlan" connects to it again)
    last: RefCell<Option<live::PlayTarget>>,
}

impl Player {
    fn again(&self) {
        let target = self.last.borrow().clone();
        if let Some(target) = target {
            self.play(target);
        }
    }

    /// A PS5 on this network connects with its pairing, one over the internet through PSN (a lease first); its
    /// picture and sound go into the engine.
    fn play(&self, target: live::PlayTarget) {
        let Some(app) = self.app.upgrade() else { return };
        *self.last.borrow_mut() = Some(target.clone());
        let title = match &target {
            live::PlayTarget::Psn { name, .. } | live::PlayTarget::Lan { name, .. } => name.clone(),
        };
        app.set_stream_title(title.into());
        game::begin(&target);
        #[cfg(feature = "engine")]
        stream::stop();
        self.report.lock().unwrap().begin();
        stream_page::enter(matches!(target, live::PlayTarget::Psn { .. }));
        let report = self.report.clone();
        let set_status = move |text: String, failed: bool| {
            let mut r = report.lock().unwrap();
            r.status = text;
            r.failed = failed;
        };
        #[cfg(feature = "engine")]
        {
            let Some(engine) = self.engine(&app) else {
                set_status("Görüntü motoru başlatılamadı. Oviora'yı kapatıp yeniden aç; sürerse ekran kartı sürücüsünü güncelle.".into(), true);
                return;
            };
            game_input::new_stream();
            let started = match target {
                live::PlayTarget::Lan { address, pairing, .. } => stream::start_lan(engine, &address, &pairing, Box::new(set_status.clone())),
                live::PlayTarget::Psn { host, duid, .. } => stream::start_psn(engine, &host, &duid, Box::new(set_status.clone())),
            };
            if let Err(e) = started {
                stream::psn_log(&format!("play: {e}"));
                set_status(e, true);
            }
        }
        #[cfg(not(feature = "engine"))]
        set_status("Bu derlemede görüntü motoru yok".into(), true);
    }

    /// The engine, started again if it could not start with the window
    #[cfg(feature = "engine")]
    fn engine(&self, app: &AppWindow) -> Option<engine::EngineHandle> {
        if let Some(e) = engine_handle(&self.native) {
            return Some(e);
        }
        let main = self.native.borrow().as_ref().map(|n| n.main)?;
        let e = start_engine(main, video_rect(app), &self.report)?;
        let _ = e.set_visible(false);
        keep::load(e.handle());
        let video = e.video_hwnd() as HWND;
        if let Some(n) = self.native.borrow_mut().as_mut() {
            n.picture = Picture::Engine(e);
            n.last_rect = (0, 0, 0, 0, false);
            n.sync(app);
        }
        subtitle::attach_video_window(video);
        self.settings.apply_engine_defaults();
        engine_handle(&self.native)
    }
}

/// The picture's place, in the window's physical pixels
fn video_rect(app: &AppWindow) -> (i32, i32, i32, i32) {
    let s = app.window().scale_factor();
    let px = |v: f32| (v * s).round() as i32;
    (px(app.get_video_x()), px(app.get_video_y()), px(app.get_video_w()), px(app.get_video_h()))
}

fn main() {
    // The engine re-runs this exe for its helper processes (AMD HIP self-test, FG probe): answer those first
    #[cfg(feature = "engine")]
    if let Some(code) = engine::child_main() {
        std::process::exit(code);
    }
    // A panic ends the program (no console to say why): its message, place and stack go to logs\oviora-rs-panic.log
    std::panic::set_hook(Box::new(|info| {
        let dir = exe_dir().join("logs");
        let _ = std::fs::create_dir_all(&dir);
        let text = format!(
            "{} {}
{}

",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            info,
            std::backtrace::Backtrace::force_capture()
        );
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("oviora-rs-panic.log")) {
            let _ = std::io::Write::write_all(&mut f, text.as_bytes());
        }
        eprintln!("{text}");
    }));
    // The shipped program's first start after an update from the Qt app: its settings come along
    if arg_after("--data-dir").is_none() && !std::env::args().any(|a| a == "--read-only") {
        let data = default_data_dir();
        if data.ends_with("runtime_local") {
            let taken = takeover::run(&data, oviora_rp::profile::default_dir().as_deref());
            if !taken.is_empty() {
                eprintln!("settings taken over from the Qt app: {}", taken.join(", "));
            }
        }
    }
    let start = Instant::now();
    let stats_file = arg_after("--stats").map(PathBuf::from);
    let exit_after = std::env::args().any(|a| a == "--exit");
    let test_video = arg_after("--test-video");
    // altyazi: --altyazi turns in-game subtitles on for this run (like OVIORA_TEST_SUBTITLE_FILE=1)
    let test_altyazi = std::env::args().any(|a| a == "--altyazi");
    let shots = arg_after("--shots");
    let exit_after_s = arg_after("--exit-after").and_then(|s| s.parse::<f64>().ok());
    let report: Arc<Mutex<EngineReport>> = Arc::new(Mutex::new(EngineReport::default()));
    // The software renderer: no swapchain of the interface's own, so RTSS/OBS/NVIDIA overlays only ever see
    // the video's (the same reason the Qt app draws its interface in software by default)
    glass::set_platform().expect("winit + software renderer");

    let app = AppWindow::new().unwrap();
    // Hareket: the timed motions' clock (ui/motion.slint)
    app.global::<Sahne>().on_clock(move || start.elapsed().as_millis() as i64);
    // The opening scene only for a normal start: test runs and direct play go straight to their page
    if std::env::args().any(|a| a.starts_with("--play") || a.starts_with("--test-") || a.ends_with("-shots") || a == "--shots" || a == "--card-test" || a == "--no-splash") {
        app.set_splash_on(false);
    }
    // --reduced-motion: no endless animation (the light bar's pulse), as Oviora's own switch
    if std::env::args().any(|a| a == "--reduced-motion") {
        app.global::<Tema>().set_reduced(true);
    }
    if let Some(page) = arg_after("--page") {
        app.set_page(page.into());
    }
    if let Some(path) = &test_video {
        let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        app.set_stream_title(format!("Test videosu · {name}").into());
        app.set_page("stream".into());
    }
    let native: Rc<RefCell<Option<Native>>> = Rc::new(RefCell::new(None));
    let binder = live::Binder::start(
        &app,
        live::Options {
            data_dir: arg_after("--data-dir").map(PathBuf::from).unwrap_or_else(default_data_dir),
            read_only: std::env::args().any(|a| a == "--read-only"),
            version: arg_after("--client-version"),
            server_code: arg_after("--server-code"),
        },
    );
    // ayarlar: bind Prefs global to Rust's own data folder and engine
    // paket: updates (download in the service, install when staged and no game runs, "Bu sürümde")
    let _update = update::start(&app, &binder, std::env::args().any(|a| a == "--read-only"));
    let settings_handle = Rc::new({
        let data_dir = arg_after("--data-dir").map(PathBuf::from).unwrap_or_else(default_data_dir);
        let read_only = std::env::args().any(|a| a == "--read-only");
        #[cfg(feature = "engine")]
        let lookup: settings::EngineLookup = {
            let native = native.clone();
            Rc::new(move || engine_handle(&native))
        };
        settings::bind(
            &app,
            data_dir,
            read_only,
            binder.clone(),
            #[cfg(feature = "engine")]
            lookup,
        )
    });
    // pro: the Pro panel inside the stream menu reads/patches the engine's settings; --pro-shots <prefix> takes
    // pictures of the panel alone (its own window, Window::take_snapshot)
    let _pro = pro::bind(
        &app,
        #[cfg(feature = "engine")]
        {
            let native = native.clone();
            Rc::new(move || engine_handle(&native))
        },
    );
    let _pro_shots = arg_after("--pro-shots").map(pro::shots);
    let player = Rc::new(Player {
        app: app.as_weak(),
        native: native.clone(),
        report: report.clone(),
        settings: settings_handle.clone(),
        last: RefCell::new(None),
    });
    stream_page::init(&app, native.clone(), report.clone());
    glass::init(&app);
    {
        let player = player.clone();
        binder.on_play_requested(move |target| player.play(target));
    }
    // diyalog: the pairing dialog plays through the same path once paired; the chat and the dialogs use the
    // service live.rs runs; the connecting screen follows the engine report
    let _connecting = {
        let play: Rc<dyn Fn(live::PlayTarget)> = {
            let player = player.clone();
            Rc::new(move |target| player.play(target))
        };
        guide::init(&app);
        pair::init(&app, binder.runtime().clone(), binder.service().cloned(), play.clone());
        dialogs::init(&app, play);
        profile::init(&app, binder.runtime().clone(), binder.service().cloned());
        chat::init(&app, binder.runtime().clone(), binder.service().cloned());
        cards::init(&app, binder.service().cloned(), binder.runtime().clone());
        pad_page::init(&app);
        game::init(
            &app,
            binder.service().cloned(),
            #[cfg(feature = "engine")]
            {
                let native = native.clone();
                Rc::new(move || engine_handle(&native))
            },
        );
        let player = player.clone();
        connecting::start(&app, report.clone(), move || player.again())
    };
    let _snow = snow::start(&app);
    // ctrl-o: bind the stream menu (engine handle, reconnect to the same console)
    #[cfg(feature = "engine")]
    shortcuts::bind(&app);
    let _stream_menu = {
        let reconnect: Option<Box<dyn Fn()>> = {
            let player = player.clone();
            cfg!(feature = "engine").then(|| Box::new(move || player.again()) as Box<dyn Fn()>)
        };
        stream_menu::bind(
            &app,
            stream_menu::Hooks {
                #[cfg(feature = "engine")]
                engine: {
                    let native = native.clone();
                    Rc::new(move || engine_handle(&native))
                },
                reconnect,
                open_chat: None,
            },
        )
    };
    // PSN "Oyna": leases and PSN go through the platform service
    #[cfg(feature = "engine")]
    stream::set_platform(binder.service().cloned(), binder.runtime().clone());
    // altyazi: subtitle OCR, translation pipeline, shared memory and Win32 layered overlay
    {
        let data_dir = arg_after("--data-dir").map(PathBuf::from).unwrap_or_else(default_data_dir);
        let read_only = std::env::args().any(|a| a == "--read-only");
        #[cfg(feature = "engine")]
        phone::init(&app, &data_dir, !read_only, binder.runtime().clone());
        subtitle::init(
            &app,
            data_dir,
            read_only,
            binder.service().cloned(),
            binder.runtime().clone(),
            #[cfg(feature = "engine")]
            {
                let native = native.clone();
                Rc::new(move || engine_handle(&native))
            },
            test_altyazi,
        );
        app.on_subtitle_key(|key, shift| subtitle::handle_shortcut(key.as_str(), shift));
        app.on_cancel_subtitle_select(subtitle::cancel_selecting_if_active);
    }
    let log: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

    {
        let (weak, native) = (app.as_weak(), native.clone());
        app.on_geometry_changed(move || {
            let app = weak.unwrap();
            let video = native.borrow_mut().as_mut().map(|n| {
                n.sync(&app);
                n.picture.hwnd()
            });
            // altyazi: attach the layered subtitle overlay child to the native video window (after the borrow:
            // the subtitle code looks the engine up through `native` again)
            if let Some(h) = video.filter(|h| !h.is_null()) {
                subtitle::attach_video_window(h);
            }
            #[cfg(feature = "engine")]
            backdrop::follow(&app, engine_handle(&native));
            // ctrl-o: the drawer's glass moves with every step of its slide
            glass::follow_menu(&app);
        });
    }
    app.on_quit_app(|| {
        let _ = slint::quit_event_loop();
    });
    // F11 / the menu: the host makes its window fullscreen and tells the presenter (pacing, memory protection)
    {
        let (weak, native) = (app.as_weak(), native.clone());
        app.on_toggle_fullscreen(move || {
            let app = weak.unwrap();
            let on = !app.window().is_fullscreen();
            app.window().set_fullscreen(on);
            app.set_fullscreen(on);
            #[cfg(feature = "engine")]
            if let Some(Native { picture: Picture::Engine(e), .. }) = native.borrow().as_ref() {
                let _ = e.set_fullscreen(on);
            }
            #[cfg(not(feature = "engine"))]
            let _ = &native;
        });
    }
    // ctrl-o: Ctrl+O opens the stream menu inside the window (a cover over the picture, ui/stream-menu.slint)
    {
        let weak = app.as_weak();
        app.on_toggle_overlay(move || {
            let app = weak.unwrap();
            // Not over the connecting scene (Ctrl+O, the pad's combination, a message): the game is not there yet
            if !app.get_overlay_open() && app.get_page() == "stream" && app.global::<Baglanti>().get_shown() {
                return;
            }
            app.set_overlay_open(!app.get_overlay_open());
        });
    }

    // --size <w>x<h>: the window's logical size (pictures of a taller home)
    if let Some((w, h)) = arg_after("--size").and_then(|s| s.split_once('x').and_then(|(w, h)| Some((w.parse::<f32>().ok()?, h.parse::<f32>().ok()?)))) {
        app.window().set_size(slint::LogicalSize::new(w, h));
    } else {
        stream_page::apply_startup_size(&app);
    }
    app.show().unwrap();

    // The window exists once the event loop runs: then create the child and start the "engine"
    let ready_timer = Rc::new(slint::Timer::default());
    {
        let (weak, native, log, me) = (app.as_weak(), native.clone(), log.clone(), Rc::downgrade(&ready_timer));
        let (report, test_video) = (report.clone(), test_video.clone());
        // ayarlar: keep handle to push saved engine settings once the engine is created
        let settings_ready = settings_handle.clone();
        ready_timer.start(slint::TimerMode::Repeated, Duration::from_millis(1), move || {
            if native.borrow().is_some() {
                return;
            }
            let app = weak.unwrap();
            let Some(main) = hwnd_of(app.window()) else { return };
            if unsafe { IsWindowVisible(main) } == 0 {
                return;
            }
            let shown_ms = ms_since_process_start();
            unsafe { SetWindowSubclass(main, Some(main_subclass), 1, 0) };
            #[cfg(feature = "engine")]
            {
                stream::set_main_window(main as isize);
                game_input::set_main_window(main as isize);
                folders::set_owner(main as isize);
            }
            let rect = video_rect(&app);
            #[cfg(feature = "engine")]
            let picture = match start_engine(main, rect, &report) {
                Some(e) => {
                    let _ = e.set_visible(false);
                    keep::load(e.handle());
                    if let Some(path) = &test_video {
                        if let Some(settings) = arg_after("--test-settings") {
                            let r = e.settings_patch_json(&settings);
                            report.lock().unwrap().log.push(format!("settings {settings} -> {r:?}"));
                        }
                        let r = e.open_file(path);
                        report.lock().unwrap().log.push(format!("open_file {path} -> {r:?}"));
                    }
                    Picture::Engine(e)
                }
                None => Picture::Missing,
            };
            #[cfg(not(feature = "engine"))]
            let picture = {
                let _ = (rect, &report, &test_video);
                let child = video::create_child(main);
                Picture::Pattern { child, renderer: video::Renderer::start(child) }
            };
            *native.borrow_mut() = Some(Native {
                main,
                picture,
                picture_ready: cfg!(not(feature = "engine")),
                last_rect: (0, 0, 0, 0, false),
                last_holes: None,
                region_sets: 0,
            });
            let video = native.borrow_mut().as_mut().map(|n| {
                n.sync(&app);
                n.picture.hwnd()
            });
            // altyazi: attach the layered subtitle overlay child to the native video window (after the borrow:
            // the subtitle code looks the engine up through `native` again)
            if let Some(h) = video.filter(|h| !h.is_null()) {
                subtitle::attach_video_window(h);
            }
            // ayarlar: apply saved engine preferences (V-Sync, volume)
            settings_ready.apply_engine_defaults();
            // Done: an idle app has no timer waking it
            if let Some(t) = me.upgrade() {
                t.stop();
            }
            log.borrow_mut().push(format!(
                "window visible: {shown_ms:.0} ms after process creation ({:.0} ms after main())",
                start.elapsed().as_secs_f64() * 1000.0
            ));
        });
    }

    // The event loop's own responsiveness while the video thread runs: a 16 ms timer's lateness
    let ui_lag = Rc::new(RefCell::new((0u64, 0f64, 0f64))); // ticks, worst lateness, sum
    let lag_timer = slint::Timer::default();
    if stats_file.is_some() {
        let ui_lag = ui_lag.clone();
        let mut last = Instant::now();
        lag_timer.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
            let now = Instant::now();
            let late = ((now - last).as_secs_f64() * 1000.0 - 16.0).max(0.0);
            last = now;
            let mut l = ui_lag.borrow_mut();
            l.0 += 1;
            if start.elapsed() > Duration::from_secs(3) {
                l.1 = l.1.max(late);
            }
            l.2 += late;
        });
    }

    // Measurements: idle on the home page is taken by the caller from outside; here the in-process numbers
    let stats_timer = slint::Timer::default();
    if let Some(file) = stats_file.clone() {
        let (native, log, ui_lag, report) = (native.clone(), log.clone(), ui_lag.clone(), report.clone());
        let when = match exit_after_s {
            Some(s) => ((s * 1000.0) as u64).saturating_sub(300).max(500),
            None => 8_000,
        };
        stats_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(when), move || {
            let (ws, private) = memory_mb();
            let mut out = log.borrow().clone();
            out.push(format!("memory: working set {ws:.1} MB, private {private:.1} MB"));
            #[cfg(not(feature = "engine"))]
            let _ = &report;
            if let Some(n) = native.borrow().as_ref() {
                match &n.picture {
                    #[cfg(not(feature = "engine"))]
                    Picture::Pattern { renderer, .. } => {
                        let s = renderer.stats.lock().unwrap().clone();
                        out.push(format!(
                            "video: {} frames, last second {:.2} fps, worst interval {:.2} ms, late (>25 ms) {}, draw+blit {:.2} ms, region updates {}",
                            s.frames, s.fps, s.worst_ms, s.late_frames, s.draw_ms, n.region_sets
                        ));
                    }
                    #[cfg(feature = "engine")]
                    _ => out.extend(engine_summary(&report, n.region_sets)),
                }
            }
            let l = *ui_lag.borrow();
            out.push(format!(
                "ui loop: {} ticks of a 16 ms timer, worst lateness {:.2} ms, mean {:.2} ms",
                l.0,
                l.1,
                l.2 / l.0.max(1) as f64
            ));
            let _ = std::fs::write(&file, out.join("\n") + "\n");
            if exit_after {
                let _ = slint::quit_event_loop();
            }
        });
    }

    // --shots <prefix>: pictures of this window with the engine's picture in it (PrintWindow on our own HWND)
    if let Some(prefix) = shots.clone() {
        let at = |ms: u64, f: Box<dyn FnOnce()>| slint::Timer::single_shot(Duration::from_millis(ms), f);
        let snap = {
            let (native, log) = (native.clone(), log.clone());
            move |name: &str| {
                let Some(main) = native.borrow().as_ref().map(|n| n.main) else { return };
                let path = PathBuf::from(format!("{prefix}{name}.png"));
                match shot::capture(main) {
                    Some(mut img) => {
                        // altyazi: composite layered child subtitle overlay onto the captured frame if visible
                        if let Some((vhwnd, ow, oh, obgra)) = subtitle::snapshot_for_capture() {
                            let (bx, by) = shot::client_origin(main);
                            let (vx, vy) = shot::client_origin(vhwnd);
                            subtitle::composite_premul_bgra(&mut img, ow, oh, &obgra, vx - bx, vy - by);
                        }
                        let (en, tr) = subtitle::current_line();
                        if !tr.is_empty() {
                            log.borrow_mut().push(format!("altyazi {name}: en=\"{en}\" tr=\"{tr}\""));
                        }
                        if let Some(parent) = path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let r = shot::save_png(&img, &path);
                        log.borrow_mut().push(format!("picture {} ({}x{}): {:?}", path.display(), img.w, img.h, r));
                    }
                    None => log.borrow_mut().push(format!("picture {}: capture failed", path.display())),
                }
            }
        };
        let s1 = snap.clone();
        at(4000, Box::new(move || s1("stream")));
        at(8000, Box::new(move || snap("stream2")));
    }

    // ctrl-o: --menu-shots <prefix>: the stream menu's sections and İstatistikler (PrintWindow on our own HWND)
    if let Some(prefix) = arg_after("--menu-shots") {
        let at = |ms: u64, f: Box<dyn FnOnce()>| slint::Timer::single_shot(Duration::from_millis(ms), f);
        let snap = {
            let (native, log) = (native.clone(), log.clone());
            move |name: &str| {
                let Some(main) = native.borrow().as_ref().map(|n| n.main) else { return };
                let path = PathBuf::from(format!("{prefix}{name}.png"));
                match shot::capture(main) {
                    Some(mut img) => {
                        // altyazi: composite layered child subtitle overlay onto the captured frame if visible
                        if let Some((vhwnd, ow, oh, obgra)) = subtitle::snapshot_for_capture() {
                            let (bx, by) = shot::client_origin(main);
                            let (vx, vy) = shot::client_origin(vhwnd);
                            subtitle::composite_premul_bgra(&mut img, ow, oh, &obgra, vx - bx, vy - by);
                        }
                        let (en, tr) = subtitle::current_line();
                        if !tr.is_empty() {
                            log.borrow_mut().push(format!("altyazi {name}: en=\"{en}\" tr=\"{tr}\""));
                        }
                        if let Some(parent) = path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let r = shot::save_png(&img, &path);
                        log.borrow_mut().push(format!("picture {} ({}x{}): {:?}", path.display(), img.w, img.h, r));
                    }
                    None => log.borrow_mut().push(format!("picture {}: capture failed", path.display())),
                }
            }
        };
        let w = app.as_weak();
        at(1500, Box::new(move || {
            let app = w.unwrap();
            app.set_page("stream".into());
            #[cfg(not(feature = "engine"))]
            stream_menu::fill_demo(&app);
            app.invoke_toggle_overlay();
        }));
        let sections = ["game", "settings", "picture", "subs", "subsphone", "keys", "chat"];
        for (i, section) in sections.iter().enumerate() {
            let (w, s) = (app.as_weak(), snap.clone());
            let section = section.to_string();
            let name = format!("menu-{section}");
            at(2500 + i as u64 * 1000, Box::new(move || {
                w.unwrap().global::<StreamMenuState>().set_section(section.as_str().into());
            }));
            at(3200 + i as u64 * 1000, Box::new(move || s(&name)));
        }
        let t = 2500 + sections.len() as u64 * 1000;
        let w = app.as_weak();
        at(t, Box::new(move || {
            let app = w.unwrap();
            app.invoke_toggle_overlay();
            app.global::<Prefs>().invoke_set_bool("showStreamStats".into(), true);
        }));
        let s = snap.clone();
        at(t + 800, Box::new(move || s("stats")));
        let w = app.as_weak();
        at(t + 1200, Box::new(move || {
            let app = w.unwrap();
            app.global::<Prefs>().invoke_set_bool("showStreamStats".into(), false);
            app.window().set_size(slint::LogicalSize::new(1600.0, 900.0));
            app.invoke_toggle_overlay();
            app.global::<StreamMenuState>().set_section("keys".into());
        }));
        let s = snap.clone();
        at(t + 2200, Box::new(move || s("menu-keys-wide")));
        at(t + 2600, Box::new(|| {
            let _ = slint::quit_event_loop();
        }));
    }

    // --play-psn: "Oyna" over PSN on the account's first PS5 (own or shared) once signed in (tests without clicking)
    if std::env::args().any(|a| a == "--play-psn") {
        let player = player.clone();
        let svc = binder.service().cloned();
        slint::Timer::single_shot(Duration::from_millis(6000), move || {
            let Some(svc) = &svc else { return };
            let snap = svc.snapshot();
            let pick = snap.account.as_ref().and_then(|a| {
                a.available.iter().find(|c| {
                    c.get("duid").and_then(|v| v.as_str()).is_some_and(|d| d.len() == 64)
                        && c.get("host").and_then(|v| v.as_str()).is_some_and(|h| !h.is_empty())
                })
            });
            if let Some(c) = pick {
                let s = |k: &str| c.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
                let target = live::PlayTarget::Psn { name: s("name"), host: s("host"), duid: s("duid"), mine: true };
                player.play(target);
            }
        });
    }
    // --play-lan <address>: "Oyna" on that LAN PS5 once the engine is up (tests without clicking);
    // --save-frame <path> <ms>: the engine writes its presented picture then
    if let Some(address) = arg_after("--play-lan") {
        let player = player.clone();
        slint::Timer::single_shot(Duration::from_millis(2000), move || {
            let target = live::PlayTarget::Lan {
                name: format!("PS5 · {address}"),
                address,
                host_id: String::new(),
                ready: true,
                running_app: String::new(),
                registered: true,
                pairing: String::new(),
            };
            player.play(target);
        });
    }
    #[cfg(feature = "engine")]
    if let (Some(path), Some(ms)) = (arg_after("--save-frame"), {
        let a: Vec<String> = std::env::args().collect();
        a.iter().position(|x| x == "--save-frame").and_then(|i| a.get(i + 2)).and_then(|s| s.parse::<u64>().ok())
    }) {
        let (native, log) = (native.clone(), log.clone());
        slint::Timer::single_shot(Duration::from_millis(ms), move || {
            if let Some(Native { picture: Picture::Engine(e), .. }) = native.borrow().as_ref() {
                let r = e.save_frame(&path);
                log.borrow_mut().push(format!("save_frame {path} -> {r:?}"));
            }
        });
    }

    // --exit-after <s>: a clean close (engine destroyed before the window)
    if let Some(s) = exit_after_s {
        slint::Timer::single_shot(Duration::from_secs_f64(s), || {
            let _ = slint::quit_event_loop();
        });
    }

    // --home-shots <prefix>: the live home and its two popovers (PrintWindow on our own HWND)
    if let Some(prefix) = arg_after("--home-shots") {
        let at = |ms: u64, f: Box<dyn FnOnce()>| slint::Timer::single_shot(Duration::from_millis(ms), f);
        let snap = {
            let (native, log) = (native.clone(), log.clone());
            move |name: &str| {
                let Some(main) = native.borrow().as_ref().map(|n| n.main) else { return };
                let path = PathBuf::from(format!("{prefix}{name}.png"));
                let r = shot::capture(main).map(|img| shot::save_png(&img, &path));
                log.borrow_mut().push(format!("picture {}: {:?}", path.display(), r.map(|r| r.is_ok())));
            }
        };
        let s1 = snap.clone();
        at(9000, Box::new(move || s1("")));
        let w = app.as_weak();
        at(9500, Box::new(move || w.unwrap().invoke_test_popover(1)));
        let s2 = snap.clone();
        at(10500, Box::new(move || s2("-notes")));
        let w = app.as_weak();
        at(11000, Box::new(move || w.unwrap().invoke_test_popover(2)));
        let s3 = snap.clone();
        at(13000, Box::new(move || s3("-history")));
        let w = app.as_weak();
        at(13500, Box::new(move || w.unwrap().invoke_test_popover(0)));
        // A dialog (Ayarlar is not in the Rust app yet: it says so)
        let w = app.as_weak();
        at(14000, Box::new(move || w.unwrap().global::<Live>().invoke_action("settings".into())));
        let s4 = snap.clone();
        at(15000, Box::new(move || s4("-dialog")));
    }

    // diyalog: --dialog-shots <prefix>: the pairing dialog, a confirmation, the PS5 keyboard and source, a chat
    // page with sample rows and the connecting screen (PrintWindow on our own HWND; nothing is sent or saved)
    if let Some(prefix) = arg_after("--dialog-shots") {
        let at = |ms: u64, f: Box<dyn FnOnce()>| slint::Timer::single_shot(Duration::from_millis(ms), f);
        let snap = {
            let (native, log) = (native.clone(), log.clone());
            move |name: &str| {
                let Some(main) = native.borrow().as_ref().map(|n| n.main) else { return };
                let path = PathBuf::from(format!("{prefix}{name}.png"));
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let r = shot::capture(main).map(|img| shot::save_png(&img, &path));
                log.borrow_mut().push(format!("picture {}: {:?}", path.display(), r.map(|r| r.is_ok())));
            }
        };
        let shot_report = report.clone();
        let steps: Vec<(&'static str, Box<dyn Fn(&AppWindow)>)> = vec![
            ("pair", Box::new(|_| {
                pair::open(Some(live::PlayTarget::Lan {
                    name: "Salon PS5".into(),
                    address: "192.168.1.20".into(),
                    host_id: String::new(),
                    ready: true,
                    running_app: String::new(),
                    registered: false,
                    pairing: String::new(),
                }))
            })),
            ("pair-error", Box::new(|app| {
                let d = app.global::<Diyalog>();
                d.set_pair_error(true);
                d.set_pair_status("Kaydedilemedi: kod ya da adres yanlış olabilir. Konsoldaki kodu ve adresi kontrol edip yeniden dene.".into());
            })),
            ("confirm", Box::new(|app| {
                app.global::<Diyalog>().set_pair_open(false);
                dialogs::confirm("Eşleştirmeyi kaldır", "Salon PS5 bu bilgisayardan kaldırılsın mı? Sonra yeniden eşleştirmen gerekir.", "Kaldır", true, |_| {});
            })),
            ("keyboard", Box::new(|app| {
                app.global::<Diyalog>().set_confirm_open(false);
                dialogs::keyboard("Merhaba", |_| {});
            })),
            ("source", Box::new(|app| {
                app.global::<Diyalog>().set_keyboard_open(false);
                dialogs::open_source(false);
            })),
            ("chat", Box::new(|app| {
                app.global::<Diyalog>().set_source_open(false);
                let s = app.global::<Sohbet>();
                let row = |kind: &str, id: i32, mine: bool, text: &str, time: &str, status: &str| ChatRow {
                    kind: kind.into(),
                    id,
                    mine,
                    sender: Default::default(),
                    text: text.into(),
                    time: time.into(),
                    status: status.into(),
                    seen: Default::default(),
                    first: id != 7,
                    last: id != 4,
                    initials: Default::default(),
                    who: Default::default(),
                };
                s.set_title("Deniz".into());
                s.set_subtitle("Çevrimiçi".into());
                s.set_online(true);
                s.set_initials("DE".into());
                s.set_rows(slint::ModelRc::new(slint::VecModel::from(vec![
                    row("day", 0, false, "Dün", "", ""),
                    row("msg", 1, false, "Akşam oynuyor muyuz?", "21:04", ""),
                    row("msg", 2, true, "Olur, PS5 boşta. Paylaştım.", "21:06", "read"),
                    row("day", 0, false, "Bugün", "", ""),
                    row("msg", 3, false, "Bağlandım, görüntü çok iyi 👍", "20:15", ""),
                    row("msg", 4, true, "Süper, kumanda da çalışıyor mu?", "20:16", "sent"),
                    row("msg", 7, true, "Uzun bir mesaj da böyle satırlara bölünüyor, saat ve tik işareti hep sağ altta kalıyor.", "20:16", "sending"),
                    row("msg", 5, true, "Bu gitmedi galiba", "20:17", "failed"),
                ])));
                s.set_typing("Deniz yazıyor…".into());
                s.set_open(true);
            })),
            ("chat-short", Box::new(|app| {
                let s = app.global::<Sohbet>();
                s.set_typing(Default::default());
                s.set_draft("Selam, akşam".into());
                let all = s.get_rows();
                use slint::Model;
                s.set_rows(slint::ModelRc::new(slint::VecModel::from(all.iter().skip(3).take(3).collect::<Vec<_>>())));
            })),
            ("chat-code", Box::new(|app| {
                let s = app.global::<Sohbet>();
                s.set_safety_code("12345 67890 12345 67890 12345 67890".into());
                s.set_key_changed("Deniz".into());
                s.set_show_code(true);
            })),
            ("tip", Box::new(|app| {
                app.global::<Sohbet>().set_open(false);
                app.global::<Ipucu>().invoke_show("Bu bilgisayarla aynı ağdaki PS5'lere doğrudan bağlanır; daha hızlıdır, PSN gerekmez".into(), 180.0, 330.0);
            })),
            ("connecting", Box::new(move |app| {
                app.global::<Ipucu>().set_on(false);
                app.global::<Sohbet>().set_open(false);
                // The screen follows the engine report (src/connecting.rs): a stage line as stream.rs writes it
                shot_report.lock().unwrap().status = "Oturum açılıyor…".into();
                app.set_page("home".into());
                app.set_stream_title("Salon PS5".into());
                let b = app.global::<Baglanti>();
                b.set_console("Salon PS5".into());
                b.set_status("Oturum açılıyor…".into());
                b.set_progress(0.4);
                b.set_shown(true);
                // Shown alone (the stream page's native picture would cover it in this build)
                app.set_page("stream".into());
            })),
        ];
        let mut t = 6000u64;
        for (name, step) in steps {
            let w = app.as_weak();
            at(t, Box::new(move || {
                if let Some(app) = w.upgrade() {
                    step(&app);
                }
            }));
            let s = snap.clone();
            at(t + 700, Box::new(move || s(name)));
            t += 1500;
        }
        if exit_after {
            at(t + 400, Box::new(|| {
                let _ = slint::quit_event_loop();
            }));
        }
    }

    // ayarlar: --settings-shots <prefix>: capture every settings section (PrintWindow on our own HWND)
    if let Some(prefix) = arg_after("--settings-shots") {
        let sections = ["general", "video", "stream", "audio", "consoles", "keys", "controllers", "subtitle", "account"];
        let at = |ms: u64, f: Box<dyn FnOnce()>| slint::Timer::single_shot(Duration::from_millis(ms), f);
        let mut t = 2000u64;
        for &sec in &sections {
            let w = app.as_weak();
            at(t, Box::new(move || {
                if let Some(app) = w.upgrade() {
                    app.invoke_open_settings(sec.into());
                }
            }));
            let (native, log, prefix) = (native.clone(), log.clone(), prefix.clone());
            at(t + 650, Box::new(move || {
                let Some(main) = native.borrow().as_ref().map(|n| n.main) else { return };
                let path = PathBuf::from(format!("{prefix}{sec}.png"));
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let r = shot::capture(main).map(|img| shot::save_png(&img, &path));
                log.borrow_mut().push(format!("picture {}: {:?}", path.display(), r.map(|r| r.is_ok())));
            }));
            t += 1200;
        }
        if exit_after {
            at(t + 400, Box::new(|| {
                let _ = slint::quit_event_loop();
            }));
        }
    }

    slint::run_event_loop().unwrap();
    #[cfg(feature = "engine")]
    keep::flush();
    // altyazi: stop OCR worker and flush shared translation memory before tearing down the engine
    subtitle::shutdown();
    #[cfg(feature = "engine")]
    phone::shutdown();
    #[cfg(feature = "engine")]
    stream::finish(Duration::from_secs(2));
    binder.shutdown();
    stream_page::shutdown();
    glass::shutdown();
    // The video (render thread or engine) stops before the window goes
    let closing = Instant::now();
    native.borrow_mut().take();
    if let Some(file) = &stats_file {
        let line = format!("closed: picture shut down in {:.0} ms\n", closing.elapsed().as_secs_f64() * 1000.0);
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(file) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

#[cfg(feature = "engine")]
fn engine_summary(report: &Arc<Mutex<EngineReport>>, region_sets: u64) -> Vec<String> {
    let r = report.lock().unwrap();
    let mut out: Vec<String> = r.log.clone();
    match r.stats {
        Some(s) => out.push(format!(
            "engine: transport {} · source {}x{} @ {:.2} fps · output {}x{} · present {:.2} fps (1% low {:.2}) · {} frames presented · late {:.2} ms · decode {:.2} ms · position {:.2} s · SR {} · HDR {} · VRAM {}/{} MiB · region updates {}",
            s.transport, s.source.0, s.source.1, s.source_fps, s.output.0, s.output.1, s.present_fps, s.present_low1_fps,
            s.frames, s.late_ms, s.decode_mean_ms, s.position_s, s.sr, s.hdr, s.vram.0, s.vram.1, region_sets
        )),
        None => out.push("engine: no stats yet".into()),
    }
    let (line, failed) = r.line();
    let own = &r.engine_status;
    out.push(format!("engine status: transport {} failed {failed} \"{}\"", r.transport, if failed || own.is_empty() { &line } else { own }));
    out
}
