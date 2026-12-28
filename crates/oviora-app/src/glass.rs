//! What Oviora says over the game (ui/glass.slint): the statistics, the notices and the cards as see-through layered
//! windows over the video, with smooth edges. Until 27 December the main window drew them and they were cut out of the
//! video window's region, whose edge is one bit deep, and nothing could show through.
//!
//! `GlassLayer` is a scene of its own, as large as the picture, drawn by Slint's software renderer into a buffer with
//! an alpha channel; each of its covers has a small child window of the video window that shows its part of the buffer.
//! The scene's globals are copies of the main window's, renewed on every step (`copy`). Everything runs on the UI thread.
//!
//! The stream menu (Ctrl+O) stays in the main window, with its hundred settings. Slint draws it there under the video;
//! `MenuPane` copies what was drawn, and src/menu_glass.rs shows it over the video, on frosted glass.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType};
use slint::platform::{Clipboard, EventLoopProxy, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, PhysicalSize, SharedString};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::menu_glass::{GROUND, Mover};
use crate::{AppWindow, Diyalog, GlassLayer, Istatistik, Kartlar, Prefs, Sahne, StreamMenuState, Tema, Tr, YayinNotu};

/// Places in `GlassLayer.covers`
const STATS: usize = 0;
const BANNER: usize = 1;
const CONFIRM: usize = 13;

const WM_MOUSELEAVE: u32 = 0x02A3;

// ---------------------------------------------------------------- the platform: winit, and buffers for this scene

thread_local! {
    /// The next component gets a window without a screen (the glass scene)
    static OFFSCREEN: Cell<bool> = const { Cell::new(false) };
    static MADE: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
    static GLASS: RefCell<Option<Rc<Glass>>> = const { RefCell::new(None) };
}

struct Both(i_slint_backend_winit::Backend);

impl Platform for Both {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        if OFFSCREEN.take() {
            let w = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
            MADE.set(Some(w.clone()));
            return Ok(w);
        }
        self.0.create_window_adapter()
    }
    fn run_event_loop(&self) -> Result<(), PlatformError> {
        self.0.run_event_loop()
    }
    fn process_events(
        &self,
        timeout: Option<Duration>,
        token: i_slint_core::InternalToken,
    ) -> Result<std::ops::ControlFlow<()>, PlatformError> {
        self.0.process_events(timeout, token)
    }
    fn bind_context(&self, ctx: i_slint_core::SlintContextWeak, token: i_slint_core::InternalToken) {
        self.0.bind_context(ctx, token)
    }
    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        self.0.new_event_loop_proxy()
    }
    fn duration_since_start(&self) -> Duration {
        self.0.duration_since_start()
    }
    fn click_interval(&self) -> Duration {
        self.0.click_interval()
    }
    fn cursor_flash_cycle(&self) -> Duration {
        self.0.cursor_flash_cycle()
    }
    fn set_clipboard_text(&self, text: &str, clipboard: Clipboard) {
        self.0.set_clipboard_text(text, clipboard)
    }
    fn clipboard_text(&self, clipboard: Clipboard) -> Option<String> {
        self.0.clipboard_text(clipboard)
    }
    fn open_url(&self, url: &str) -> Result<(), PlatformError> {
        self.0.open_url(url)
    }
}

/// winit with the software renderer, as `BackendSelector` sets it up, plus the glass scene's window
pub fn set_platform() -> Result<(), PlatformError> {
    let backend = i_slint_backend_winit::Backend::builder()
        .with_renderer_name("software")
        // What is under the video window is drawn too: the stream menu is copied from there
        .with_window_attributes_hook(|a| {
            use i_slint_backend_winit::winit::platform::windows::WindowAttributesExtWindows;
            a.with_clip_children(false)
        })
        .build()?;
    slint::platform::set_platform(Box::new(Both(backend))).map_err(|e| PlatformError::from(e.to_string()))
}

// ---------------------------------------------------------------- the windows

/// One cover's window
struct Pane {
    window: HWND,
    /// In the scene, physical
    rect: Cell<(i32, i32, i32, i32)>,
    /// Parts of it that another window shows (the scene has both there already mixed)
    cuts: RefCell<Vec<(i32, i32, i32, i32)>>,
    dc: HDC,
    dib: Cell<HBITMAP>,
    bits: Cell<*mut u8>,
    size: Cell<(i32, i32)>,
    shown: Cell<bool>,
    clicks: Cell<bool>,
    /// It comes up under everything else that stands there: the menu may be open
    low: bool,
}

impl Drop for Pane {
    fn drop(&mut self) {
        // SAFETY: made by `pane`, used on this thread alone
        unsafe {
            if IsWindow(self.window) != 0 {
                DestroyWindow(self.window);
            }
            DeleteDC(self.dc);
            if !self.dib.get().is_null() {
                DeleteObject(self.dib.get() as _);
            }
        }
    }
}

/// The stream menu's window
struct MenuPane {
    mover: Mover,
    /// What was drawn last, copied from the main window
    dc: HDC,
    dib: Cell<HBITMAP>,
    bits: Cell<*mut u32>,
    size: Cell<(i32, i32)>,
}

impl Drop for MenuPane {
    fn drop(&mut self) {
        // SAFETY: made by `MenuPane::new`, used on this thread alone
        unsafe {
            DeleteDC(self.dc);
            if !self.dib.get().is_null() {
                DeleteObject(self.dib.get() as _);
            }
        }
    }
}

/// The menu's sections, in the order of ui/stream-menu.slint `mark-of`, and how deep each lies
const SECTIONS: [(&str, u8); 8] =
    [("game", 0), ("settings", 1), ("chat", 1), ("shortcuts", 2), ("picture", 2), ("subs", 2), ("keys", 2), ("subsphone", 3)];

/// The section whose mark this drawn colour is (0x00RRGGBB)
fn marked(p: u32) -> Option<usize> {
    let [b, g, r, _] = p.to_le_bytes();
    let i = usize::from(r / 20).checked_sub(1)?;
    (b == 160 && g == 0 && r % 20 == 0 && i < SECTIONS.len()).then_some(i)
}

impl MenuPane {
    fn new(video: HWND) -> Option<MenuPane> {
        Some(MenuPane {
            mover: Mover::new(layered(video)?),
            // SAFETY: plain call
            dc: unsafe { CreateCompatibleDC(std::ptr::null_mut()) },
            dib: Cell::new(std::ptr::null_mut()),
            bits: Cell::new(std::ptr::null_mut()),
            size: Cell::default(),
        })
    }

    /// Copies the drawn menu, `at` (x, y) in the main window: which section is drawn there, and its pixels. None while
    /// the main window still has something else there: the marks in its two upper corners say so
    fn read(&self, main: HWND, at: (i32, i32), (w, h): (i32, i32), scale: f32) -> Option<(usize, &[u32])> {
        // SAFETY: a w x h DIB of 32 bits; the window is ours
        unsafe {
            if self.size.get() != (w, h) {
                let (dib, bits) = bitmap(self.dc, w, h)?;
                SelectObject(self.dc, dib as _);
                let old = self.dib.replace(dib);
                if !old.is_null() {
                    DeleteObject(old as _);
                }
                self.bits.set(bits as *mut u32);
                self.size.set((w, h));
            }
            let from = GetDC(main);
            let ok = BitBlt(self.dc, 0, 0, w, h, from, at.0, at.1, SRCCOPY) != 0;
            ReleaseDC(main, from);
            GdiFlush();
            let pixels = std::slice::from_raw_parts_mut(self.bits.get(), w as usize * h as usize);
            let w = w as usize;
            let section = marked(pixels[0])?;
            if !ok || marked(pixels[w - 1]) != Some(section) {
                return None;
            }
            // The marks are ground again
            let ground = u32::from_le_bytes([GROUND[2], GROUND[1], GROUND[0], 0]);
            let (mw, mh) = ((3.0 * scale).ceil() as usize + 1, (2.0 * scale).ceil() as usize + 1);
            for line in pixels.chunks_exact_mut(w).take(mh) {
                line[..mw.min(w)].fill(ground);
                line[w.saturating_sub(mw)..].fill(ground);
            }
            Some((section, pixels))
        }
    }
}

struct Glass {
    scene: GlassLayer,
    surface: Rc<MinimalSoftwareWindow>,
    video: Cell<HWND>,
    size: Cell<(i32, i32)>,
    scale: Cell<f32>,
    buffer: RefCell<Vec<PremultipliedRgbaColor>>,
    panes: RefCell<Vec<Pane>>,
    menu: RefCell<Option<MenuPane>>,
    /// How deep the menu's section lies that was drawn last
    depth: Cell<u8>,
    /// The statistics are wanted: the panel is on, or the menu is open, where one click shows it
    counts: Cell<bool>,
    /// The picture is on screen
    on: Cell<bool>,
    timer: slint::Timer,
}

fn glass() -> Option<Rc<Glass>> {
    GLASS.with(|g| g.borrow().clone())
}

/// Milliseconds since the scene was made
fn clock() -> i64 {
    thread_local!(static START: std::time::Instant = std::time::Instant::now());
    START.with(|s| s.elapsed().as_millis() as i64)
}

/// The scene, once `init` made it
pub fn layer(_app: &AppWindow) -> Option<GlassLayer> {
    glass().map(|g| g.scene.clone_strong())
}

pub fn with(app: &AppWindow, f: impl FnOnce(&GlassLayer)) {
    if let Some(l) = layer(app) {
        f(&l);
    }
}

pub fn init(app: &AppWindow) {
    OFFSCREEN.set(true);
    let scene = GlassLayer::new();
    OFFSCREEN.set(false);
    let (Ok(scene), Some(surface)) = (scene, MADE.take()) else {
        eprintln!("glass: the scene over the game could not be made");
        return;
    };
    let tr = scene.global::<Tr>();
    let ss = |s: String| SharedString::from(s);
    tr.on_lookup(move |_, s| ss(crate::i18n::tr(&s)));
    tr.on_lookup_ctx(move |_, s, c| ss(crate::i18n::tr_ctx(&s, &c)));
    tr.on_lookup1(move |_, s, a| ss(crate::i18n::tr_args(&s, &[&a])));
    tr.on_lookup2(move |_, s, a, b| ss(crate::i18n::tr_args(&s, &[&a, &b])));
    // The clicks go to the main window's globals, which cards.rs answers
    let k = scene.global::<Kartlar>();
    let weak = app.as_weak();
    k.on_answer(move |ok, minutes| {
        if let Some(app) = weak.upgrade() {
            app.global::<Kartlar>().invoke_answer(ok, minutes);
        }
    });
    let weak = app.as_weak();
    k.on_toast_clicked(move || {
        if let Some(app) = weak.upgrade() {
            app.global::<Kartlar>().invoke_toast_clicked();
        }
    });
    let weak = app.as_weak();
    k.on_save_done(move |yes| {
        if let Some(app) = weak.upgrade() {
            app.global::<Kartlar>().invoke_save_done(yes);
        }
    });
    let weak = app.as_weak();
    scene.global::<Diyalog>().on_confirm_done(move |yes| {
        if let Some(app) = weak.upgrade() {
            app.global::<Diyalog>().invoke_confirm_done(yes);
        }
    });
    // The question's way in and out (ui/modal.slint); `copy` moves the clock on
    scene.global::<Sahne>().on_clock(clock);
    let weak = app.as_weak();
    scene.on_stats_placed(move |x, y| {
        if let Some(app) = weak.upgrade() {
            let p = app.global::<Prefs>();
            p.invoke_set_float("statsX".into(), x);
            p.invoke_set_float("statsY".into(), y);
            copy(&app);
        }
    });
    let g = Rc::new(Glass {
        scene,
        surface,
        video: Cell::new(std::ptr::null_mut()),
        size: Cell::new((0, 0)),
        scale: Cell::new(0.0),
        buffer: RefCell::default(),
        panes: RefCell::default(),
        menu: RefCell::default(),
        depth: Cell::new(0),
        counts: Cell::new(false),
        on: Cell::new(false),
        timer: slint::Timer::default(),
    });
    let weak = app.as_weak();
    g.timer.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
        if let Some(app) = weak.upgrade() {
            step(&app);
        }
    });
    g.timer.stop();
    GLASS.set(Some(g));
}

/// The game is on screen in `video` (or not): what stands over it follows (every 100 ms, and with a change)
pub fn follow(app: &AppWindow, video: Option<HWND>) {
    let Some(g) = glass() else { return };
    let video = video.filter(|v| !v.is_null()).unwrap_or(std::ptr::null_mut());
    let on = !video.is_null() && app.get_video_visible();
    app.set_glass_live(on);
    if !on {
        if g.on.replace(false) {
            g.timer.stop();
            g.scene.set_live(false);
            g.hide_all();
        }
        return;
    }
    if g.video.replace(video) != video {
        g.panes.borrow_mut().clear();
        *g.menu.borrow_mut() = None;
    }
    if !g.on.replace(true) {
        // Fades in with the first step, over a picture that is already there
        g.scene.set_live(true);
        g.timer.restart();
        step(app);
    }
}

/// Bağlantıyı kes: what stands over the game fades, so that only the game is left (about 220 ms)
pub fn fade() {
    if let Some(g) = glass() {
        g.scene.set_live(false);
    }
}

pub fn shutdown() {
    if let Some(g) = GLASS.take() {
        g.timer.stop();
        g.panes.borrow_mut().clear();
        *g.menu.borrow_mut() = None;
    }
}

/// The stream menu's glass: where the slide has it now, with what is drawn now (with every step and every move)
pub fn follow_menu(app: &AppWindow) {
    let Some(g) = glass().filter(|g| g.on.get()) else { return };
    // A window message may come from inside the copy itself
    let Ok(mut menu) = g.menu.try_borrow_mut() else { return };
    let open = app.get_overlay_open();
    if !open && !app.get_smenu_shown() {
        // It has its own way out, which may end a little later
        if let Some(m) = &*menu
            && m.mover.gone()
        {
            m.mover.hide();
        }
        return;
    }
    if menu.is_none() {
        *menu = MenuPane::new(g.video.get());
        #[cfg(feature = "engine")]
        crate::backdrop::flows_to(menu.as_ref().map(|m| m.mover.ground()));
    }
    let Some(m) = &*menu else { return };
    // SAFETY: plain query of our own window
    let main = unsafe { GetParent(g.video.get()) };
    let s = app.window().scale_factor();
    let px = |v: f32| (v * s).round() as i32;
    let size = (px(app.get_smenu_w()), px(app.get_smenu_h()));
    if main.is_null() || size.0 < 8 || size.1 < 8 {
        return;
    }
    let reduced = app.global::<Tema>().get_reduced();
    // On its way out it stays as it was: the main window has its list back already
    if open && let Some((section, pixels)) = m.read(main, (px(app.get_smenu_at()), px(app.get_smenu_y())), size, s) {
        let (name, depth) = SECTIONS[section];
        let deeper = depth >= g.depth.replace(depth);
        m.mover.drawn(name, deeper, pixels, (size.0 as usize, size.1 as usize), reduced);
    }
    let left = app.global::<Prefs>().invoke_get_str(0, "streamMenuSide".into(), "right".into()) == "left";
    m.mover.follow(open, left, g.size.get().0, s, reduced);
}

fn step(app: &AppWindow) {
    copy(app);
    if let Some(g) = glass()
        && g.on.get()
    {
        g.draw();
        follow_menu(app);
    }
}

/// The main window's globals and the menu's place onto the scene
fn copy(app: &AppWindow) {
    let Some(g) = glass() else { return };
    let to = &g.scene;
    macro_rules! same {
        ($global:ident: $($set:ident = $get:ident),* $(,)?) => {{
            let (a, b) = (app.global::<$global>(), to.global::<$global>());
            $(b.$set(a.$get());)*
        }};
    }
    same!(Kartlar:
        set_ask_shown = get_ask_shown, set_ask_extend = get_ask_extend, set_ask_guest = get_ask_guest,
        set_ask_console = get_ask_console, set_ask_more = get_ask_more, set_game_warning = get_game_warning,
        set_toast_shown = get_toast_shown, set_toast_title = get_toast_title, set_toast_text = get_toast_text,
        set_toast_chat = get_toast_chat, set_toast_small = get_toast_small, set_cant_display = get_cant_display, set_fg_hint = get_fg_hint,
        set_aim_hint = get_aim_hint, set_sound_note = get_sound_note, set_work_shown = get_work_shown, set_work_title = get_work_title,
        set_work_line = get_work_line, set_work_state = get_work_state, set_save_shown = get_save_shown,
        set_save_title = get_save_title, set_save_what = get_save_what, set_save_left = get_save_left,
    );
    same!(Diyalog:
        set_confirm_title = get_confirm_title, set_confirm_text = get_confirm_text, set_confirm_accept = get_confirm_accept,
        set_confirm_reject = get_confirm_reject, set_confirm_danger = get_confirm_danger, set_confirm_open = get_confirm_open,
    );
    let motion = to.global::<Sahne>();
    if motion.get_now() < motion.get_until() {
        motion.set_now(clock());
    }
    app.global::<Kartlar>().set_toast_hover(to.global::<Kartlar>().get_toast_hover());
    same!(YayinNotu:
        set_weak_shown = get_weak_shown, set_weak_severe = get_weak_severe, set_weak_text = get_weak_text,
        set_note_shown = get_note_shown, set_note_text = get_note_text,
    );
    same!(Tema: set_reduced = get_reduced);
    same!(Tr: set_lang = get_lang, set_rev = get_rev);
    let p = app.global::<Prefs>();
    let menu = app.global::<StreamMenuState>();
    let left = p.invoke_get_str(0, "streamMenuSide".into(), "right".into()) == "left";
    to.set_menu_open(app.get_overlay_open());
    to.set_chat_open(app.get_overlay_open() && menu.get_section() == "chat");
    to.set_menu_left(left);
    let covered = if !app.get_smenu_shown() {
        0.0
    } else if left {
        app.get_smenu_x() + app.get_smenu_w()
    } else {
        app.get_video_w() - app.get_smenu_x()
    };
    to.set_menu_w(covered.max(0.0));
    let stats = p.invoke_get_bool(0, "showStreamStats".into(), false);
    to.set_stats_on(stats);
    // Filled before the first click on İstatistikler, not up to a second after it
    let counts = stats || app.get_overlay_open();
    if counts && !g.counts.replace(counts) {
        #[cfg(feature = "engine")]
        crate::stream_menu::count_now();
    }
    g.counts.set(counts);
    to.set_stats_view(p.invoke_get_str(0, "statsView".into(), "full".into()));
    to.set_stats_x(p.invoke_get_float(0, "statsX".into(), 0.0));
    to.set_stats_y(p.invoke_get_float(0, "statsY".into(), 0.0));
    to.set_banner_corner(crate::prefs::banner_corner().unwrap_or_default().into());
    let _ = to.global::<Istatistik>();
    // As large as the picture
    let mut client: RECT = unsafe { std::mem::zeroed() };
    // SAFETY: a plain query of our own window
    unsafe { GetClientRect(g.video.get(), &mut client) };
    let (size, scale) = ((client.right, client.bottom), app.window().scale_factor());
    if size.0 > 0 && size.1 > 0 && (size != g.size.get() || scale != g.scale.get()) {
        g.size.set(size);
        g.scale.set(scale);
        let w: &slint::Window = &g.surface;
        w.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
        g.surface.set_size(PhysicalSize::new(size.0 as u32, size.1 as u32));
        *g.buffer.borrow_mut() = vec![PremultipliedRgbaColor::default(); (size.0 * size.1) as usize];
        g.surface.request_redraw();
    }
}

impl Glass {
    fn hide_all(&self) {
        for p in self.panes.borrow().iter() {
            p.hide();
        }
        if let Some(m) = &*self.menu.borrow() {
            m.mover.hide();
        }
    }

    fn draw(self: &Rc<Self>) {
        let (w, h) = self.size.get();
        if w <= 0 || h <= 0 {
            return;
        }
        let mut dirty = (0, 0, 0, 0);
        self.surface.draw_if_needed(|r| {
            let mut buffer = self.buffer.borrow_mut();
            let region = r.render(&mut buffer, w as usize);
            let (at, size) = (region.bounding_box_origin(), region.bounding_box_size());
            dirty = (at.x, at.y, size.width as i32, size.height as i32);
        });
        let s = self.scale.get();
        let covers = self.scene.get_covers();
        debug_assert_eq!(covers.row_count(), CONFIRM + 1);
        let mut panes = self.panes.borrow_mut();
        while panes.len() < covers.row_count() {
            let Some(p) = pane(self.video.get(), panes.len() == BANNER) else { return };
            panes.push(p);
        }
        let rects: Vec<_> = covers
            .iter()
            .map(|c| {
                // Whole pixels around it, inside the picture
                let (x0, y0) = (((c.x * s).floor() as i32).max(0), ((c.y * s).floor() as i32).max(0));
                let (x1, y1) = ((((c.x + c.w) * s).ceil() as i32).min(w), (((c.y + c.h) * s).ceil() as i32).min(h));
                (c.shown && x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
            })
            .collect();
        for (i, (p, c)) in panes.iter().zip(covers.iter()).enumerate() {
            let Some(rect) = rects[i] else {
                p.hide();
                continue;
            };
            p.clicks.set(c.clicks);
            let (x0, y0, x1, y1) = (rect.0, rect.1, rect.0 + rect.2, rect.1 + rect.3);
            // Where two covers meet, the later one shows both; twice would be a darker square
            let cuts: Vec<_> = rects[i + 1..].iter().flatten().filter_map(|&o| common(rect, o)).collect();
            let touched = dirty.2 > 0 && dirty.0 < x1 && x0 < dirty.0 + dirty.2 && dirty.1 < y1 && y0 < dirty.1 + dirty.3;
            if touched || p.rect.get() != rect || !p.shown.get() || *p.cuts.borrow() != cuts {
                *p.cuts.borrow_mut() = cuts;
                p.put(rect, &self.buffer.borrow(), w as usize);
            }
        }
    }

    fn send(&self, e: WindowEvent) {
        let w: &slint::Window = &self.surface;
        w.dispatch_event(e);
    }
}

/// What two rectangles (x, y, width, height) have in common
fn common(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> Option<(i32, i32, i32, i32)> {
    let (x, y) = (a.0.max(b.0), a.1.max(b.1));
    let (w, h) = ((a.0 + a.2).min(b.0 + b.2) - x, (a.1 + a.3).min(b.1 + b.3) - y);
    (w > 0 && h > 0).then_some((x, y, w, h))
}

fn pane(video: HWND, low: bool) -> Option<Pane> {
    Some(Pane {
        window: layered(video)?,
        rect: Cell::default(),
        cuts: RefCell::default(),
        // SAFETY: plain call
        dc: unsafe { CreateCompatibleDC(std::ptr::null_mut()) },
        dib: Cell::new(std::ptr::null_mut()),
        bits: Cell::new(std::ptr::null_mut()),
        size: Cell::default(),
        shown: Cell::new(false),
        clicks: Cell::new(false),
        low,
    })
}

/// A see-through window over the video, not shown yet
fn layered(video: HWND) -> Option<HWND> {
    // SAFETY: a child window of the video window, made and used on the UI thread
    unsafe {
        let class: Vec<u16> = "OvioraRsGlass\0".encode_utf16().collect();
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(pane_proc);
        wc.hInstance = GetModuleHandleW(std::ptr::null());
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);
        let window = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE,
            class.as_ptr(),
            std::ptr::null(),
            WS_CHILD,
            0,
            0,
            1,
            1,
            video,
            std::ptr::null_mut(),
            wc.hInstance,
            std::ptr::null(),
        );
        (!window.is_null()).then_some(window)
    }
}

impl Pane {
    fn hide(&self) {
        if self.shown.replace(false) {
            // SAFETY: our own window
            unsafe { ShowWindow(self.window, SW_HIDE) };
        }
    }

    /// Shows the `rect` part of the scene's buffer (`stride` pixels a line) at its place
    fn put(&self, rect: (i32, i32, i32, i32), buffer: &[PremultipliedRgbaColor], stride: usize) {
        let (x, y, w, _) = rect;
        self.fill(rect, |out| {
            for (line, row) in out.chunks_exact_mut(w as usize).zip(y as usize..) {
                let from = &buffer[row * stride + x as usize..][..w as usize];
                for (o, c) in line.iter_mut().zip(from) {
                    *o = u32::from_le_bytes([c.blue, c.green, c.red, c.alpha]);
                }
            }
            for &(cx, cy, cw, ch) in self.cuts.borrow().iter() {
                for line in out.chunks_exact_mut(w as usize).skip((cy - y) as usize).take(ch as usize) {
                    line[(cx - x) as usize..][..cw as usize].fill(0);
                }
            }
        });
    }

    /// Shows what `paint` puts into the w x h premultiplied pixels at `rect`
    fn fill(&self, rect: (i32, i32, i32, i32), paint: impl FnOnce(&mut [u32])) {
        let (x, y, w, h) = rect;
        // SAFETY: the DIB is w x h, 32 bits
        unsafe {
            if self.size.get() != (w, h) {
                let Some((dib, bits)) = bitmap(self.dc, w, h) else { return };
                SelectObject(self.dc, dib as _);
                let old = self.dib.replace(dib);
                if !old.is_null() {
                    DeleteObject(old as _);
                }
                self.bits.set(bits);
                self.size.set((w, h));
            }
            paint(std::slice::from_raw_parts_mut(self.bits.get() as *mut u32, w as usize * h as usize));
            let (at, size, origin) = (POINT { x, y }, SIZE { cx: w, cy: h }, POINT { x: 0, y: 0 });
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(self.window, std::ptr::null_mut(), &at, &size, self.dc, &origin, 0, &blend, ULW_ALPHA);
            self.rect.set(rect);
            if !self.shown.replace(true) {
                // Over the subtitles, which are a child of the video window too
                SetWindowPos(self.window, if self.low { HWND_BOTTOM } else { HWND_TOP }, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
            }
        }
    }
}

/// A top-down 32-bit picture of w x h and its pixels
pub unsafe fn bitmap(dc: HDC, w: i32, h: i32) -> Option<(HBITMAP, *mut u8)> {
    // SAFETY: a zeroed header is valid; the caller owns the bitmap
    unsafe {
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -h;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits = std::ptr::null_mut();
        let dib = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        (!dib.is_null() && !bits.is_null()).then_some((dib, bits as *mut u8))
    }
}

/// Which cover `h` is, and whether the mouse is for it
fn cover_at(h: HWND) -> Option<(Rc<Glass>, usize, (i32, i32, i32, i32))> {
    let g = glass()?;
    let found = {
        // Drawing holds the panes; no mouse message comes from inside it
        let panes = g.panes.try_borrow().ok()?;
        panes.iter().position(|p| p.window == h).filter(|&i| panes[i].clicks.get()).map(|i| (i, panes[i].rect.get()))
    };
    found.map(|(i, r)| (g, i, r))
}

fn aiming() -> bool {
    #[cfg(feature = "engine")]
    return crate::game_input::pointer_captured();
    #[cfg(not(feature = "engine"))]
    false
}

unsafe extern "system" fn pane_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        // The game keeps the mouse everywhere but on the cards that take clicks
        WM_NCHITTEST => return if aiming() || cover_at(h).is_none() { HTTRANSPARENT as LRESULT } else { HTCLIENT as LRESULT },
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as LRESULT,
        WM_SETCURSOR => {
            if let Some((_, i, _)) = cover_at(h) {
                // SAFETY: the UI thread answers for its own window
                unsafe { SetCursor(LoadCursorW(
                        std::ptr::null_mut(),
                        match i {
                            STATS => IDC_SIZEALL,
                            CONFIRM => IDC_ARROW,
                            _ => IDC_HAND,
                        },
                    )) };
                return 1;
            }
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP => {
            if let Some((g, _, r)) = cover_at(h) {
                let (x, y) = ((l & 0xffff) as i16 as i32 + r.0, ((l >> 16) & 0xffff) as i16 as i32 + r.1);
                let s = g.scale.get().max(0.1);
                let position = LogicalPosition::new(x as f32 / s, y as f32 / s);
                // SAFETY: capture and leave tracking of our own window
                unsafe {
                    match m {
                        WM_LBUTTONDOWN => {
                            SetCapture(h);
                        }
                        WM_LBUTTONUP => {
                            ReleaseCapture();
                        }
                        _ => {
                            let mut t: TRACKMOUSEEVENT = std::mem::zeroed();
                            t.cbSize = std::mem::size_of::<TRACKMOUSEEVENT>() as u32;
                            t.dwFlags = TME_LEAVE;
                            t.hwndTrack = h;
                            TrackMouseEvent(&mut t);
                        }
                    }
                }
                let button = PointerEventButton::Left;
                g.send(match m {
                    WM_LBUTTONDOWN => WindowEvent::PointerPressed { position, button },
                    WM_LBUTTONUP => WindowEvent::PointerReleased { position, button },
                    _ => WindowEvent::PointerMoved { position },
                });
                return 0;
            }
        }
        WM_MOUSELEAVE => {
            if let Some(g) = glass() {
                g.send(WindowEvent::PointerExited);
            }
            return 0;
        }
        _ => {}
    }
    // SAFETY: the default for our own window
    unsafe { DefWindowProcW(h, m, w, l) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_that_meet_are_cut_once() {
        assert_eq!(common((10, 10, 500, 300), (400, 0, 300, 60)), Some((400, 10, 110, 50)));
        assert_eq!(common((10, 10, 100, 100), (110, 10, 50, 50)), None);
    }

    #[test]
    fn the_marks_say_which_section_is_drawn() {
        for i in 0..SECTIONS.len() {
            assert_eq!(marked(u32::from_le_bytes([160, 0, (i as u8 + 1) * 20, 0])), Some(i));
        }
        assert_eq!(marked(u32::from_le_bytes([GROUND[2], GROUND[1], GROUND[0], 0])), None);
        assert_eq!(marked(0), None);
        assert_eq!(marked(u32::from_le_bytes([160, 0, 200, 0])), None);
    }
}
