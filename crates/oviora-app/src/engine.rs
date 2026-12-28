// Safe wrapper over the C++ video engine's C ABI (include/oviora/engine/oviora_engine_c.h, static library
// oviora_engine_c linked by cmake/OvioraRustApp.cmake). All `unsafe` of the engine lives in this file.
//
// Two handles:
//   * `Engine` - owned by the UI thread (create/destroy/bounds/visibility move or destroy a window there);
//   * `EngineHandle` - Send + Sync, cheap to clone, for everything else (sources, stream push from the PS5
//     receive threads, stats, settings). After the `Engine` is dropped every handle call returns
//     `EngineError::Destroyed` instead of touching freed memory.
// Engine callbacks arrive on engine threads as `Event`s through the sink given to `Engine::create`; the sink must
// be quick and marshal to the UI thread itself (slint::invoke_from_event_loop).
// The stream push / link / settings API is here for the Rust PS5 session (oviora-proto) before it is wired up
#![allow(dead_code)]

use std::ffi::{CString, c_char, c_void};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, RwLock};

mod ffi {
    use std::ffi::{c_char, c_void};

    pub enum OvioraEngine {}

    #[repr(C)]
    #[derive(Clone, Copy, Default, Debug)]
    pub struct OvioraEngineStats {
        pub struct_size: u32,
        pub transport: i32,
        pub session_id: u64,
        pub running: u8,
        pub failed: u8,
        pub gpu_failed: u8,
        pub image: u8,
        pub remote_play: u8,
        pub applying: u8,
        pub audio_available: u8,
        pub muted: u8,
        pub nr_active: u8,
        pub sr_active: u8,
        pub fg_active: u8,
        pub video_hdr_active: u8,
        pub source_hdr: u8,
        pub remote_link_ready: u8,
        pub remote_recovering: u8,
        pub reserved0: u8,
        pub volume: f32,
        pub source_width: u32,
        pub source_height: u32,
        pub source_display_aspect: f64,
        pub output_width: u32,
        pub output_height: u32,
        pub position_s: f64,
        pub duration_s: f64,
        pub source_fps: f64,
        pub present_fps: f64,
        pub present_low1_fps: f64,
        pub nominal_source_fps: f64,
        pub late_ms: f64,
        pub late_p95_ms: f64,
        pub frames: u64,
        pub generated: u64,
        pub vram_usage_mib: u64,
        pub vram_budget_mib: u64,
        pub remote_state: i32,
        pub remote_reconnect_attempts: u32,
        pub remote_received_fps: f64,
        pub remote_decoded_fps: f64,
        pub remote_received: u64,
        pub remote_decoded: u64,
        pub remote_dropped: u64,
        pub remote_skipped: u64,
        pub remote_packet_loss: f64,
        pub remote_mbps: f64,
        pub remote_rtt_ms: f64,
        pub decode_mean_ms: f64,
        pub decode_p95_ms: f64,
        pub remote_hardware_decode: u8,
        pub reserved1: [u8; 3],
        pub display_vrr: u32,
        pub display_refresh_hz: f64,
        pub fg_multi_frame_max: u32,
        pub display_fg_suggestion: u32,
    }

    // altyazi: CPU copy of a region of the processed frame (oviora_engine_c.h OvioraEngineRegionSample)
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct OvioraEngineRegionSample {
        pub serial: u64,
        pub frame_width: u32,
        pub frame_height: u32,
        pub x: u32,
        pub y: u32,
        pub width: u32,
        pub height: u32,
        pub dxgi_format: u32,
        pub bytes_per_pixel: u32,
        pub captured_ms: i64,
        pub pixels: *const u8,
        pub size: usize,
    }

    #[repr(C)]
    pub struct OvioraEngineCallbacks {
        pub struct_size: u32,
        pub user: *mut c_void,
        pub on_state: Option<unsafe extern "C" fn(*mut c_void, u64, i32, i32, *const c_char)>,
        pub on_stats: Option<unsafe extern "C" fn(*mut c_void, *const OvioraEngineStats)>,
        pub on_frame_saved: Option<unsafe extern "C" fn(*mut c_void, *const c_char)>,
        pub on_poster: Option<unsafe extern "C" fn(*mut c_void, u64, *const u8, u32, u32)>,
        // altyazi: subtitle region tap callback
        pub on_subtitle_sample: Option<unsafe extern "C" fn(*mut c_void, *const OvioraEngineRegionSample)>,
        pub on_backdrop_sample: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
        pub on_stream_idr_request: Option<unsafe extern "C" fn(*mut c_void)>,
    }

    #[repr(C)]
    pub struct OvioraEngineGlobalInit {
        pub struct_size: u32,
        pub log_path_utf8: *const c_char,
        pub console_log: i32,
        pub crash_dump_dir_utf8: *const c_char,
    }

    #[repr(C)]
    pub struct OvioraEngineCreateInfo {
        pub struct_size: u32,
        pub parent_hwnd: *mut c_void,
        pub x: i32,
        pub y: i32,
        pub width: i32,
        pub height: i32,
        pub data_dir_utf8: *const c_char,
        pub stats_interval_ms: u32,
        pub callbacks: OvioraEngineCallbacks,
    }

    #[repr(C)]
    pub struct OvioraEngineStreamDesc {
        pub struct_size: u32,
        pub codec: i32,
        pub width: u32,
        pub height: u32,
        pub fps: u32,
        pub bitrate_kbps: u32,
        pub decode: i32,
        pub smoothing: u8,
        pub high_quality_sampling: u8,
        pub reserved: [u8; 2],
    }

    #[repr(C)]
    pub struct OvioraEngineLink {
        pub struct_size: u32,
        pub ready: u8,
        pub microphone_on: u8,
        pub reserved: [u8; 2],
        pub packet_loss: f64,
        pub measured_mbps: f64,
        pub rtt_ms: f64,
    }

    // The x64 MSVC layouts of oviora_engine_c.h (measured with cl: sizeof / offsetof)
    const _: () = {
        use std::mem::{offset_of, size_of};
        assert!(size_of::<OvioraEngineStats>() == 280);
        assert!(offset_of!(OvioraEngineStats, frames) == 128);
        assert!(offset_of!(OvioraEngineStats, display_fg_suggestion) == 276);
        assert!(size_of::<OvioraEngineCallbacks>() == 72);
        assert!(size_of::<OvioraEngineGlobalInit>() == 32);
        assert!(size_of::<OvioraEngineCreateInfo>() == 120);
        assert!(size_of::<OvioraEngineStreamDesc>() == 32);
        assert!(size_of::<OvioraEngineLink>() == 32);
        // altyazi: OvioraEngineRegionSample layout on x64 MSVC
        assert!(size_of::<OvioraEngineRegionSample>() == 64);
        assert!(offset_of!(OvioraEngineRegionSample, captured_ms) == 40);
        assert!(offset_of!(OvioraEngineRegionSample, pixels) == 48);
        assert!(offset_of!(OvioraEngineRegionSample, size) == 56);
    };

    unsafe extern "C" {
        pub fn oviora_engine_abi_version() -> u32;
        pub fn oviora_engine_global_init(init: *const OvioraEngineGlobalInit) -> i32;
        pub fn oviora_engine_child_main() -> i32;
        pub fn oviora_engine_create(info: *const OvioraEngineCreateInfo) -> *mut OvioraEngine;
        pub fn oviora_engine_destroy(engine: *mut OvioraEngine);
        pub fn oviora_engine_video_hwnd(engine: *mut OvioraEngine) -> *mut c_void;
        pub fn oviora_engine_set_bounds(engine: *mut OvioraEngine, x: i32, y: i32, w: i32, h: i32) -> i32;
        pub fn oviora_engine_set_visible(engine: *mut OvioraEngine, visible: i32) -> i32;
        pub fn oviora_engine_set_fullscreen(engine: *mut OvioraEngine, fullscreen: i32) -> i32;
        pub fn oviora_engine_set_window_hint(engine: *mut OvioraEngine, hint: i32, value: u64) -> i32;
        pub fn oviora_engine_presentation_patch_json(engine: *mut OvioraEngine, json: *const c_char) -> i32;
        pub fn oviora_engine_open_file(engine: *mut OvioraEngine, path: *const c_char) -> i32;
        pub fn oviora_engine_open_stream(engine: *mut OvioraEngine, desc: *const OvioraEngineStreamDesc) -> i32;
        pub fn oviora_engine_close(engine: *mut OvioraEngine) -> i32;
        pub fn oviora_engine_stream_push_video(
            engine: *mut OvioraEngine,
            data: *const u8,
            size: usize,
            kind: i32,
            width: u32,
            height: u32,
            frames_lost: i32,
            flags: u32,
            wire_frame_index: u16,
        ) -> i32;
        pub fn oviora_engine_stream_push_audio(
            engine: *mut OvioraEngine,
            pcm: *const i16,
            frames: usize,
            channels: u32,
            rate: u32,
            flags: u32,
        ) -> i32;
        pub fn oviora_engine_stream_connected(engine: *mut OvioraEngine) -> i32;
        pub fn oviora_engine_stream_failed(engine: *mut OvioraEngine, code: i32) -> i32;
        pub fn oviora_engine_stream_set_link(engine: *mut OvioraEngine, link: *const OvioraEngineLink) -> i32;
        pub fn oviora_engine_pause(engine: *mut OvioraEngine, paused: i32) -> i32;
        pub fn oviora_engine_set_volume(engine: *mut OvioraEngine, gain: f32, muted: i32) -> i32;
        pub fn oviora_engine_set_ambient_bars(engine: *mut OvioraEngine, percent: i32, fade_only: i32) -> i32;
        pub fn oviora_engine_settings_patch_json(engine: *mut OvioraEngine, json: *const c_char) -> i32;
        pub fn oviora_engine_get_stats(engine: *mut OvioraEngine, stats: *mut OvioraEngineStats) -> i32;
        pub fn oviora_engine_snapshot_json(
            engine: *mut OvioraEngine,
            buffer: *mut c_char,
            capacity: usize,
            needed: *mut usize,
        ) -> i32;
        pub fn oviora_engine_frame_stats_json(
            engine: *mut OvioraEngine,
            buffer: *mut c_char,
            capacity: usize,
            needed: *mut usize,
        ) -> i32;
        pub fn oviora_engine_save_frame(engine: *mut OvioraEngine, path: *const c_char) -> i32;
        // pro: the Pro panel's readers and the preset library
        pub fn oviora_engine_settings_get_json(
            engine: *mut OvioraEngine,
            which: i32,
            buffer: *mut c_char,
            capacity: usize,
            needed: *mut usize,
        ) -> i32;
        // The Neural Rendering layers, and the picture settings kept between two runs
        pub fn oviora_engine_nr_layers_json(
            engine: *mut OvioraEngine,
            buffer: *mut c_char,
            capacity: usize,
            needed: *mut usize,
        ) -> i32;
        pub fn oviora_engine_nr_layer_patch_json(engine: *mut OvioraEngine, layer: u32, json: *const c_char) -> i32;
        pub fn oviora_engine_nr_layer_action(engine: *mut OvioraEngine, layer: u32, action: i32) -> i32;
        pub fn oviora_engine_session_load(engine: *mut OvioraEngine) -> i32;
        pub fn oviora_engine_session_save(engine: *mut OvioraEngine) -> i32;
        pub fn oviora_engine_presentation_get_json(
            engine: *mut OvioraEngine,
            buffer: *mut c_char,
            capacity: usize,
            needed: *mut usize,
        ) -> i32;
        pub fn oviora_engine_presets_json(
            engine: *mut OvioraEngine,
            buffer: *mut c_char,
            capacity: usize,
            needed: *mut usize,
        ) -> i32;
        pub fn oviora_engine_preset_apply(engine: *mut OvioraEngine, index: u32) -> i32;
        pub fn oviora_engine_preset_save(
            engine: *mut OvioraEngine,
            name: *const c_char,
            note: *const c_char,
            contents: u32,
            replace: i32,
        ) -> i32;
        pub fn oviora_engine_preset_erase(engine: *mut OvioraEngine, index: u32) -> i32;
        // ctrl-o: the picture's view (Görünüm: fit / fill and zoom / stretch)
        pub fn oviora_engine_set_view(engine: *mut OvioraEngine, view: *const OvioraEngineView) -> i32;
        // altyazi: current view, region tap and present-pass cover
        pub fn oviora_engine_get_view(engine: *mut OvioraEngine, view: *mut OvioraEngineView) -> i32;
        pub fn oviora_engine_backdrop_tap(engine: *mut OvioraEngine, enabled: i32, x: f32, y: f32, w: f32, h: f32, interval_ms: u32) -> i32;
        pub fn oviora_engine_subtitle_tap(
            engine: *mut OvioraEngine,
            enabled: i32,
            x: f32,
            y: f32,
            w: f32,
            h: f32,
            interval_ms: u32,
        ) -> i32;
        pub fn oviora_engine_set_subtitle_cover(engine: *mut OvioraEngine, rects: *const f32, count: i32) -> i32;
    }

    // ctrl-o: OvioraEngineView (x64 MSVC: 4 + 4 + 4 + 4 + 4, 4 padding, 8 = 32 bytes)
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct OvioraEngineView {
        pub struct_size: u32,
        pub zoom: f32,
        pub center_x: f32,
        pub center_y: f32,
        pub mode: i32,
        pub display_aspect: f64,
    }
    const _: () = assert!(std::mem::size_of::<OvioraEngineView>() == 32);
}

pub use ffi::OvioraEngineStats as Stats;

pub const ABI_VERSION: u32 = 1;

/// Transport states (OVIORA_ENGINE_TRANSPORT_*)
pub mod transport {
    pub const EMPTY: i32 = 0;
    pub const OPENING: i32 = 1;
    pub const PLAYING: i32 = 2;
    pub const PAUSED: i32 = 3;
    pub const ENDED: i32 = 4;
    pub const STOPPING: i32 = 5;
    pub const FAILED: i32 = 6;
}

/// Window hints for the presenter (OVIORA_ENGINE_HINT_*)
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub enum WindowHint {
    InteractiveMove = 0,
    DpiTransition = 1,
    ResizeDeferUntil = 2,
    FilmPixelRounding = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineError {
    InvalidArg,
    State,
    NotReady,
    Unsupported,
    Rejected,
    BufferTooSmall,
    Internal,
    Other(i32),
    /// The `Engine` was dropped; the handle outlived it
    Destroyed,
    /// A string argument held a NUL byte
    Nul,
}

impl EngineError {
    fn from_code(code: i32) -> Result<(), EngineError> {
        match code {
            0 => Ok(()),
            -1 => Err(Self::InvalidArg),
            -2 => Err(Self::State),
            -3 => Err(Self::NotReady),
            -4 => Err(Self::Unsupported),
            -5 => Err(Self::Rejected),
            -6 => Err(Self::BufferTooSmall),
            -7 => Err(Self::Internal),
            c => Err(Self::Other(c)),
        }
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl std::error::Error for EngineError {}

/// What the engine reports from its threads
#[derive(Clone, Debug)]
pub enum Event {
    State { session_id: u64, transport: i32, failed: bool, status: String },
    Stats(Box<Stats>),
    FrameSaved(String),
    /// altyazi: CPU copy of the requested subtitle region (notifier thread)
    SubtitleSample(RegionSample),
    /// The strip of the picture under the stream menu (notifier thread)
    BackdropSample(RegionSample),
    /// External stream: the decoder needs a keyframe (ask the console for an IDR); decoder thread
    IdrRequest,
}

// altyazi: owned copy of OvioraEngineRegionSample (pixels are only valid during the callback)
#[derive(Clone, Debug)]
pub struct RegionSample {
    pub serial: u64,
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

// altyazi: engine preview view snapshot (PreviewView)
#[derive(Clone, Copy, Debug)]
pub struct EngineView {
    pub zoom: f32,
    pub center_x: f32,
    pub center_y: f32,
    pub mode: i32,
    pub display_aspect: f64,
}

impl Default for EngineView {
    fn default() -> Self {
        Self { zoom: 1.0, center_x: 0.5, center_y: 0.5, mode: 0, display_aspect: 0.0 }
    }
}

pub type EventSink = Box<dyn Fn(Event) + Send + Sync + 'static>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264 = 0,
    H265 = 1,
    H265Hdr = 2,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decode {
    Auto = 0,
    Software = 1,
    Hardware = 2,
}

/// An external PS5 stream whose protocol session runs in Rust (960x540 / 1280x720 / 1920x1080, 30/60 fps,
/// 1000..100000 kbit/s - the engine validates it like its built-in session)
#[derive(Clone, Copy, Debug)]
pub struct StreamDesc {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub decode: Decode,
    pub smoothing: bool,
    pub high_quality_sampling: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleKind {
    /// SPS/PPS(/VPS) only
    CodecConfig = 0,
    /// One complete picture (may carry its parameter sets too)
    AccessUnit = 1,
}

pub const VIDEO_REFERENCE_RECOVERED: u32 = 0x1;
pub const VIDEO_WIRE_INDEX_VALID: u32 = 0x2;
pub const AUDIO_DISCONTINUITY: u32 = 0x1;

#[derive(Clone, Copy, Debug, Default)]
pub struct Link {
    pub ready: bool,
    pub microphone_on: bool,
    /// 0..1
    pub packet_loss: f64,
    pub measured_mbps: f64,
    /// -1 unknown
    pub rtt_ms: f64,
}

fn cstring(s: &str) -> Result<CString, EngineError> {
    CString::new(s).map_err(|_| EngineError::Nul)
}

fn text(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: the engine passes NUL-terminated UTF-8 valid for the callback's duration
    unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// Call first thing in main(): the engine re-runs this exe for helper processes (AMD HIP self-test, FG probe).
/// Some(code) = this process was such a helper; exit with the code.
pub fn child_main() -> Option<i32> {
    // SAFETY: no arguments; reads the process command line
    let code = unsafe { ffi::oviora_engine_child_main() };
    (code >= 0).then_some(code)
}

/// Once per process before the first `Engine::create` (later calls only change the log file)
pub fn global_init(log_path: Option<&str>, console_log: bool, crash_dump_dir: Option<&str>) -> Result<(), EngineError> {
    // SAFETY: no arguments
    let abi = unsafe { ffi::oviora_engine_abi_version() };
    if abi != ABI_VERSION {
        return Err(EngineError::Other(abi as i32));
    }
    let log = log_path.map(cstring).transpose()?;
    let dumps = crash_dump_dir.map(cstring).transpose()?;
    let init = ffi::OvioraEngineGlobalInit {
        struct_size: std::mem::size_of::<ffi::OvioraEngineGlobalInit>() as u32,
        log_path_utf8: log.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
        console_log: console_log as i32,
        crash_dump_dir_utf8: dumps.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
    };
    // SAFETY: the struct and its strings live through the call; the engine copies them
    EngineError::from_code(unsafe { ffi::oviora_engine_global_init(&init) })
}

// ---- callbacks: engine threads -> the sink. Never unwind into C++. ------------------------------------------

fn deliver(user: *mut c_void, event: impl FnOnce() -> Event) {
    if user.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `user` is the Box<EventSink> owned by Engine, freed only after oviora_engine_destroy returned
        // (after which no callback runs)
        let sink = unsafe { &*(user as *const EventSink) };
        sink(event());
    }));
}

unsafe extern "C" fn on_state(user: *mut c_void, session_id: u64, transport: i32, failed: i32, status: *const c_char) {
    deliver(user, || Event::State { session_id, transport, failed: failed != 0, status: text(status) });
}

unsafe extern "C" fn on_stats(user: *mut c_void, stats: *const ffi::OvioraEngineStats) {
    if stats.is_null() {
        return;
    }
    deliver(user, || {
        // Copy only the prefix both sides know (a newer engine may append fields)
        let mut out = Stats::default();
        // SAFETY: the engine's struct is valid for the callback and at least struct_size bytes long
        unsafe {
            let n = ((*stats).struct_size as usize).min(std::mem::size_of::<Stats>());
            std::ptr::copy_nonoverlapping(stats as *const u8, &mut out as *mut Stats as *mut u8, n);
        }
        Event::Stats(Box::new(out))
    });
}

unsafe extern "C" fn on_frame_saved(user: *mut c_void, path: *const c_char) {
    deliver(user, || Event::FrameSaved(text(path)));
}

unsafe extern "C" fn on_idr(user: *mut c_void) {
    deliver(user, || Event::IdrRequest);
}

// altyazi: copies the region pixels out before returning from the engine's notifier thread
unsafe extern "C" fn on_subtitle_sample(user: *mut c_void, sample: *const ffi::OvioraEngineRegionSample) {
    if !sample.is_null() {
        // SAFETY: valid for this callback
        let s = unsafe { region_of(sample) };
        deliver(user, move || Event::SubtitleSample(s));
    }
}

unsafe extern "C" fn on_backdrop_sample(user: *mut c_void, sample: *const c_void) {
    if !sample.is_null() {
        // SAFETY: valid for this callback
        let s = unsafe { region_of(sample as *const ffi::OvioraEngineRegionSample) };
        deliver(user, move || Event::BackdropSample(s));
    }
}

/// # Safety
/// `sample` and its pixels are readable
unsafe fn region_of(sample: *const ffi::OvioraEngineRegionSample) -> RegionSample {
    // SAFETY: sample and its pixels slice are valid for the duration of this callback
    let s = unsafe { *sample };
    let pixels = if !s.pixels.is_null() && s.size > 0 {
        unsafe { std::slice::from_raw_parts(s.pixels, s.size) }.to_vec()
    } else {
        Vec::new()
    };
    RegionSample {
        serial: s.serial,
        frame_width: s.frame_width,
        frame_height: s.frame_height,
        x: s.x,
        y: s.y,
        width: s.width,
        height: s.height,
        dxgi_format: s.dxgi_format,
        bytes_per_pixel: s.bytes_per_pixel,
        captured_ms: s.captured_ms,
        pixels,
    }
}

// ---- the engine ----------------------------------------------------------------------------------------------

struct Inner {
    // null after destroy; readers hold the lock across a call so destroy waits for running calls
    raw: RwLock<usize>,
}

/// Send + Sync access for any thread (stream push, sources, stats)
#[derive(Clone)]
pub struct EngineHandle(Arc<Inner>);

/// The engine and its child window; lives on the UI thread that owns the parent window
pub struct Engine {
    handle: EngineHandle,
    video: isize,
    sink: *mut EventSink,
}

impl Engine {
    /// Creates the engine with its video child window inside `parent` (an HWND) at the given client rectangle.
    /// `data_dir`: presets/session folder (None: <exe>\runtime_local).
    pub fn create(
        parent: *mut c_void,
        rect: (i32, i32, i32, i32),
        data_dir: Option<&str>,
        stats_interval_ms: u32,
        sink: EventSink,
    ) -> Result<Engine, EngineError> {
        let data_dir = data_dir.map(cstring).transpose()?;
        let sink = Box::into_raw(Box::new(sink));
        let info = ffi::OvioraEngineCreateInfo {
            struct_size: std::mem::size_of::<ffi::OvioraEngineCreateInfo>() as u32,
            parent_hwnd: parent,
            x: rect.0,
            y: rect.1,
            width: rect.2.max(1),
            height: rect.3.max(1),
            data_dir_utf8: data_dir.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            stats_interval_ms,
            callbacks: ffi::OvioraEngineCallbacks {
                struct_size: std::mem::size_of::<ffi::OvioraEngineCallbacks>() as u32,
                user: sink as *mut c_void,
                on_state: Some(on_state),
                on_stats: Some(on_stats),
                on_frame_saved: Some(on_frame_saved),
                on_poster: None,
                on_subtitle_sample: Some(on_subtitle_sample),
                on_backdrop_sample: Some(on_backdrop_sample),
                on_stream_idr_request: Some(on_idr),
            },
        };
        // SAFETY: info and its strings live through the call; `sink` stays alive until after destroy
        let raw = unsafe { ffi::oviora_engine_create(&info) };
        if raw.is_null() {
            // SAFETY: the engine was not created, so no callback holds the sink
            drop(unsafe { Box::from_raw(sink) });
            return Err(EngineError::Internal);
        }
        // SAFETY: raw is a live engine
        let video = unsafe { ffi::oviora_engine_video_hwnd(raw) } as isize;
        Ok(Engine { handle: EngineHandle(Arc::new(Inner { raw: RwLock::new(raw as usize) })), video, sink })
    }

    pub fn handle(&self) -> EngineHandle {
        self.handle.clone()
    }

    /// The engine's child window (for a window region over Slint covers); never destroy or paint it
    pub fn video_hwnd(&self) -> *mut c_void {
        self.video as *mut c_void
    }

    fn raw(&self) -> *mut ffi::OvioraEngine {
        *self.handle.0.raw.read().unwrap_or_else(|e| e.into_inner()) as *mut ffi::OvioraEngine
    }

    /// Child rectangle in the parent's client pixels (UI thread)
    pub fn set_bounds(&self, x: i32, y: i32, w: i32, h: i32) -> Result<(), EngineError> {
        // SAFETY: the engine lives as long as self; called on the parent's thread
        EngineError::from_code(unsafe { ffi::oviora_engine_set_bounds(self.raw(), x, y, w.max(1), h.max(1)) })
    }

    pub fn set_visible(&self, visible: bool) -> Result<(), EngineError> {
        // SAFETY: as set_bounds
        EngineError::from_code(unsafe { ffi::oviora_engine_set_visible(self.raw(), visible as i32) })
    }
}

impl std::ops::Deref for Engine {
    type Target = EngineHandle;
    fn deref(&self) -> &EngineHandle {
        &self.handle
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        {
            let mut raw = self.handle.0.raw.write().unwrap_or_else(|e| e.into_inner());
            if *raw != 0 {
                // SAFETY: the only destroy; no handle call runs while the write lock is held
                unsafe { ffi::oviora_engine_destroy(*raw as *mut ffi::OvioraEngine) };
                *raw = 0;
            }
        }
        // SAFETY: no callback runs after destroy returned
        drop(unsafe { Box::from_raw(self.sink) });
    }
}

impl EngineHandle {
    fn call(&self, f: impl FnOnce(*mut ffi::OvioraEngine) -> i32) -> Result<(), EngineError> {
        let raw = self.0.raw.read().unwrap_or_else(|e| e.into_inner());
        if *raw == 0 {
            return Err(EngineError::Destroyed);
        }
        EngineError::from_code(f(*raw as *mut ffi::OvioraEngine))
    }

    /// Video file, PNG/JPEG image or URL; replaces the current source (progress through Event::State)
    pub fn open_file(&self, path: &str) -> Result<(), EngineError> {
        let path = cstring(path)?;
        // SAFETY: live engine (read lock held), string valid through the call
        self.call(|e| unsafe { ffi::oviora_engine_open_file(e, path.as_ptr()) })
    }

    /// Opens an external PS5 stream; then push media until close/another open
    pub fn open_stream(&self, desc: &StreamDesc) -> Result<(), EngineError> {
        let d = ffi::OvioraEngineStreamDesc {
            struct_size: std::mem::size_of::<ffi::OvioraEngineStreamDesc>() as u32,
            codec: desc.codec as i32,
            width: desc.width,
            height: desc.height,
            fps: desc.fps,
            bitrate_kbps: desc.bitrate_kbps,
            decode: desc.decode as i32,
            smoothing: desc.smoothing as u8,
            high_quality_sampling: desc.high_quality_sampling as u8,
            reserved: [0; 2],
        };
        // SAFETY: live engine, struct valid through the call
        self.call(|e| unsafe { ffi::oviora_engine_open_stream(e, &d) })
    }

    pub fn close(&self) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_close(e) })
    }

    /// One Annex-B access unit (or codec config). `NotReady` = decoder not attached yet: keep the IDR and retry.
    #[allow(clippy::too_many_arguments)]
    pub fn push_video(
        &self,
        data: &[u8],
        kind: SampleKind,
        width: u32,
        height: u32,
        frames_lost: i32,
        flags: u32,
        wire_frame_index: u16,
    ) -> Result<(), EngineError> {
        // SAFETY: live engine; the engine copies `data` before returning
        self.call(|e| unsafe {
            ffi::oviora_engine_stream_push_video(
                e,
                data.as_ptr(),
                data.len(),
                kind as i32,
                width,
                height,
                frames_lost,
                flags,
                wire_frame_index,
            )
        })
    }

    /// Interleaved 16-bit PCM, 48 kHz, 1 or 2 channels, at most 200 ms per call
    pub fn push_audio(&self, pcm: &[i16], channels: u32, rate: u32, flags: u32) -> Result<(), EngineError> {
        if channels == 0 || !pcm.len().is_multiple_of(channels as usize) {
            return Err(EngineError::InvalidArg);
        }
        let frames = pcm.len() / channels as usize;
        // SAFETY: live engine; pcm holds frames*channels samples, copied before returning
        self.call(|e| unsafe { ffi::oviora_engine_stream_push_audio(e, pcm.as_ptr(), frames, channels, rate, flags) })
    }

    pub fn stream_connected(&self) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_stream_connected(e) })
    }

    pub fn stream_failed(&self, code: i32) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_stream_failed(e, code) })
    }

    pub fn stream_set_link(&self, link: &Link) -> Result<(), EngineError> {
        let l = ffi::OvioraEngineLink {
            struct_size: std::mem::size_of::<ffi::OvioraEngineLink>() as u32,
            ready: link.ready as u8,
            microphone_on: link.microphone_on as u8,
            reserved: [0; 2],
            packet_loss: link.packet_loss,
            measured_mbps: link.measured_mbps,
            rtt_ms: link.rtt_ms,
        };
        // SAFETY: live engine, struct valid through the call
        self.call(|e| unsafe { ffi::oviora_engine_stream_set_link(e, &l) })
    }

    /// The host made its window fullscreen (pacing, memory protection)
    pub fn set_fullscreen(&self, fullscreen: bool) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_set_fullscreen(e, fullscreen as i32) })
    }

    pub fn set_window_hint(&self, hint: WindowHint, value: u64) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_set_window_hint(e, hint as i32, value) })
    }

    pub fn presentation_patch_json(&self, json: &str) -> Result<(), EngineError> {
        let json = cstring(json)?;
        // SAFETY: live engine, string valid through the call
        self.call(|e| unsafe { ffi::oviora_engine_presentation_patch_json(e, json.as_ptr()) })
    }

    pub fn settings_patch_json(&self, json: &str) -> Result<(), EngineError> {
        let json = cstring(json)?;
        // SAFETY: live engine, string valid through the call
        self.call(|e| unsafe { ffi::oviora_engine_settings_patch_json(e, json.as_ptr()) })
    }

    pub fn pause(&self, paused: bool) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_pause(e, paused as i32) })
    }

    pub fn set_volume(&self, gain: f32, muted: bool) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_set_volume(e, gain, muted as i32) })
    }

    /// Kenar ambiyansı: 0..100 % (0 black bars). The light spreads out of the picture and draws back; `fade_only`: it only
    /// gets brighter and darker
    pub fn set_ambient_bars(&self, percent: i32, fade_only: bool) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_set_ambient_bars(e, percent.clamp(0, 100), i32::from(fade_only)) })
    }

    /// Screenshot of the next presented frame (completion: Event::FrameSaved)
    pub fn save_frame(&self, path: &str) -> Result<(), EngineError> {
        let path = cstring(path)?;
        // SAFETY: live engine, string valid through the call
        self.call(|e| unsafe { ffi::oviora_engine_save_frame(e, path.as_ptr()) })
    }

    pub fn stats(&self) -> Result<Stats, EngineError> {
        let mut s = Stats { struct_size: std::mem::size_of::<Stats>() as u32, ..Default::default() };
        // SAFETY: live engine; the engine writes at most struct_size bytes
        self.call(|e| unsafe { ffi::oviora_engine_get_stats(e, &mut s) })?;
        Ok(s)
    }

    /// Status, warnings, audio tracks, codec/decode path ... as JSON
    pub fn snapshot_json(&self) -> Result<String, EngineError> {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let mut needed = 0usize;
            // SAFETY: live engine; the buffer is `capacity` bytes long
            let r = self.call(|e| unsafe {
                ffi::oviora_engine_snapshot_json(e, buf.as_mut_ptr() as *mut c_char, buf.len(), &mut needed)
            });
            match r {
                Err(EngineError::BufferTooSmall) if needed > buf.len() => buf.resize(needed, 0),
                Err(e) => return Err(e),
                Ok(()) => {
                    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                    return Ok(String::from_utf8_lossy(&buf[..end]).into_owned());
                }
            }
        }
    }
    // pro: the Pro panel's readers (pending settings, presentation) and the preset library in data_dir
    fn json_out(&self, f: impl Fn(*mut ffi::OvioraEngine, *mut c_char, usize, *mut usize) -> i32) -> Result<String, EngineError> {
        let mut buf = vec![0u8; 8 * 1024];
        loop {
            let mut needed = 0usize;
            let r = self.call(|e| f(e, buf.as_mut_ptr() as *mut c_char, buf.len(), &mut needed));
            match r {
                Err(EngineError::BufferTooSmall) if needed > buf.len() => buf.resize(needed, 0),
                Err(e) => return Err(e),
                Ok(()) => {
                    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                    return Ok(String::from_utf8_lossy(&buf[..end]).into_owned());
                }
            }
        }
    }

    /// OVIORA_ENGINE_SETTINGS_PENDING (0) / DESIRED (1) / APPLIED (2) as a flat JSON object
    pub fn settings_get_json(&self, which: i32) -> Result<String, EngineError> {
        // SAFETY: live engine; the buffer is `capacity` bytes long
        self.json_out(|e, b, c, n| unsafe { ffi::oviora_engine_settings_get_json(e, which, b, c, n) })
    }

    /// The statistics panel's numbers (stream, GPU stages, budget, GPU load); null = not measured
    pub fn frame_stats_json(&self) -> Result<String, EngineError> {
        // SAFETY: live engine; the buffer is `capacity` bytes long
        self.json_out(|e, b, c, n| unsafe { ffi::oviora_engine_frame_stats_json(e, b, c, n) })
    }

    /// The Neural Rendering layers (1..4) of the pending settings: a JSON array of flat objects
    pub fn nr_layers_json(&self) -> Result<String, EngineError> {
        // SAFETY: live engine; the buffer is `capacity` bytes long
        self.json_out(|e, b, c, n| unsafe { ffi::oviora_engine_nr_layers_json(e, b, c, n) })
    }

    pub fn nr_layer_patch_json(&self, layer: u32, json: &str) -> Result<(), EngineError> {
        let json = cstring(json)?;
        // SAFETY: live engine, string valid through the call
        self.call(|e| unsafe { ffi::oviora_engine_nr_layer_patch_json(e, layer, json.as_ptr()) })
    }

    /// `action`: OVIORA_ENGINE_NR_LAYER_*
    pub fn nr_layer_action(&self, layer: u32, action: i32) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_nr_layer_action(e, layer, action) })
    }

    /// The picture settings of the last run (`chain-session.v1` in the engine's data folder), then the default preset
    pub fn session_load(&self) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_session_load(e) })
    }

    pub fn session_save(&self) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_session_save(e) })
    }

    pub fn presentation_get_json(&self) -> Result<String, EngineError> {
        // SAFETY: live engine; the buffer is `capacity` bytes long
        self.json_out(|e, b, c, n| unsafe { ffi::oviora_engine_presentation_get_json(e, b, c, n) })
    }

    pub fn presets_json(&self) -> Result<String, EngineError> {
        // SAFETY: live engine; the buffer is `capacity` bytes long
        self.json_out(|e, b, c, n| unsafe { ffi::oviora_engine_presets_json(e, b, c, n) })
    }

    pub fn preset_apply(&self, index: u32) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_preset_apply(e, index) })
    }

    /// Saves the pending settings as a list preset; `contents` = OVIORA_ENGINE_PRESET_* mask
    pub fn preset_save(&self, name: &str, note: &str, contents: u32, replace: bool) -> Result<(), EngineError> {
        let (name, note) = (cstring(name)?, cstring(note)?);
        // SAFETY: live engine, strings valid through the call
        self.call(|e| unsafe { ffi::oviora_engine_preset_save(e, name.as_ptr(), note.as_ptr(), contents, replace as i32) })
    }

    pub fn preset_erase(&self, index: u32) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_preset_erase(e, index) })
    }

    // ctrl-o: View.cpp applyAspect: mode 0 fit, 2 fill (zoom 1..5), 3 stretch; centred; display_aspect 0 keeps the source's
    pub fn set_view(&self, mode: i32, zoom: f32, display_aspect: f64) -> Result<(), EngineError> {
        let v = ffi::OvioraEngineView {
            struct_size: std::mem::size_of::<ffi::OvioraEngineView>() as u32,
            zoom,
            center_x: 0.5,
            center_y: 0.5,
            mode,
            display_aspect,
        };
        // SAFETY: live engine; the struct lives through the call
        self.call(|e| unsafe { ffi::oviora_engine_set_view(e, &v) })
    }

    // altyazi: current preview view for overlay & region mapping
    pub fn get_view(&self) -> Result<EngineView, EngineError> {
        let mut v = ffi::OvioraEngineView {
            struct_size: std::mem::size_of::<ffi::OvioraEngineView>() as u32,
            zoom: 1.0,
            center_x: 0.5,
            center_y: 0.5,
            mode: 0,
            display_aspect: 0.0,
        };
        // SAFETY: live engine; the struct lives through the call
        self.call(|e| unsafe { ffi::oviora_engine_get_view(e, &mut v) })?;
        Ok(EngineView {
            zoom: v.zoom,
            center_x: v.center_x,
            center_y: v.center_y,
            mode: v.mode,
            display_aspect: v.display_aspect,
        })
    }

    // altyazi: normalized (0..1) region copy tap into on_subtitle_sample
    pub fn subtitle_tap(&self, enabled: bool, x: f32, y: f32, w: f32, h: f32, interval_ms: u32) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_subtitle_tap(e, enabled as i32, x, y, w, h, interval_ms) })
    }

    /// The strip under the stream menu, copied every `interval_ms` into Event::BackdropSample
    pub fn backdrop_tap(&self, enabled: bool, x: f32, y: f32, w: f32, h: f32, interval_ms: u32) -> Result<(), EngineError> {
        // SAFETY: live engine
        self.call(|e| unsafe { ffi::oviora_engine_backdrop_tap(e, enabled as i32, x, y, w, h, interval_ms) })
    }

    // altyazi: up to 4 normalized frame rows [x0, y0, x1, y1] the present pass fills from surrounding picture
    pub fn set_subtitle_cover(&self, rects: &[[f32; 4]]) -> Result<(), EngineError> {
        let count = rects.len().min(4);
        let mut flat = [0.0f32; 16];
        for (i, r) in rects.iter().take(count).enumerate() {
            flat[i * 4..i * 4 + 4].copy_from_slice(r);
        }
        // SAFETY: live engine; flat has 16 floats (>= count * 4)
        self.call(|e| unsafe { ffi::oviora_engine_set_subtitle_cover(e, flat.as_ptr(), count as i32) })
    }
}
