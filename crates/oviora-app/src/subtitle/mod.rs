//! In-game subtitle translation (OCR + translation + Win32 layered Turkish overlay + region selection),
//! ported from `src/platform/subtitle/` (`SubtitleTranslator.cpp`, `PaddleOcr.cpp`, `TranslationOverlay.cpp`,
//! `TranslationMemory.cpp`) and reusing pure text/glossary/dictionary logic from `oviora-subtitle`.

pub mod memory;
pub mod ocr;
mod ort_ffi;
pub mod overlay;
mod speakers;
pub mod translate;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use oviora_platform::service::PlatformService;
use oviora_subtitle::{
    Dictionary, Glossary, Rect as SubRect, clean_ocr_text, height_keep, line_sha,
    normalize_for_compare, partial_read, row_noise, same_place, set_extra_words, submit_reason,
    text_reason, text_similarity, texts_similar,
};
use serde_json::Value;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;

use crate::{AppWindow, MenuSubLine, Prefs, StreamMenuState};

use self::memory::SharedMemory;
use self::ocr::{GrayImage, OcrLine, PaddleOcr, PixelRect, RgbImage, count_text_pixels, sample_to_rgb};
use self::overlay::{Block, NormRect, Overlay, OverlayState, PreviewView, SelectEvent};
use self::speakers::{Current, Row, Speakers};
use self::translate::{TranslateParams, TranslatorClient};

const MIN_DISPLAY_MS: i64 = 1200;
const SUBMIT_MIN_SCORE: f64 = 0.90;
const SUBMIT_SINGLE_SCORE: f64 = 0.96;

#[cfg(feature = "engine")]
pub type EngineLookup = Rc<dyn Fn() -> Option<crate::engine::EngineHandle>>;

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn has_ocr_files(dir: &Path) -> bool {
    let ocr = dir.join("altyazi").join("ocr");
    ["onnxruntime.dll", "det.onnx", "rec.onnx", "dict.txt"]
        .iter()
        .all(|f| ocr.join(f).is_file())
}

/// Locates the `runtime/` folder holding `altyazi/{ocr,sozluk,terim}`.
/// Checks `OVIORA_RUNTIME_DIR`, `<exe>/runtime`, then dev sibling `<exe>/../uygulama3/runtime`.
pub fn runtime_dir() -> PathBuf {
    if let Ok(env) = std::env::var("OVIORA_RUNTIME_DIR") {
        let p = PathBuf::from(env);
        if has_ocr_files(&p) {
            return p;
        }
    }
    let local = exe_dir().join("runtime");
    if has_ocr_files(&local) {
        return local;
    }
    if let Some(parent) = exe_dir().parent() {
        let dev = parent.join("uygulama3").join("runtime");
        if has_ocr_files(&dev) {
            return dev;
        }
    }
    local
}

pub fn ocr_available() -> bool {
    has_ocr_files(&runtime_dir())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

/// Owned region sample delivered by the engine's `on_subtitle_sample` callback.
#[derive(Clone)]
pub struct RegionSample {
    pub frame_width: u32,
    pub frame_height: u32,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub dxgi_format: u32,
    pub bytes_per_pixel: u32,
    pub captured_ms: i64,
    pub pixels: Vec<u8>,
}

#[cfg(feature = "engine")]
impl From<crate::engine::RegionSample> for RegionSample {
    fn from(s: crate::engine::RegionSample) -> Self {
        Self {
            frame_width: s.frame_width,
            frame_height: s.frame_height,
            x: s.x,
            y: s.y,
            width: s.width,
            height: s.height,
            dxgi_format: s.dxgi_format,
            bytes_per_pixel: s.bytes_per_pixel,
            captured_ms: s.captured_ms,
            pixels: s.pixels,
        }
    }
}

#[derive(Clone)]
struct WorkerParams {
    region: NormRect,
    threshold: u8,
    require_outline: bool,
    centered_only: bool,
    debug_dump: bool,
    translate: TranslateParams,
}

struct OcrOutput {
    text: String,
    frame_w: u32,
    frame_h: u32,
    box_norm: NormRect,
    lines: i32,
    rows: Vec<Row>,
    sample_ms: i64,
    score: f64,
    fresh: bool,
}

struct PendingTranslation {
    seq: u64,
    text: String,
    box_norm: NormRect,
    lines: i32,
    rows: Vec<NormRect>,
    early: bool,
    score: f64,
}

struct SubmitWaiting {
    source: String,
    translation: String,
    engine: String,
    since_ms: i64,
}

#[derive(Clone)]
struct HistoryEntry {
    en: String,
    tr: String,
}

struct WorkerSlot {
    sample: Option<RegionSample>,
    reset: bool,
    shutdown: bool,
}

struct WorkerBridge {
    active: AtomicBool,
    params: Mutex<WorkerParams>,
    slot: Mutex<WorkerSlot>,
    wake: Condvar,
}

struct SubtitleState {
    app: slint::Weak<AppWindow>,
    rt: tokio::runtime::Handle,
    #[cfg(feature = "engine")]
    engine: EngineLookup,
    translator: TranslatorClient,
    tm: SharedMemory,
    bridge: Arc<WorkerBridge>,
    worker_thread: RefCell<Option<std::thread::JoinHandle<()>>>,

    video_hwnd: RefCell<HWND>,
    overlay: RefCell<Option<Overlay>>,

    ocr_available: bool,
    test_mode: bool,
    file_live: bool,
    streaming: bool,
    selecting: bool,
    drag_rect: NormRect,
    frame_size: (u32, u32),
    game_id: String,

    dict: Option<Arc<Dictionary>>,
    dict_requested: bool,

    // Subtitle recognition & display state (SubtitleTranslator.cpp)
    ocr_text: String,
    ocr_box: NormRect,
    ocr_lines: i32,
    ocr_rows: Vec<Row>,
    /// Lines still on screen beside the newest one (several people talking)
    speakers: Speakers,
    /// Since when only a part of the line is read
    partial_since_ms: i64,

    displayed_source: String,
    translated_text: String,
    display_box: NormRect,
    display_lines: i32,
    display_rows: Vec<NormRect>,
    history: VecDeque<HistoryEntry>,

    empty_streak: i32,
    burst_tap: bool,
    candidate_text: String,
    candidate_box: NormRect,
    candidate_lines: i32,
    candidate_hits: i32,
    candidate_since_ms: i64,
    line_since_ms: i64,

    cache: HashMap<String, String>,
    pending: HashMap<String, PendingTranslation>,
    clean_reads: HashSet<String>,
    submit_waiting: HashMap<String, SubmitWaiting>,
    best_single_score: HashMap<String, f64>,
    last_fresh_norm: String,
    last_fresh_score: f64,

    next_seq: u64,
    displayed_seq: u64,
    displayed_at_ms: i64,
    source_seen_ms: i64,
    clear_deadline_ms: Option<i64>,
    last_warm_ms: i64,

    _poll_timer: slint::Timer,
}

// Single process-wide worker bridge for fast lock-free delivery from the engine's notifier thread
static WORKER_BRIDGE: Mutex<Option<Arc<WorkerBridge>>> = Mutex::new(None);

thread_local! {
    static CONTROLLER: RefCell<Option<Rc<RefCell<SubtitleState>>>> = const { RefCell::new(None) };
}

fn on_ui(f: impl FnOnce(&mut SubtitleState) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        CONTROLLER.with(|c| {
            let Some(rc) = c.borrow().clone() else { return };
            let mut st = rc.borrow_mut();
            f(&mut st);
        });
    });
}

/// Called from the engine's notifier thread on `Event::SubtitleSample`.
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
pub fn push_sample(sample: RegionSample) {
    let bridge = WORKER_BRIDGE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(bridge) = bridge else { return };
    if !bridge.active.load(Ordering::Acquire) {
        return;
    }
    let mut slot = bridge.slot.lock().unwrap_or_else(|e| e.into_inner());
    slot.sample = Some(sample);
    bridge.wake.notify_one();
}

/// Notified by `settings.rs` when any `sub.*` key changes (or `sub-reset` runs).
pub fn on_pref_changed(key: &str) {
    CONTROLLER.with(|c| {
        let Some(rc) = c.borrow().clone() else { return };
        if let Ok(mut st) = rc.try_borrow_mut() {
            st.on_pref_changed(key);
            return;
        }
        // The subtitles changed it themselves (the drawn region, Ctrl+T ...) and are at work: once they are done
        let key = key.to_string();
        on_ui(move |st| st.on_pref_changed(&key));
    });
}

/// The game the stream shows: its title id, else its name, else empty (game.rs)
pub fn set_game(game: &str) {
    CONTROLLER.with(|c| {
        let Some(rc) = c.borrow().clone() else { return };
        let Ok(mut st) = rc.try_borrow_mut() else { return };
        if st.game_id != game {
            st.game_id = game.to_string();
            st.tm.set_game(game);
            st.reload_glossary();
        }
    });
}

static SELECTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A region is being drawn over the picture: the pointer and the keys are its own (stream_page.rs).
pub fn selecting() -> bool {
    SELECTING.load(std::sync::atomic::Ordering::Relaxed)
}

/// Called by `main.rs` once the native video child HWND exists.
pub fn attach_video_window(video_hwnd: HWND) {
    CONTROLLER.with(|c| {
        let Some(rc) = c.borrow().clone() else { return };
        rc.borrow_mut().attach_video(video_hwnd);
    });
}

/// Called by `stream_menu.rs` ("Bölge seç") or Ctrl+B.
pub fn start_select_region() {
    CONTROLLER.with(|c| {
        let Some(rc) = c.borrow().clone() else { return };
        let mut st = rc.borrow_mut();
        let next = !st.selecting;
        st.set_selecting(next);
    });
}

/// Called by `app.slint` / `main.rs` on Esc when region selection is active; returns true if handled.
pub fn cancel_selecting_if_active() -> bool {
    CONTROLLER.with(|c| {
        let Some(rc) = c.borrow().clone() else { return false };
        let mut st = rc.borrow_mut();
        if st.selecting {
            st.set_selecting(false);
            return true;
        }
        false
    })
}

/// Handles Ctrl+<key> subtitle shortcuts while on the stream page (matching `Main.qml:737-755`).
pub fn handle_shortcut(key: &str, shift: bool) -> bool {
    CONTROLLER.with(|c| {
        let Some(rc) = c.borrow().clone() else { return false };
        let mut st = rc.borrow_mut();
        st.handle_shortcut(key, shift)
    })
}

/// Composites the current subtitle overlay (if visible) onto a captured window image for `--altyazi` shots.
pub fn snapshot_for_capture() -> Option<(HWND, usize, usize, Vec<u8>)> {
    CONTROLLER.with(|c| {
        let rc = c.borrow().clone()?;
        let st = rc.borrow();
        let ov_ref = st.overlay.borrow();
        let ov = ov_ref.as_ref()?;
        let (w, h, bgra) = ov.snapshot_bgra()?;
        Some((ov.video_hwnd(), w, h, bgra))
    })
}

const SELECT_HINT: &str = "Altyazının çıktığı yere fareyle kutu çiz\nEsc, sağ tık veya Ctrl+B: vazgeç";

/// Returns `(current_english, current_turkish)` for test diagnostics/logs.
pub fn current_line() -> (String, String) {
    CONTROLLER.with(|c| {
        let Some(rc) = c.borrow().clone() else { return (String::new(), String::new()) };
        let st = rc.borrow();
        st.shown()
    })
}

/// Shuts down the OCR worker thread and flushes the shared translation memory cache.
pub fn shutdown() {
    let rc = CONTROLLER.with(|c| c.borrow_mut().take());
    if let Some(rc) = rc {
        let mut st = rc.borrow_mut();
        st.shutdown_inner();
    }
    *WORKER_BRIDGE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Initializes the subtitle subsystem (call once from `main.rs` after `settings::bind` and `stream_menu::bind`).
pub fn init(
    app: &AppWindow,
    data_dir: PathBuf,
    read_only: bool,
    service: Option<PlatformService>,
    rt: tokio::runtime::Handle,
    #[cfg(feature = "engine")] engine: EngineLookup,
    test_altyazi: bool,
) {
    let available = ocr_available();
    app.global::<Prefs>().set_sub_available(available);
    app.global::<StreamMenuState>().set_sub_available(available);

    let file_live = test_altyazi
        || std::env::var("OVIORA_TEST_SUBTITLE_FILE")
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
            .is_some_and(|v| v > 0);

    let initial_params = read_params_from_app(app, None);
    let bridge = Arc::new(WorkerBridge {
        active: AtomicBool::new(false),
        params: Mutex::new(initial_params),
        slot: Mutex::new(WorkerSlot { sample: None, reset: false, shutdown: false }),
        wake: Condvar::new(),
    });
    *WORKER_BRIDGE.lock().unwrap_or_else(|e| e.into_inner()) = Some(bridge.clone());

    let tm = SharedMemory::new(
        &data_dir,
        read_only,
        service,
        rt.clone(),
        Arc::new(|sha, tr| {
            on_ui(move |st| st.on_shared_found(&sha, &tr));
        }),
    );

    let worker_bridge = bridge.clone();
    let worker_handle = std::thread::Builder::new()
        .name("subtitles".into())
        .spawn(move || worker_loop(worker_bridge))
        .ok();

    let poll_timer = slint::Timer::default();
    let state = Rc::new(RefCell::new(SubtitleState {
        app: app.as_weak(),
        rt,
        #[cfg(feature = "engine")]
        engine,
        translator: TranslatorClient::new(),
        tm,
        bridge,
        worker_thread: RefCell::new(worker_handle),
        video_hwnd: RefCell::new(std::ptr::null_mut()),
        overlay: RefCell::new(None),
        ocr_available: available,
        test_mode: test_altyazi,
        file_live,
        streaming: false,
        selecting: false,
        drag_rect: NormRect::default(),
        frame_size: (1920, 1080),
        game_id: String::new(),
        dict: None,
        dict_requested: false,
        ocr_text: String::new(),
        ocr_box: NormRect::default(),
        ocr_lines: 0,
        ocr_rows: Vec::new(),
        speakers: Speakers::default(),
        partial_since_ms: 0,
        displayed_source: String::new(),
        translated_text: String::new(),
        display_box: NormRect::default(),
        display_lines: 0,
        display_rows: Vec::new(),
        history: VecDeque::new(),
        empty_streak: 0,
        burst_tap: false,
        candidate_text: String::new(),
        candidate_box: NormRect::default(),
        candidate_lines: 0,
        candidate_hits: 0,
        candidate_since_ms: 0,
        line_since_ms: 0,
        cache: HashMap::new(),
        pending: HashMap::new(),
        clean_reads: HashSet::new(),
        submit_waiting: HashMap::new(),
        best_single_score: HashMap::new(),
        last_fresh_norm: String::new(),
        last_fresh_score: 0.0,
        next_seq: 1,
        displayed_seq: 0,
        displayed_at_ms: 0,
        source_seen_ms: 0,
        clear_deadline_ms: None,
        last_warm_ms: 0,
        _poll_timer: poll_timer,
    }));

    // 150 ms UI timer: polls stream state, clears expired/stale subtitles, refreshes overlay geometry
    let weak_st = Rc::downgrade(&state);
    state.borrow()._poll_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(150),
        move || {
            if let Some(rc) = weak_st.upgrade() {
                rc.borrow_mut().tick();
            }
        },
    );

    state.borrow_mut().apply_config();
    CONTROLLER.with(|c| *c.borrow_mut() = Some(state));
}

fn read_params_from_app(app: &AppWindow, glossary: Option<Arc<Glossary>>) -> WorkerParams {
    let p = app.global::<Prefs>();
    let rev = p.get_rev();
    let rx = p.invoke_get_float(rev, ss("sub.regionX"), 0.10) as f64;
    let ry = p.invoke_get_float(rev, ss("sub.regionY"), 0.78) as f64;
    let rw = p.invoke_get_float(rev, ss("sub.regionW"), 0.80) as f64;
    let rh = p.invoke_get_float(rev, ss("sub.regionH"), 0.17) as f64;
    WorkerParams {
        region: NormRect::new(rx, ry, rw, rh).intersect_unit(),
        threshold: p.invoke_get_int(rev, ss("sub.threshold"), 180).clamp(1, 255) as u8,
        require_outline: p.invoke_get_bool(rev, ss("sub.requireOutline"), true),
        centered_only: p.invoke_get_bool(rev, ss("sub.centeredOnly"), true),
        debug_dump: p.invoke_get_bool(rev, ss("sub.debugDump"), false),
        translate: TranslateParams {
            engine: p.invoke_get_int(rev, ss("sub.engine"), 0),
            deepl_key: p.invoke_get_str(rev, ss("sub.deeplKey"), ss("")).to_string(),
            llm_url: p
                .invoke_get_str(rev, ss("sub.llmUrl"), ss("http://127.0.0.1:11434/api/chat"))
                .to_string(),
            llm_model: p
                .invoke_get_str(rev, ss("sub.llmModel"), ss("translategemma:4b"))
                .to_string(),
            llm_key: p.invoke_get_str(rev, ss("sub.llmKey"), ss("")).to_string(),
            source_lang: p.invoke_get_str(rev, ss("sub.sourceLang"), ss("en")).to_string(),
            target_lang: p.invoke_get_str(rev, ss("sub.targetLang"), ss("tr")).to_string(),
            glossary,
        },
    }
}

impl SubtitleState {
    fn enabled(&self) -> bool {
        if self.test_mode {
            return true;
        }
        let Some(app) = self.app.upgrade() else { return false };
        let p = app.global::<Prefs>();
        p.invoke_get_bool(p.get_rev(), ss("sub.enabled"), false)
    }

    fn pref_bool(&self, key: &str, default: bool) -> bool {
        let Some(app) = self.app.upgrade() else { return default };
        let p = app.global::<Prefs>();
        p.invoke_get_bool(p.get_rev(), ss(key), default)
    }

    fn pref_int(&self, key: &str, default: i32) -> i32 {
        let Some(app) = self.app.upgrade() else { return default };
        let p = app.global::<Prefs>();
        p.invoke_get_int(p.get_rev(), ss(key), default)
    }

    fn pref_float(&self, key: &str, default: f64) -> f64 {
        let Some(app) = self.app.upgrade() else { return default };
        let p = app.global::<Prefs>();
        p.invoke_get_float(p.get_rev(), ss(key), default as f32) as f64
    }

    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    fn tap_interval(&self) -> u32 {
        if self.burst_tap {
            50
        } else {
            self.pref_int("sub.intervalMs", 100).clamp(50, 5000) as u32
        }
    }

    fn attach_video(&mut self, video_hwnd: HWND) {
        // The video window is told more than once; and the old overlay goes before the new one comes: its end takes
        // the selection's callback away, and the drag went nowhere
        if *self.video_hwnd.borrow() == video_hwnd && self.overlay.borrow().is_some() {
            return;
        }
        self.overlay.borrow_mut().take();
        *self.video_hwnd.borrow_mut() = video_hwnd;
        *self.overlay.borrow_mut() = Some(Overlay::new(
            video_hwnd,
            Box::new(|ev| {
                on_ui(move |st| st.on_select_event(ev));
            }),
        ));
        self.update_tap();
    }

    fn current_view(&self) -> PreviewView {
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            if let Ok(v) = e.get_view() {
                return PreviewView {
                    zoom: v.zoom,
                    center_x: v.center_x,
                    center_y: v.center_y,
                    mode: v.mode,
                    display_aspect: v.display_aspect,
                };
            }
        }
        PreviewView::default()
    }

    fn apply_config(&mut self) {
        let Some(app) = self.app.upgrade() else { return };
        let glossary = self.bridge.params.lock().unwrap_or_else(|e| e.into_inner()).translate.glossary.clone();
        let next = read_params_from_app(&app, glossary);
        *self.bridge.params.lock().unwrap_or_else(|e| e.into_inner()) = next;
        self.tm.set_enabled(self.pref_bool("sub.sharedMemory", true));
        self.update_tap();
    }

    fn on_pref_changed(&mut self, key: &str) {
        let was_active = self.bridge.active.load(Ordering::Relaxed);
        self.apply_config();
        let sub_key = key.strip_prefix("sub.").unwrap_or(key);
        if matches!(sub_key, "engine" | "targetLang" | "sourceLang" | "sub-reset") {
            self.cache.clear();
            self.ocr_text.clear();
            self.speakers.clear();
            self.pending.clear();
        }
        if sub_key.starts_with("region")
            || matches!(sub_key, "threshold" | "requireOutline" | "centeredOnly" | "sub-reset")
        {
            self.reset_worker();
        }
        if sub_key == "engine" && self.streaming && self.enabled() {
            self.warm_connection();
        }
        if sub_key == "enabled" {
            if !self.enabled() {
                self.speakers.clear();
                self.set_display(String::new(), String::new(), NormRect::default(), 0, Vec::new());
                self.ocr_text.clear();
            } else if self.streaming && !was_active {
                self.warm_connection();
            }
        }
        self.refresh_overlay();
    }

    fn reset_worker(&self) {
        let mut slot = self.bridge.slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.reset = true;
        self.bridge.wake.notify_one();
    }

    fn pace_tap(&mut self, burst: bool) {
        if burst == self.burst_tap {
            return;
        }
        self.burst_tap = burst;
        #[cfg(feature = "engine")]
        if self.bridge.active.load(Ordering::Acquire) {
            let r = self.bridge.params.lock().unwrap_or_else(|e| e.into_inner()).region;
            if let Some(e) = (self.engine)() {
                let _ = e.subtitle_tap(true, r.x as f32, r.y as f32, r.w as f32, r.h as f32, self.tap_interval());
            }
        }
    }

    fn update_tap(&mut self) {
        let active = self.enabled() && self.streaming && self.ocr_available;
        self.bridge.active.store(active, Ordering::Release);
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            let r = self.bridge.params.lock().unwrap_or_else(|e| e.into_inner()).region;
            let _ = e.subtitle_tap(active, r.x as f32, r.y as f32, r.w as f32, r.h as f32, self.tap_interval());
        }
        self.refresh_overlay();
        if active && !self.dict_requested {
            self.load_dictionaries();
        }
    }

    fn load_dictionaries(&mut self) {
        self.dict_requested = true;
        self.reload_glossary();
        let dir = runtime_dir().join("altyazi").join("sozluk");
        self.rt.spawn_blocking(move || {
            let mut d = Dictionary::new();
            let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().and_then(|s| s.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("json")))
                .collect();
            files.sort();
            for path in files {
                let Ok(bytes) = std::fs::read(&path) else { continue };
                let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&bytes) else { continue };
                for (k, v) in obj {
                    if let Some(val) = v.as_str() {
                        d.add(&k, val);
                    }
                }
            }
            let words = d.words();
            set_extra_words(&words);
            let arc = Arc::new(d);
            on_ui(move |st| st.dict = Some(arc));
        });
    }

    fn reload_glossary(&mut self) {
        let dir = runtime_dir().join("altyazi").join("terim");
        let g = Glossary::load_dir(&dir, &self.game_id).map(Arc::new);
        self.bridge.params.lock().unwrap_or_else(|e| e.into_inner()).translate.glossary = g;
    }

    fn warm_connection(&mut self) {
        if !self.enabled() || !self.streaming {
            return;
        }
        self.last_warm_ms = now_ms();
        let params = self.bridge.params.lock().unwrap_or_else(|e| e.into_inner()).translate.clone();
        let client = self.translator.clone();
        self.rt.spawn(async move {
            client.warm(&params).await;
        });
    }

    fn tick(&mut self) {
        let Some(app) = self.app.upgrade() else { return };
        let on_stream = app.get_page() == "stream";
        #[cfg(feature = "engine")]
        let (live, size) = {
            if let Some(e) = (self.engine)() {
                if let Ok(s) = e.stats() {
                    let running = s.running != 0 && s.image == 0 && (s.remote_play != 0 || self.file_live);
                    let w = if s.output_width > 0 { s.output_width } else { s.source_width };
                    let h = if s.output_height > 0 { s.output_height } else { s.source_height };
                    (on_stream && running, (w, h))
                } else {
                    (false, (0, 0))
                }
            } else {
                (false, (0, 0))
            }
        };
        #[cfg(not(feature = "engine"))]
        let (live, size) = (on_stream && self.file_live, (1920u32, 1080u32));

        if size.0 > 0 && size.1 > 0 {
            self.frame_size = size;
        }
        if live != self.streaming {
            self.streaming = live;
            if live {
                self.history.clear();
                self.sync_menu_history();
                self.warm_connection();
            } else {
                self.tm.save();
                self.set_selecting(false);
                self.speakers.clear();
                self.set_display(String::new(), String::new(), NormRect::default(), 0, Vec::new());
                self.ocr_text.clear();
                self.pending.clear();
                self.empty_streak = 0;
                self.candidate_hits = 0;
                self.clear_deadline_ms = None;
            }
            self.update_tap();
        }

        let now = now_ms();
        // Deferred clear after kMinDisplayMs (1200 ms)
        if let Some(deadline) = self.clear_deadline_ms {
            if now >= deadline {
                self.clear_deadline_ms = None;
                self.set_display(String::new(), String::new(), NormRect::default(), 0, Vec::new());
            }
        }
        // Stale safety net (2500 ms without seeing source)
        if !self.translated_text.is_empty() && now - self.source_seen_ms > 2500 {
            self.set_display(String::new(), String::new(), NormRect::default(), 0, Vec::new());
        }
        self.speakers.drop_stale(now, 2500);
        // Periodic warm every 10 s
        if self.streaming && self.enabled() && now - self.last_warm_ms >= 10_000 {
            self.warm_connection();
        }
        if (self.enabled() && self.streaming) || self.selecting {
            self.refresh_overlay();
        }
    }

    fn set_selecting(&mut self, mut on: bool) {
        if on && !self.streaming {
            on = false;
        }
        if on == self.selecting {
            return;
        }
        self.selecting = on;
        SELECTING.store(on, std::sync::atomic::Ordering::Relaxed);
        self.drag_rect = NormRect::default();
        self.update_tap();
    }

    fn set_region(&mut self, r: NormRect) {
        let w = r.w.clamp(0.05, 1.0);
        let h = r.h.clamp(0.03, 1.0);
        let x = r.x.clamp(0.0, 1.0 - w);
        let y = r.y.clamp(0.0, 1.0 - h);
        let round3 = |v: f64| ((v * 1000.0).round() / 1000.0) as f32;
        if let Some(app) = self.app.upgrade() {
            let p = app.global::<Prefs>();
            p.invoke_set_float(ss("sub.regionX"), round3(x));
            p.invoke_set_float(ss("sub.regionY"), round3(y));
            p.invoke_set_float(ss("sub.regionW"), round3(w));
            p.invoke_set_float(ss("sub.regionH"), round3(h));
        }
    }

    fn region_from_fractions(&self, x0: f64, y0: f64, x1: f64, y1: f64) -> NormRect {
        let hwnd = *self.video_hwnd.borrow();
        if hwnd.is_null() {
            return NormRect::default();
        }
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        if unsafe { GetClientRect(hwnd, &mut rc) } == 0 || rc.right < 1 || rc.bottom < 1 {
            return NormRect::default();
        }
        let view = self.current_view();
        let (cw, ch) = (rc.right as f64, rc.bottom as f64);
        let iw = if self.frame_size.0 > 0 { self.frame_size.0 as f64 } else { 1920.0 };
        let ih = if self.frame_size.1 > 0 { self.frame_size.1 as f64 } else { 1080.0 };
        let a = view.source_point(x0 * cw, y0 * ch, cw, ch, iw, ih);
        let b = view.source_point(x1 * cw, y1 * ch, cw, ch, iw, ih);
        NormRect::normalized_from_points(a.0, a.1, b.0, b.1).intersect_unit()
    }

    fn on_select_event(&mut self, ev: SelectEvent) {
        if !self.selecting {
            return;
        }
        match ev {
            SelectEvent::Cancel => self.set_selecting(false),
            SelectEvent::Drag { x0, y0, x1, y1 } => {
                self.drag_rect = self.region_from_fractions(x0, y0, x1, y1);
                self.refresh_overlay();
            }
            SelectEvent::Commit { x0, y0, x1, y1 } => {
                let hwnd = *self.video_hwnd.borrow();
                let mut rc: RECT = unsafe { std::mem::zeroed() };
                if hwnd.is_null() || unsafe { GetClientRect(hwnd, &mut rc) } == 0 {
                    return;
                }
                if (x1 - x0).abs() * (rc.right as f64) < 20.0 || (y1 - y0).abs() * (rc.bottom as f64) < 10.0 {
                    self.drag_rect = NormRect::default();
                    self.refresh_overlay();
                    return;
                }
                let r = self.region_from_fractions(x0, y0, x1, y1);
                if !r.is_valid() {
                    return;
                }
                self.set_region(r);
                self.ocr_text.clear();
                self.speakers.clear();
                self.pending.clear();
                self.set_display(String::new(), String::new(), NormRect::default(), 0, Vec::new());
                if !self.enabled() {
                    if let Some(app) = self.app.upgrade() {
                        app.global::<Prefs>().invoke_set_bool(ss("sub.enabled"), true);
                    }
                }
                self.set_selecting(false);
            }
        }
    }

    fn handle_shortcut(&mut self, key: &str, shift: bool) -> bool {
        if !self.streaming {
            return false;
        }
        let Some(app) = self.app.upgrade() else { return false };
        let prefs = app.global::<Prefs>();
        match key {
            "t" | "T" => {
                let cur = self.pref_bool("sub.enabled", false);
                prefs.invoke_set_bool(ss("sub.enabled"), !cur);
                return true;
            }
            "b" | "B" => {
                let next = !self.selecting;
                self.set_selecting(next);
                return true;
            }
            "r" | "R" => {
                let cur = self.pref_bool("sub.showRegion", false);
                prefs.invoke_set_bool(ss("sub.showRegion"), !cur);
                return true;
            }
            "d" | "D" => {
                let cur = self.pref_bool("sub.debugDump", false);
                prefs.invoke_set_bool(ss("sub.debugDump"), !cur);
                return true;
            }
            _ => {}
        }
        if !self.pref_bool("sub.showRegion", false) {
            return false;
        }
        let step = 0.01;
        let mut r = self.bridge.params.lock().unwrap_or_else(|e| e.into_inner()).region;
        match key {
            "left" => {
                if shift { r.x += step; r.w -= 2.0 * step; } else { r.x -= step; }
            }
            "right" => {
                if shift { r.x -= step; r.w += 2.0 * step; } else { r.x += step; }
            }
            "up" => {
                if shift { r.y -= step; r.h += step; } else { r.y -= step; }
            }
            "down" => {
                if shift { r.y += step; r.h -= step; } else { r.y += step; }
            }
            "pgup" | "pgdn" => {
                let cur = self.pref_int("sub.threshold", 180);
                let next = (cur + if key == "pgup" { 10 } else { -10 }).clamp(50, 250);
                prefs.invoke_set_int(ss("sub.threshold"), next);
                return true;
            }
            "+" | "=" | "-" => {
                let cur = self.pref_float("sub.fontRel", 1.0);
                let next = (cur + if key == "-" { -0.1 } else { 0.1 }).clamp(0.5, 2.0);
                prefs.invoke_set_float(ss("sub.fontRel"), next as f32);
                return true;
            }
            _ => return false,
        }
        self.set_region(r);
        true
    }

    /// The newest line on screen with its translation, else one that is still beside it
    fn shown(&self) -> (String, String) {
        if self.translated_text.is_empty() {
            if let Some(u) = self.speakers.held.iter().rev().find(|u| !u.translation.is_empty()) {
                return (u.source.clone(), u.translation.clone());
            }
        }
        (self.displayed_source.clone(), self.translated_text.clone())
    }

    fn remember_line(&mut self, source: &str, translation: &str) {
        if source.trim().is_empty() || translation.trim().is_empty() {
            return;
        }
        if self.history.front().is_some_and(|h| h.en == source) {
            self.history.pop_front();
        }
        self.history.push_front(HistoryEntry { en: source.to_string(), tr: translation.to_string() });
        self.history.truncate(40);
        self.sync_menu_history();
    }

    /// Gives a line that is held beside the newest one its translation
    fn fill_held(&mut self, translation: &str, is: impl Fn(&str) -> bool) -> bool {
        let Some(u) = self.speakers.held.iter_mut().find(|u| is(&u.source)) else { return false };
        if u.translation != translation {
            u.translation = translation.to_string();
            let source = u.source.clone();
            self.remember_line(&source, translation);
            self.refresh_overlay();
        }
        true
    }

    fn known_translation(&self, text: &str) -> Option<String> {
        self.find_in_dictionary(text)
            .or_else(|| if self.tm.active() { self.tm.cached(text) } else { None })
            .or_else(|| self.cache.get(&normalize_for_compare(text)).cloned())
    }

    /// Takes the lines that are already known out of the read; what is left is the newest line
    fn split_speakers(&mut self, out: &mut OcrOutput) {
        if self.speakers.held.is_empty() && out.rows.len() < 2 {
            return;
        }
        let translated = texts_similar(&self.ocr_text, &self.displayed_source);
        let current = Current {
            text: &self.ocr_text,
            translation: if translated { &self.translated_text } else { "" },
            rows: &self.ocr_rows,
            since_ms: if translated { self.displayed_at_ms } else { self.line_since_ms },
        };
        let whole = out.rows.len();
        let taken = self.speakers.take(std::mem::take(&mut out.rows), Some(current), now_ms());
        out.rows = taken.rest;
        if out.rows.len() != whole {
            let text = clean_ocr_text(&speakers::join(&out.rows));
            out.text = if text_reason(&text).is_empty() { text } else { String::new() };
            if out.text.is_empty() {
                out.rows.clear();
            }
            out.box_norm = speakers::union(&out.rows);
            out.lines = out.rows.len() as i32;
        }
        if taken.moved {
            self.ocr_text.clear();
            self.ocr_rows.clear();
            self.clear_deadline_ms = None;
            self.set_display(String::new(), String::new(), NormRect::default(), 0, Vec::new());
        }
        if let Some(text) = taken.ask {
            if let Some(tr) = self.known_translation(&text) {
                self.fill_held(&tr, |s| s == text);
            } else {
                if self.tm.active() {
                    self.tm.lookup(&text);
                }
                let norm = normalize_for_compare(&text);
                if let Some(p) = self.pending.get_mut(&norm) {
                    p.early = false;
                } else {
                    let seq = self.next_seq;
                    self.next_seq += 1;
                    self.pending.insert(
                        norm,
                        PendingTranslation { seq, text: text.clone(), box_norm: NormRect::default(), lines: 1, rows: Vec::new(), early: false, score: 0.0 },
                    );
                    self.spawn_translate(text);
                }
            }
        }
        if taken.changed {
            self.refresh_overlay();
        }
    }

    fn set_display(
        &mut self,
        source: String,
        translation: String,
        box_norm: NormRect,
        lines: i32,
        rows: Vec<NormRect>,
    ) {
        if source == self.displayed_source && translation == self.translated_text && box_norm == self.display_box {
            return;
        }
        self.remember_line(&source, &translation);
        self.displayed_source = source;
        self.translated_text = translation;
        self.display_box = box_norm;
        self.display_lines = lines;
        self.display_rows = rows;
        self.refresh_overlay();
    }

    fn sync_menu_history(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let items: Vec<MenuSubLine> = self
            .history
            .iter()
            .map(|h| MenuSubLine { tr: ss(&h.tr), en: ss(&h.en) })
            .collect();
        app.global::<StreamMenuState>()
            .set_sub_history(ModelRc::new(VecModel::from(items)));
    }

    fn find_in_dictionary(&self, text: &str) -> Option<String> {
        let no_dict = std::env::var("OVIORA_TEST_NO_DICTIONARY")
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
            .is_some_and(|v| v > 0);
        if no_dict || !self.pref_bool("sub.useDictionary", true) {
            return None;
        }
        self.dict.as_ref()?.find(text)
    }

    fn known_line(&self, text: &str) -> bool {
        if self.cache.contains_key(&normalize_for_compare(text)) {
            return true;
        }
        if self.tm.active() && self.tm.cached(text).is_some() {
            return true;
        }
        self.find_in_dictionary(text).is_some()
    }

    fn on_ocr_result(&mut self, mut out: OcrOutput) {
        if !self.enabled() {
            return;
        }
        if out.frame_w > 0 && out.frame_h > 0 {
            self.frame_size = (out.frame_w, out.frame_h);
        }
        self.split_speakers(&mut out);
        if out.fresh {
            self.note_clean_read(&out.text, out.score);
        }
        if out.text.is_empty() {
            self.candidate_hits = 0;
            self.empty_streak += 1;
            if self.empty_streak >= 2 && (!self.ocr_text.is_empty() || !self.translated_text.is_empty()) {
                self.ocr_text.clear();
                self.request_clear();
            }
            self.pace_tap(false);
            return;
        }
        if texts_similar(&out.text, &self.displayed_source) {
            self.source_seen_ms = now_ms();
        }
        if texts_similar(&out.text, &self.ocr_text) {
            self.empty_streak = 0;
            self.candidate_hits = 0;
            self.partial_since_ms = 0;
            // Alone, but on another row than before (the line beside it is over): its translation goes with it
            if speakers::moved(self.ocr_box, self.ocr_rows.len(), out.box_norm, out.rows.len()) {
                self.ocr_box = out.box_norm;
                self.ocr_lines = out.lines;
                self.ocr_rows = out.rows;
                if !self.translated_text.is_empty() && texts_similar(&self.ocr_text, &self.displayed_source) {
                    let areas = areas(&self.ocr_rows);
                    self.set_display(
                        self.displayed_source.clone(),
                        self.translated_text.clone(),
                        self.ocr_box,
                        self.ocr_lines,
                        areas,
                    );
                }
            }
            self.pace_tap(false);
            return;
        }
        let partial =
            !self.ocr_text.is_empty() && !self.translated_text.is_empty() && partial_read(&out.text, &self.ocr_text);
        if !partial {
            self.partial_since_ms = 0;
        } else if self.partial_since_ms == 0 {
            self.partial_since_ms = now_ms();
        }
        // Of two people's lines one is over and the other stays: that is a change, not a badly read frame
        let one_left = partial
            && now_ms() - self.partial_since_ms >= MIN_DISPLAY_MS
            && speakers::line_left(&self.ocr_rows, &out.text);
        if partial && !one_left {
            if texts_similar(&self.ocr_text, &self.displayed_source) {
                self.source_seen_ms = now_ms();
            }
            self.empty_streak = 0;
            self.candidate_hits = 0;
            self.pace_tap(false);
            return;
        }

        let to_sub = |r: NormRect| SubRect { x: r.x, y: r.y, w: r.w, h: r.h };
        if self.candidate_hits > 0
            && text_similarity(&out.text, &self.candidate_text) >= 0.85
            && same_place(to_sub(out.box_norm), out.lines, to_sub(self.candidate_box), self.candidate_lines)
        {
            self.candidate_hits += 1;
        } else {
            self.candidate_text = out.text.clone();
            self.candidate_box = out.box_norm;
            self.candidate_lines = out.lines;
            self.candidate_hits = 1;
            self.candidate_since_ms = out.sample_ms;
        }

        let known = self.candidate_hits == 1 && self.known_line(&out.text);
        if self.candidate_hits < 2 && !known {
            if self.candidate_hits == 1 && out.text.chars().count() >= 3 && (!out.fresh || out.score >= 0.88) {
                self.request_early(&out.text, out.box_norm, out.lines, areas(&out.rows), if out.fresh { out.score } else { 0.0 });
            }
            self.empty_streak += 1;
            if self.empty_streak >= 2 && (!self.ocr_text.is_empty() || !self.translated_text.is_empty()) {
                self.ocr_text.clear();
                self.request_clear();
            }
            self.pace_tap(true);
            return;
        }

        self.pace_tap(false);
        self.candidate_hits = 0;
        self.empty_streak = 0;
        self.partial_since_ms = 0;
        if !self.translated_text.is_empty() && !texts_similar(&out.text, &self.displayed_source) {
            self.clear_deadline_ms = None;
            self.set_display(String::new(), String::new(), NormRect::default(), 0, Vec::new());
        }
        self.ocr_text = out.text.clone();
        self.ocr_box = out.box_norm;
        self.ocr_lines = out.lines;
        self.ocr_rows = out.rows.clone();
        self.line_since_ms = if self.candidate_since_ms > 0 { self.candidate_since_ms } else { out.sample_ms };

        if let Some(tr) = self.find_in_dictionary(&out.text) {
            let seq = self.next_seq;
            self.next_seq += 1;
            self.show_translation(seq, &out.text, &tr, out.box_norm, out.lines, areas(&out.rows));
            return;
        }
        if self.tm.active() {
            if let Some(tr) = self.tm.cached(&out.text) {
                self.cache.insert(normalize_for_compare(&out.text), tr.clone());
                let seq = self.next_seq;
                self.next_seq += 1;
                self.show_translation(seq, &out.text, &tr, out.box_norm, out.lines, areas(&out.rows));
                return;
            }
        }
        let norm = normalize_for_compare(&out.text);
        if let Some(tr) = self.cache.get(&norm).cloned() {
            let seq = self.next_seq;
            self.next_seq += 1;
            self.show_translation(seq, &out.text, &tr, out.box_norm, out.lines, areas(&out.rows));
            if self.tm.active() {
                self.tm.lookup(&out.text);
            }
            return;
        }
        if self.tm.active() {
            self.tm.lookup(&out.text);
        }
        self.request_translation(&out.text);
    }

    fn request_early(&mut self, source: &str, box_norm: NormRect, lines: i32, rows: Vec<NormRect>, score: f64) {
        let norm = normalize_for_compare(source);
        if self.pending.contains_key(&norm) || self.cache.contains_key(&norm) {
            return;
        }
        if self.find_in_dictionary(source).is_some() {
            return;
        }
        if self.tm.active() && self.tm.cached(source).is_some() {
            return;
        }
        if self.tm.active() {
            self.tm.lookup(source);
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.pending.insert(
            norm,
            PendingTranslation {
                seq,
                text: source.to_string(),
                box_norm,
                lines,
                rows,
                early: true,
                score,
            },
        );
        self.spawn_translate(source.to_string());
    }

    fn request_translation(&mut self, source: &str) {
        let norm = normalize_for_compare(source);
        if let Some(p) = self.pending.get_mut(&norm) {
            if p.early {
                p.early = false;
                p.box_norm = self.ocr_box;
                p.lines = self.ocr_lines;
                p.rows = areas(&self.ocr_rows);
            }
            return;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.pending.insert(
            norm,
            PendingTranslation {
                seq,
                text: source.to_string(),
                box_norm: self.ocr_box,
                lines: self.ocr_lines,
                rows: areas(&self.ocr_rows),
                early: false,
                score: 0.0,
            },
        );
        self.spawn_translate(source.to_string());
    }

    fn spawn_translate(&self, source: String) {
        let params = self.bridge.params.lock().unwrap_or_else(|e| e.into_inner()).translate.clone();
        let client = self.translator.clone();
        self.rt.spawn(async move {
            let res = client.translate(&source, &params).await;
            on_ui(move |st| st.on_translated(&source, res));
        });
    }

    fn on_translated(&mut self, source: &str, res: Result<String, String>) {
        let norm = normalize_for_compare(source);
        let Some(p) = self.pending.remove(&norm) else { return };
        let translation = match res {
            Ok(t) => t,
            Err(e) => {
                eprintln!("altyazi: translation failed: {e}");
                return;
            }
        };
        if self.cache.len() > 5000 {
            self.cache.clear();
        }
        self.cache.insert(norm, translation.clone());
        let engine_id = self.bridge.params.lock().unwrap_or_else(|e| e.into_inner()).translate.engine;
        let engine_name = if engine_id == 2 || engine_id == 4 { "llm" } else { "google" };

        if self.fill_held(&translation, |s| texts_similar(s, source)) {
            if self.tm.active() {
                self.offer_to_memory(source, &translation, engine_name);
            }
            return;
        }
        if p.early && !texts_similar(&self.ocr_text, source) {
            if self.candidate_hits > 0 && texts_similar(&self.candidate_text, source) {
                self.offer_to_memory(source, &translation, engine_name);
            } else if self.tm.active() && p.score >= SUBMIT_SINGLE_SCORE {
                self.offer_fast_line(source, &translation, engine_name);
            }
            return;
        }
        if self.tm.active() {
            self.offer_to_memory(source, &translation, engine_name);
        }
        if texts_similar(&self.ocr_text, source) {
            // Where it is now: it may have moved while it was being translated
            self.show_translation(p.seq, source, &translation, self.ocr_box, self.ocr_lines, areas(&self.ocr_rows));
        } else if self.ocr_text.is_empty() {
            self.show_translation(p.seq, source, &translation, p.box_norm, p.lines, p.rows);
            self.request_clear();
        }
    }

    fn on_shared_found(&mut self, sha: &str, translation: &str) {
        let matching_keys: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| line_sha(&p.text) == sha)
            .map(|(k, _)| k.clone())
            .collect();
        for k in matching_keys {
            if let Some(p) = self.pending.remove(&k) {
                self.cache.insert(normalize_for_compare(&p.text), translation.to_string());
                if self.fill_held(translation, |s| texts_similar(s, &p.text)) {
                    continue;
                }
                if texts_similar(&self.ocr_text, &p.text) {
                    self.show_translation(p.seq, &p.text, translation, p.box_norm, p.lines, p.rows);
                }
            }
        }
        if !self.displayed_source.is_empty()
            && line_sha(&self.displayed_source) == sha
            && self.translated_text != translation
        {
            let src = self.displayed_source.clone();
            let (b, l, r) = (self.display_box, self.display_lines, self.display_rows.clone());
            self.cache.insert(normalize_for_compare(&src), translation.to_string());
            self.set_display(src, translation.to_string(), b, l, r);
        }
    }

    fn note_clean_read(&mut self, text: &str, score: f64) {
        let norm = if text.is_empty() { String::new() } else { normalize_for_compare(text) };
        if !norm.is_empty() {
            if self.best_single_score.len() > 2000 {
                self.best_single_score.clear();
            }
            let entry = self.best_single_score.entry(norm.clone()).or_insert(0.0);
            *entry = entry.max(score);
        }
        if !norm.is_empty() && norm == self.last_fresh_norm {
            let pair_score = score.min(self.last_fresh_score);
            if pair_score >= SUBMIT_MIN_SCORE {
                if self.clean_reads.len() > 2000 {
                    self.clean_reads.clear();
                }
                self.clean_reads.insert(norm.clone());
                if let Some(w) = self.submit_waiting.remove(&norm) {
                    self.offer_to_memory(&w.source, &w.translation, &w.engine);
                }
            }
        }
        self.last_fresh_norm = norm;
        self.last_fresh_score = score;

        let now = now_ms();
        let expired: Vec<String> = self
            .submit_waiting
            .iter()
            .filter(|(_, w)| now - w.since_ms > 15_000)
            .map(|(k, _)| k.clone())
            .collect();
        for k in expired {
            if let Some(w) = self.submit_waiting.remove(&k) {
                let single = self.best_single_score.get(&k).copied().unwrap_or(0.0);
                if single >= SUBMIT_SINGLE_SCORE {
                    self.offer_fast_line(&w.source, &w.translation, &w.engine);
                }
            }
        }
    }

    fn offer_to_memory(&mut self, source: &str, translation: &str, engine: &str) {
        if !self.tm.active() || !submit_reason(source).is_empty() {
            return;
        }
        let norm = normalize_for_compare(source);
        if !self.clean_reads.contains(&norm) {
            if self.submit_waiting.len() > 50 {
                self.submit_waiting.clear();
            }
            self.submit_waiting.insert(
                norm,
                SubmitWaiting {
                    source: source.to_string(),
                    translation: translation.to_string(),
                    engine: engine.to_string(),
                    since_ms: now_ms(),
                },
            );
            return;
        }
        self.tm.offer(source, translation, engine);
    }

    fn offer_fast_line(&self, source: &str, translation: &str, engine: &str) {
        if !self.tm.active() || !submit_reason(source).is_empty() {
            return;
        }
        self.tm.offer(source, translation, engine);
    }

    fn show_translation(
        &mut self,
        seq: u64,
        source: &str,
        translation: &str,
        box_norm: NormRect,
        lines: i32,
        rows: Vec<NormRect>,
    ) {
        if seq < self.displayed_seq {
            return;
        }
        self.displayed_seq = seq;
        self.displayed_at_ms = now_ms();
        self.source_seen_ms = self.displayed_at_ms;
        self.clear_deadline_ms = None;
        self.set_display(source.to_string(), translation.to_string(), box_norm, lines, rows);
    }

    fn request_clear(&mut self) {
        let shown_for = now_ms() - self.displayed_at_ms;
        if shown_for >= MIN_DISPLAY_MS {
            self.clear_deadline_ms = None;
            self.set_display(String::new(), String::new(), NormRect::default(), 0, Vec::new());
        } else {
            self.clear_deadline_ms = Some(now_ms() + (MIN_DISPLAY_MS - shown_for));
        }
    }

    fn refresh_overlay(&self) {
        let want = (self.enabled() && self.streaming) || self.selecting;
        #[cfg(feature = "engine")]
        {
            let (source, translated) = if self.enabled() && self.streaming { self.shown() } else { Default::default() };
            crate::phone::line(&translated, &source);
        }
        let cover_on = self.pref_bool("sub.coverOriginal", true);
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            let mut rects: Vec<[f32; 4]> = Vec::new();
            if want && !self.selecting && cover_on {
                let mut rows: Vec<NormRect> = Vec::new();
                if self.translated_text.is_empty() {
                } else if !self.display_rows.is_empty() {
                    rows.extend(&self.display_rows);
                } else if self.display_box.is_valid() {
                    rows.push(self.display_box);
                }
                for u in self.speakers.held.iter().filter(|u| !u.translation.is_empty()) {
                    rows.extend(u.rows.iter().map(|r| r.area));
                }
                for r in rows.into_iter().take(4) {
                    if r.is_valid() {
                        rects.push([r.left() as f32, r.top() as f32, r.right() as f32, r.bottom() as f32]);
                    }
                }
            }
            let _ = e.set_subtitle_cover(&rects);
        }

        let mut ov_ref = self.overlay.borrow_mut();
        let Some(ov) = ov_ref.as_mut() else { return };
        if !want {
            ov.hide();
            return;
        }
        let region = self.bridge.params.lock().unwrap_or_else(|e| e.into_inner()).region;
        let mut blocks: Vec<Block> = Vec::new();
        if !self.translated_text.is_empty() {
            blocks.push(Block {
                text: self.translated_text.clone(),
                source: self.displayed_source.clone(),
                area: self.display_box,
                lines: self.display_lines,
            });
        }
        for u in self.speakers.held.iter().filter(|u| !u.translation.is_empty()) {
            blocks.push(Block {
                text: u.translation.clone(),
                source: u.source.clone(),
                area: speakers::union(&u.rows),
                lines: u.rows.len() as i32,
            });
        }
        let state = OverlayState {
            blocks,
            region,
            font_rel: self.pref_float("sub.fontRel", 1.0),
            box_opacity: self.pref_int("sub.boxOpacity", 0),
            cover_original: cover_on,
            show_source: self.pref_bool("sub.showSource", false),
            show_region: self.pref_bool("sub.showRegion", false),
            selecting: self.selecting,
            drag: self.drag_rect,
            #[cfg(feature = "engine")]
            select_hint: self
                .app
                .upgrade()
                .map(|app| crate::shortcuts::named(&app, &crate::i18n::tr(SELECT_HINT)))
                .unwrap_or_else(|| SELECT_HINT.into()),
            #[cfg(not(feature = "engine"))]
            select_hint: SELECT_HINT.into(),
        };
        let view = self.current_view();
        ov.update(&state, &view, self.frame_size.0 as f64, self.frame_size.1 as f64);
    }

    fn shutdown_inner(&mut self) {
        self.bridge.active.store(false, Ordering::Release);
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            let _ = e.subtitle_tap(false, 0.0, 0.0, 0.0, 0.0, 250);
            let _ = e.set_subtitle_cover(&[]);
        }
        self.tm.save();
        {
            let mut slot = self.bridge.slot.lock().unwrap_or_else(|e| e.into_inner());
            slot.shutdown = true;
            self.bridge.wake.notify_all();
        }
        if let Some(h) = self.worker_thread.borrow_mut().take() {
            let _ = h.join();
        }
        self.overlay.borrow_mut().take();
    }
}

// ---- OCR worker thread (SubtitleTranslator.cpp Worker::process + runPaddle) ------------------------

fn areas(rows: &[Row]) -> Vec<NormRect> {
    rows.iter().map(|r| r.area).collect()
}

struct LastRead {
    text: String,
    box_norm: NormRect,
    lines: i32,
    rows: Vec<Row>,
    score: f64,
}

fn worker_loop(bridge: Arc<WorkerBridge>) {
    let mut paddle: Option<PaddleOcr> = None;
    let mut paddle_failed = false;
    let mut prev_gray: Option<GrayImage> = None;
    let mut prev_raw_sig: Vec<u8> = Vec::new();
    let mut last_read_ms: i64 = 0;
    let mut last: Option<LastRead> = None;

    loop {
        let (sample, reset) = {
            let mut slot = bridge.slot.lock().unwrap_or_else(|e| e.into_inner());
            while !slot.shutdown && slot.sample.is_none() && !slot.reset {
                slot = bridge.wake.wait(slot).unwrap_or_else(|e| e.into_inner());
            }
            if slot.shutdown {
                return;
            }
            let r = std::mem::take(&mut slot.reset);
            let s = slot.sample.take();
            (s, r)
        };
        if reset {
            prev_gray = None;
            prev_raw_sig.clear();
            last = None;
        }
        let Some(sample) = sample else { continue };
        if !bridge.active.load(Ordering::Acquire) {
            continue;
        }

        if paddle.is_none() && !paddle_failed {
            let dir = runtime_dir().join("altyazi").join("ocr");
            match PaddleOcr::load(&dir) {
                Ok(p) => paddle = Some(p),
                Err(e) => {
                    eprintln!("altyazi: PaddleOCR load failed ({}): {e}", dir.display());
                    paddle_failed = true;
                }
            }
        }
        let Some(ocr) = paddle.as_mut() else { continue };
        let params = bridge.params.lock().unwrap_or_else(|e| e.into_inner()).clone();
        process_sample(
            &sample,
            &params,
            ocr,
            &mut prev_gray,
            &mut prev_raw_sig,
            &mut last_read_ms,
            &mut last,
        );
    }
}

fn emit_ocr(out: OcrOutput) {
    on_ui(move |st| st.on_ocr_result(out));
}

#[allow(clippy::too_many_arguments)]
fn process_sample(
    sample: &RegionSample,
    p: &WorkerParams,
    ocr: &mut PaddleOcr,
    prev_gray: &mut Option<GrayImage>,
    prev_raw_sig: &mut Vec<u8>,
    last_read_ms: &mut i64,
    last: &mut Option<LastRead>,
) {
    let (frame_w, frame_h) = (sample.frame_width, sample.frame_height);
    let captured_ms = if sample.captured_ms > 0 { sample.captured_ms } else { now_ms() };

    // Cheap sparse raw-pixel change check (every 4th row, every 8th pixel, byte +1)
    let stride = sample.width as usize * sample.bytes_per_pixel as usize;
    if sample.bytes_per_pixel >= 2 && sample.pixels.len() >= stride * sample.height as usize {
        let mut sig = Vec::with_capacity((sample.height as usize / 4 + 1) * (sample.width as usize / 8 + 1));
        for y in (0..sample.height as usize).step_by(4) {
            let row = &sample.pixels[y * stride..(y + 1) * stride];
            for x in (0..sample.width as usize).step_by(8) {
                sig.push(row[x * sample.bytes_per_pixel as usize + 1]);
            }
        }
        let now = now_ms();
        let max_reuse_ms = if last.as_ref().is_some_and(|l| !l.text.is_empty()) { 450 } else { 2000 };
        if !sig.is_empty() && sig.len() == prev_raw_sig.len() && now - *last_read_ms < max_reuse_ms {
            let diff = sig
                .iter()
                .zip(prev_raw_sig.iter())
                .filter(|&(&a, &b)| (a as i32 - b as i32).abs() > 40)
                .count();
            if diff < sig.len() / 400 + 1 {
                if let Some(l) = last.as_ref() {
                    emit_ocr(OcrOutput {
                        text: l.text.clone(),
                        frame_w,
                        frame_h,
                        box_norm: l.box_norm,
                        lines: l.lines,
                        rows: l.rows.clone(),
                        sample_ms: captured_ms,
                        score: l.score,
                        fresh: false,
                    });
                }
                return;
            }
        }
        *prev_raw_sig = sig;
    }

    let crop = PixelRect::new(sample.x as i32, sample.y as i32, sample.width as i32, sample.height as i32);
    let Some(mut rgb) = sample_to_rgb(sample.width, sample.height, sample.dxgi_format, sample.bytes_per_pixel, &sample.pixels) else {
        return;
    };
    let scale = if frame_h > 1200 { 1080.0 / frame_h as f64 } else { 1.0 };
    if scale < 1.0 {
        let nw = ((rgb.w as f64 * scale).round() as usize).max(1);
        let nh = ((rgb.h as f64 * scale).round() as usize).max(1);
        rgb = rgb.resize_smooth(nw, nh);
    }
    let gray = rgb.to_gray();
    let det_scale_default = if frame_h as f64 * scale >= 1000.0 { 0.6 } else { 1.0 };
    let det_scale = std::env::var("OVIORA_OCR_DET_SCALE")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|&v| (0.3..=1.0).contains(&v))
        .unwrap_or(det_scale_default);

    let region_tol = (frame_w as f64 * 0.08).min((crop.w as f64 * 0.15).max(frame_w as f64 * 0.03));
    let center_x = crop.w as f64 * scale * 0.5;
    let center_tol = region_tol * scale;

    let full_rect = PixelRect::new(0, 0, gray.w as i32, gray.h as i32);
    let band_rect = if p.centered_only {
        let half = (center_tol + frame_w as f64 * 0.06 * scale).ceil() as i32;
        let b = PixelRect::new(center_x as i32 - half, 0, 2 * half, gray.h as i32).intersect(full_rect);
        if b.w < 8 { full_rect } else { b }
    } else {
        full_rect
    };
    let band_gray = if band_rect == full_rect { gray.clone() } else { gray.crop(band_rect) };
    let now = now_ms();

    // Band gray diff check
    if let Some(prev) = prev_gray.as_ref() {
        if prev.w == band_gray.w && prev.h == band_gray.h {
            let mut diff = 0usize;
            for y in (0..band_gray.h).step_by(2) {
                let a = &band_gray.data[y * band_gray.w..(y + 1) * band_gray.w];
                let b = &prev.data[y * prev.w..(y + 1) * prev.w];
                for x in (0..band_gray.w).step_by(2) {
                    if (a[x] as i32 - b[x] as i32).abs() > 40 {
                        diff += 1;
                    }
                }
            }
            let max_reuse_ms = if last.as_ref().is_some_and(|l| !l.text.is_empty()) { 450 } else { 2000 };
            if diff < band_gray.w * band_gray.h / 4 / 400 && now - *last_read_ms < max_reuse_ms {
                if let Some(l) = last.as_ref() {
                    emit_ocr(OcrOutput {
                        text: l.text.clone(),
                        frame_w,
                        frame_h,
                        box_norm: l.box_norm,
                        lines: l.lines,
                        rows: l.rows.clone(),
                        sample_ms: captured_ms,
                        score: l.score,
                        fresh: false,
                    });
                }
                return;
            }
        }
    }
    *prev_gray = Some(band_gray.clone());
    *last_read_ms = now;

    let area = band_gray.w * band_gray.h;
    let mut debug_log = String::new();
    let mut remember = |text: String, box_norm: NormRect, lines: i32, rows: Vec<Row>, score: f64| {
        *last = Some(LastRead {
            text: text.clone(),
            box_norm,
            lines,
            rows: rows.clone(),
            score,
        });
        emit_ocr(OcrOutput {
            text,
            frame_w,
            frame_h,
            box_norm,
            lines,
            rows,
            sample_ms: captured_ms,
            score,
            fresh: true,
        });
    };

    if p.require_outline {
        let pixels = count_text_pixels(&band_gray, p.threshold, true);
        if p.debug_dump {
            debug_log.push_str(&format!("[kapi] kenarlikli piksel={pixels} esik={}\n", area / 2000));
        }
        if pixels < area / 2000 {
            if p.debug_dump {
                dump_debug(&rgb, &(debug_log + "SONUC: (kenarlikli yazi yok)"));
            }
            remember(String::new(), NormRect::default(), 0, Vec::new(), 0.0);
            return;
        }
    }

    let t0 = Instant::now();
    let (text, box_img, lines, rows_img, score) =
        run_paddle(&rgb, p, ocr, det_scale, center_x, center_tol, &mut debug_log);
    if p.debug_dump {
        debug_log.push_str(&format!(
            "SONUC ({} ms): {text}",
            t0.elapsed().as_millis()
        ));
        dump_debug(&rgb, &debug_log);
    }

    let map_box = |b: PixelRect| -> NormRect {
        if text.is_empty() || !b.is_valid() || frame_w == 0 || frame_h == 0 {
            return NormRect::default();
        }
        NormRect::new(
            (crop.x as f64 + b.x as f64 / scale) / frame_w as f64,
            (crop.y as f64 + b.y as f64 / scale) / frame_h as f64,
            (b.w as f64 / scale) / frame_w as f64,
            (b.h as f64 / scale) / frame_h as f64,
        )
    };
    let rows_norm: Vec<Row> =
        rows_img.into_iter().map(|(text, b)| Row { text, area: map_box(b) }).collect();
    let box_norm = map_box(box_img);
    let final_score = if text.is_empty() { 0.0 } else { score };
    remember(text, box_norm, lines, rows_norm, final_score);
}

struct CandidateRow {
    text: String,
    box_px: PixelRect,
    letters: i32,
    score: f64,
}

fn run_paddle(
    rgb: &RgbImage,
    p: &WorkerParams,
    ocr: &mut PaddleOcr,
    det_scale: f64,
    center_x: f64,
    center_tol: f64,
    debug: &mut String,
) -> (String, PixelRect, i32, Vec<(String, PixelRect)>, f64) {
    let detected = ocr.detect(rgb, det_scale);
    let mut row_boxes_det: Vec<PixelRect> = Vec::new();
    let mut row_of: Vec<usize> = Vec::with_capacity(detected.len());
    for &b in &detected {
        let mut found = None;
        for (r, rb) in row_boxes_det.iter_mut().enumerate() {
            let tol = rb.h.min(b.h) as f64 * 0.5;
            if (rb.center_y() - b.center_y()).abs() <= tol {
                *rb = rb.union(b);
                found = Some(r);
                break;
            }
        }
        if let Some(r) = found {
            row_of.push(r);
        } else {
            row_of.push(row_boxes_det.len());
            row_boxes_det.push(b);
        }
    }

    let mut raw: Vec<OcrLine> = Vec::new();
    for (i, &b) in detected.iter().enumerate() {
        let row = row_boxes_det[row_of[i]];
        if p.centered_only && (row.center_x() - center_x).abs() > center_tol {
            if p.debug_dump {
                debug.push_str(&format!(
                    "  ortada olmayan satir okunmadi: {},{} {}x{}\n",
                    row.x, row.y, row.w, row.h
                ));
            }
            continue;
        }
        let (line, _) = ocr.recognize(rgb, b);
        if !line.text.is_empty() {
            raw.push(line);
        }
    }
    raw.sort_by(|a, b| a.box_px.center_y().total_cmp(&b.box_px.center_y()));

    struct Row {
        parts: Vec<OcrLine>,
        box_px: PixelRect,
    }
    let mut rows: Vec<Row> = Vec::new();
    for l in raw {
        let mut merged = false;
        for row in &mut rows {
            let tol = row.box_px.h.min(l.box_px.h) as f64 * 0.5;
            if (row.box_px.center_y() - l.box_px.center_y()).abs() <= tol {
                row.box_px = row.box_px.union(l.box_px);
                row.parts.push(l.clone());
                merged = true;
                break;
            }
        }
        if !merged {
            let b = l.box_px;
            rows.push(Row { parts: vec![l], box_px: b });
        }
    }

    let mut candidates: Vec<CandidateRow> = Vec::new();
    for mut row in rows {
        row.parts.sort_by_key(|l| l.box_px.x);
        let mut words = Vec::with_capacity(row.parts.len());
        let (mut score_sum, mut weight, mut letters) = (0.0f64, 0usize, 0i32);
        for part in &row.parts {
            words.push(part.text.as_str());
            let len = part.text.encode_utf16().count();
            score_sum += part.score as f64 * len as f64;
            weight += len;
            letters += part.text.chars().filter(|c| c.is_alphabetic()).count() as i32;
        }
        let line_text = words.join(" ");
        let score = if weight > 0 { score_sum / weight as f64 } else { 0.0 };
        let confident = score >= 0.80 && letters >= 3;
        let centered = !p.centered_only || (row.box_px.center_x() - center_x).abs() <= center_tol;
        let noise = if confident && centered { row_noise(&line_text) } else { String::new() };
        if p.debug_dump {
            let ok = confident && centered && noise.is_empty();
            debug.push_str(&format!(
                "  satir guven={} ortali={} kabul={}{}: {}\n",
                (score * 100.0) as i32,
                i32::from(centered),
                i32::from(ok),
                if noise.is_empty() { String::new() } else { format!(" ({noise})") },
                line_text
            ));
        }
        if confident && centered && noise.is_empty() {
            let trim = row.box_px.h * 15 / 100;
            candidates.push(CandidateRow {
                text: line_text,
                box_px: row.box_px.adjusted(0, trim, 0, -trim),
                letters,
                score,
            });
        }
    }

    let heights: Vec<i32> = candidates.iter().map(|c| c.box_px.h).collect();
    let letters: Vec<i32> = candidates.iter().map(|c| c.letters).collect();
    let keep = height_keep(&heights, &letters);
    let mut kept = Vec::new();
    let mut text_box = PixelRect::default();
    let mut kept_boxes = Vec::new();
    let mut lowest = 1.0f64;
    for (c, k) in candidates.into_iter().zip(keep.into_iter()) {
        if !k {
            continue;
        }
        lowest = lowest.min(c.score);
        text_box = text_box.union(c.box_px);
        kept_boxes.push((c.text.clone(), c.box_px));
        kept.push(c.text);
    }
    let text = clean_ocr_text(&kept.join(" "));
    if text.is_empty() {
        return (String::new(), PixelRect::default(), 0, Vec::new(), 0.0);
    }
    let reason = text_reason(&text);
    if !reason.is_empty() {
        if p.debug_dump {
            debug.push_str(&format!("  altyaziya benzemiyor ({reason}): {text}\n"));
        }
        return (String::new(), PixelRect::default(), 0, Vec::new(), 0.0);
    }
    (text, text_box, kept.len() as i32, kept_boxes, lowest)
}

fn dump_debug(rgb: &RgbImage, log: &str) {
    let dir = exe_dir().join("logs").join("altyazi");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(file) = std::fs::File::create(dir.join("1_bolge.png")) {
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), rgb.w as u32, rgb.h as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        if let Ok(mut w) = enc.write_header() {
            let _ = w.write_image_data(&rgb.data);
        }
    }
    let log_path = dir.join("ocr_log.txt");
    if std::fs::metadata(&log_path).is_ok_and(|m| m.len() > 2 * 1024 * 1024) {
        let _ = std::fs::remove_file(&log_path);
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = writeln!(f, "=== {}\n{}\n", now_ms(), log);
    }
}

/// Premultiplied BGRA alpha blend of the subtitle overlay onto a captured BGRX image (`shot::Image`).
pub fn composite_premul_bgra(base: &mut crate::shot::Image, ov_w: usize, ov_h: usize, ov_bgra: &[u8], dx: i32, dy: i32) {
    for y in 0..ov_h as i32 {
        let by = y + dy;
        if by < 0 || by >= base.h as i32 {
            continue;
        }
        for x in 0..ov_w as i32 {
            let bx = x + dx;
            if bx < 0 || bx >= base.w as i32 {
                continue;
            }
            let s = (y as usize * ov_w + x as usize) * 4;
            let a = ov_bgra[s + 3] as u32;
            if a == 0 {
                continue;
            }
            let d = (by as usize * base.w + bx as usize) * 4;
            let inv = 255 - a;
            for c in 0..3 {
                // Source is premultiplied BGRA: out = src + dst * (1 - a)
                let v = (ov_bgra[s + c] as u32 + (base.bgra[d + c] as u32 * inv) / 255).min(255);
                base.bgra[d + c] = v as u8;
            }
        }
    }
}
