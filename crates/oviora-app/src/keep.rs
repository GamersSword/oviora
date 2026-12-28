//! The picture settings between two runs, as the C++ app keeps them (QmlPlayerBridge.cpp): the effect chain in the
//! engine's own `chain-session.v1`, the settings outside the chain in the preferences file under its names.
//! `load` right after the engine started, `touch` after every change the user made, `flush` before it ends.
use std::cell::{Cell, RefCell};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::engine::EngineHandle;
use crate::settings::{component_installed, set_value, value};

/// Engine setting -> preference
const SETTINGS: [(&str, &str); 10] = [
    ("audio_sync", "audioSync"),
    ("audio_offset_ms", "audioOffsetMs"),
    ("fg_motion_refine", "edgeAegis"),
    ("dlssg_lite", "dlssgPerformance"),
    ("vfg_auto_regulate", "vfgAutoRegulate"),
    ("content_rate", "contentRate"),
    ("nr_hold_strength", "nrHoldStrength"),
    ("nr_hold_tolerance", "nrHoldTolerance"),
    ("nr_reuse", "nrReuse"),
    ("force_sdr_preview", "captureForceSdr"),
];
/// Engine presentation -> field of the "presentation" preference
const PRESENTATION: [(&str, &str); 6] = [
    ("low_queue", "lowQueue"),
    ("nvidia_low_latency", "nvidiaLowLatency"),
    ("display_sync", "display"),
    ("output_rate", "outputRate"),
    ("custom_fps", "customFps"),
    ("variable_refresh", "vrr"),
];
const VFG: i64 = 4;

thread_local! {
    static ENGINE: RefCell<Option<EngineHandle>> = const { RefCell::new(None) };
    static TIMER: slint::Timer = slint::Timer::default();
    static DIRTY: Cell<bool> = const { Cell::new(false) };
}

fn object(text: Result<String, crate::engine::EngineError>) -> Map<String, Value> {
    match text.ok().and_then(|t| serde_json::from_str(&t).ok()) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}
fn number(v: Option<&Value>) -> i64 {
    v.and_then(|v| v.as_i64().or_else(|| v.as_bool().map(i64::from))).unwrap_or(0)
}

pub fn load(e: EngineHandle) {
    if let Err(err) = e.session_load() {
        eprintln!("keep: the last picture settings could not be read: {err}");
    }
    let mut patch = Map::new();
    for (key, pref) in SETTINGS {
        // A default preset brings its own cadence
        if let Some(v) = value(pref).filter(|_| key != "content_rate" || !default_preset(&e)) {
            patch.insert(key.into(), v);
        }
    }
    if !patch.is_empty() && e.settings_patch_json(&Value::Object(patch.clone()).to_string()).is_err() {
        // One value the engine refuses must not cost the others
        for (k, v) in patch {
            let _ = e.settings_patch_json(&json!({ k: v }).to_string());
        }
    }
    let mut p = Map::new();
    if let Some(Value::Object(saved)) = value("presentation") {
        for (key, field) in PRESENTATION {
            if let Some(v) = saved.get(field) {
                p.insert(key.into(), v.clone());
            }
        }
    }
    if let Some(v) = value("hdrFgCompatibility") {
        p.insert("hdr_fg_compatibility".into(), v);
    }
    if !p.is_empty()
        && let Err(err) = e.presentation_patch_json(&Value::Object(p).to_string())
    {
        eprintln!("keep: the last presentation settings were refused: {err}");
    }
    // An effect whose runtime is not there (any more) starts off instead of failing with the first picture
    let s = object(e.settings_get_json(0));
    let mut off = Map::new();
    if number(s.get("nr")) != 0 && !component_installed("dlssnr") {
        off.insert("nr".into(), json!(false));
    }
    if number(s.get("multiplier")) > 1 && number(s.get("frame_generation_backend")) == VFG && !component_installed("vfg") {
        off.insert("multiplier".into(), json!(1));
    }
    if !off.is_empty() {
        let _ = e.settings_patch_json(&Value::Object(off).to_string());
    }
    ENGINE.with(|h| *h.borrow_mut() = Some(e));
}

fn default_preset(e: &EngineHandle) -> bool {
    let list = e.presets_json().ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    list.as_ref().and_then(Value::as_array).is_some_and(|l| l.iter().any(|p| p.get("default") == Some(&Value::Bool(true))))
}

/// The user changed something: written once the hand rests
pub fn touch() {
    DIRTY.with(|d| d.set(true));
    TIMER.with(|t| t.start(slint::TimerMode::SingleShot, Duration::from_secs(1), flush));
}

pub fn flush() {
    if !DIRTY.with(|d| d.replace(false)) || std::env::args().any(|a| a == "--read-only") {
        return;
    }
    let Some(e) = ENGINE.with(|h| h.borrow().clone()) else { return };
    if let Err(err) = e.session_save() {
        eprintln!("keep: the picture settings could not be written: {err}");
    }
    let (s, p) = (object(e.settings_get_json(0)), object(e.presentation_get_json()));
    if s.is_empty() || p.is_empty() {
        return;
    }
    for (key, pref) in SETTINGS {
        if let Some(v) = s.get(key) {
            set_value(pref, v.clone());
        }
    }
    let map: Map<String, Value> = PRESENTATION.iter().filter_map(|(k, f)| p.get(*k).map(|v| (f.to_string(), v.clone()))).collect();
    set_value("presentation", Value::Object(map));
    // The switch of Görüntü › Dikey eşitleme shows the same choice
    if let Some(v) = p.get("display_sync") {
        set_value("displaySync", v.clone());
    }
    if let Some(v) = p.get("hdr_fg_compatibility") {
        set_value("hdrFgCompatibility", v.clone());
    }
}
