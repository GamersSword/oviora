//! The stream page's life around the picture (Qt: Main.qml's window rules): entering and leaving it, the return
//! home when the stream ends, the window it asks for (Görüntü → Pencere), the pointer over the picture, the
//! double click for full screen, and closing the program during a stream (Genel → Yayından çıkınca).
//! Everything here runs on the UI thread.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{CloseRequestResponse, ComponentHandle};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, ScreenToClient,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::connecting::Reveal;
use crate::notices::Notices;
use crate::{AppWindow, Baglanti, Diyalog, EngineReport, Native, Prefs};

/// In full screen the pointer goes after this long without movement, whatever the setting (Main.qml fullHide)
const FULLSCREEN_IDLE: Duration = Duration::from_millis(1600);
/// Closing during a stream waits this long for the PS5 to end it
const CLOSE_LIMIT: Duration = Duration::from_secs(4);

/// The picture is on screen with nothing to click over it
static CLEAR: AtomicBool = AtomicBool::new(false);
static POINTER_HIDDEN: AtomicBool = AtomicBool::new(false);
static DOUBLE_CLICK: AtomicBool = AtomicBool::new(true);

#[derive(Clone, Copy, PartialEq)]
enum Applied {
    Nothing,
    Maximized,
    Fullscreen,
}

struct Page {
    app: slint::Weak<AppWindow>,
    native: Rc<RefCell<Option<Native>>>,
    report: Arc<Mutex<EngineReport>>,
    /// What the stream changed on the window; it goes back when the page closes
    applied: Cell<Applied>,
    /// "PS5 dinlenme moduna geçsin mi?" is open: the program closes with its answer
    asking: Cell<bool>,
    /// The program closes once the stream has ended (or after CLOSE_LIMIT)
    closing: Cell<Option<Instant>>,
    pointer: Cell<(i32, i32)>,
    moved: Cell<Instant>,
    last_press: Cell<Option<(Instant, i32, i32)>>,
    /// Bağlantıyı kes: what stands over the game is fading
    clearing: Cell<bool>,
    notices: RefCell<Notices>,
    /// The stream comes over the internet (PSN), not the home network
    internet: Cell<bool>,
    #[cfg(feature = "engine")]
    work: RefCell<crate::applying::Watch>,
    timer: slint::Timer,
}

thread_local! {
    static PAGE: RefCell<Option<Rc<Page>>> = const { RefCell::new(None) };
}

fn page() -> Option<Rc<Page>> {
    PAGE.with(|p| p.borrow().clone())
}

pub fn init(app: &AppWindow, native: Rc<RefCell<Option<Native>>>, report: Arc<Mutex<EngineReport>>) {
    let page = Rc::new(Page {
        app: app.as_weak(),
        native,
        report,
        applied: Cell::new(Applied::Nothing),
        asking: Cell::new(false),
        closing: Cell::new(None),
        pointer: Cell::new((0, 0)),
        moved: Cell::new(Instant::now()),
        last_press: Cell::new(None),
        clearing: Cell::new(false),
        notices: RefCell::new(Notices::default()),
        internet: Cell::new(false),
        #[cfg(feature = "engine")]
        work: RefCell::default(),
        timer: slint::Timer::default(),
    });
    page.timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), || {
        if let Some(p) = self::page() {
            p.tick();
        }
    });
    PAGE.with(|p| *p.borrow_mut() = Some(page));
    app.window().on_close_requested(|| self::page().map_or(CloseRequestResponse::HideWindow, |p| p.close_requested()));
    app.on_dismiss_confirm(|| {
        if let Some(p) = self::page() {
            p.asking.set(false);
            if let Some(app) = p.app.upgrade() {
                app.global::<Diyalog>().invoke_confirm_done(false);
            }
        }
    });
}

/// "Oyna": the page opens with the window the settings ask for.
pub fn enter(internet: bool) {
    let Some(p) = page() else { return };
    let Some(app) = p.app.upgrade() else { return };
    p.notices.borrow_mut().begin(&app, internet);
    p.internet.set(internet);
    if app.get_page() == "stream" {
        return;
    }
    p.moved.set(Instant::now());
    app.set_page("stream".into());
    crate::connecting::now();
    match app.global::<Prefs>().invoke_get_str(0, "streamWindow".into(), "normal".into()).as_str() {
        "fullscreen" if !app.window().is_fullscreen() => {
            app.invoke_toggle_fullscreen();
            p.applied.set(Applied::Fullscreen);
        }
        "maximized" if !app.window().is_maximized() && !app.window().is_fullscreen() => {
            app.window().set_maximized(true);
            p.applied.set(Applied::Maximized);
        }
        _ => {}
    }
}

/// Bağlantıyı kes: the last picture falls into the centre (ui/motion.slint LeavingEffect), the session ends under it.
pub fn leave_softly() {
    let Some(p) = page() else { return };
    let Some(app) = p.app.upgrade() else { return };
    if app.get_page() != "stream" || app.global::<crate::Delik>().get_shown() {
        return;
    }
    // What stands over the game goes first (the menu slides out in 300 ms, the rest fades), so that it is not in
    // the picture
    let menu = app.get_overlay_open();
    if menu {
        app.invoke_toggle_overlay();
    }
    if menu || !p.clearing.replace(true) {
        p.clearing.set(true);
        crate::glass::fade();
        slint::Timer::single_shot(Duration::from_millis(if menu { 340 } else { 240 }), leave_softly);
        return;
    }
    p.clearing.set(false);
    crate::glass::follow(&app, None);
    // SAFETY: waits for the desktop's next picture, without them
    unsafe { windows_sys::Win32::Graphics::Dwm::DwmFlush() };
    let video = p.native.borrow().as_ref().map(|n| n.picture.hwnd()).filter(|h| !h.is_null());
    let picture = video.filter(|_| app.get_video_visible() && !app.global::<crate::Tema>().get_reduced()).and_then(last_picture);
    let Some(picture) = picture else {
        leave();
        return;
    };
    let d = app.global::<crate::Delik>();
    d.on_end_session(|| {
        // Unless the stream ended by itself meanwhile
        if self::page().and_then(|p| p.app.upgrade()).is_some_and(|a| a.get_page() == "stream") {
            leave();
        }
    });
    d.invoke_begin(picture);
}

/// What the video window shows, at most 960 px wide: it only shrinks from here, and is drawn on every step
fn last_picture(video: windows_sys::Win32::Foundation::HWND) -> Option<slint::Image> {
    let img = crate::shot::capture(video)?;
    let f = img.w.div_ceil(960).max(1);
    let (w, h) = (img.w / f, img.h / f);
    if w == 0 || h == 0 {
        return None;
    }
    let mut buf = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(w as u32, h as u32);
    for (i, px) in buf.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (i % w * f, i / w * f);
        let mut sum = [0u32; 3];
        for row in y..y + f {
            for p in img.bgra[(row * img.w + x) * 4..][..f * 4].chunks_exact(4) {
                sum[0] += u32::from(p[2]);
                sum[1] += u32::from(p[1]);
                sum[2] += u32::from(p[0]);
            }
        }
        let n = (f * f) as u32;
        *px = slint::Rgb8Pixel { r: (sum[0] / n) as u8, g: (sum[1] / n) as u8, b: (sum[2] / n) as u8 };
    }
    Some(slint::Image::from_rgb8(buf))
}

/// Back to the home page: the session, the engine's stream and what was open over the picture end with it.
pub fn leave() {
    let Some(p) = page() else { return };
    let Some(app) = p.app.upgrade() else { return };
    #[cfg(feature = "engine")]
    {
        crate::stream::stop();
        // Nothing borrowed while the engine works: its callbacks may look it up again
        let engine = crate::engine_handle(&p.native);
        if let Some(e) = engine {
            let _ = e.close();
        }
    }
    if app.get_overlay_open() {
        app.invoke_toggle_overlay();
    }
    // The PS5's own questions end with its session; a card that is not about the stream stays
    let d = app.global::<Diyalog>();
    if d.get_keyboard_open() {
        d.invoke_keyboard_done(false, Default::default());
    }
    if p.asking.get() {
        d.invoke_confirm_done(false);
    }
    p.report.lock().unwrap().begin();
    if app.get_fullscreen() {
        app.invoke_toggle_fullscreen();
    }
    if p.applied.replace(Applied::Nothing) == Applied::Maximized && app.window().is_maximized() {
        app.window().set_maximized(false);
    }
    let b = app.global::<Baglanti>();
    b.set_shown(false);
    b.set_holding(false);
    b.set_leaving(false);
    b.set_failed(false);
    b.set_cancel_armed(false);
    b.set_cancel_allowed(false);
    if app.get_page() == "stream" {
        app.set_page("home".into());
    }
    p.clearing.set(false);
    crate::glass::follow(&app, None);
    p.show_picture(&app, false);
    p.follow_pointer(&app, false);
    p.notices.borrow_mut().end(&app);
}

/// Before the video window goes: what hangs on it
pub fn shutdown() {
    PAGE.with(|p| p.borrow_mut().take());
}

/// The stream ended by itself (the PS5 went to rest, another device took over): home again.
#[cfg(feature = "engine")]
pub fn ended() {
    leave();
}

/// The pad's combination opens and closes the stream menu like Ctrl+O.
#[cfg(feature = "engine")]
pub fn toggle_menu() {
    let Some(app) = page().and_then(|p| p.app.upgrade()) else { return };
    let d = app.global::<Diyalog>();
    if app.get_page() == "stream" && !d.get_keyboard_open() && !d.get_confirm_open() && !app.global::<Baglanti>().get_shown() {
        app.invoke_toggle_overlay();
    }
}

/// The stream comes over the internet
pub fn internet() -> bool {
    page().is_some_and(|p| p.internet.get())
}

impl Page {
    /// Whether the game is on screen, or still behind the connecting scene
    fn shows(&self, app: &AppWindow) -> Reveal {
        let picture = app.get_page() == "stream" && self.report.lock().unwrap().shows_picture();
        crate::connecting::reveal(app, picture, self.internet.get())
    }

    fn tick(&self) {
        let Some(app) = self.app.upgrade() else { return };
        #[cfg(feature = "engine")]
        if self.closing.get().is_some_and(|t| !crate::stream::active() || t.elapsed() >= CLOSE_LIMIT) {
            self.closing.set(None);
            let _ = slint::quit_event_loop();
            return;
        }
        let at = self.shows(&app);
        let shows = at == Reveal::Shown;
        #[cfg(feature = "engine")]
        {
            // They share one tap: the one that ends goes first
            let engine = || crate::engine_handle(&self.native);
            let holds = matches!(at, Reveal::Holding | Reveal::Leaving);
            if holds {
                crate::backdrop::follow(&app, engine());
            }
            crate::backdrop::still(&app, engine(), holds);
            if !holds {
                crate::backdrop::follow(&app, engine());
            }
        }
        self.show_picture(&app, shows);
        crate::settings::picture_shows(shows);
        let clear = shows && app.get_keys_allowed() && !crate::subtitle::selecting();
        self.follow_pointer(&app, clear);
        let stats = self.report.lock().unwrap().stats.filter(|_| shows);
        self.notices.borrow_mut().tick(&app, stats.as_ref());
        self.follow_glass(&app, shows);
        crate::game::tick(&app, shows);
        crate::cards::tick(&app, shows, stats.as_ref(), self.internet.get());
        self.follow_work(&app, stats.as_ref());
    }

    /// The notice while changed settings are being built (applying.rs)
    fn follow_work(&self, app: &AppWindow, stats: Option<&crate::EngineStatsLite>) {
        #[cfg(feature = "engine")]
        {
            let mut work = self.work.borrow_mut();
            let want = stats.and_then(|_| crate::engine_handle(&self.native)).and_then(|e| e.settings_get_json(0).ok()).and_then(|t| {
                let v: serde_json::Value = serde_json::from_str(&t).ok()?;
                let n = |k: &str| v.get(k).and_then(serde_json::Value::as_f64).map(|f| f as i64);
                Some((n("multiplier")?, n("frame_generation_backend")?))
            });
            let (Some(s), Some(want)) = (stats, want) else {
                *work = Default::default();
                app.global::<crate::Kartlar>().set_work_shown(false);
                return;
            };
            crate::cards::work(app, work.step(Instant::now(), s.applying, want, s.fg));
        }
        #[cfg(not(feature = "engine"))]
        let _ = (app, stats);
    }

    /// The statistics, the notices and the cards over the game
    fn follow_glass(&self, app: &AppWindow, shows: bool) {
        let video = self.native.borrow().as_ref().filter(|_| shows).map(|n| n.picture.hwnd());
        crate::glass::follow(app, video);
    }

    /// The native picture comes up with a session's first frame and goes with its end.
    fn show_picture(&self, app: &AppWindow, on: bool) {
        if let Some(n) = self.native.borrow_mut().as_mut()
            && n.picture_ready != on
            && !n.stand_in()
        {
            n.picture_ready = on;
            n.sync(app);
        }
    }

    fn follow_pointer(&self, app: &AppWindow, clear: bool) {
        CLEAR.store(clear, Ordering::Relaxed);
        #[cfg(feature = "engine")]
        {
            crate::game_input::set_allowed(clear);
            crate::game_input::set_streaming(app.get_page() == "stream", app.get_video_visible());
        }
        let mut at = POINT { x: 0, y: 0 };
        // SAFETY: plain query
        unsafe { GetCursorPos(&mut at) };
        if self.pointer.replace((at.x, at.y)) != (at.x, at.y) || !clear {
            self.moved.set(Instant::now());
        }
        let mut hide = false;
        if clear {
            let prefs = app.global::<Prefs>();
            DOUBLE_CLICK.store(prefs.invoke_get_bool(0, "fullscreenDoubleClick".into(), true), Ordering::Relaxed);
            let idle = self.moved.get().elapsed();
            hide = app.get_fullscreen() && idle >= FULLSCREEN_IDLE
                || prefs.invoke_get_bool(0, "hideCursor".into(), false)
                    && idle >= Duration::from_secs(prefs.invoke_get_int(0, "hideCursorSeconds".into(), 2).max(1) as u64);
        }
        if POINTER_HIDDEN.swap(hide, Ordering::Relaxed) != hide {
            let main = self.native.borrow().as_ref().map(|n| n.main);
            if let Some(main) = main
                && over_client(main, at)
            {
                // Windows asks for the pointer's shape only when it moves
                // SAFETY: the UI thread owns the window under the pointer
                unsafe { SetCursor(if hide || captured() { std::ptr::null_mut() } else { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) }) };
            }
        }
    }

    fn close_requested(&self) -> CloseRequestResponse {
        let Some(app) = self.app.upgrade() else { return CloseRequestResponse::HideWindow };
        self.remember_size(&app);
        #[cfg(feature = "engine")]
        {
            // OVIORA_TEST_CLOSE=1: a test video asks as a stream does
            let live = crate::stream::active() || (app.get_page() == "stream" && std::env::var_os("OVIORA_TEST_CLOSE").is_some());
            if self.closing.get().is_some() || !live {
                return CloseRequestResponse::HideWindow;
            }
            match app.global::<Prefs>().invoke_get_str(0, "disconnectAction".into(), "ask".into()).as_str() {
                "nothing" => return CloseRequestResponse::HideWindow,
                "sleep" => self.close_after(true),
                _ if self.asking.get() => {}
                _ => {
                    if app.get_overlay_open() {
                        app.invoke_toggle_overlay();
                    }
                    crate::dialogs::confirm("Bağlantıyı kes", "PS5 dinlenme moduna geçsin mi?", "Dinlenmeye al", false, |rest| {
                        // Esc puts the card away and nothing closes
                        if let Some(p) = page()
                            && p.asking.replace(false)
                        {
                            p.close_after(rest);
                        }
                    });
                    app.global::<Diyalog>().set_confirm_reject("Sadece bağlantıyı kes".into());
                    self.asking.set(true);
                }
            }
            CloseRequestResponse::KeepWindowShown
        }
        #[cfg(not(feature = "engine"))]
        CloseRequestResponse::HideWindow
    }

    #[cfg(feature = "engine")]
    fn close_after(&self, rest: bool) {
        self.closing.set(Some(Instant::now()));
        if rest {
            crate::stream::goto_bed();
        } else {
            crate::stream::stop();
        }
    }

    /// Genel → Pencere boyutu "son boyut" (Qt: rememberWindowSize)
    fn remember_size(&self, app: &AppWindow) {
        let w = app.window();
        if w.is_fullscreen() || w.is_maximized() || w.is_minimized() {
            return;
        }
        let size = w.size().to_logical(w.scale_factor());
        let text = format!("{}x{}", size.width.round() as i32, size.height.round() as i32);
        app.global::<Prefs>().invoke_set_str("lastWindow".into(), text.into());
    }
}

fn captured() -> bool {
    #[cfg(feature = "engine")]
    return crate::game_input::pointer_captured();
    #[cfg(not(feature = "engine"))]
    false
}

fn over_client(main: HWND, mut at: POINT) -> bool {
    // SAFETY: plain window queries on our own window
    unsafe {
        let under = WindowFromPoint(at);
        if under.is_null() || GetAncestor(under, GA_ROOT) != main {
            return false;
        }
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(main, &mut r);
        ScreenToClient(main, &mut at);
        at.x >= 0 && at.y >= 0 && at.x < r.right && at.y < r.bottom
    }
}

/// The main window's messages after the game's input took its share. `Some`: answered here.
pub fn window_message(m: u32, l: LPARAM) -> Option<LRESULT> {
    match m {
        WM_SETCURSOR if (l & 0xffff) as u32 == HTCLIENT => {
            if captured() {
                // SAFETY: the UI thread answers for its own window
                unsafe { SetCursor(std::ptr::null_mut()) };
                return Some(1);
            }
            if !POINTER_HIDDEN.load(Ordering::Relaxed) {
                return None;
            }
            // It also comes without a movement (the picture's window changed): the pointer stays away then
            let mut at = POINT { x: 0, y: 0 };
            // SAFETY: as above
            unsafe { GetCursorPos(&mut at) };
            if page().is_none_or(|p| p.pointer.get() != (at.x, at.y)) {
                POINTER_HIDDEN.store(false, Ordering::Relaxed);
                return None;
            }
            // SAFETY: as above
            unsafe { SetCursor(std::ptr::null_mut()) };
            Some(1)
        }
        WM_LBUTTONDOWN if CLEAR.load(Ordering::Relaxed) && DOUBLE_CLICK.load(Ordering::Relaxed) => {
            let p = page()?;
            let (x, y) = ((l & 0xffff) as i16 as i32, ((l >> 16) & 0xffff) as i16 as i32);
            // SAFETY: plain queries
            let (limit, dx, dy) =
                unsafe { (GetDoubleClickTime(), GetSystemMetrics(SM_CXDOUBLECLK), GetSystemMetrics(SM_CYDOUBLECLK)) };
            let double = p.last_press.get().is_some_and(|(t, px, py)| {
                t.elapsed() < Duration::from_millis(limit as u64) && (x - px).abs() * 2 <= dx && (y - py).abs() * 2 <= dy
            });
            p.last_press.set((!double).then(|| (Instant::now(), x, y)));
            if double {
                let app = p.app.clone();
                let _ = app.upgrade_in_event_loop(|app| app.invoke_toggle_fullscreen());
            }
            None
        }
        _ => None,
    }
}

/// `text` ("1280x720") as a 16:9 size fitted into a work area of `area` logical pixels
fn startup_size(text: &str, area: (f64, f64)) -> Option<(f64, f64)> {
    let (w, h) = text.split_once('x')?;
    let (w, h) = (w.trim().parse::<f64>().ok()?, h.trim().parse::<f64>().ok()?);
    if !(w > 0.0 && h > 0.0) {
        return None;
    }
    // Always 16:9 like the picture, so no bars above and below the stream
    let h = (w * 9.0 / 16.0).round();
    let fit = 1f64.min((area.0 - 40.0) / w).min((area.1 - 40.0) / h);
    let w = (w * fit).round().max(720.0);
    Some((w, (w * 9.0 / 16.0).round()))
}

/// Genel → Pencere boyutu: before the window first shows, centred on the monitor the pointer is on.
pub fn apply_startup_size(app: &AppWindow) {
    let prefs = app.global::<Prefs>();
    let text = |key: &str| prefs.invoke_get_str(0, key.into(), "1280x720".into());
    let mut choice = text("windowSize");
    if choice == "last" {
        choice = text("lastWindow");
    }
    // SAFETY: plain monitor queries into our own structs
    let (area, scale) = unsafe {
        let mut at = POINT { x: 0, y: 0 };
        GetCursorPos(&mut at);
        let monitor = MonitorFromPoint(at, MONITOR_DEFAULTTOPRIMARY);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return;
        }
        let (mut dx, mut dy) = (96, 96);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        (info.rcWork, dx as f64 / 96.0)
    };
    let (aw, ah) = ((area.right - area.left) as f64, (area.bottom - area.top) as f64);
    let Some((w, h)) = startup_size(&choice, (aw / scale, ah / scale)) else { return };
    app.window().set_size(slint::LogicalSize::new(w as f32, h as f32));
    app.window().set_position(slint::PhysicalPosition::new(
        area.left + ((aw - w * scale) / 2.0) as i32,
        area.top + ((ah - h * scale) / 2.0) as i32,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_sizes() {
        assert_eq!(startup_size("1280x720", (1920.0, 1040.0)), Some((1280.0, 720.0)));
        // The old 16:10 default keeps its width
        assert_eq!(startup_size("1280x800", (1920.0, 1040.0)), Some((1280.0, 720.0)));
        // Bigger than the screen: fitted as a whole
        assert_eq!(startup_size("2560x1440", (1920.0, 1040.0)), Some((1778.0, 1000.0)));
        assert_eq!(startup_size("last", (1920.0, 1040.0)), None);
        assert_eq!(startup_size("0x0", (1920.0, 1040.0)), None);
    }
}
