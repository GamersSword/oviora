//! The Tuşlar / Kumandalar settings on a running stream (the C++ app's bridge/GameInput.cpp and
//! bridge/MouseAim.cpp): the pad's stream menu combination and button map, rumble / haptics / gyro strength,
//! keyboard play, mouse aim and the mouse touchpad.
//!
//! Two threads meet here: the window's messages (UI thread: `window_message`) keep what is held, the controller
//! thread (stream.rs, every 4 ms) merges it into the pad's state (`tick`). `set_allowed` says when the picture is
//! shown with nothing over it; nothing goes to the game otherwise.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use oviora_remoteplay::controller::GyroAimMode;
use oviora_remoteplay::types::{ControllerState, buttons};
use serde_json::Value;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Input::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::prefs::Prefs;

// Old button values (the keyMap preference uses them): the 16 digital buttons, then L2, R2 and the sticks
const L2: u32 = 1 << 16;
const R2: u32 = 1 << 17;
const LEFT_RIGHT: u32 = 1 << 18;
const LEFT_LEFT: u32 = 1 << 19;
const LEFT_UP: u32 = 1 << 20;
const LEFT_DOWN: u32 = 1 << 21;
const RIGHT_RIGHT: u32 = 1 << 22;
const RIGHT_LEFT: u32 = 1 << 23;
const RIGHT_UP: u32 = 1 << 24;
const RIGHT_DOWN: u32 = 1 << 25;

const KEY_ESC: i32 = 0x0100_0000;
const KEY_F1: i32 = 0x0100_0030;
const KEY_F24: i32 = 0x0100_0047;
const KEY_BACK: i32 = 0x0100_0003;
const KEY_DELETE: i32 = 0x0100_0007;

// Modifiers in a shortcut, as Qt adds them to the key
pub const SHIFT: i32 = 0x0200_0000;
pub const CTRL: i32 = 0x0400_0000;
pub const ALT: i32 = 0x0800_0000;
const MODIFIERS: i32 = SHIFT | CTRL | ALT;

/// GameInput.cpp kDefaultKeys: button -> Qt key
const DEFAULT_KEYS: [(u32, i32); 26] = [
    (1 << 0, 0x0100_0004),
    (1 << 1, 0x0100_0003),
    (1 << 2, 0x5c),
    (1 << 3, 0x43),
    (1 << 4, 0x0100_0012),
    (1 << 5, 0x0100_0014),
    (1 << 6, 0x0100_0013),
    (1 << 7, 0x0100_0015),
    (1 << 8, 0x32),
    (1 << 9, 0x33),
    (1 << 10, 0x35),
    (1 << 11, 0x36),
    (1 << 12, 0x4f),
    (1 << 13, 0x46),
    (1 << 14, 0x54),
    (1 << 15, KEY_ESC),
    (L2, 0x31),
    (R2, 0x34),
    (LEFT_RIGHT, 0x5d),
    (LEFT_LEFT, 0x5b),
    (LEFT_UP, 0x0100_0006),
    (LEFT_DOWN, 0x0100_0007),
    (RIGHT_RIGHT, 0x3d),
    (RIGHT_LEFT, 0x2d),
    (RIGHT_UP, 0x0100_0016),
    (RIGHT_DOWN, 0x0100_0017),
];

const SMOOTH_TAU: f64 = 0.012; // s, pointer speed smoothing
const STOP_AFTER: f64 = 0.045; // s without movement: stick back to the centre
const MIN_SPEED: f64 = 12.0; // px/s; below this the stick rests
const WHEEL_PRESS: Duration = Duration::from_millis(90); // a wheel step is a short press
const FULL_SPEED_AT_50: f64 = 1200.0; // px/s for full deflection at sensitivity 50
const PRESS_GUARD: Duration = Duration::from_millis(200); // a click that brings the window back doesn't fire

#[derive(Clone)]
struct Settings {
    menu_buttons: u32, // 0: the combination is off
    pad_source: [u8; 16],
    pad_background: bool,
    legacy_pads: bool,
    view_only: bool,
    rumble: f32,
    haptics: f32,
    gyro: GyroAimMode,
    gyro_sens: f32,
    keyboard: bool,
    keys: HashMap<i32, u32>,
    aim: bool,
    sensitivity: f64,
    accel: f64,
    invert_y: bool,
    ads: f64,
    dead_zone: f64,
    actions: [i64; 7], // left, right, middle, x1, x2, wheel up, wheel down
    toggle_key: i32,
    touch: bool,
    /// The stream's shortcuts (shortcuts.rs): the key with its modifiers, and which one it is
    shortcuts: Vec<(i32, &'static str)>,
}

impl Settings {
    fn read(p: &Prefs) -> Settings {
        let flag = |k: &str, d: bool| p.get(k).and_then(|v| v.as_bool()).unwrap_or(d);
        let int = |k: &str, d: i64| p.get(k).and_then(|v| v.as_i64()).unwrap_or(d);
        let pc = flag("keyboardMouse", true);
        let mut menu_buttons = 0;
        if flag("padMenuCombo", true) {
            for n in 0..4 {
                let b = int(&format!("padMenuButtons.{n}"), 0);
                if (1..=16).contains(&b) {
                    menu_buttons |= 1 << (b - 1);
                }
            }
        }
        let mut pad_source: [u8; 16] = std::array::from_fn(|k| k as u8);
        if let Some(Value::Object(m)) = p.get("padButtonMap") {
            for (k, v) in &m {
                if let (Ok(out @ 0..=15), Some(src @ 0..=15)) = (k.parse::<usize>(), v.as_u64()) {
                    pad_source[out] = src as u8;
                }
            }
        }
        // As the C++ app inverts its map: a key given to two buttons works for the later one
        let custom = p.key_map();
        let mut keys = HashMap::new();
        for (action, key) in DEFAULT_KEYS {
            let code = custom.get(&action.to_string()).and_then(|v| v.as_i64()).map_or(key, |v| v as i32);
            if code > 0 {
                keys.insert(code, action);
            }
        }
        let aim = p.mouse_aim();
        let a = |k: &str, d: i64| aim.get(k).and_then(|v| v.as_i64()).unwrap_or(d);
        let action = |k: &str, d: i64| a(k, d).clamp(0, 16);
        let gyro = match p.get("gyroAim").as_ref().and_then(|v| v.as_str()) {
            Some("l2") => GyroAimMode::WhileL2,
            Some("always") => GyroAimMode::Always,
            _ => GyroAimMode::Off,
        };
        Settings {
            menu_buttons,
            pad_source,
            pad_background: flag("padBackground", true),
            legacy_pads: flag("legacyPads", false),
            view_only: flag("ps5.viewOnly", false),
            // Kapalı … Çok güçlü
            rumble: [0.0, 0.2, 0.5, 1.0, 2.0, 5.0][int("rumbleStrength", 3).clamp(0, 5) as usize],
            haptics: int("hapticStrength", 100).clamp(0, 200) as f32 / 100.0,
            gyro,
            gyro_sens: int("gyroAimSens", 10).clamp(2, 40) as f32 / 10.0,
            keyboard: pc && flag("keyboardPlay", true),
            keys,
            aim: pc && aim.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false),
            sensitivity: a("sensitivity", 50).clamp(1, 100) as f64,
            accel: a("accel", 30).clamp(0, 100) as f64,
            invert_y: aim.get("invert_y").and_then(|v| v.as_bool()).unwrap_or(false),
            ads: a("ads", 100).clamp(20, 100) as f64 / 100.0,
            dead_zone: a("deadzone", 18).clamp(0, 35) as f64 / 100.0,
            actions: [
                action("left", 1),
                action("right", 2),
                action("middle", 5),
                action("x1", 0),
                action("x2", 0),
                action("wheel_up", 0),
                action("wheel_down", 0),
            ],
            toggle_key: a("toggle_key", 0x0100_0037) as i32,
            touch: pc && flag("mouseTouch", true),
            shortcuts: crate::shortcuts::keys(p),
        }
    }
}

/// Buttons and trigger pulls something holds
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct Held {
    buttons: u32,
    l2: u8,
    r2: u8,
}

impl Held {
    /// A mouse button's choice (the mouseAim preference stores these numbers) pressed or let go
    fn press(&mut self, action: i64, on: bool) {
        let bit = match action {
            1 => {
                self.r2 = if on { 255 } else { 0 };
                return;
            }
            2 => {
                self.l2 = if on { 255 } else { 0 };
                return;
            }
            3 => buttons::R1,
            4 => buttons::L1,
            5 => buttons::R3,
            6 => buttons::L3,
            7 => buttons::SQUARE,
            8 => buttons::CROSS,
            9 => buttons::CIRCLE,
            10 => buttons::TRIANGLE,
            11 => buttons::UP,
            12 => buttons::DOWN,
            13 => buttons::LEFT,
            14 => buttons::RIGHT,
            15 => buttons::TOUCHPAD,
            16 => buttons::OPTIONS,
            _ => return,
        };
        if on {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
    }
}

struct Aim {
    captured: bool,
    // The toggle key and Esc let the pointer go; a new stream takes it again
    wanted: bool,
    captured_at: Instant,
    last_tick: Instant,
    last_motion: Instant,
    acc: (f64, f64),
    vel: (f64, f64),
    abs: Option<(i32, i32)>,
    down: [bool; 5],
    held: Held,
    wheel: Held,
    wheel_until: [Option<Instant>; 2],
}

impl Aim {
    fn new() -> Aim {
        let now = Instant::now();
        Aim {
            captured: false,
            wanted: true,
            captured_at: now,
            last_tick: now,
            last_motion: now,
            acc: (0.0, 0.0),
            vel: (0.0, 0.0),
            abs: None,
            down: [false; 5],
            held: Held::default(),
            wheel: Held::default(),
            wheel_until: [None; 2],
        }
    }

    fn clear(&mut self) {
        *self = Aim { captured: self.captured, wanted: self.wanted, ..Aim::new() };
    }
}

struct Input {
    settings: Option<Settings>,
    allowed: bool,
    keys_down: HashMap<u16, u32>, // virtual key -> action
    tapped: u32,
    // The character message of a key the game took is dropped too
    drop_char: bool,
    combo_held: bool,
    aim: Aim,
    touch_id: i8,
    touch_click: bool,
    touch_at: (u16, u16),
    next_touch: u8,
}

static INPUT: OnceLock<Mutex<Input>> = OnceLock::new();
/// The settings changed: the controller thread applies the feedback strengths again
static SETTINGS_REV: AtomicI32 = AtomicI32::new(0);
/// The pointer over the picture is hidden (captured by mouse aim, or the idle rule in main.rs)
static CAPTURED: AtomicBool = AtomicBool::new(false);
/// The buttons the pad holds right now, before the button map (Kumandalar's button mapping reads it)
static PAD_PRESSED: AtomicI32 = AtomicI32::new(0);
static MAIN: AtomicIsize = AtomicIsize::new(0);
/// The game is on screen, whatever stands over it
static STREAMING: AtomicBool = AtomicBool::new(false);
/// The stream's page is open (the connecting screen too)
static ON_PAGE: AtomicBool = AtomicBool::new(false);
/// The next key becomes a shortcut
static CATCHING: AtomicBool = AtomicBool::new(false);

fn input() -> MutexGuard<'static, Input> {
    INPUT
        .get_or_init(|| {
            Mutex::new(Input {
                settings: None,
                allowed: false,
                keys_down: HashMap::new(),
                tapped: 0,
                drop_char: false,
                combo_held: false,
                aim: Aim::new(),
                touch_id: -1,
                touch_click: false,
                touch_at: (0, 0),
                next_touch: 0,
            })
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// The preferences changed (settings.rs: at start and after each change)
pub fn publish(p: &Prefs) {
    let s = Settings::read(p);
    {
        let mut i = input();
        if !s.keyboard {
            i.release_keys();
        }
        if !s.touch {
            i.release_touch();
        }
        if i.aim.captured {
            i.aim.clear();
        }
        i.settings = Some(s);
    }
    SETTINGS_REV.fetch_add(1, Ordering::Release);
    update_capture();
}

pub fn set_main_window(hwnd: isize) {
    MAIN.store(hwnd, Ordering::Relaxed);
}

/// The picture is on screen with nothing over it (app.slint's game-keys-allowed)
pub fn set_allowed(on: bool) {
    {
        let mut i = input();
        if i.allowed == on {
            return;
        }
        i.allowed = on;
        if !on {
            i.release_keys();
            i.release_touch();
        }
    }
    update_capture();
}

/// `page`: the stream's page is open; `picture`: the game is on it
pub fn set_streaming(page: bool, picture: bool) {
    ON_PAGE.store(page, Ordering::Relaxed);
    STREAMING.store(picture, Ordering::Relaxed);
}

/// Waits for the key of a shortcut (`shortcuts::caught` gets it)
pub fn catch_key(on: bool) {
    CATCHING.store(on, Ordering::Relaxed);
}

pub fn catching() -> bool {
    CATCHING.load(Ordering::Relaxed)
}

/// Why a key cannot be, or had better not be, the shortcut
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Clash {
    Free,
    /// It presses a PS5 button in the game too; the shortcut goes first
    Game,
}

pub fn clash(key: i32) -> Clash {
    input().settings.as_ref().map_or(Clash::Free, |s| s.clash(key))
}

impl Settings {
    fn clash(&self, key: i32) -> Clash {
        if key & MODIFIERS == 0 && self.keyboard && self.keys.contains_key(&key) {
            Clash::Game
        } else {
            Clash::Free
        }
    }
}

/// The shortcut works over the menu too, unless it could be a letter being written there
fn anywhere(key: i32) -> bool {
    (KEY_F1..=KEY_F24).contains(&(key & !MODIFIERS)) || matches!(key & (CTRL | ALT), CTRL | ALT)
}

/// A new stream: mouse aim takes the pointer again
pub fn new_stream() {
    input().aim.wanted = true;
}

pub fn pointer_captured() -> bool {
    CAPTURED.load(Ordering::Relaxed)
}

pub fn view_only() -> bool {
    input().settings.as_ref().is_some_and(|s| s.view_only)
}

/// The key that takes and frees the pointer; None while mouse aim is off
pub fn aim_key() -> Option<i32> {
    input().settings.as_ref().filter(|s| s.aim).map(|s| s.toggle_key)
}

pub fn pad_pressed() -> u32 {
    PAD_PRESSED.load(Ordering::Relaxed) as u32
}

pub fn set_pad_pressed(state: &ControllerState) {
    PAD_PRESSED.store((state.buttons & 0xffff) as i32, Ordering::Relaxed);
}

/// What the controller thread sets on the pad; `None` while nothing changed since `rev`
pub struct PadSetup {
    pub rumble: f32,
    pub haptics: f32,
    pub gyro: GyroAimMode,
    pub gyro_sens: f32,
    pub legacy_pads: bool,
}

pub fn pad_setup(rev: &mut i32) -> Option<PadSetup> {
    let now = SETTINGS_REV.load(Ordering::Acquire);
    if *rev == now {
        return None;
    }
    *rev = now;
    let i = input();
    let s = i.settings.as_ref()?;
    Some(PadSetup { rumble: s.rumble, haptics: s.haptics, gyro: s.gyro, gyro_sens: s.gyro_sens, legacy_pads: s.legacy_pads })
}

/// The pad keeps playing while another program is in front unless "Pencere arkadayken de dinle" is off
pub fn pad_reads(focused: bool) -> bool {
    focused || input().settings.as_ref().is_none_or(|s| s.pad_background)
}

impl Input {
    fn release_keys(&mut self) {
        self.keys_down.clear();
        self.tapped = 0;
    }

    fn release_touch(&mut self) {
        self.touch_id = -1;
        self.touch_click = false;
    }

    /// The pad's state through the settings, with the keyboard and the mouse merged in. True: the stream menu
    /// combination was just pressed.
    fn merge(&mut self, state: &mut ControllerState, focused: bool, now: Instant) -> bool {
        let Some(s) = self.settings.clone() else { return false };
        let mut raw = state.buttons & 0xffff;
        let mut menu = false;
        // The combination's buttons stay away from the PS5 until all of them are let go
        if s.menu_buttons != 0 {
            if !self.combo_held && raw & s.menu_buttons == s.menu_buttons {
                self.combo_held = true;
                menu = true;
            } else if self.combo_held && raw & s.menu_buttons == 0 {
                self.combo_held = false;
            }
            if self.combo_held {
                raw &= !s.menu_buttons;
            }
        } else {
            self.combo_held = false;
        }
        state.buttons = (0..16).filter(|&k| raw & (1 << s.pad_source[k]) != 0).fold(0, |b, k| b | 1 << k);

        // The keyboard is tied to the focus: a key held at Alt+Tab never sees its release
        if !focused {
            self.release_keys();
            self.release_touch();
        }
        if focused && s.keyboard && self.allowed {
            state.input_active = true;
        }
        // The keys held, and a key pressed and let go since the last tick
        let kb = self.keys_down.values().fold(std::mem::take(&mut self.tapped), |a, k| a | k);
        if kb != 0 {
            state.buttons |= kb & 0xffff;
            if kb & L2 != 0 {
                state.l2 = 255;
            }
            if kb & R2 != 0 {
                state.r2 = 255;
            }
            let axis = |v: &mut i16, plus: u32, minus: u32| {
                let d = i16::from(kb & plus != 0) - i16::from(kb & minus != 0);
                if d != 0 {
                    *v = d * 0x7fff;
                }
            };
            axis(&mut state.left_x, LEFT_RIGHT, LEFT_LEFT);
            axis(&mut state.left_y, LEFT_DOWN, LEFT_UP);
            axis(&mut state.right_x, RIGHT_RIGHT, RIGHT_LEFT);
            axis(&mut state.right_y, RIGHT_DOWN, RIGHT_UP);
        }
        if self.aim.captured {
            self.aim_tick(&s, state, now);
        }
        if self.touch_id >= 0 || self.touch_click {
            state.input_active = true;
            if self.touch_click {
                state.buttons |= buttons::TOUCHPAD;
            }
            // The pad's own fingers first; the mouse takes a free slot
            if self.touch_id >= 0
                && let Some(t) = state.touches.iter_mut().find(|t| t.id < 0)
            {
                (t.id, t.x, t.y) = (self.touch_id, self.touch_at.0, self.touch_at.1);
            }
        }
        menu
    }

    /// The right stick from the pointer's movement since the last tick (the stronger deflection of each axis wins)
    fn aim_tick(&mut self, s: &Settings, state: &mut ControllerState, now: Instant) {
        let m = &mut self.aim;
        let dt = now.saturating_duration_since(m.last_tick).as_secs_f64();
        let mut stick = (0i16, 0i16);
        if dt > 0.0 {
            m.last_tick = now;
            let raw = (m.acc.0 / dt, m.acc.1 / dt);
            m.acc = (0.0, 0.0);
            let a = 1.0 - (-dt / SMOOTH_TAU).exp();
            m.vel.0 += (raw.0 - m.vel.0) * a;
            m.vel.1 += (raw.1 - m.vel.1) * a;
            if now.saturating_duration_since(m.last_motion).as_secs_f64() > STOP_AFTER {
                m.vel = (0.0, 0.0);
            }
        }
        let speed = m.vel.0.hypot(m.vel.1);
        // Aiming (L2 held by the mouse or the pad): the aim sensitivity
        let aiming = m.held.l2 > 0 || state.l2 > 40;
        let d = curve(speed, s.sensitivity * if aiming { s.ads } else { 1.0 }, s.accel, s.dead_zone);
        if d > 0.0 {
            let y = if s.invert_y { -m.vel.1 } else { m.vel.1 };
            stick = ((m.vel.0 / speed * d * 32767.0) as i16, (y / speed * d * 32767.0) as i16);
        }
        for dir in 0..2 {
            if m.wheel_until[dir].is_some_and(|t| now >= t) {
                m.wheel_until[dir] = None;
                m.wheel.press(s.actions[5 + dir], false);
            }
        }
        state.input_active = true;
        state.buttons |= m.held.buttons | m.wheel.buttons;
        state.l2 = state.l2.max(m.held.l2).max(m.wheel.l2);
        state.r2 = state.r2.max(m.held.r2).max(m.wheel.r2);
        if stick.0.unsigned_abs() > state.right_x.unsigned_abs() {
            state.right_x = stick.0;
        }
        if stick.1.unsigned_abs() > state.right_y.unsigned_abs() {
            state.right_y = stick.1;
        }
    }

    fn raw_mouse(&mut self, dx: f64, dy: f64, flags: u32, wheel: i16, now: Instant) {
        let Some(s) = &self.settings else { return };
        let m = &mut self.aim;
        if dx != 0.0 || dy != 0.0 {
            m.acc.0 += dx;
            m.acc.1 += dy;
            m.last_motion = now;
        }
        let guarded = now.saturating_duration_since(m.captured_at) < PRESS_GUARD;
        // RI_MOUSE_*: two bits a button, down then up
        for b in 0..5 {
            let (down, up) = (flags & (1 << (2 * b)) != 0, flags & (2 << (2 * b)) != 0);
            if !(down || up) || (down && guarded) || down == m.down[b] {
                continue;
            }
            m.down[b] = down;
            m.held.press(s.actions[b], down);
        }
        if flags & RI_MOUSE_WHEEL != 0 && !guarded {
            let dir = usize::from(wheel <= 0);
            if s.actions[5 + dir] != 0 {
                m.wheel_until[dir] = Some(now + WHEEL_PRESS);
                m.wheel.press(s.actions[5 + dir], true);
            }
        }
    }
}

/// Pointer speed (px/s) to deflection 0..1: the lift skips the dead zone games put around the stick's centre
fn curve(speed: f64, sensitivity: f64, accel: f64, dead_zone: f64) -> f64 {
    if speed < MIN_SPEED {
        return 0.0;
    }
    let full = FULL_SPEED_AT_50 * 50.0 / sensitivity.clamp(0.2, 100.0);
    dead_zone + (1.0 - dead_zone) * (speed / full).min(1.0).powf(1.0 + accel / 100.0)
}

/// One controller tick while a session runs (controller thread). True: open or close the stream menu.
pub fn tick(state: &mut ControllerState, focused: bool) -> bool {
    set_pad_pressed(state);
    let menu = input().merge(state, focused, Instant::now());
    // Windows drops the clip on some focus and display changes
    if pointer_captured() {
        clip(MAIN.load(Ordering::Relaxed) as HWND);
    }
    menu
}

/// The captured pointer stays on one pixel in the middle of the window
fn clip(hwnd: HWND) {
    // SAFETY: plain window and cursor calls with local structs; a stale handle fails them
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        if hwnd.is_null() || GetClientRect(hwnd, &mut r) == 0 {
            return;
        }
        let mut c = POINT { x: (r.left + r.right) / 2, y: (r.top + r.bottom) / 2 };
        if ClientToScreen(hwnd, &mut c) == 0 {
            return;
        }
        let want = RECT { left: c.x, top: c.y, right: c.x + 1, bottom: c.y + 1 };
        let mut have: RECT = std::mem::zeroed();
        if GetClipCursor(&mut have) != 0 && (have.left, have.top, have.right, have.bottom) != (want.left, want.top, want.right, want.bottom) {
            ClipCursor(&want);
        }
    }
}

/// Takes the pointer when everything allows it, lets it go as soon as anything doesn't (UI thread)
fn update_capture() {
    let hwnd = MAIN.load(Ordering::Relaxed) as HWND;
    let mut i = input();
    // SAFETY: plain query
    let focused = !hwnd.is_null() && unsafe { GetForegroundWindow() } == hwnd;
    let want = i.allowed && focused && i.aim.wanted && i.settings.as_ref().is_some_and(|s| s.aim);
    if want == i.aim.captured {
        return;
    }
    i.aim.captured = want;
    i.aim.clear();
    if want {
        i.release_touch();
    }
    drop(i);
    CAPTURED.store(want, Ordering::Relaxed);
    let device = RAWINPUTDEVICE {
        usUsagePage: 1, // generic desktop / mouse
        usUsage: 2,
        dwFlags: if want { 0 } else { RIDEV_REMOVE },
        hwndTarget: if want { hwnd } else { std::ptr::null_mut() },
    };
    // SAFETY: one device struct of the size told; cursor calls take plain values
    unsafe {
        if RegisterRawInputDevices(&device, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) == 0 {
            eprintln!("mouse-aim: raw input registration failed");
        }
        if want {
            clip(hwnd);
            SetCursor(std::ptr::null_mut());
        } else {
            ClipCursor(std::ptr::null());
        }
    }
}

/// The Qt key code of a virtual key (the keyMap preference stores Qt's)
fn qt_key(vk: u16, extended: bool) -> i32 {
    match vk {
        VK_ESCAPE => KEY_ESC,
        VK_TAB => 0x0100_0001,
        VK_BACK => 0x0100_0003,
        VK_RETURN => 0x0100_0004 + i32::from(extended), // the numeric pad's Enter is a key of its own
        VK_INSERT => 0x0100_0006,
        VK_DELETE => 0x0100_0007,
        VK_PAUSE => 0x0100_0008,
        VK_HOME => 0x0100_0010,
        VK_END => 0x0100_0011,
        VK_LEFT => 0x0100_0012,
        VK_UP => 0x0100_0013,
        VK_RIGHT => 0x0100_0014,
        VK_DOWN => 0x0100_0015,
        VK_PRIOR => 0x0100_0016,
        VK_NEXT => 0x0100_0017,
        VK_SHIFT => 0x0100_0020,
        VK_CAPITAL => 0x0100_0024,
        VK_SCROLL => 0x0100_0026,
        VK_F1..=VK_F24 => 0x0100_0030 + i32::from(vk - VK_F1),
        VK_NUMPAD0..=VK_NUMPAD9 => 0x30 + i32::from(vk - VK_NUMPAD0),
        // Letters and digits are their own code; the rest is the layout's character without Shift
        0x30..=0x39 | 0x41..=0x5a => i32::from(vk),
        _ => {
            // SAFETY: plain lookup; the top bit marks a dead key
            let c = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_CHAR) } & 0x7fff_ffff;
            char::from_u32(c).and_then(|c| c.to_uppercase().next()).map_or(0, |c| c as i32)
        }
    }
}

fn held(vk: u16) -> bool {
    // SAFETY: plain query
    unsafe { GetKeyState(i32::from(vk)) < 0 }
}

/// The main window's messages, before the interface sees them (UI thread). `Some`: taken, the interface must not
/// get it. `video` is the picture's rectangle in client pixels.
pub fn window_message(hwnd: HWND, m: u32, w: WPARAM, l: LPARAM, video: (i32, i32, i32, i32), fullscreen: bool) -> Option<LRESULT> {
    match m {
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = w as u16;
            let key = qt_key(vk, l & (1 << 24) != 0);
            let repeat = l & (1 << 30) != 0;
            let mut i = input();
            i.drop_char = false;
            let modifier = matches!(vk, VK_SHIFT | VK_CONTROL | VK_MENU | VK_LWIN | VK_RWIN);
            let full = key
                | if held(VK_SHIFT) { SHIFT } else { 0 }
                | if held(VK_CONTROL) { CTRL } else { 0 }
                | if held(VK_MENU) { ALT } else { 0 };
            if CATCHING.load(Ordering::Relaxed) {
                // A modifier waits for its key
                if !modifier && !repeat && key > 0 {
                    CATCHING.store(false, Ordering::Relaxed);
                    let caught = match full {
                        KEY_ESC => None,
                        KEY_BACK | KEY_DELETE => Some(0),
                        k => Some(k),
                    };
                    let _ = slint::invoke_from_event_loop(move || crate::shortcuts::caught(caught));
                }
                i.drop_char = true;
                return Some(0);
            }
            if key > 0
                && ON_PAGE.load(Ordering::Relaxed)
                && (i.allowed || anywhere(full))
                && !held(VK_LWIN)
                && !held(VK_RWIN)
                // Mouse aim's own key is judged below; the sound's only with a game on screen
                && let Some(id) = i.settings.as_ref().and_then(|s| s.shortcuts.iter().find(|(k, _)| *k == full)).map(|(_, id)| *id)
                && id != "aim"
                && (id != "mute" || STREAMING.load(Ordering::Relaxed))
            {
                if !repeat {
                    let _ = slint::invoke_from_event_loop(move || crate::shortcuts::run(id));
                }
                i.drop_char = true;
                return Some(0);
            }
            if !i.allowed || held(VK_CONTROL) || held(VK_MENU) || held(VK_LWIN) || held(VK_RWIN) {
                return None;
            }
            let s = i.settings.as_ref()?;
            // The release key and Esc always belong to mouse aim
            if s.aim && (key == s.toggle_key || (key == KEY_ESC && i.aim.captured)) {
                if !repeat {
                    i.aim.wanted = key != KEY_ESC && !i.aim.captured;
                    drop(i);
                    update_capture();
                }
                return Some(0);
            }
            // Never taken: Esc in fullscreen (leaves it)
            if !s.keyboard || (key == KEY_ESC && fullscreen) {
                return None;
            }
            let action = *s.keys.get(&key)?;
            if !repeat {
                i.keys_down.insert(vk, action);
                i.tapped |= action;
            }
            i.drop_char = true;
            Some(0)
        }
        // A key that pressed a PS5 button always lets it go, whatever happened since
        WM_KEYUP | WM_SYSKEYUP => input().keys_down.remove(&(w as u16)).map(|_| 0),
        WM_CHAR | WM_DEADCHAR => input().drop_char.then_some(0),
        WM_SETFOCUS | WM_KILLFOCUS | WM_ACTIVATE => {
            if m == WM_KILLFOCUS {
                let mut i = input();
                i.release_keys();
                i.release_touch();
            }
            // Judged once the change is done: the foreground window is still the old one here
            // SAFETY: posts to our own window
            unsafe { PostMessageW(hwnd, WM_NULL, FOCUS_CHANGED, 0) };
            None
        }
        WM_NULL if w == FOCUS_CHANGED => {
            update_capture();
            Some(0)
        }
        WM_INPUT if pointer_captured() => {
            read_raw(l);
            None
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_XBUTTONDOWN
        | WM_XBUTTONUP | WM_MOUSEWHEEL => {
            // Captured: the clicks go to the PS5 through raw input
            if pointer_captured() {
                return Some(0);
            }
            // Touch and pen come as synthesized mouse messages too: not these
            // SAFETY: plain query
            if unsafe { GetMessageExtraInfo() } as usize & 0xffff_ff00 != 0xff51_5700 {
                let at = ((l & 0xffff) as i16 as i32, ((l >> 16) & 0xffff) as i16 as i32);
                mouse_touch(m, w, at, video);
            }
            None
        }
        _ => None,
    }
}

const FOCUS_CHANGED: WPARAM = 0x4f56;

/// The mouse touchpad: the left button drags a finger over the picture, the right and middle click the touchpad
fn mouse_touch(m: u32, w: WPARAM, at: (i32, i32), video: (i32, i32, i32, i32)) {
    let mut i = input();
    if !i.allowed || !i.settings.as_ref().is_some_and(|s| s.touch) || video.2 < 1 || video.3 < 1 {
        return;
    }
    let (x, y) = (at.0 - video.0, at.1 - video.1);
    let inside = x >= 0 && y >= 0 && x < video.2 && y < video.3;
    match m {
        WM_RBUTTONDOWN | WM_MBUTTONDOWN if inside => i.touch_click = true,
        WM_RBUTTONUP | WM_MBUTTONUP => i.touch_click = false,
        WM_LBUTTONUP => i.touch_id = -1,
        WM_MOUSEMOVE if w & 1 != 0 && (inside || i.touch_id >= 0) => {
            if i.touch_id < 0 {
                i.touch_id = (i.next_touch & 0x7f) as i8;
                i.next_touch = i.next_touch.wrapping_add(1);
            }
            let scale = |v: i32, size: i32, top: f64| (f64::from(v) / f64::from(size)).clamp(0.0, 1.0) * top;
            i.touch_at = (scale(x, video.2, 1919.0) as u16, scale(y, video.3, 1079.0) as u16);
        }
        _ => {}
    }
}

fn read_raw(l: LPARAM) {
    // SAFETY: the buffer is a RAWINPUT, large enough for a mouse packet; the header says what arrived
    let mouse = unsafe {
        let mut raw: RAWINPUT = std::mem::zeroed();
        let mut size = std::mem::size_of::<RAWINPUT>() as u32;
        let n = GetRawInputData(l as HRAWINPUT, RID_INPUT, &mut raw as *mut _ as *mut _, &mut size, std::mem::size_of::<RAWINPUTHEADER>() as u32);
        if n == u32::MAX || raw.header.dwType != RIM_TYPEMOUSE {
            return;
        }
        raw.data.mouse
    };
    // SAFETY: the union's button view is always valid for a mouse packet
    let (flags, wheel) = unsafe { (u32::from(mouse.Anonymous.Anonymous.usButtonFlags), mouse.Anonymous.Anonymous.usButtonData as i16) };
    let mut i = input();
    let (mut dx, mut dy) = (f64::from(mouse.lLastX), f64::from(mouse.lLastY));
    if mouse.usFlags & MOUSE_MOVE_ABSOLUTE != 0 {
        // Remote desktop and tablets report positions (0..65535 over the screen): their change
        let virt = mouse.usFlags & MOUSE_VIRTUAL_DESKTOP != 0;
        // SAFETY: plain queries
        let (sw, sh) = unsafe {
            if virt {
                (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN))
            } else {
                (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
            }
        };
        let last = i.aim.abs.replace((mouse.lLastX, mouse.lLastY));
        (dx, dy) = last.map_or((0.0, 0.0), |(x, y)| {
            (f64::from(mouse.lLastX - x) * f64::from(sw) / 65535.0, f64::from(mouse.lLastY - y) * f64::from(sh) / 65535.0)
        });
    }
    i.raw_mouse(dx, dy, flags, wheel, Instant::now());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(set: &[(&str, Value)]) -> Input {
        let dir = std::env::temp_dir().join(format!("oviora-game-input-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut p = Prefs::load(&dir);
        for (k, v) in set {
            assert!(p.set(k, v.clone()), "{k}");
        }
        Input {
            settings: Some(Settings::read(&p)),
            allowed: true,
            keys_down: HashMap::new(),
            tapped: 0,
            drop_char: false,
            combo_held: false,
            aim: Aim::new(),
            touch_id: -1,
            touch_click: false,
            touch_at: (0, 0),
            next_touch: 0,
        }
    }

    #[test]
    fn a_shortcut_knows_the_games_keys() {
        let i = with(&[]);
        let s = i.settings.unwrap();
        assert!(s.shortcuts.contains(&(CTRL | 0x4f, "menu")) && s.shortcuts.iter().all(|(_, id)| *id != "mute"));
        assert_eq!(s.clash(0x43), Clash::Game); // C is Üçgen
        assert_eq!(s.clash(CTRL | 0x43), Clash::Free);
        assert_eq!(s.clash(0x4d), Clash::Free); // M
        assert_eq!(s.clash(KEY_F1 + 7), Clash::Free);
        // Over the menu only what no text field wants: not a letter, not AltGr (Ctrl+Alt)
        assert!(anywhere(CTRL | 0x4d) && anywhere(KEY_F1 + 7));
        assert!(!anywhere(0x4d) && !anywhere(SHIFT | 0x4d) && !anywhere(CTRL | ALT | 0x51));
    }

    #[test]
    fn menu_combination_stays_away_from_the_console() {
        let mut i = with(&[]);
        // 9, 10, 11, 12: L1 + R1 + L3 + R3
        let combo = buttons::L1 | buttons::R1 | buttons::L3 | buttons::R3;
        let mut s = ControllerState { buttons: combo | buttons::CROSS, ..Default::default() };
        assert!(i.merge(&mut s, true, Instant::now()));
        assert_eq!(s.buttons, buttons::CROSS);
        // Still partly held: neither told again nor sent
        let mut s = ControllerState { buttons: buttons::L1, ..Default::default() };
        assert!(!i.merge(&mut s, true, Instant::now()));
        assert_eq!(s.buttons, 0);
        let mut s = ControllerState::default();
        i.merge(&mut s, true, Instant::now());
        let mut s = ControllerState { buttons: buttons::L1, ..Default::default() };
        i.merge(&mut s, true, Instant::now());
        assert_eq!(s.buttons, buttons::L1);
    }

    #[test]
    fn pad_buttons_follow_the_map() {
        // Cross and circle swapped
        let mut i = with(&[("padButtonMap", serde_json::json!({ "0": 1, "1": 0 }))]);
        let mut s = ControllerState { buttons: buttons::CROSS | buttons::UP, ..Default::default() };
        i.merge(&mut s, true, Instant::now());
        assert_eq!(s.buttons, buttons::CIRCLE | buttons::UP);
    }

    #[test]
    fn keys_reach_buttons_triggers_and_sticks() {
        let mut i = with(&[("keyMap", serde_json::json!({ "1": 0x20 }))]);
        let keys = i.settings.as_ref().unwrap().keys.clone();
        assert_eq!(keys.get(&0x20), Some(&1)); // space: cross
        assert_eq!(keys.get(&0x0100_0004), None);
        i.keys_down.insert(1, L2);
        i.keys_down.insert(2, LEFT_UP);
        i.tapped = buttons::CROSS;
        let mut s = ControllerState::default();
        i.merge(&mut s, true, Instant::now());
        assert_eq!((s.buttons, s.l2, s.left_y), (buttons::CROSS, 255, -0x7fff));
        // The tap is sent once; another window in front lets everything go
        let mut s = ControllerState::default();
        i.merge(&mut s, true, Instant::now());
        assert_eq!((s.buttons, s.l2), (0, 255));
        let mut s = ControllerState::default();
        i.merge(&mut s, false, Instant::now());
        assert_eq!((s.l2, s.left_y), (0, 0));
    }

    #[test]
    fn mouse_turns_the_right_stick() {
        let mut i = with(&[("mouseAim.enabled", Value::Bool(true))]);
        let t0 = Instant::now();
        i.aim.captured = true;
        i.aim.captured_at = t0;
        i.aim.last_tick = t0;
        let mut now = t0;
        let mut s = ControllerState::default();
        for _ in 0..100 {
            now += Duration::from_millis(4);
            i.raw_mouse(8.0, 0.0, 0, 0, now); // 2000 px/s
            s = ControllerState::default();
            i.merge(&mut s, true, now);
        }
        assert!(s.right_x > 32000 && s.right_y == 0, "{} {}", s.right_x, s.right_y);
        // Left button: R2; the stick rests after the pointer stopped
        now += Duration::from_millis(60);
        i.raw_mouse(0.0, 0.0, RI_MOUSE_LEFT_BUTTON_DOWN, 0, now);
        let mut s = ControllerState::default();
        i.merge(&mut s, true, now);
        assert_eq!((s.right_x, s.r2), (0, 255));
        i.raw_mouse(0.0, 0.0, RI_MOUSE_LEFT_BUTTON_UP, 0, now);
        let mut s = ControllerState::default();
        i.merge(&mut s, true, now);
        assert_eq!(s.r2, 0);
    }

    #[test]
    fn curve_lifts_over_the_dead_zone() {
        assert_eq!(curve(5.0, 50.0, 30.0, 0.18), 0.0);
        assert!(curve(20.0, 50.0, 30.0, 0.18) > 0.18);
        assert!((curve(5000.0, 50.0, 30.0, 0.18) - 1.0).abs() < 1e-9);
    }
}
