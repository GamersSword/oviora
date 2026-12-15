// Spike: Oviora's interface in Slint (software renderer) around a native child HWND that stands in for the
// C++ video engine. Two answers to "Slint over the picture" are shown side by side:
//   * covers: Slint items over the picture are cut out of the child's window region (what main.cpp's
//     syncVideoCovers does for QML today);
//   * an owned top-level Slint window (the Ctrl+O drawer) that floats over the picture, layered, without
//     touching the child at all.
// --demo <dir> takes pictures of these windows only (PrintWindow on our own HWNDs), --stats <file> writes
// the measurements, --exit closes after the demo.
// With the cargo feature `engine` (cmake/OvioraRustApp.cmake) the picture is the real C++ video engine
// (engine.rs): --test-video <file> opens a file in it, --shots <prefix> takes pictures of this window,
// --exit-after <s> closes cleanly. Without the feature the GDI test pattern (video.rs) stands in.
// The home is bound to the platform service (live.rs): --data-dir <path> (default: default_data_dir()),
// --read-only (a copied session: nothing written, no messaging key, no update check, no Discord),
// --client-version <YYYY.MM.DD-HHMM>, --server-code <YAKAMOZ-SUNUCU-...>, --home-shots <prefix> (pictures of
// this window: home, notifications, history, a dialog), --size <w>x<h>.
#![windows_subsystem = "windows"]

#[cfg(feature = "engine")]
mod engine;
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
mod i18n;
mod lan;
mod live;
// diyalog: pairing, the generic dialogs, the chat page and the connecting screen
mod chat;
mod connecting;
mod dialogs;
mod pair;
// ayarlar: settings store and Slint Prefs bridge
mod prefs;
// pro: the Pro panel (Ctrl+O picture/sound inspector)
mod pro;
mod settings;
mod shot;
// ctrl-o: the stream menu (Ctrl+O) and İstatistikler
mod stream_menu;
#[cfg(feature = "engine")]
mod stream;
// mic: the computer's microphone to the PS5 (WASAPI capture, Opus)
#[cfg(feature = "engine")]
mod mic;
// altyazi: in-game subtitle OCR, translation and layered Win32 overlay
mod subtitle;
// paket: the updater's chip, install and "Bu sürümde"
mod update;
mod video;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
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

// What the main window's subclass needs to keep the drawer on the picture while the window moves
static OVERLAY_HWND: AtomicIsize = AtomicIsize::new(0);
static OVERLAY_SHOWN: AtomicBool = AtomicBool::new(false);
static VIDEO_RECT: Mutex<(i32, i32, i32, i32)> = Mutex::new((0, 0, 0, 0)); // physical, client-relative
const DRAWER_ALPHA: u8 = 240;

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

/// Puts the drawer over the right edge of the picture, in screen coordinates
fn place_drawer(main: HWND) {
    let drawer = OVERLAY_HWND.load(Ordering::Relaxed) as HWND;
    if drawer.is_null() || !OVERLAY_SHOWN.load(Ordering::Relaxed) {
        return;
    }
    let (vx, vy, vw, vh) = *VIDEO_RECT.lock().unwrap();
    let (ox, oy) = shot::client_origin(main);
    let scale = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(main) } as f64 / 96.0;
    let w = ((360.0 * scale) as i32).min(vw);
    unsafe {
        SetWindowPos(drawer, std::ptr::null_mut(), ox + vx + vw - w, oy + vy, w, vh, SWP_NOACTIVATE | SWP_NOZORDER);
    }
}

unsafe extern "system" fn main_subclass(h: HWND, m: u32, w: WPARAM, l: LPARAM, _id: usize, _data: usize) -> LRESULT {
    if m == WM_WINDOWPOSCHANGED {
        place_drawer(h);
    }
    unsafe { DefSubclassProc(h, m, w, l) }
}

/// What fills the video area: the engine's own child window, or the GDI stand-in
enum Picture {
    Pattern { child: HWND, renderer: video::Renderer },
    #[cfg(feature = "engine")]
    Engine(engine::Engine),
}

impl Picture {
    fn hwnd(&self) -> HWND {
        match self {
            Picture::Pattern { child, .. } => *child,
            #[cfg(feature = "engine")]
            Picture::Engine(e) => e.video_hwnd() as HWND,
        }
    }

    fn place(&self, rect: (i32, i32, i32, i32), visible: bool) {
        match self {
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
        }
    }
}

/// The engine's last report, written from its notifier thread and read by the UI timers
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
#[derive(Default)]
struct EngineReport {
    stats: Option<EngineStatsLite>,
    status: String,
    transport: i32,
    failed: bool,
    log: Vec<String>,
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
    hdr: bool,
    sr: bool,
    vram: (u64, u64),
}

#[cfg_attr(not(feature = "engine"), allow(dead_code))]
impl EngineStatsLite {
    fn header_text(&self) -> String {
        let mut t = format!("{:.1} fps · {}x{}", self.present_fps, self.source.0, self.source.1);
        if self.output != self.source && self.output.0 > 0 {
            t += &format!(" → {}x{}", self.output.0, self.output.1);
        }
        t += &format!(" · {} kare · gecikme {:.1} ms", self.frames, self.late_ms);
        if self.decode_mean_ms >= 0.0 {
            t += &format!(" · çözme {:.1} ms", self.decode_mean_ms);
        }
        if self.hdr {
            t += " · HDR";
        }
        t
    }
}

struct Native {
    main: HWND,
    picture: Picture,
    // The engine's window stays hidden until its first presented frame (it is blank while the GPU starts)
    picture_ready: bool,
    last_rect: (i32, i32, i32, i32, bool),
    last_holes: Vec<(i32, i32, i32, i32, i32)>,
    region_sets: u64,
}

impl Native {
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
            self.last_holes.clear();
            place_drawer(self.main);
        }
        if !visible {
            return;
        }
        let mut holes = vec![(px(app.get_chip_x()), px(app.get_chip_y()), px(app.get_chip_w()), px(app.get_chip_h()), px(36.0))];
        if app.get_menu_open() {
            holes.push((px(app.get_menu_x()), px(app.get_menu_y()), px(app.get_menu_w()), px(app.get_menu_h()), px(16.0)));
        }
        // ctrl-o: the stream menu (square) and the statistics panel are cut out of the picture too
        if app.get_smenu_shown() {
            holes.push((px(app.get_smenu_x()), px(app.get_smenu_y()), px(app.get_smenu_w()), px(app.get_smenu_h()), 0));
        }
        if app.get_sstats_shown() {
            holes.push((px(app.get_sstats_x()), px(app.get_sstats_y()), px(app.get_sstats_w()), px(app.get_sstats_h()), px(20.0)));
        }
        for hole in holes.iter_mut() {
            hole.0 -= rect.0;
            hole.1 -= rect.1;
        }
        if holes == self.last_holes {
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
        self.last_holes = holes;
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
    let push = |report: &Arc<Mutex<EngineReport>>, line: String| report.lock().unwrap().log.push(line);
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
        let mut r = sink_report.lock().unwrap();
        match ev {
            engine::Event::SubtitleSample(_) => unreachable!(),
            engine::Event::State { session_id, transport, failed, status } => {
                r.log.push(format!("state session={session_id} transport={transport} failed={failed} status={status}"));
                r.transport = transport;
                r.failed = failed;
                r.status = i18n::text(&status);
            }
            engine::Event::Stats(s) => {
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
                    hdr: s.video_hdr_active != 0,
                    sr: s.sr_active != 0,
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

/// "Oyna" on a console row: a PS5 on this network connects with the Rust session (oviora-rp) using the installed
/// app's pairing, its picture and sound go into the engine. PSN targets (lease first) come with the holepunch step.
fn play_requested(console: live::PlayTarget, app: &AppWindow, native: &Rc<RefCell<Option<Native>>>, report: &Arc<Mutex<EngineReport>>) {
    let title = match &console {
        live::PlayTarget::Psn { name, .. } | live::PlayTarget::Lan { name, .. } => name.clone(),
    };
    app.set_stream_title(title.into());
    let set_status = {
        let report = report.clone();
        move |text: String, failed: bool| {
            let mut r = report.lock().unwrap();
            r.status = text;
            r.failed = failed;
        }
    };
    let address = match console {
        live::PlayTarget::Lan { address, .. } => address,
        live::PlayTarget::Psn { host, duid, .. } => {
            app.set_page("stream".into());
            #[cfg(feature = "engine")]
            {
                let engine = match native.borrow().as_ref().map(|n| &n.picture) {
                    Some(Picture::Engine(e)) => e.handle(),
                    _ => {
                        set_status("Görüntü motoru hazır değil".into(), true);
                        return;
                    }
                };
                if let Err(e) = stream::start_psn(engine, &host, &duid, Box::new(set_status.clone())) {
                    set_status(e, true);
                }
            }
            #[cfg(not(feature = "engine"))]
            {
                let _ = (host, duid);
                set_status("Bu derlemede görüntü motoru yok".into(), true);
            }
            return;
        }
    };
    app.set_page("stream".into());
    #[cfg(feature = "engine")]
    {
        let engine = match native.borrow().as_ref().map(|n| &n.picture) {
            Some(Picture::Engine(e)) => e.handle(),
            _ => {
                set_status("Görüntü motoru hazır değil".into(), true);
                return;
            }
        };
        if let Err(e) = stream::start_lan(engine, &address, Box::new(set_status.clone())) {
            set_status(e, true);
        }
    }
    #[cfg(not(feature = "engine"))]
    {
        let _ = (native, address);
        set_status("Bu derlemede görüntü motoru yok".into(), true);
    }
}

fn main() {
    // The engine re-runs this exe for its helper processes (AMD HIP self-test, FG probe): answer those first
    #[cfg(feature = "engine")]
    if let Some(code) = engine::child_main() {
        std::process::exit(code);
    }
    let start = Instant::now();
    let demo_dir = arg_after("--demo").map(PathBuf::from);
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
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select()
        .expect("winit + software renderer");

    let app = AppWindow::new().unwrap();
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
    // ctrl-o: the console played last (the menu's "Kaliteyi düşür ve yeniden bağlan" connects to it again)
    let last_played: Rc<RefCell<Option<live::PlayTarget>>> = Rc::new(RefCell::new(None));
    {
        let (weak, native, report) = (app.as_weak(), native.clone(), report.clone());
        // ctrl-o: remembers the console
        let last_played = last_played.clone();
        binder.on_play_requested(move |console| {
            *last_played.borrow_mut() = Some(console.clone());
            if let Some(app) = weak.upgrade() {
                play_requested(console, &app, &native, &report);
            }
        });
    }
    // diyalog: the pairing dialog plays through the same path once paired; the chat and the dialogs use the
    // service live.rs runs; the connecting screen follows the engine report
    let _connecting = {
        let (weak, native, rep, last_played) = (app.as_weak(), native.clone(), report.clone(), last_played.clone());
        let play: Rc<dyn Fn(live::PlayTarget)> = Rc::new(move |console| {
            *last_played.borrow_mut() = Some(console.clone());
            if let Some(app) = weak.upgrade() {
                play_requested(console, &app, &native, &rep);
            }
        });
        pair::init(&app, binder.runtime().clone(), binder.service().cloned(), play.clone());
        dialogs::init(&app, play);
        chat::init(&app, binder.runtime().clone(), binder.service().cloned());
        connecting::start(&app, report.clone())
    };
    // ctrl-o: bind the stream menu (engine handle, reconnect to the same console)
    let _stream_menu = {
        #[cfg(feature = "engine")]
        let reconnect: Option<Box<dyn Fn()>> = {
            let (weak, native, report, last_played) = (app.as_weak(), native.clone(), report.clone(), last_played.clone());
            Some(Box::new(move || {
                let console = last_played.borrow().clone();
                if let (Some(app), Some(console)) = (weak.upgrade(), console) {
                    play_requested(console, &app, &native, &report);
                }
            }))
        };
        #[cfg(not(feature = "engine"))]
        let reconnect: Option<Box<dyn Fn()>> = {
            let _ = &last_played;
            None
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
    let drawer = StreamMenuWindow::new().unwrap();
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
            if let Some(h) = video {
                subtitle::attach_video_window(h);
            }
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
    // ctrl-o: Ctrl+O opens the stream menu inside the window (a cover over the picture, ui/stream-menu.slint);
    // the owned StreamMenuWindow stays defined for the --demo pictures but is no longer shown
    let toggle = {
        let (weak, dweak) = (app.as_weak(), drawer.as_weak());
        move || {
            let app = weak.unwrap();
            let open = !app.get_overlay_open();
            app.set_overlay_open(open);
            OVERLAY_SHOWN.store(false, Ordering::Relaxed);
            let _ = dweak.upgrade().map(|d| d.hide());
        }
    };
    let toggle = Rc::new(toggle);
    {
        let t = toggle.clone();
        app.on_toggle_overlay(move || t());
    }
    {
        let weak = app.as_weak();
        drawer.on_close_menu(move || weak.unwrap().invoke_toggle_overlay());
    }

    // --size <w>x<h>: the window's logical size (pictures of a taller home)
    if let Some((w, h)) = arg_after("--size").and_then(|s| s.split_once('x').and_then(|(w, h)| Some((w.parse::<f32>().ok()?, h.parse::<f32>().ok()?)))) {
        app.window().set_size(slint::LogicalSize::new(w, h));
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
            stream::set_main_window(main as isize);
            let s = app.window().scale_factor();
            let px = |v: f32| (v * s).round() as i32;
            let rect = (px(app.get_video_x()), px(app.get_video_y()), px(app.get_video_w()), px(app.get_video_h()));
            #[cfg(feature = "engine")]
            let picture = match start_engine(main, rect, &report) {
                Some(e) => {
                    let _ = e.set_visible(false);
                    if let Some(path) = &test_video {
                        let r = e.open_file(path);
                        report.lock().unwrap().log.push(format!("open_file {path} -> {r:?}"));
                    }
                    Some(Picture::Engine(e))
                }
                None => None,
            };
            #[cfg(not(feature = "engine"))]
            let picture: Option<Picture> = {
                let _ = (rect, &report, &test_video);
                None
            };
            let picture = picture.unwrap_or_else(|| {
                let child = video::create_child(main);
                Picture::Pattern { child, renderer: video::Renderer::start(child) }
            });
            let picture_ready = matches!(picture, Picture::Pattern { .. });
            *native.borrow_mut() = Some(Native {
                main,
                picture,
                picture_ready,
                last_rect: (0, 0, 0, 0, false),
                last_holes: Vec::new(),
                region_sets: 0,
            });
            let video = native.borrow_mut().as_mut().map(|n| {
                n.sync(&app);
                n.picture.hwnd()
            });
            // altyazi: attach the layered subtitle overlay child to the native video window (after the borrow:
            // the subtitle code looks the engine up through `native` again)
            if let Some(h) = video {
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

    // The fps line (Rust -> Slint binding while the video runs)
    let fps_timer = slint::Timer::default();
    {
        let (weak, dweak, native, report) = (app.as_weak(), drawer.as_weak(), native.clone(), report.clone());
        fps_timer.start(slint::TimerMode::Repeated, Duration::from_millis(500), move || {
            if weak.unwrap().get_page() != "stream" {
                return;
            }
            #[cfg(not(feature = "engine"))]
            let _ = &report;
            #[cfg(feature = "engine")]
            if let Some(n) = native.borrow_mut().as_mut() {
                let presented = report.lock().unwrap().stats.is_some_and(|s| s.frames > 0);
                if presented && !n.picture_ready {
                    n.picture_ready = true;
                    n.sync(&weak.unwrap());
                }
            }
            let text = match native.borrow().as_ref().map(|n| &n.picture) {
                Some(Picture::Pattern { renderer, .. }) => {
                    let s = renderer.stats.lock().unwrap().clone();
                    (s.frames > 0).then(|| format!("{:.1} fps · en kötü {:.1} ms · çizim {:.2} ms", s.fps, s.worst_ms, s.draw_ms))
                }
                #[cfg(feature = "engine")]
                Some(Picture::Engine(_)) => {
                    let r = report.lock().unwrap();
                    match (r.failed, r.stats) {
                        (true, _) => Some(format!("hata: {}", r.status)),
                        (false, Some(s)) if s.frames > 0 => Some(s.header_text()),
                        _ => (!r.status.is_empty()).then(|| r.status.clone()),
                    }
                }
                None => None,
            };
            if let Some(text) = text {
                weak.unwrap().set_fps_text(text.clone().into());
                dweak.unwrap().set_fps_text(text.into());
            }
        });
    }

    // --demo: the three pictures, then the measurements
    if let Some(dir) = demo_dir.clone() {
        let _ = std::fs::create_dir_all(&dir);
        let at = |ms: u64, f: Box<dyn FnOnce()>| slint::Timer::single_shot(Duration::from_millis(ms), f);
        let main_of = {
            let native = native.clone();
            move || native.borrow().as_ref().map(|n| n.main)
        };
        let save = {
            let log = log.clone();
            move |img: Option<shot::Image>, name: &str, dir: &PathBuf| match img {
                Some(img) => {
                    let p = dir.join(name);
                    let r = shot::save_png(&img, &p);
                    log.borrow_mut().push(format!("picture {} ({}x{}): {:?}", p.display(), img.w, img.h, r));
                }
                None => log.borrow_mut().push(format!("picture {name}: capture failed")),
            }
        };
        let (m1, s1, d1) = (main_of.clone(), save.clone(), dir.clone());
        at(2500, Box::new(move || {
            if let Some(h) = m1() {
                s1(shot::capture(h), "slint-home.png", &d1);
            }
        }));
        let w = app.as_weak();
        at(3000, Box::new(move || w.unwrap().set_page("stream".into())));
        let w = app.as_weak();
        at(4500, Box::new(move || w.unwrap().set_menu_open(true)));
        let (m2, s2, d2) = (main_of.clone(), save.clone(), dir.clone());
        at(5200, Box::new(move || {
            if let Some(h) = m2() {
                s2(shot::capture(h), "slint-video-menu.png", &d2);
            }
        }));
        let w = app.as_weak();
        at(5600, Box::new(move || {
            let app = w.unwrap();
            app.set_menu_open(false);
            app.invoke_toggle_overlay();
        }));
        let (m3, s3, d3) = (main_of.clone(), save.clone(), dir.clone());
        at(7000, Box::new(move || {
            let Some(h) = m3() else { return };
            let Some(mut base) = shot::capture(h) else { return };
            let drawer = OVERLAY_HWND.load(Ordering::Relaxed) as HWND;
            if !drawer.is_null() {
                if let Some(top) = shot::capture(drawer) {
                    let (bx, by) = shot::client_origin(h);
                    let (tx, ty) = shot::client_origin(drawer);
                    shot::blend(&mut base, &top, tx - bx, ty - by, DRAWER_ALPHA);
                }
            }
            s3(Some(base), "slint-video-overlay.png", &d3);
        }));
    }

    // Measurements: idle on the home page is taken by the caller from outside; here the in-process numbers
    let stats_timer = slint::Timer::default();
    if let Some(file) = stats_file.clone() {
        let (native, log, ui_lag, report) = (native.clone(), log.clone(), ui_lag.clone(), report.clone());
        let when = match exit_after_s {
            Some(s) => ((s * 1000.0) as u64).saturating_sub(300).max(500),
            None if demo_dir.is_some() => 12_000,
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
                    Picture::Pattern { renderer, .. } => {
                        let s = renderer.stats.lock().unwrap().clone();
                        out.push(format!(
                            "video: {} frames, last second {:.2} fps, worst interval {:.2} ms, late (>25 ms) {}, draw+blit {:.2} ms, region updates {}",
                            s.frames, s.fps, s.worst_ms, s.late_frames, s.draw_ms, n.region_sets
                        ));
                    }
                    #[cfg(feature = "engine")]
                    Picture::Engine(_) => out.extend(engine_summary(&report, n.region_sets)),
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
        let w = app.as_weak();
        at(5000, Box::new(move || w.unwrap().set_menu_open(true)));
        let s2 = snap.clone();
        at(6000, Box::new(move || s2("menu")));
        let w = app.as_weak();
        at(6500, Box::new(move || w.unwrap().set_menu_open(false)));
        let s3 = snap.clone();
        at(8000, Box::new(move || s3("stream2")));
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
        let sections = ["game", "settings", "picture", "sound", "subs", "subsphone", "keys", "chat"];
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
        let (weak, native, report) = (app.as_weak(), native.clone(), report.clone());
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
                play_requested(target, &weak.unwrap(), &native, &report);
            }
        });
    }
    // --play-lan <address>: "Oyna" on that LAN PS5 once the engine is up (tests without clicking);
    // --save-frame <path> <ms>: the engine writes its presented picture then
    if let Some(address) = arg_after("--play-lan") {
        let (weak, native, report) = (app.as_weak(), native.clone(), report.clone());
        slint::Timer::single_shot(Duration::from_millis(2000), move || {
            let target = live::PlayTarget::Lan {
                name: format!("PS5 · {address}"),
                address,
                host_id: String::new(),
                ready: true,
                running_app: String::new(),
                registered: true,
            };
            play_requested(target, &weak.unwrap(), &native, &report);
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
                };
                s.set_title("Deniz".into());
                s.set_initials("DE".into());
                s.set_rows(slint::ModelRc::new(slint::VecModel::from(vec![
                    row("day", 0, false, "Dün", "", ""),
                    row("msg", 1, false, "Akşam oynuyor muyuz?", "21:04", ""),
                    row("msg", 2, true, "Olur, PS5 boşta. Paylaştım.", "21:06", "read"),
                    row("day", 0, false, "Bugün", "", ""),
                    row("msg", 3, false, "Bağlandım, görüntü çok iyi 👍", "20:15", ""),
                    row("msg", 4, true, "Süper, kumanda da çalışıyor mu?", "20:16", "sent"),
                    row("msg", 5, true, "Bu gitmedi galiba", "20:17", "failed"),
                ])));
                s.set_typing("Deniz yazıyor…".into());
                app.set_page("chat".into());
            })),
            ("connecting", Box::new(move |app| {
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
    // altyazi: stop OCR worker and flush shared translation memory before tearing down the engine
    subtitle::shutdown();
    #[cfg(feature = "engine")]
    stream::stop();
    binder.shutdown();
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
    drop(toggle);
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
    out.push(format!("engine status: transport {} failed {} \"{}\"", r.transport, r.failed, r.status));
    out
}
