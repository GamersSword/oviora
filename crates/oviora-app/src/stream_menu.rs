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
    let g = app.global::<StreamMenuState>();
    g.set_can_reconnect(state.hooks.reconnect.is_some());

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
            app.global::<Prefs>().invoke_set_int(ss(format!("ps5.{key}")), mbps);
            if let Some(reconnect) = &st.hooks.reconnect {
                reconnect();
            }
        });
    }
    // Ek süre iste: the PS5's owner is asked (shared PS5s; the answer comes as a notification)
    #[cfg(feature = "engine")]
    g.on_more_time(|| crate::stream::ask_more_time(Box::new(|t: String, _failed: bool| eprintln!("ek süre: {t}"))));
    g.on_save_game(|| eprintln!("stream-menu: game profile requested (no game detection yet)"));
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
    // altyazi: region selection, line correction and history click
    g.on_select_region(crate::subtitle::start_select_region);
    g.on_fix_subtitle(crate::subtitle::open_fix_current);
    g.on_correct_line(|en, tr| crate::subtitle::open_correct_line(en.as_str(), tr.as_str()));
    {
        let st = Rc::downgrade(&state);
        g.on_open_chat(move || {
            if let Some(open) = st.upgrade().as_ref().and_then(|s| s.hooks.open_chat.as_ref()) {
                open();
            }
        });
    }
    // Mesajlar: the conversation opens on the chat page (src/chat.rs); its Geri comes back to the stream
    g.on_open_peer(|name| crate::chat::open_peer(name.as_str()));
    g.on_open_group(crate::chat::open_group);
    {
        let weak = app.as_weak();
        let no_phone = move || {
            if let Some(app) = weak.upgrade() {
                app.global::<StreamMenuState>().set_phone_error(ss("Telefonda altyazı paylaşımı bu sürümde henüz yok"));
            }
        };
        let again = no_phone.clone();
        g.on_phone_start(move |_| no_phone());
        g.on_phone_refresh(move || again());
    }

    // Görünüm starts at fit, zoom 1 (prefs.rs has no "aspect" / "viewZoom" keys yet: kept for this run only)
    g.set_view_zoom(1.0);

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

impl State {
    #[cfg(feature = "engine")]
    fn engine(&self) -> Option<crate::engine::EngineHandle> {
        (self.hooks.engine)()
    }

    fn disconnect(&self) {
        let Some(app) = self.app.upgrade() else { return };
        if app.get_overlay_open() {
            app.invoke_toggle_overlay();
        }
        #[cfg(feature = "engine")]
        {
            crate::stream::stop();
            if let Some(e) = self.engine() {
                let _ = e.close();
            }
        }
        self.history.borrow_mut().clear();
        self.view_applied.set(false);
        if app.get_fullscreen() {
            app.invoke_toggle_fullscreen();
        }
        app.set_page(ss("home"));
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
        let chosen = app.global::<Prefs>().invoke_get_str(0, ss("screenshotDir"), ss(""));
        let folder = if chosen.is_empty() {
            let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
            std::path::Path::new(&home).join("Pictures").join("Oviora")
        } else {
            std::path::PathBuf::from(chosen.as_str())
        };
        if std::fs::create_dir_all(&folder).is_err() {
            eprintln!("stream-menu: screenshot folder unavailable: {}", folder.display());
            return;
        }
        let path = folder.join(format!("oviora-{}.png", local_stamp()));
        #[cfg(feature = "engine")]
        if let Some(e) = self.engine() {
            if let Err(err) = e.save_frame(&path.to_string_lossy()) {
                eprintln!("stream-menu: save_frame failed: {err}");
            }
        }
        #[cfg(not(feature = "engine"))]
        let _ = path;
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

    /// Once a second: the live numbers, the last 60 seconds of the link, the statistics panel
    fn tick(&self) {
        let Some(app) = self.app.upgrade() else { return };
        if app.get_page() != "stream" {
            if !self.history.borrow().is_empty() {
                self.history.borrow_mut().clear();
                clear_live(&app);
            }
            return;
        }
        app.global::<StreamMenuState>().set_stream_title(app.get_stream_title());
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
            // The engine's own status lines for İstatistikler (Chinese in the engine, translated here)
            let notes = if app.global::<Prefs>().invoke_get_bool(0, ss("showStreamStats"), false) {
                self.engine()
                    .and_then(|e| e.snapshot_json().ok())
                    .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                    .map(|v| engine_notes(&v))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let live = Live {
                has_source: s.running != 0 || s.frames > 0,
                remote: s.remote_play != 0,
                connected: s.remote_play != 0 && s.remote_link_ready != 0,
                height: s.source_height,
                width: s.source_width,
                fps: if s.remote_play != 0 { s.remote_received_fps } else { s.source_fps },
                present_fps: s.present_fps,
                present_low1: s.present_low1_fps,
                mbps: s.remote_mbps,
                loss: s.remote_packet_loss,
                rtt: s.remote_rtt_ms,
                skipped: s.remote_skipped,
                decode_ms: s.decode_mean_ms,
                late_ms: s.late_ms,
                hdr: s.source_hdr != 0,
                sr: s.sr_active != 0,
                nr: s.nr_active != 0,
                fg: s.fg_active != 0,
                hardware: s.remote_hardware_decode != 0,
                notes,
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
        g.set_skipped_frames(s.skipped.min(i32::MAX as u64) as i32);
        g.set_sr(s.sr);
        g.set_nr(s.nr);
        g.set_sr_quality(self.sr_quality.get());
        g.set_dual_sr(self.dual_sr.get());

        // The last 60 seconds while a PS5 stream runs
        {
            let mut h = self.history.borrow_mut();
            if s.remote {
                h.push_back(Sample { mbps: s.mbps, loss: s.loss });
                while h.len() > 60 {
                    h.pop_front();
                }
            } else {
                h.clear();
            }
        }
        let h = self.history.borrow();
        let requested = app
            .global::<Prefs>()
            .invoke_get_int(0, ss(if s.remote && g.get_internet() { "ps5.remoteBitrateMbps" } else { "ps5.bitrateMbps" }), 0);
        let (path, marks) = graph(&h, requested as f64);
        g.set_graph_path(ss(path));
        g.set_graph_samples(h.len() as i32);
        g.set_loss_marks(ModelRc::new(VecModel::from(marks)));
        g.set_lossy(h.iter().rev().take(15).any(|x| x.loss > 0.01) || s.skipped > 0);

        g.set_overlay_lines(ModelRc::new(VecModel::from(overlay_lines(s).into_iter().map(ss).collect::<Vec<_>>())));
    }
}

/// What the engine reported, in the menu's terms
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
#[derive(Default)]
struct Live {
    has_source: bool,
    remote: bool,
    connected: bool,
    width: u32,
    height: u32,
    fps: f64,
    present_fps: f64,
    present_low1: f64,
    mbps: f64,
    loss: f64,
    rtt: f64,
    skipped: u64,
    decode_ms: f64,
    late_ms: f64,
    hdr: bool,
    sr: bool,
    nr: bool,
    fg: bool,
    hardware: bool,
    // The engine's status text, already in the interface language
    notes: Vec<String>,
}

fn clear_live(app: &AppWindow) {
    let g = app.global::<StreamMenuState>();
    g.set_has_source(false);
    g.set_connected(false);
    g.set_stats_shown(false);
    g.set_graph_samples(0);
    g.set_overlay_lines(ModelRc::default());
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

/// İstatistikler: the panel's lines
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
fn overlay_lines(s: &Live) -> Vec<String> {
    if !s.has_source {
        return Vec::new();
    }
    let mut out = Vec::new();
    if s.width > 0 {
        out.push(format!("{}x{}{} · {:.0} fps", s.width, s.height, if s.hdr { " HDR" } else { "" }, s.fps));
    }
    out.push(format!("Ekranda {:.0} fps · %1 en düşük {:.0}", s.present_fps, s.present_low1));
    if s.remote {
        out.push(format!("{:.1} Mbps · paket kaybı %{:.1}", s.mbps, s.loss * 100.0));
        if s.rtt > 0.0 {
            out.push(format!("Gecikme (PS5) {:.0} ms", s.rtt));
        }
        out.push(format!("Atlanan kare {}", s.skipped));
    }
    if s.decode_ms >= 0.0 {
        out.push(format!("Çözme {:.1} ms{}", s.decode_ms, if s.hardware { " · donanım" } else { "" }));
    }
    out.push(format!("Sunum gecikmesi {:.1} ms", s.late_ms));
    let mut fx = Vec::new();
    if s.sr {
        fx.push("Ölçekleme");
    }
    if s.nr {
        fx.push("Gürültü azaltma");
    }
    if s.fg {
        fx.push("Ara kare");
    }
    if !fx.is_empty() {
        out.push(fx.join(" · "));
    }
    out.extend(s.notes.iter().cloned());
    out
}

/// snapshot_json's text fields worth showing under the numbers, through the interface language
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
fn engine_notes(snap: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in ["status", "backend_warning", "remote_recovery_message", "source_notice"] {
        let raw = snap.get(key).and_then(serde_json::Value::as_str).unwrap_or("").trim();
        if raw.is_empty() {
            continue;
        }
        let t = crate::i18n::text(raw);
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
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
        h.push_back(Sample { mbps: 24.0 + 6.0 * (f / 5.0).sin(), loss: if i % 17 == 5 { 0.02 } else { 0.0 } });
    }
    let (path, marks) = graph(&h, 30.0);
    g.set_graph_path(ss(path));
    g.set_graph_samples(60);
    g.set_loss_marks(ModelRc::new(VecModel::from(marks)));
    g.set_lossy(true);
    g.set_can_reconnect(true);
    g.set_unread(3);
    g.set_sr(true);
    g.set_sr_quality(3);
    g.set_sub_has_text(true);
    g.set_sub_history(ModelRc::new(VecModel::from(vec![
        MenuSubLine { tr: ss("Kapıyı kapat, soğuk giriyor."), en: ss("Close the door, it's getting cold.") },
        MenuSubLine { tr: ss("Yarın sabah yola çıkıyoruz."), en: ss("We leave tomorrow morning.") },
    ])));
    let live = Live {
        has_source: true,
        remote: true,
        connected: true,
        width: 1920,
        height: 1080,
        fps: 60.0,
        present_fps: 59.9,
        present_low1: 57.0,
        mbps: 28.4,
        loss: 0.004,
        rtt: 6.3,
        skipped: 2,
        decode_ms: 2.1,
        late_ms: 0.8,
        sr: true,
        hardware: true,
        ..Default::default()
    };
    g.set_overlay_lines(ModelRc::new(VecModel::from(overlay_lines(&live).into_iter().map(ss).collect::<Vec<_>>())));
}
