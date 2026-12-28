//! The stream menu (Ctrl+O, ui/stream-menu.slint): the live numbers of the stream, the picture presets and
//! the actions that reach the engine or the session. Persistent choices (volume, subtitles, menu side,
//! statistics, keyboard and mouse) go through the Prefs global (settings.rs) straight from Slint.
//!
//! Engine keys used here (oviora_engine_c.h / rust-motor-sinir.md):
//!   settings_patch_json: "sr", "nr", "video_sr_quality" (3 high, 4 highest), "dual_sr_enabled"
//!   settings_get_json(0): "video_sr_quality", "dual_sr_enabled" (which preset is on, once a second)
//!   set_view(mode 0 fit / 2 fill with zoom 1..5 / 3 stretch, display_aspect) for Görünüm (View.cpp applyAspect)
//!   save_frame(<Pictures>\Oviora\oviora-<date>.png) for "Ekran görüntüsü"
//!   stats(): remote_* numbers, source/present fps, sr/nr flags for the presets and İstatistikler
//!   snapshot_json(): "status", "backend_warning", "remote_recovery_message", "source_notice" (engine text,
//!     through crate::i18n::text) under İstatistikler
//!   crate::stream::request_idr() after a preset rebuilt the chain, crate::stream::stop() on "Bağlantıyı kes"
//! Volume: Prefs "volume" -> settings.rs apply_volume -> Engine::set_volume.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::i18n;
use crate::{AppWindow, MenuSubLine, Prefs, StreamMenuState};

#[cfg(feature = "engine")]
pub type EngineLookup = Rc<dyn Fn() -> Option<crate::engine::EngineHandle>>;

/// What main.rs answers for the menu (the session and the window are its business)
pub struct Hooks {
    #[cfg(feature = "engine")]
    pub engine: EngineLookup,
    /// Reconnects to the same console with the saved (just lowered) rate; None: no session can do that yet
    pub reconnect: Option<Box<dyn Fn()>>,
    /// The chat panel over the picture (Mesajlar)
    pub open_chat: Option<Box<dyn Fn()>>,
}

#[derive(Clone, Copy, Default)]
struct Sample {
    mbps: f64,
    loss: f64,
    /// Skipped frames since the stream began
    skipped: u64,
    connected: bool,
    /// What works on the picture (sharper, NR, frames made)
    work: [bool; 3],
    /// A change of that is being built
    changing: bool,
}

/// Seconds a picture takes to start: what comes before the graphics card is ready is left out on purpose (~60 frames).
/// The same goes for a change of its work: the frames of the moment it steps in are no stutter
const STARTING: usize = 3;

/// What the stutters of the last seconds come from
#[derive(Clone, Copy, PartialEq, Debug)]
enum Advice {
    None,
    /// Packets are lost: a lower rate helps
    Link,
    /// No loss, and still frames are skipped: the picture's work takes the graphics card too long
    Card,
}

fn advice(h: &VecDeque<Sample>) -> Advice {
    if h.iter().rev().take(15).any(|x| x.loss > 0.01) {
        return Advice::Link;
    }
    if h.len() > 10 && misses(h).iter().rev().take(10).sum::<u64>() >= 10 { Advice::Card } else { Advice::None }
}

/// Missed in the samples kept (the last 60 seconds)
fn missed(h: &VecDeque<Sample>) -> u64 {
    misses(h).iter().sum()
}

/// The same second by second, without what belongs to the picture's start or to a change of its work
fn misses(h: &VecDeque<Sample>) -> Vec<u64> {
    let mut quiet = STARTING;
    let mut out = Vec::with_capacity(h.len());
    for (a, b) in h.iter().filter(|x| x.connected).zip(h.iter().filter(|x| x.connected).skip(1)) {
        if b.changing || a.work != b.work {
            quiet = quiet.max(2);
        }
        out.push(if quiet > 0 { 0 } else { b.skipped.saturating_sub(a.skipped) });
        quiet = quiet.saturating_sub(1);
    }
    out
}

/// Frames missed in the last minute, for the statistics
#[cfg(feature = "engine")]
pub fn missed_lately() -> u64 {
    MISSED.with(|m| m.get())
}

thread_local! {
    static MISSED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static MENU: RefCell<std::rc::Weak<State>> = const { RefCell::new(std::rc::Weak::new()) };
}

fn menu_app() -> Option<AppWindow> {
    MENU.with(|m| m.borrow().upgrade())?.app.upgrade()
}

/// The sound off, or back to what it was; true: it is off now
fn toggle_mute(app: &AppWindow) -> bool {
    let p = app.global::<Prefs>();
    let now = p.invoke_get_float(0, ss("volume"), 1.0);
    if now > 0.0 {
        p.invoke_set_float(ss("volumeBefore"), now);
        p.invoke_set_float(ss("volume"), 0.0);
        return true;
    }
    let before = p.invoke_get_float(0, ss("volumeBefore"), 1.0);
    p.invoke_set_float(ss("volume"), if before > 0.0 { before } else { 1.0 });
    false
}

/// The "Sesi aç/kapat" shortcut was pressed (game_input.rs)
#[cfg(feature = "engine")]
pub fn mute_key() {
    if let Some(app) = menu_app() {
        let off = toggle_mute(&app);
        crate::cards::sound_note(&app, if off { "Ses kapatıldı" } else { "Ses açıldı" });
    }
}

struct State {
    app: slint::Weak<AppWindow>,
    hooks: Hooks,
    history: RefCell<VecDeque<Sample>>,
    timer: slint::Timer,
    // The preset the user picked last (until the engine's pending settings are read back)
    sr_quality: std::cell::Cell<i32>,
    dual_sr: std::cell::Cell<bool>,
    // Görünüm: the engine's view resets with a new source, so it is applied again once the picture comes
    view_applied: std::cell::Cell<bool>,
}

/// Keeps the menu's state and its one-second timer alive
pub struct MenuHandle {
    _state: Rc<State>,
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

pub fn bind(app: &AppWindow, hooks: Hooks) -> MenuHandle {
    let state = Rc::new(State {
        app: app.as_weak(),
        hooks,
        history: RefCell::new(VecDeque::new()),
        timer: slint::Timer::default(),
        sr_quality: std::cell::Cell::new(3),
        dual_sr: std::cell::Cell::new(false),
        view_applied: std::cell::Cell::new(false),
    });
    MENU.set(Rc::downgrade(&state));
    let g = app.global::<StreamMenuState>();
    g.set_can_reconnect(state.hooks.reconnect.is_some());
    {
        let weak = app.as_weak();
        g.on_toggle_mute(move || {
            if let Some(app) = weak.upgrade() {
                toggle_mute(&app);
            }
        });
    }
    {
        let st = Rc::downgrade(&state);
        g.on_shots_folder(move |what| {
            if let Some(app) = st.upgrade().and_then(|st| st.app.upgrade()) {
                shots_folder_action(&app, &what);
            }
        });
        show_shots_folder(app);
    }

    {
        let weak = app.as_weak();
        g.on_close_menu(move || {
            if let Some(app) = weak.upgrade() {
                if app.get_overlay_open() {
                    app.invoke_toggle_overlay();
                }
            }
        });
    }
    {
        let st = Rc::downgrade(&state);
        g.on_disconnect(move || {
            if let Some(st) = st.upgrade() {
                st.disconnect();
            }
        });
    }
    {
        let st = Rc::downgrade(&state);
        g.on_screenshot(move || {
            if let Some(st) = st.upgrade() {
                st.screenshot();
            }
        });
    }
    // Dinlenmeye al: the session has no "rest" input yet (stream.rs); see the report
    // Dinlenmeye al: the console goes into rest mode
    #[cfg(feature = "engine")]
    g.on_rest(crate::stream::goto_bed);
    {
        let st = Rc::downgrade(&state);
        g.on_reconnect_lower(move |key, mbps| {
            let Some(st) = st.upgrade() else { return };
            let Some(app) = st.app.upgrade() else { return };
            // The lower rate is saved first (the console's stream settings), then the same PS5 again
            app.global::<Prefs>().invoke_set_int(ss(format!("ps5.playing.{key}")), mbps);
            if let Some(reconnect) = &st.hooks.reconnect {
                reconnect();
            }
        });
    }
    // Ek süre iste: the PS5's owner is asked (shared PS5s; the answer comes as a notification)
    #[cfg(feature = "engine")]
    g.on_more_time(|| crate::stream::ask_more_time(Box::new(|t: String, _failed: bool| eprintln!("ek süre: {t}"))));
    // mic: Mikrofon on/off: the chosen microphone ("micDevice") to the PS5
    #[cfg(feature = "engine")]
    {
        let st = Rc::downgrade(&state);
        g.on_toggle_mic(move || {
            let Some(st) = st.upgrade() else { return };
            let Some(app) = st.app.upgrade() else { return };
            let on = !crate::stream::mic_on();
            let device = app.global::<Prefs>().invoke_get_str(0, ss("micDevice"), ss(""));
            match crate::stream::set_mic(on, device.as_str()) {
                Ok(()) => app.global::<StreamMenuState>().set_mic_on(on),
                Err(e) => {
                    eprintln!("mikrofon: {e}");
                    app.global::<StreamMenuState>().set_mic_on(crate::stream::mic_on());
                }
            }
        });
    }
    #[cfg(not(feature = "engine"))]
    g.on_toggle_mic(|| eprintln!("stream-menu: microphone toggle requested (no session without the engine)"));
    {
        let st = Rc::downgrade(&state);
        g.on_set_aspect(move |mode| {
            let Some(st) = st.upgrade() else { return };
            if let Some(app) = st.app.upgrade() {
                app.global::<StreamMenuState>().set_aspect_mode(mode.clamp(0, 6));
            }
            crate::settings::set_value("aspect", mode.clamp(0, 6).into());
            st.apply_view();
        });
    }
    {
        let st = Rc::downgrade(&state);
        g.on_set_zoom(move |zoom| {
            let Some(st) = st.upgrade() else { return };
            if let Some(app) = st.app.upgrade() {
                app.global::<StreamMenuState>().set_view_zoom(zoom.clamp(1.0, 5.0));
            }
            crate::settings::set_value("viewZoom", f64::from(zoom.clamp(1.0, 5.0)).into());
            st.apply_view();
        });
    }
    {
        let st = Rc::downgrade(&state);
        g.on_apply_preset(move |kind| {
            if let Some(st) = st.upgrade() {
                st.apply_preset(kind.as_str());
            }
        });
    }
    // altyazi: region selection
    g.on_select_region(crate::subtitle::start_select_region);
    {
        let st = Rc::downgrade(&state);
        g.on_open_chat(move || {
            if let Some(open) = st.upgrade().as_ref().and_then(|s| s.hooks.open_chat.as_ref()) {
                open();
            }
        });
    }
    // Mesajlar: the conversation opens inside the menu (src/chat.rs); its Geri comes back to the list
    g.on_open_peer(|name| crate::chat::open_peer(name.as_str()));
    g.on_open_group(crate::chat::open_group);
    // Görünüm as it was left
    g.set_aspect_mode(crate::settings::value("aspect").and_then(|v| v.as_i64()).unwrap_or(0) as i32);
    g.set_view_zoom(crate::settings::value("viewZoom").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32);

    {
        let st = Rc::downgrade(&state);
        state.timer.start(slint::TimerMode::Repeated, Duration::from_millis(1000), move || {
            if let Some(st) = st.upgrade() {
                st.tick();
            }
        });
    }
    MenuHandle { _state: state }
}

/// The statistics are about to be wanted (src/glass.rs)
#[cfg(feature = "engine")]
pub fn count_now() {
    let Some(st) = MENU.with(|m| m.borrow().upgrade()) else { return };
    let (Some(app), Some(s)) = (st.app.upgrade(), st.engine().and_then(|e| e.stats().ok())) else { return };
    st.count(&app, &s);
}

impl State {
    #[cfg(feature = "engine")]
    fn engine(&self) -> Option<crate::engine::EngineHandle> {
        (self.hooks.engine)()
    }

    fn disconnect(&self) {
        self.history.borrow_mut().clear();
        self.view_applied.set(false);
        crate::stream_page::leave_softly();
    }

    /// Görünüm onto the engine's view, as View.cpp applyAspect (zoom only in fill mode, centred)
    fn apply_view(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<StreamMenuState>();
        let (mode, zoom) = (g.get_aspect_mode(), g.get_view_zoom());
        #[cfg(feature = "engine")]
        {
            let Some(e) = self.engine() else { return };
            // The source's display aspect only when it differs from its coded size (anamorphic)
            let dar = e
                .stats()
                .ok()
                .map(|s| {
                    let coded = if s.source_height > 0 { s.source_width as f64 / s.source_height as f64 } else { 0.0 };
                    if s.source_display_aspect > 0.0 && coded > 0.0 && (s.source_display_aspect - coded).abs() > 0.001 {
                        s.source_display_aspect
                    } else {
                        0.0
                    }
                })
                .unwrap_or(0.0);
            let z = if mode == 2 { zoom.clamp(1.0, 5.0) } else { 1.0 };
            match e.set_view(mode, z, dar) {
                Ok(()) => self.view_applied.set(true),
                Err(err) => eprintln!("stream-menu: set_view mode={mode} zoom={z:.2} rejected: {err}"),
            }
        }
        #[cfg(not(feature = "engine"))]
        let _ = (mode, zoom);
    }

    fn screenshot(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let name = format!("oviora-{}.png", local_stamp());
        // The chosen folder may be gone (another disk, no permission): the usual one takes the picture, and says so
        let chosen = shots_folder(&app);
        let elsewhere = !(std::fs::create_dir_all(&chosen).is_ok() && writable(&chosen));
        let path = if !elsewhere {
            chosen.join(name)
        } else {
            let usual = usual_shots_folder();
            if usual == chosen || std::fs::create_dir_all(&usual).is_err() {
                eprintln!("stream-menu: screenshot folder unavailable: {}", chosen.display());
                crate::cards::note(&app, "Ekran görüntüsü kaydedilemedi", "Klasöre yazılamıyor; Ctrl+O menüsünden başka bir klasör seç");
                return;
            }
            usual.join(name)
        };
        #[cfg(feature = "engine")]
        if let Some(e) = self.engine() {
            if let Err(err) = e.save_frame(&path.to_string_lossy()) {
                eprintln!("stream-menu: save_frame failed: {err}");
            }
            // It says so once the file is there
            crate::cards::shot(path, elsewhere);
        }
        #[cfg(not(feature = "engine"))]
        let _ = (path, elsewhere);
    }

    /// Quality presets (SR + NR, frame generation untouched), as StreamMenu.qml applyQualityPreset
    fn apply_preset(&self, kind: &str) {
        let Some(patch) = preset_patch(kind) else { return };
        let (sr, nr, quality) = match kind {
            "standard" => (false, false, self.sr_quality.get()),
            "high" => (true, false, 3),
            "highSharp" => (true, true, 3),
            _ => (true, true, 4),
        };
        #[cfg(feature = "engine")]
        {
            let Some(e) = self.engine() else { return };
            if let Err(err) = e.settings_patch_json(&patch) {
                eprintln!("stream-menu: preset {kind} rejected ({patch}): {err}");
                return;
            }
            // The chain is rebuilt: a fresh key frame from the PS5 instead of waiting for the next one
            crate::stream::request_idr();
            crate::keep::touch();
        }
        #[cfg(not(feature = "engine"))]
        let _ = patch;
        self.sr_quality.set(quality);
        if kind != "standard" {
            self.dual_sr.set(false);
        }
        if let Some(app) = self.app.upgrade() {
            let g = app.global::<StreamMenuState>();
            g.set_sr(sr);
            g.set_nr(nr);
            g.set_sr_quality(quality);
            g.set_dual_sr(self.dual_sr.get());
        }
    }

    /// The statistics panel's numbers, also while the menu is open: one click shows it, and it is filled by then
    #[cfg(feature = "engine")]
    fn count(&self, app: &AppWindow, s: &crate::engine::Stats) -> bool {
        let wanted = app.get_overlay_open() || app.global::<Prefs>().invoke_get_bool(0, ss("showStreamStats"), false);
        let Some(e) = self.engine().filter(|_| wanted && (s.running != 0 || s.frames > 0)) else { return false };
        crate::stats::show(app, &e, s, app.global::<StreamMenuState>().get_internet());
        true
    }

    /// Once a second: the live numbers, the last 60 seconds of the link, the statistics panel
    fn tick(&self) {
        let Some(app) = self.app.upgrade() else { return };
        // The page with the shortcuts went while a key was waited for
        #[cfg(feature = "engine")]
        if crate::game_input::catching() && !(app.get_page() == "settings" || (app.get_page() == "stream" && app.get_overlay_open())) {
            crate::shortcuts::stop_catching();
        }
        if app.get_page() != "stream" {
            if !self.history.borrow().is_empty() {
                self.history.borrow_mut().clear();
                clear_live(&app);
            }
            return;
        }
        app.global::<StreamMenuState>().set_stream_title(app.get_stream_title());
        app.global::<StreamMenuState>().set_internet(crate::stream_page::internet());
        #[cfg(feature = "engine")]
        {
            let pad = crate::stream::pad_info();
            let g = app.global::<StreamMenuState>();
            g.set_battery(pad.as_ref().map_or(-1, |p| p.battery));
            g.set_charging(pad.is_some_and(|p| p.charging));
        }
        #[cfg(feature = "engine")]
        {
            let stats = self.engine().and_then(|e| e.stats().ok());
            let Some(s) = stats else {
                self.view_applied.set(false);
                clear_live(&app);
                return;
            };
            let has_source = s.running != 0 || s.frames > 0;
            if !has_source {
                self.view_applied.set(false);
            } else if !self.view_applied.get() {
                if app.global::<StreamMenuState>().get_aspect_mode() != 0 {
                    self.apply_view();
                } else {
                    self.view_applied.set(true);
                }
            }
            // Which preset is on: the engine's pending settings (the Pro panel may have changed them)
            if let Some(e) = self.engine() {
                if let Ok(serde_json::Value::Object(m)) =
                    e.settings_get_json(0).map(|t| serde_json::from_str(&t).unwrap_or(serde_json::Value::Null))
                {
                    if let Some(q) = m.get("video_sr_quality").and_then(serde_json::Value::as_i64) {
                        self.sr_quality.set(q as i32);
                    }
                    if let Some(d) = m.get("dual_sr_enabled").and_then(serde_json::Value::as_bool) {
                        self.dual_sr.set(d);
                    }
                }
            }
            if !self.count(&app, &s) {
                crate::stats::clear(&app);
            }
            let live = Live {
                has_source: s.running != 0 || s.frames > 0,
                remote: s.remote_play != 0,
                connected: s.remote_play != 0 && s.remote_link_ready != 0,
                height: s.source_height,
                fps: if s.remote_play != 0 { s.remote_received_fps } else { s.source_fps },
                mbps: s.remote_mbps,
                loss: s.remote_packet_loss,
                rtt: s.remote_rtt_ms,
                skipped: s.remote_skipped,
                sr: s.sr_active != 0,
                nr: s.nr_active != 0,
                fg: s.fg_active != 0,
                changing: s.applying != 0,
            };
            self.show(&app, &live);
        }
    }

    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    fn show(&self, app: &AppWindow, s: &Live) {
        let g = app.global::<StreamMenuState>();
        g.set_has_source(s.has_source);
        g.set_connected(s.connected || (!s.remote && s.has_source));
        g.set_stats_shown(s.remote);
        g.set_live_resolution(ss(if s.remote && s.height > 0 { format!("{}p", s.height) } else { String::new() }));
        g.set_live_fps(ss(if s.remote && s.fps > 0.0 { format!("{}", s.fps.round() as i64) } else { String::new() }));
        g.set_live_mbps(ss(if s.remote { format!("{:.1}", s.mbps) } else { String::new() }));
        g.set_packet_loss(s.loss as f32);
        g.set_rtt_ms(s.rtt as f32);
        g.set_sr(s.sr);
        g.set_nr(s.nr);
        g.set_sr_quality(self.sr_quality.get());
        g.set_dual_sr(self.dual_sr.get());

        // The last 60 seconds while a PS5 stream runs
        {
            let mut h = self.history.borrow_mut();
            if s.remote {
                h.push_back(Sample { mbps: s.mbps, loss: s.loss, skipped: s.skipped, connected: s.connected, work: [s.sr, s.nr, s.fg], changing: s.changing });
                while h.len() > 60 {
                    h.pop_front();
                }
            } else {
                h.clear();
            }
        }
        let h = self.history.borrow();
        let missed = missed(&h);
        MISSED.with(|m| m.set(missed));
        g.set_skipped_frames(missed.min(i32::MAX as u64) as i32);
        let requested = app
            .global::<Prefs>()
            .invoke_get_int(0, ss(if s.remote && g.get_internet() { "ps5.playing.remoteBitrateMbps" } else { "ps5.playing.bitrateMbps" }), 0);
        let (path, marks) = graph(&h, requested as f64);
        g.set_graph_path(ss(path));
        g.set_graph_samples(h.len() as i32);
        g.set_loss_marks(ModelRc::new(VecModel::from(marks)));
        // The statistics count the last minute; only the last seconds call for a change
        let why = advice(&h);
        g.set_advice(why as i32);
        g.set_advice_detail(ss(i18n::tr(if s.nr {
            "Yapay zekâ iyileştirmesinin (NR) katmanlarını azalt"
        } else if s.fg {
            "Kare üretimi çarpanını düşür ya da kapat"
        } else {
            "Süper çözünürlük kalitesini düşür"
        })));
    }
}

/// What the engine reported, in the menu's terms
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
#[derive(Default)]
struct Live {
    has_source: bool,
    remote: bool,
    connected: bool,
    height: u32,
    fps: f64,
    mbps: f64,
    loss: f64,
    rtt: f64,
    skipped: u64,
    sr: bool,
    nr: bool,
    fg: bool,
    changing: bool,
}

fn clear_live(app: &AppWindow) {
    let g = app.global::<StreamMenuState>();
    g.set_has_source(false);
    g.set_connected(false);
    g.set_stats_shown(false);
    g.set_graph_samples(0);
    #[cfg(feature = "engine")]
    crate::stats::clear(app);
}

/// The JSON for a preset (None for "custom": that only opens the engine's own settings)
fn preset_patch(kind: &str) -> Option<String> {
    Some(match kind {
        "standard" => r#"{"sr":false,"nr":false}"#.to_owned(),
        "high" => r#"{"dual_sr_enabled":false,"video_sr_quality":3,"sr":true,"nr":false}"#.to_owned(),
        "highSharp" => r#"{"dual_sr_enabled":false,"video_sr_quality":3,"sr":true,"nr":true}"#.to_owned(),
        "sharpest" => r#"{"dual_sr_enabled":false,"video_sr_quality":4,"sr":true,"nr":true}"#.to_owned(),
        _ => return None,
    })
}

/// The Mbps line on the 590 x 56 grid of stream-menu.slint (newest at the right edge, one step a second)
/// and the seconds with loss as 0..1 positions
fn graph(h: &VecDeque<Sample>, requested: f64) -> (String, Vec<f32>) {
    let n = h.len();
    if n < 2 {
        return (String::new(), Vec::new());
    }
    let (w, height) = (590.0f64, 56.0f64);
    let top = h.iter().fold(requested, |m, s| m.max(s.mbps)).max(1.0 / 1.1) * 1.1;
    let step = w / 59.0;
    let base = height - 6.0;
    let mut path = String::new();
    let mut marks = Vec::new();
    for (i, s) in h.iter().enumerate() {
        let x = w - (n - 1 - i) as f64 * step;
        let y = base - (s.mbps / top) * (base - 4.0);
        path += &format!("{}{x:.1} {y:.1} ", if i == 0 { "M" } else { "L" });
        if s.loss > 0.001 {
            marks.push((x / w) as f32);
        }
    }
    (path.trim_end().to_owned(), marks)
}

/// <Resimler>\Oviora, wherever Windows has that folder (OneDrive moves it)
fn usual_shots_folder() -> std::path::PathBuf {
    crate::folders::pictures().join("Oviora")
}

fn shots_folder(app: &AppWindow) -> std::path::PathBuf {
    let chosen = app.global::<Prefs>().invoke_get_str(0, ss("screenshotDir"), ss(""));
    if chosen.is_empty() { usual_shots_folder() } else { std::path::PathBuf::from(chosen.as_str()) }
}

fn writable(folder: &std::path::Path) -> bool {
    let probe = folder.join(format!(".oviora-{}", std::process::id()));
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(probe);
    ok
}

fn show_shots_folder(app: &AppWindow) {
    let g = app.global::<StreamMenuState>();
    g.set_shots_path(ss(shots_folder(app).to_string_lossy()));
    g.set_shots_changed(!app.global::<Prefs>().invoke_get_str(0, ss("screenshotDir"), ss("")).is_empty());
}

/// "pick", "open", "reset"
fn shots_folder_action(app: &AppWindow, what: &str) {
    let put = |app: &AppWindow, dir: &str| {
        app.global::<Prefs>().invoke_set_str(ss("screenshotDir"), ss(dir));
        show_shots_folder(app);
    };
    match what {
        "pick" => {
            let weak = app.as_weak();
            crate::folders::pick(crate::folders::Kind::Folder, shots_folder(app), move |chosen| {
                if let Some(app) = weak.upgrade() {
                    put(&app, &chosen.to_string_lossy());
                }
            });
        }
        "open" => {
            let folder = shots_folder(app);
            let _ = std::fs::create_dir_all(&folder);
            crate::folders::open(&folder);
        }
        _ => put(app, ""),
    }
}

/// yyyyMMdd-HHmmss-zzz in local time (the C++ app's screenshot name)
fn local_stamp() -> String {
    // SAFETY: plain query into a local struct
    let t = unsafe {
        let mut t = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t);
        t
    };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

/// --menu-shots without an engine: a stream that looks alive, so every section shows its rows
#[cfg_attr(feature = "engine", allow(dead_code))]
pub fn fill_demo(app: &AppWindow) {
    let g = app.global::<StreamMenuState>();
    g.set_stream_title(ss("Salon PS5"));
    g.set_has_source(true);
    g.set_connected(true);
    g.set_battery(64);
    g.set_stats_shown(true);
    g.set_live_resolution(ss("1080p"));
    g.set_live_fps(ss("60"));
    g.set_live_mbps(ss("28.4"));
    g.set_packet_loss(0.004);
    g.set_skipped_frames(2);
    g.set_rtt_ms(6.3);
    let mut h = VecDeque::new();
    for i in 0..60 {
        let f = i as f64;
        h.push_back(Sample { mbps: 24.0 + 6.0 * (f / 5.0).sin(), loss: if i % 17 == 5 { 0.02 } else { 0.0 }, skipped: 0, connected: true, ..Default::default() });
    }
    let (path, marks) = graph(&h, 30.0);
    g.set_graph_path(ss(path));
    g.set_graph_samples(60);
    g.set_loss_marks(ModelRc::new(VecModel::from(marks)));
    g.set_advice(1);
    g.set_can_reconnect(true);
    g.set_unread(3);
    g.set_sr(true);
    g.set_sr_quality(3);
    g.set_sub_history(ModelRc::new(VecModel::from(vec![
        MenuSubLine { tr: ss("Kapıyı kapat, soğuk giriyor."), en: ss("Close the door, it's getting cold.") },
        MenuSubLine { tr: ss("Yarın sabah yola çıkıyoruz."), en: ss("We leave tomorrow morning.") },
    ])));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(samples: impl IntoIterator<Item = (f64, u64)>) -> Advice {
        advice(&samples.into_iter().map(|(loss, skipped)| Sample { mbps: 20.0, loss, skipped, connected: true, ..Default::default() }).collect())
    }

    #[test]
    fn the_start_of_a_stream_is_not_counted_as_missed() {
        let of = |s: &[(u64, bool)]| missed(&s.iter().map(|&(skipped, connected)| Sample { mbps: 20.0, loss: 0.0, skipped, connected, ..Default::default() }).collect());
        assert_eq!(of(&[]), 0);
        assert_eq!(of(&[(0, false), (0, false), (40, true), (59, true)]), 0);
        assert_eq!(of(&[(0, false), (40, true), (59, true), (59, true), (59, true), (62, true)]), 3);
        // Frame generation steps in: its moment is not counted, what comes later is
        let step = |skipped, changing, fg| Sample { mbps: 20.0, loss: 0.0, skipped, connected: true, work: [false, false, fg], changing };
        let mut h: VecDeque<Sample> = (0..5).map(|_| step(2, false, false)).collect();
        h.extend([step(2, true, false), step(30, true, false), step(45, false, true), step(48, false, true), step(49, false, true), step(51, false, true)]);
        assert_eq!(missed(&h), 3);
        assert_eq!(advice(&h), Advice::None);
    }

    #[test]
    fn the_advice_follows_the_cause() {
        assert_eq!(run([]), Advice::None);
        // Many skipped frames once, none lately: the count of the whole stream is no reason
        assert_eq!(run((0..30).map(|_| (0.0, 6139))), Advice::None);
        // Skipped all the time without a lost packet
        assert_eq!(run((0..30).map(|i| (0.0, i * 20))), Advice::Card);
        // The first seconds of a stream say nothing yet
        assert_eq!(run((0..5).map(|i| (0.0, i * 20))), Advice::None);
        // Lost packets come first
        assert_eq!(run((0..30).map(|i| (if i == 25 { 0.03 } else { 0.0 }, i * 20))), Advice::Link);
        assert_eq!(run((0..30).map(|i| (if i == 5 { 0.03 } else { 0.0 }, 0))), Advice::None);
    }
}
