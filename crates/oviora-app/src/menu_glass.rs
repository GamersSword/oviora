//! The stream menu (Ctrl+O) over the game: frosted glass that slides in and out and changes its section smoothly.
//!
//! The menu stays in the main window, with its hundred settings. Slint draws it there under the video, at rest and at
//! its final size, once for every change; src/glass.rs copies what was drawn and hands it over here (`Mover::drawn`).
//! A thread of its own does everything that moves, once per refresh of the display: the slide from the edge, the way
//! from one section to the next, and the frost, the game under the menu, which src/backdrop.rs copies small and blurs
//! 10 to 30 times a second. So nothing the UI thread is busy with holds a movement up.
//! Until 27 December the UI thread drew the menu anew for every step of these ways.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, POINT, SIZE};
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// The menu's ground, as ui/stream-menu.slint paints it over the game (`glass`), and how much of the blurred game it
/// hides (0.80 in the Qt app)
pub const GROUND: [u8; 3] = [0x16, 0x15, 0x1C];
const COAT: f32 = 0.76;
/// How much white the frost has in it
const FROST: f32 = 0.16;
/// A colour this far from the ground (of 255) is solid: the words, the icons, the switches
const SOLID_AT: f32 = 96.0;

/// From the edge to its place, and back
const SLIDE: f32 = 0.30;
/// From one section to the next, and how far the new one comes in
const TURN: f32 = 0.28;
const TURN_BY: f32 = 28.0;

/// How much of the glass each colour of the drawn menu hides (of 256), from its distance to the ground
struct Matte([u16; 256]);

impl Matte {
    fn new() -> Matte {
        Matte(std::array::from_fn(|d| {
            let a = COAT + (1.0 - COAT) * (d as f32 / SOLID_AT).min(1.0);
            (a * 256.0).round() as u16
        }))
    }

    /// One drawn pixel (0x00RRGGBB): its own part of the four bytes in sixteenths, and in the fourth place, whose own
    /// part is always full, the glass's share of 256
    fn cut(&self, p: u32) -> [u16; 4] {
        let [b, g, r, _] = p.to_le_bytes();
        let far = r.abs_diff(GROUND[0]).max(g.abs_diff(GROUND[1])).max(b.abs_diff(GROUND[2]));
        let a = self.0[usize::from(far)];
        let m = |c: u8| ((u32::from(c) * u32::from(a) + 8) >> 4) as u16;
        [m(b), m(g), m(r), 256 - a]
    }
}

/// A copied strip, averaged small and blurred: `width` x `height` colours (0..255, RGB) that cover `from`..`to` of
/// the picture's width and all of its height
pub struct Strip {
    pub colours: Vec<f32>,
    pub width: usize,
    pub height: usize,
    pub from: f32,
    pub to: f32,
}

impl Strip {
    /// The same picture as `like` divides it; beyond its edges their colour goes on
    fn cut_as(&self, like: &Strip) -> Vec<f32> {
        if self.width == like.width && self.height == like.height && self.from == like.from && self.to == like.to {
            return self.colours.clone();
        }
        let mut out = Vec::with_capacity(like.width * like.height * 3);
        for y in 0..like.height {
            let (ya, yb, fy) = place((y as f32 + 0.5) / like.height as f32, self.height);
            for x in 0..like.width {
                let at = like.from + (like.to - like.from) * (x as f32 + 0.5) / like.width as f32;
                let (xa, xb, fx) = place((at - self.from) / (self.to - self.from).max(1e-4), self.width);
                let (fx, fy) = (fx as f32 / 256.0, fy as f32 / 256.0);
                for k in 0..3 {
                    let c = |x: usize, y: usize| self.colours[(y * self.width + x) * 3 + k];
                    let (top, low) = (c(xa, ya) + (c(xb, ya) - c(xa, ya)) * fx, c(xa, yb) + (c(xb, yb) - c(xa, yb)) * fx);
                    out.push(top + (low - top) * fy);
                }
            }
        }
        out
    }
}

/// The game under the menu: from one copy of it to the next
struct Under {
    /// What was shown when `to` came
    from: Vec<f32>,
    to: Arc<Strip>,
    since: Instant,
    /// How long it takes: about as long as the copies are apart
    span: f32,
    /// `to` was painted as it is
    done: bool,
}

impl Under {
    /// The first copy comes up out of the coat's own colour
    fn first(to: Strip) -> Under {
        let from = GROUND.iter().map(|&c| f32::from(c)).cycle().take(to.colours.len()).collect();
        Under { from, to: Arc::new(to), since: Instant::now(), span: 0.18, done: false }
    }

    fn at(&self) -> f32 {
        (self.since.elapsed().as_secs_f32() / self.span).min(1.0)
    }

    fn now(&self, t: f32) -> Vec<f32> {
        self.from.iter().zip(&self.to.colours).map(|(a, b)| a + (b - a) * t).collect()
    }

    fn next(&mut self, to: Strip) {
        let shown = Strip { colours: self.now(self.at()), width: self.to.width, height: self.to.height, from: self.to.from, to: self.to.to };
        // A wider menu has a wider strip: what was shown stays where it was
        self.from = shown.cut_as(&to);
        // A little longer than the last gap, so that it never stands still waiting
        self.span = self.span * 0.7 + (self.since.elapsed().as_secs_f32() * 1.15).clamp(0.02, 0.25) * 0.3;
        self.since = Instant::now();
        self.to = Arc::new(to);
        self.done = false;
    }
}

/// Where the middle of pixel `i` of `n` lies between two of `m` small ones: the first, the second, 0..256 between
fn place(at: f32, m: usize) -> (usize, usize, i32) {
    let p = (at * m as f32 - 0.5).clamp(0.0, (m - 1) as f32);
    let a = p as usize;
    (a, (a + 1).min(m - 1), ((p - a as f32) * 256.0) as i32)
}

/// A drawn section, through the matte: four numbers a pixel (`Matte::cut`)
#[derive(Default)]
struct Layer {
    section: String,
    cut: Vec<u16>,
    w: usize,
    h: usize,
}

/// Something on its way from 0 to 1 or back
#[derive(Clone, Copy)]
struct Way {
    from: f32,
    to: f32,
    since: Instant,
    span: f32,
}

impl Way {
    fn resting(at: f32) -> Way {
        Way { from: at, to: at, since: Instant::now(), span: 0.0 }
    }

    /// Where it is, and whether it has arrived
    fn at(&self, now: Instant, ease: fn(f32) -> f32) -> (f32, bool) {
        let t = if self.span <= 0.0 { 1.0 } else { (now.saturating_duration_since(self.since).as_secs_f32() / self.span).min(1.0) };
        (self.from + (self.to - self.from) * ease(t), t >= 1.0)
    }
}

fn out_quart(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(4)
}
/// Leaves softly as well, for what is already on screen
fn in_out(t: f32) -> f32 {
    if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (2.0 - 2.0 * t).powi(3) / 2.0 }
}

struct State {
    /// The menu's section and the one before it, while it gives way
    now: Option<Arc<Layer>>,
    before: Option<Arc<Layer>>,
    turn: Way,
    /// The new section comes from the right (1) or from the left (-1)
    side: f32,
    /// 0 beyond the edge, 1 at rest
    slide: Way,
    open: bool,
    on_left: bool,
    /// The picture's width, and the display's scale
    all: i32,
    scale: f32,
    under: Option<Under>,
    /// Something has to be painted although nothing moves
    fresh: bool,
    /// The thread painted the menu where it cannot be seen any more
    gone: bool,
    quit: bool,
}

/// The menu's window and the thread that moves it
pub struct Mover {
    window: HWND,
    shared: Arc<(Mutex<State>, Condvar)>,
    shown: std::cell::Cell<bool>,
    last: std::cell::RefCell<Vec<u32>>,
    matte: Matte,
}

struct Window(HWND);
// SAFETY: a window handle may be used from any thread; the owner outlives the thread's use or the calls fail
unsafe impl Send for Window {}

impl Drop for Mover {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().quit = true;
        self.shared.1.notify_all();
        // The thread is not waited for: it may be inside a call that the UI thread has to answer
        // SAFETY: our own window
        unsafe {
            if IsWindow(self.window) != 0 {
                DestroyWindow(self.window);
            }
        }
    }
}

impl Mover {
    /// `window`: a layered child window of the video window
    pub fn new(window: HWND) -> Mover {
        let state = State {
            now: None,
            before: None,
            turn: Way::resting(1.0),
            side: 1.0,
            slide: Way::resting(0.0),
            open: false,
            on_left: false,
            all: 0,
            scale: 1.0,
            under: None,
            fresh: false,
            gone: true,
            quit: false,
        };
        let shared = Arc::new((Mutex::new(state), Condvar::new()));
        let (theirs, w) = (shared.clone(), Window(window));
        let _ = std::thread::Builder::new().name("menu-glass".into()).spawn(move || {
            let w = w;
            run(w.0, &theirs);
        });
        Mover { window, shared, shown: Default::default(), last: Default::default(), matte: Matte::new() }
    }

    /// The menu is open or on its way out, over a picture `all` wide
    pub fn follow(&self, open: bool, on_left: bool, all: i32, scale: f32, reduced: bool) {
        let mut s = self.shared.0.lock().unwrap();
        if (s.all, s.on_left, s.scale) != (all, on_left, scale) {
            (s.all, s.on_left, s.scale) = (all, on_left, scale);
            s.fresh = true;
        }
        // It starts in once there is something to show: `drawn`
        if open != s.open && (!open || s.now.is_some()) {
            let now = Instant::now();
            let at = s.slide.at(now, out_quart).0;
            s.open = open;
            s.gone = false;
            s.slide = Way { from: at, to: if open { 1.0 } else { 0.0 }, since: now, span: if reduced { 0.0 } else { SLIDE } };
        }
        drop(s);
        self.shared.1.notify_all();
        if open && !self.shown.replace(true) {
            // Over the subtitles and the banner, which are the video window's children too
            // SAFETY: our own window
            unsafe { SetWindowPos(self.window, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW) };
        }
    }

    /// What the main window drew: `section`, `w` x `h` pixels (0x00RRGGBB). `deeper`: it lies behind the one before
    pub fn drawn(&self, section: &str, deeper: bool, pixels: &[u32], (w, h): (usize, usize), reduced: bool) {
        let mut last = self.last.borrow_mut();
        let same = last.as_slice() == pixels;
        let mut s = self.shared.0.lock().unwrap();
        if same && s.now.as_ref().is_some_and(|n| n.section == section && (n.w, n.h) == (w, h)) {
            return;
        }
        drop(s);
        last.clear();
        last.extend_from_slice(pixels);
        let layer = Layer { section: section.into(), cut: pixels.iter().flat_map(|p| self.matte.cut(*p)).collect(), w, h };
        s = self.shared.0.lock().unwrap();
        if let Some(old) = s.now.replace(Arc::new(layer))
            && old.section != section
            && old.h == h
            && s.open
            && !reduced
        {
            s.before = Some(old);
            s.turn = Way { from: 0.0, to: 1.0, since: Instant::now(), span: TURN };
            s.side = if deeper { 1.0 } else { -1.0 };
        }
        s.fresh = true;
        drop(s);
        self.shared.1.notify_all();
    }

    /// A new copy of the game under the menu (any thread, `Mover::ground`)
    pub fn ground(&self) -> Ground {
        Ground(self.shared.clone())
    }

    /// Slid out to the end
    pub fn gone(&self) -> bool {
        self.shared.0.lock().unwrap().gone
    }

    /// Takes the window away; the next opening starts anew
    pub fn hide(&self) {
        if self.shown.replace(false) {
            // SAFETY: our own window
            unsafe { ShowWindow(self.window, SW_HIDE) };
        }
        self.last.borrow_mut().clear();
        let mut s = self.shared.0.lock().unwrap();
        (s.now, s.before, s.under) = (None, None, None);
        (s.open, s.gone) = (false, true);
        s.slide = Way::resting(0.0);
        s.turn = Way::resting(1.0);
    }
}

/// Where the copies of the game go
#[derive(Clone)]
pub struct Ground(Arc<(Mutex<State>, Condvar)>);

impl Ground {
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    pub fn push(&self, strip: Strip) {
        let mut s = self.0.0.lock().unwrap();
        // The last one stays while it slides out
        if s.gone && s.now.is_none() && !s.open || s.quit {
            return;
        }
        match &mut s.under {
            Some(u) => u.next(strip),
            None => s.under = Some(Under::first(strip)),
        }
        drop(s);
        self.0.1.notify_all();
    }
}

// ---------------------------------------------------------------- the thread

/// One step of what moves
struct Frame {
    now: Arc<Layer>,
    before: Option<Arc<Layer>>,
    turn: f32,
    side: f32,
    slide: f32,
    on_left: bool,
    all: i32,
    scale: f32,
    colours: Vec<f32>,
    /// width, height, from, to of the small picture
    small: (usize, usize, f32, f32),
}

fn run(window: HWND, shared: &(Mutex<State>, Condvar)) {
    let mut canvas = Canvas::new();
    let mut times = Times::default();
    loop {
        let (frame, moving) = {
            let mut s = shared.0.lock().unwrap();
            loop {
                if s.quit {
                    return;
                }
                let flows = s.under.as_ref().is_some_and(|u| !u.done);
                if s.now.is_some() && (s.fresh || flows || s.before.is_some() || !s.gone && s.slide.span >= 0.0 && !s.settled()) {
                    break;
                }
                s = shared.1.wait(s).unwrap();
            }
            s.frame()
        };
        let began = Instant::now();
        canvas.paint(window, &frame);
        times.add(moving, began);
        // The next step belongs to the display's next picture. The frost alone needs no more than 60 steps a second
        // SAFETY: plain call
        if unsafe { DwmFlush() } != 0 {
            std::thread::sleep(Duration::from_millis(7));
        } else if !moving {
            let rest = Duration::from_millis(13).saturating_sub(began.elapsed());
            std::thread::sleep(rest);
        }
    }
}

impl State {
    /// The slide's end was painted
    fn settled(&self) -> bool {
        self.slide.span == 0.0 && self.slide.from == self.slide.to
    }

    /// What to paint now, and whether the menu itself moves
    fn frame(&mut self) -> (Frame, bool) {
        let now = Instant::now();
        let (slide, arrived) = self.slide.at(now, out_quart);
        if arrived {
            self.slide = Way::resting(self.slide.to);
            self.gone = !self.open;
        }
        let (turn, turned) = self.turn.at(now, in_out);
        if turned {
            self.before = None;
        }
        self.fresh = false;
        let (colours, small) = match &mut self.under {
            Some(u) => {
                let t = u.at();
                u.done = t >= 1.0;
                (u.now(t), (u.to.width, u.to.height, u.to.from, u.to.to))
            }
            None => (GROUND.iter().map(|&c| f32::from(c)).cycle().take(12).collect(), (2, 2, 0.0, 1.0)),
        };
        let frame = Frame {
            now: self.now.clone().unwrap_or_default(),
            before: self.before.clone(),
            turn,
            side: self.side,
            slide,
            on_left: self.on_left,
            all: self.all,
            scale: self.scale,
            colours,
            small,
        };
        (frame, !arrived || !turned)
    }
}

/// How evenly it moved (OVIORA_TEST_MENU_TIMES=1): one line for each way
#[derive(Default)]
struct Times {
    steps: Vec<(f32, f32)>,
    last: Option<Instant>,
}

impl Times {
    fn add(&mut self, moving: bool, began: Instant) {
        static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("OVIORA_TEST_MENU_TIMES").is_some());
        if !*ON {
            return;
        }
        let paint = began.elapsed().as_secs_f32() * 1000.0;
        if let Some(last) = self.last {
            self.steps.push(((began - last).as_secs_f32() * 1000.0, paint));
        }
        self.last = moving.then_some(began);
        if !moving && !self.steps.is_empty() {
            let n = self.steps.len() as f32;
            let sum = |f: fn(&(f32, f32)) -> f32| self.steps.iter().map(f).sum::<f32>() / n;
            let top = |f: fn(&(f32, f32)) -> f32| self.steps.iter().map(f).fold(0.0, f32::max);
            eprintln!(
                "menu-glass: {n} steps, {:.1} ms apart (longest {:.1}), painting {:.1} ms (longest {:.1})",
                sum(|s| s.0),
                top(|s| s.0),
                sum(|s| s.1),
                top(|s| s.1),
            );
            self.steps.clear();
        }
    }
}

/// The window's pixels
struct Canvas {
    dc: HDC,
    dib: HBITMAP,
    bits: *mut u32,
    size: (i32, i32),
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: made and used on this thread
        unsafe {
            DeleteDC(self.dc);
            if !self.dib.is_null() {
                DeleteObject(self.dib as _);
            }
        }
    }
}

impl Canvas {
    fn new() -> Canvas {
        // SAFETY: plain call
        let dc = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
        Canvas { dc, dib: std::ptr::null_mut(), bits: std::ptr::null_mut(), size: (0, 0) }
    }

    fn paint(&mut self, window: HWND, f: &Frame) {
        // As wide as the wider of the two sections, so that the window itself stands still while they change
        let w = f.now.w.max(f.before.as_ref().map_or(0, |b| b.w)) as i32;
        let h = f.now.h as i32;
        if w <= 0 || h <= 0 || f.all <= 0 {
            return;
        }
        // SAFETY: the DIB is w x h, 32 bits
        unsafe {
            if self.size != (w, h) {
                let Some((dib, bits)) = crate::glass::bitmap(self.dc, w, h) else { return };
                SelectObject(self.dc, dib as _);
                if !self.dib.is_null() {
                    DeleteObject(self.dib as _);
                }
                (self.dib, self.bits, self.size) = (dib, bits as *mut u32, (w, h));
            }
            let x = if f.on_left { 0 } else { f.all - w };
            compose(std::slice::from_raw_parts_mut(self.bits, w as usize * h as usize), w as usize, x, f);
            let (at, size, origin) = (POINT { x, y: 0 }, SIZE { cx: w, cy: h }, POINT { x: 0, y: 0 });
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(window, std::ptr::null_mut(), &at, &size, self.dc, &origin, 0, &blend, ULW_ALPHA);
        }
    }
}

/// A section's place in the panel, and how much of it is there (of 256)
struct Part<'a> {
    layer: &'a Layer,
    by: i32,
    share: i32,
}

/// Paints one step into the window's pixels, `w` wide, whose first column is `x` in the picture
fn compose(out: &mut [u32], w: usize, x: i32, f: &Frame) {
    let ease = |a: f32, b: f32| ((f.turn - a) / (b - a)).clamp(0.0, 1.0);
    // The panel: its width between the two sections', and how far it is beyond the edge
    let wide = f.before.as_ref().map_or(f.now.w as f32, |b| b.w as f32 + (f.now.w as f32 - b.w as f32) * f.turn);
    let wide = (wide.round() as i32).clamp(1, w as i32);
    let away = ((1.0 - f.slide) * (wide as f32 + 8.0 * f.scale)).round() as i32;
    let left = if f.on_left { -away } else { w as i32 - wide + away };
    let mut parts = Vec::new();
    if let Some(b) = &f.before {
        // The old one is gone before the new one stands: two lists of words over each other cannot be read
        let gone = ease(0.0, 0.45);
        parts.push(Part { layer: b, by: (-f.side * gone * TURN_BY * 0.6 * f.scale).round() as i32, share: ((1.0 - gone) * 256.0) as i32 });
        let there = ease(0.3, 1.0);
        parts.push(Part {
            layer: &f.now,
            by: (f.side * (1.0 - there) * TURN_BY * f.scale).round() as i32,
            share: (there * 256.0) as i32,
        });
    } else {
        parts.push(Part { layer: &f.now, by: 0, share: 256 });
    }
    parts.retain(|p| p.share > 0 && p.layer.h * w == out.len());
    let (from, to) = (left.clamp(0, w as i32) as usize, (left + wide).clamp(0, w as i32) as usize);
    let (sw, sh, sf, st) = f.small;
    let columns: Vec<_> =
        (from..to).map(|i| place(((x + i as i32) as f32 + 0.5 - f.all as f32 * sf) / (f.all as f32 * (st - sf).max(1e-4)), sw)).collect();
    // In sixteenths, with the frost's white; each small line stretched to the panel's width
    let small: Vec<i32> = f.colours.iter().map(|c| ((c + (255.0 - c) * FROST) * 16.0) as i32).collect();
    let n = columns.len();
    let mut lines = vec![0i32; sh * n * 4];
    for (line, from) in lines.chunks_exact_mut(n.max(1) * 4).zip(small.chunks_exact(sw * 3)) {
        for (o, &(a, b, f)) in line.chunks_exact_mut(4).zip(&columns) {
            for k in 0..3 {
                // The window's bytes are B, G, R
                let (a, b) = (from[a * 3 + 2 - k], from[b * 3 + 2 - k]);
                o[k] = a + (((b - a) * f) >> 8);
            }
        }
    }
    let h = out.len() / w;
    let paint = |first: usize, out: &mut [u32]| {
        let ground = Matte::new().cut(u32::from_le_bytes([GROUND[2], GROUND[1], GROUND[0], 0]));
        let mut mixed: Vec<u16> = Vec::new();
        for (y, line) in out.chunks_exact_mut(w).enumerate().map(|(i, l)| (i + first, l)) {
            line[..from].fill(0);
            line[to..].fill(0);
            if n == 0 {
                continue;
            }
            let (a, b, fy) = place((y as f32 + 0.5) / h as f32, sh);
            let (a, b) = (&lines[a * n * 4..][..n * 4], &lines[b * n * 4..][..n * 4]);
            let whole = match parts.as_slice() {
                // At rest: what was drawn, as it is
                [Part { layer, by: 0, share: 256 }] if layer.w as i32 == wide => {
                    let skip = (from as i32 - left) as usize;
                    Some(&layer.cut[(y * layer.w + skip) * 4..][..n * 4])
                }
                _ => None,
            };
            let cut = whole.unwrap_or_else(|| {
                mixed.clear();
                mixed.extend(std::iter::repeat_n(ground, n).flatten());
                for p in &parts {
                    // Its columns that lie on the panel's visible ones
                    let at = left + p.by - from as i32;
                    let (skip, to) = ((-at).max(0) as usize, at.max(0) as usize);
                    let count = p.layer.w.saturating_sub(skip).min(n.saturating_sub(to));
                    if count == 0 {
                        continue;
                    }
                    let row = &p.layer.cut[(y * p.layer.w + skip) * 4..][..count * 4];
                    for (m, c) in mixed[to * 4..][..count * 4].chunks_exact_mut(4).zip(row.chunks_exact(4)) {
                        for k in 0..4 {
                            let g = i32::from(ground[k]);
                            m[k] = (i32::from(m[k]) + (((i32::from(c[k]) - g) * p.share) >> 8)).max(0) as u16;
                        }
                    }
                }
                &mixed
            });
            blend(&mut line[from..to], cut, a, b, fy, y);
        }
    };
    // Two halves at once: a wide menu on a large display has two million pixels
    let half = h / 2 * w;
    if out.len() < 300_000 {
        paint(0, out);
    } else {
        let (top, low) = out.split_at_mut(half);
        std::thread::scope(|s| {
            s.spawn(|| paint(0, top));
            paint(h / 2, low);
        });
    }
}

/// One line: the drawn menu's own part over the small colours between the lines `a` and `b`
fn blend(line: &mut [u32], cut: &[u16], a: &[i32], b: &[i32], fy: i32, y: usize) {
    // Half a step of ordered noise keeps the dark gradients from banding
    const NOISE: [[i32; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
    let noise = NOISE[y & 3];
    let rows = cut.chunks_exact(4).zip(a.chunks_exact(4).zip(b.chunks_exact(4)));
    for (i, (o, (c, (a, b)))) in line.iter_mut().zip(rows).enumerate() {
        let share = i32::from(c[3]);
        let mut px = [255u8; 4];
        for k in 0..3 {
            let under = a[k] + (((b[k] - a[k]) * fy) >> 8);
            px[k] = ((i32::from(c[k]) + ((under * share) >> 8) + noise[i & 3]) >> 4).min(255) as u8;
        }
        *o = u32::from_le_bytes(px);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(section: &str, drawn: &[[u8; 3]], w: usize) -> Arc<Layer> {
        let m = Matte::new();
        let cut = drawn.iter().flat_map(|[r, g, b]| m.cut(u32::from_le_bytes([*b, *g, *r, 0]))).collect();
        Arc::new(Layer { section: section.into(), cut, w, h: drawn.len() / w })
    }

    fn frame(now: Arc<Layer>, colours: &[f32]) -> Frame {
        let all = now.w as i32;
        Frame {
            now,
            before: None,
            turn: 1.0,
            side: 1.0,
            slide: 1.0,
            on_left: false,
            all,
            scale: 1.0,
            colours: colours.to_vec(),
            small: (2, 2, 0.0, 1.0),
        }
    }

    fn painted(f: &Frame) -> Vec<[u8; 4]> {
        let w = f.now.w.max(f.before.as_ref().map_or(0, |b| b.w));
        let mut out = vec![1u32; w * f.now.h];
        compose(&mut out, w, f.all - w as i32, f);
        out.iter().map(|p| p.to_le_bytes()).collect()
    }

    #[test]
    fn the_menu_ground_is_glass_and_its_words_are_not() {
        let red = [200.0, 100.0, 0.0].repeat(4);
        let out = painted(&frame(layer("a", &[GROUND, [255, 255, 255], [0x1D, 0x1B, 0x27], GROUND], 2), &red));
        // The coat over the game's colour, which has the frost's white in it; bytes are B, G, R, A
        let want = |c: f32, ground: u8| f32::from(ground) * COAT + (c + (255.0 - c) * FROST) * (1.0 - COAT);
        for k in 0..3 {
            let (c, g) = ([0.0, 100.0, 200.0][k], GROUND[2 - k]);
            assert!((f32::from(out[0][k]) - want(c, g)).abs() <= 1.6, "{:?}", out[0]);
        }
        assert_eq!(out[1], [255; 4]);
        assert!(out.iter().all(|p| p[3] == 255));
    }

    #[test]
    fn the_frost_is_smooth() {
        // From black to white across 200 pixels: no step, and never backwards beyond the noise
        let line = painted(&frame(layer("a", &[GROUND; 200], 200), &[0.0, 0.0, 0.0, 255.0, 255.0, 255.0].repeat(2)));
        assert!(line.windows(2).all(|p| (i32::from(p[1][0]) - i32::from(p[0][0])).abs() <= 2));
        assert!(line[199][0] > line[0][0] + 30);
    }

    #[test]
    fn one_copy_flows_into_the_next() {
        let strip = |c: f32| Strip { colours: vec![c; 12], width: 2, height: 2, from: 0.7, to: 1.0 };
        let mut u = Under::first(strip(100.0));
        assert_eq!(u.now(0.0)[0], f32::from(GROUND[0]));
        assert_eq!(u.now(1.0)[0], 100.0);
        u.since = Instant::now() - Duration::from_secs(1);
        u.next(strip(200.0));
        assert_eq!(u.now(0.0)[0], 100.0);
        assert!((u.now(0.5)[0] - 150.0).abs() < 0.01);
        assert!(u.span <= 0.25 && !u.done);
        // A wider strip: the old one's edge goes on, nothing jumps to the new colours
        u.since = Instant::now() - Duration::from_secs(1);
        u.next(Strip { colours: vec![50.0; 24], width: 4, height: 2, from: 0.4, to: 1.0 });
        assert!(u.now(0.0).iter().all(|c| (c - 200.0).abs() < 0.01));
    }

    #[test]
    fn it_slides_in_from_its_edge() {
        let white = layer("a", &[[255; 3]; 40], 40);
        let mut f = frame(white, &[0.0; 12]);
        f.slide = 0.5;
        let out = painted(&f);
        // Half of its width and of the 8 pixels beyond it are away
        assert!(out[..24].iter().all(|p| *p == [0; 4]) && out[24..].iter().all(|p| *p == [255; 4]));
        f.on_left = true;
        let out = painted(&f);
        assert!(out[..16].iter().all(|p| *p == [255; 4]) && out[16..].iter().all(|p| *p == [0; 4]));
        for left in [true, false] {
            (f.on_left, f.slide) = (left, 0.0);
            assert!(painted(&f).iter().all(|p| *p == [0; 4]));
        }
    }

    #[test]
    fn a_section_gives_way_to_a_wider_one() {
        let mut f = frame(layer("b", &[[255; 3]; 60], 60), &[0.0; 12]);
        f.before = Some(layer("a", &[[255; 3]; 40], 40));
        let open = |f: &Frame| painted(f).iter().filter(|p| p[3] == 255).count();
        f.turn = 0.0;
        assert_eq!(open(&f), 40);
        let out = painted(&f);
        assert!(out[20..].iter().all(|p| *p == [255; 4]));
        f.turn = 0.5;
        assert_eq!(open(&f), 50);
        f.turn = 1.0;
        let out = painted(&f);
        assert!(out.iter().all(|p| p[0] >= 254), "{:?}", out[0]);
    }

    #[test]
    fn a_way_can_turn_back_where_it_is() {
        let now = Instant::now();
        let w = Way { from: 0.0, to: 1.0, since: now - Duration::from_millis(100), span: 0.3 };
        let (at, arrived) = w.at(now, out_quart);
        assert!(at > 0.7 && at < 0.9 && !arrived);
        let back = Way { from: at, to: 0.0, since: now, span: 0.3 };
        assert!((back.at(now, out_quart).0 - at).abs() < 1e-6);
        assert_eq!(back.at(now + Duration::from_secs(1), out_quart), (0.0, true));
    }
}
