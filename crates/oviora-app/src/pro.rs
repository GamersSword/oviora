//! The Pro panel (ui/pro.slint, port of qml/Oviora/ProPage.qml and its panels): reads the engine's pending
//! settings, presentation and snapshot JSON, builds the panel's cards and rows from them, and turns every edit
//! into a settings / presentation patch (`oviora_engine_settings_patch_json` / `..._presentation_patch_json`).
//! Presets are the engine's own library (`presets.v1` in the engine's data folder, which the app creates as
//! `<exe>\runtime_local`), saved and applied through the engine so the file format is the C++ one.
//! Without the engine (the GDI test build) the panel edits an in-memory copy of the engine defaults.
//!
//! The Neural Rendering layers (NrLayerEditor.qml) are one card each, edited through `oviora_engine_nr_layer_*`.
//!
//! What the engine's C ABI does not carry yet (colour wheels / curves / mixer / LUT file, protection masks,
//! HDR brightness curve) is not offered here.
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use serde_json::{Map, Value, json};
use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::i18n;
use crate::{ProCard, ProPreset, ProRow, ProState};

#[cfg(feature = "engine")]
pub type EngineLookup = Rc<dyn Fn() -> Option<crate::engine::EngineHandle>>;

// OVIORA_ENGINE_PRESET_* (oviora_engine_c.h)
const PRESET_CHAIN: u32 = 0x1;
const PRESET_COLOR: u32 = 0x2;
const PRESET_FG: u32 = 0x4;
const PRESET_AUDIO: u32 = 0x8;
const PRESET_FLOW: u32 = 0x10;

// SR algorithms of the list (Hardware.cpp srBackendChoices): DLSS SR, the three RTX Video SR families, FSR
const SR_ALGOS: [&str; 5] = ["DLSS SR", "RTX Video SR · Standart", "RTX Video SR · Yüksek bit hızı", "RTX Video SR · Yayın", "FSR 3.1"];
// SR targets in the order the panel offers them (SrStageEditor.qml) and their engine ids (pipeline::SrTarget)
const TARGET_LABELS: [&str; 6] = ["2K", "4K", "5K", "6K", "7K", "8K"];
const TARGET_IDS: [i64; 6] = [0, 1, 3, 4, 5, 2];
// Frame generation backends (FrameGeneration.cpp fgBackendChoices) and engine ids (FrameGenerationBackend)
const FG_LABELS: [&str; 6] = [
    "ANR FG (Çok düşük kalite) · Yerel deney",
    "DLSS Kare Üretimi",
    "Intel XeSS · deneysel",
    "FSR 3.1 · 2X",
    "FSR 4 ML · RX 9000 · deneysel",
    "NVIDIA VFG · RTX 30 (deneysel) / 40 / 50",
];
const FG_IDS: [i64; 6] = [5, 0, 1, 2, 3, 4];
const COLOR_KEYS: [&str; 13] = [
    "exposure", "contrast", "highlights", "shadows", "whites", "blacks", "texture", "clarity", "dehaze", "temperature", "tint",
    "vibrance", "saturation",
];

// The Neural Rendering layers (oviora_engine_c.h OVIORA_ENGINE_NR_LAYER_*)
const NR_CARDS: [&str; 4] = ["nr1", "nr2", "nr3", "nr4"];
const NR_ADD: i32 = 0;
const NR_COPY: i32 = 1;
const NR_REMOVE: i32 = 2;
const NR_RESET: i32 = 3;
const NR_AUTO_VALUES: i32 = 4;
const NR_CLEAR: i32 = 5;
// Internal resolutions and their engine ids (pipeline::NrSizePolicy); 100 + percent = the manual scale.
// The automatic size is never there for a stream, so it is not offered.
const NR_SIZES: [(&str, i64); 6] = [("480p", 2), ("720p", 3), ("900p", 4), ("1080p · varsayılan", 0), ("1440p", 5), ("Yerel", 1)];
/// key, label, hint, maximum, default
type NrValue = (&'static str, &'static str, &'static str, f64, f64);
const NR_CHANGE: [NrValue; 5] = [
    ("total", "Genel değişim gücü", "Genel çarpan · Dört değişim yönünün hepsini etkiler", 5.0, 1.0),
    ("darken", "Koyulaştırma değişimi", "Genel parlaklığı düşürmek yerine NR'nin getirdiği kararmayı artır.", 2.0, 1.0),
    ("brighten", "Parlaklık değişimi", "NR'nin getirdiği aydınlatmayı artır; 0 bu değişimi kaldırır.", 2.0, 1.0),
    ("color", "Renk değişimi", "NR'nin getirdiği renk değişimlerini artır; 0 bu değişimi kaldırır.", 2.0, 1.0),
    ("luminance", "Açıklık değişimi", "NR'nin getirdiği parlaklık değişimlerini artır; 0 bu değişimi kaldırır.", 2.0, 1.0),
];
const NR_CORRECTION: [NrValue; 9] = [
    ("correction.hue", "Ton koruması", "Kaynak tonunu korur; ton zaten eşleşiyorsa değişim azdır", 1.0, 1.0),
    ("correction.chroma", "Renk koruması", "Aşırı renk değişimlerini yumuşat; küçük değişimleri koru", 1.0, 0.75),
    ("correction.neutral", "Nötr renk koruması", "Beyaz duvarlarda, bulutlarda ve gri alanlarda eklenen renk tonunu bastır", 1.0, 0.0),
    ("correction.color_keep", "Kaynak renk koruma", "Kaynak ton ve doygunluğunu korur; 1 rengi tamamen korur", 1.0, 0.0),
    ("correction.luma_keep", "Açıklık koruma", "NR açıklık değişimlerini azalt; 1 kaynak açıklığını korur", 1.0, 0.0),
    ("correction.shadow", "Gölge koruma", "Gölgelerin daha da kararmasını azalt, parlak ayrıntıları koru", 1.0, 0.0),
    ("correction.highlight", "Parlak alan koruması", "Yalnızca beyaza patlayan değişimleri sıkıştır; parlak alanların kararmasını koru", 1.0, 1.0),
    ("correction.compression", "Yerel sıkıştırma", "Aşırı açıklık ve renk değişimlerini birlikte yumuşat", 1.0, 0.75),
    ("correction.stability", "Zamansal kararlılık", "Oynatma sırasında titremeyi azalt; duraklatılmış karede zamansal efektler görünmez", 1.0, 0.8),
];

/// One layer as the engine starts it (NrLayerSettings)
fn default_layer() -> Map<String, Value> {
    let v = json!({
        "enabled": false, "policy": 0, "temporal": false, "anti_flicker": 2, "intensity": 1.0, "tone": 1.0, "structure": 1.0,
        "skin": -1.0, "style": 0, "auto_mask": false, "ui_correction": false, "performance": true, "total": 1.0, "darken": 1.0,
        "brighten": 1.0, "color": 1.0, "luminance": 1.0, "correction.enabled": false, "correction.automatic": true,
        "correction.amount": 1.0, "correction.hue": 1.0, "correction.chroma": 0.75, "correction.neutral": 0.0,
        "correction.color_keep": 0.0, "correction.luma_keep": 0.0, "correction.shadow": 0.0, "correction.highlight": 1.0,
        "correction.compression": 0.75, "correction.stability": 0.8
    });
    v.as_object().cloned().unwrap_or_default()
}
fn nr_size_label(policy: i64) -> String {
    match NR_SIZES.iter().find(|(_, id)| *id == policy) {
        Some((label, _)) => i18n::tr(label),
        None if (125..=200).contains(&policy) => i18n::pct(policy - 100),
        None => i18n::tr("Otomatik (yüke göre)"),
    }
}
/// The buttons of a layer's card: its copy only where there is room (its removal is on the card's head)
fn nr_actions(count: usize) -> Vec<(&'static str, i32)> {
    let mut out = Vec::new();
    if count < NR_CARDS.len() {
        out.push(("Kopyala", NR_COPY));
    }
    out.push(("Sıfırla", NR_RESET));
    out
}

/// The engine's own defaults (EnhancementSettings / PresentationSettings), used without the engine and by
/// "Bu sayfayı sıfırla"
fn default_settings() -> Map<String, Value> {
    let v: Value = serde_json::from_str(
        r#"{
        "nr": false, "sr": false, "low_latency": false, "nr_runtime": 2, "nr_temporal": false, "nr_anti_flicker": 2,
        "nr_policy": 0, "nr_reuse": 0, "nr_hold_strength": 0.0, "nr_hold_tolerance": 0.02,
        "sr_target": 1, "video_sr_quality": 2, "dlss_sr_model": 0, "sr_prescale": 0, "sr_output": 0,
        "dual_sr_enabled": false, "dual_sr_target": 1, "dual_sr_quality": 2,
        "multiplier": 1, "frame_generation_backend": 0, "vfg_quality": 1, "fg_strict_admission": false,
        "fg_motion": 2, "sr_motion": 1, "nr_motion": 1, "fg_motion_refine": true, "dlssg_lite": false,
        "vfg_auto_regulate": false, "flow_quality": 1, "optical_flow_backend": 0, "amd_flow_half_resolution": false,
        "content_rate": 0, "audio_sync": 0, "audio_offset_ms": 0, "force_sdr_preview": false, "hdr_output_mode": 0,
        "video_hdr.enabled": false, "video_hdr.contrast": 125, "video_hdr.saturation": 75, "video_hdr.middle_gray": 44,
        "video_hdr.peak_nits": 1000, "anti_alias.enabled": false, "anti_alias.method": 1, "anti_alias.quality": 2,
        "color.enabled": false, "color.temperature": 0, "color.tint": 0, "color.exposure": 0, "color.contrast": 0,
        "color.highlights": 0, "color.shadows": 0, "color.whites": 0, "color.blacks": 0, "color.texture": 0,
        "color.clarity": 0, "color.dehaze": 0, "color.vibrance": 0, "color.saturation": 0, "color.black_white": false,
        "color.lut_strength": 100
    }"#,
    )
    .unwrap_or(Value::Null);
    v.as_object().cloned().unwrap_or_default()
}

fn default_presentation() -> Map<String, Value> {
    let v = json!({
        "low_queue": false, "display_sync": 2, "output_rate": 0, "custom_fps": 60.0, "fullscreen": false,
        "hdr_fg_compatibility": false, "variable_refresh": false, "nvidia_low_latency": false
    });
    v.as_object().cloned().unwrap_or_default()
}

fn num(m: &Map<String, Value>, key: &str) -> f64 {
    match m.get(key) {
        Some(Value::Bool(b)) => *b as i32 as f64,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        _ => 0.0,
    }
}
fn int(m: &Map<String, Value>, key: &str) -> i64 {
    num(m, key).round() as i64
}
fn flag(m: &Map<String, Value>, key: &str) -> bool {
    num(m, key) != 0.0
}

fn strings(items: &[&str]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(items.iter().map(|s| SharedString::from(i18n::tr(s))).collect::<Vec<_>>()))
}

fn row(kind: &str, key: &str, label: &str, hint: &str) -> ProRow {
    ProRow {
        kind: kind.into(),
        key: key.into(),
        label: i18n::tr(label).into(),
        hint: i18n::tr(hint).into(),
        options: ModelRc::default(),
        index: -1,
        value: 0.0,
        minimum: 0.0,
        maximum: 1.0,
        step: 1.0,
        default_value: 0.0,
        text: SharedString::default(),
        enabled: true,
    }
}
fn toggle(key: &str, label: &str, hint: &str, on: bool) -> ProRow {
    ProRow { value: on as i32 as f32, ..row("toggle", key, label, hint) }
}
fn seg(key: &str, label: &str, hint: &str, options: &[&str], index: i64) -> ProRow {
    // More than a row can show side by side: a list
    if options.len() * 3 + options.iter().map(|o| i18n::tr(o).chars().count()).sum::<usize>() > 48 {
        return select(key, label, hint, options, index);
    }
    ProRow { options: strings(options), index: index as i32, ..row("seg", key, label, hint) }
}
fn select(key: &str, label: &str, hint: &str, options: &[&str], index: i64) -> ProRow {
    ProRow { options: strings(options), index: index as i32, ..row("select", key, label, hint) }
}
#[allow(clippy::too_many_arguments)]
fn slider(key: &str, label: &str, hint: &str, value: f64, min: f64, max: f64, step: f64, default: f64, text: String) -> ProRow {
    ProRow {
        value: value as f32,
        minimum: min as f32,
        maximum: max as f32,
        step: step as f32,
        default_value: default as f32,
        text: text.into(),
        ..row("slider", key, label, hint)
    }
}
fn header(label: &str) -> ProRow {
    row("header", "", label, "")
}
fn note(label: &str) -> ProRow {
    row("note", "", label, "")
}
fn warn(label: &str) -> ProRow {
    row("warn", "", label, "")
}
fn disabled(mut r: ProRow, off: bool) -> ProRow {
    if off {
        r.enabled = false;
    }
    r
}

struct Card {
    id: &'static str,
    removable: bool,
    title: String,
    about: String,
    summary: String,
    switch: Option<bool>,
    hue: Color,
    rows: Vec<ProRow>,
}
fn card(id: &'static str, title: &str, about: &str, hue: u32) -> Card {
    Card {
        id,
        removable: false,
        title: i18n::tr(title),
        about: i18n::tr(about),
        summary: String::new(),
        switch: None,
        hue: Color::from_argb_encoded(0xFF00_0000 | hue),
        rows: Vec::new(),
    }
}

// RTX Video SR (Enhancement.cpp): standard 1..4, high bitrate 16..19, streaming 21 / 23
fn rtx_sr(q: i64) -> bool {
    (1..=4).contains(&q) || (16..=19).contains(&q) || q == 21 || q == 23
}
fn sr_algo_index(q: i64) -> i64 {
    match q {
        0 => 0,
        1..=4 => 1,
        16..=19 => 2,
        21 | 23 => 3,
        5 => 4,
        _ => -1,
    }
}
fn sr_tier(q: i64) -> i64 {
    match q {
        16..=19 => q - 15,
        21 => 2,
        23 => 4,
        _ => q,
    }
}
fn sr_quality_for(algo: i64, tier: i64) -> i64 {
    let tier = tier.clamp(1, 4);
    match algo {
        0 => 0,
        1 => tier,
        2 => 15 + tier,
        3 => {
            if tier <= 2 {
                21
            } else {
                23
            }
        }
        _ => 5,
    }
}
fn tier_labels(q: i64) -> (&'static [&'static str], Vec<i64>) {
    if q == 21 || q == 23 {
        (&["Orta", "Ultra"], vec![2, 4])
    } else {
        (&["Düşük", "Orta", "Yüksek", "Ultra"], vec![1, 2, 3, 4])
    }
}
fn sr_quality_label(q: i64) -> String {
    if !rtx_sr(q) {
        return String::new();
    }
    i18n::tr(["Düşük", "Orta", "Yüksek", "Ultra"][(sr_tier(q).clamp(1, 4) - 1) as usize])
}
fn target_index(id: i64) -> i64 {
    TARGET_IDS.iter().position(|&t| t == id).map(|p| p as i64).unwrap_or(1)
}
fn fg_choices(backend: i64) -> Vec<i64> {
    match backend {
        4 => (2..=8).collect(),
        5 => (2..=6).collect(),
        2 | 3 => vec![2],
        1 => vec![2, 3, 4],
        _ => vec![2, 3, 4, 6],
    }
}

pub struct Pro<T: ComponentHandle + 'static> {
    weak: slint::Weak<T>,
    settings: RefCell<Map<String, Value>>,
    presentation: RefCell<Map<String, Value>>,
    /// The Neural Rendering layers, first to last
    layers: RefCell<Vec<Map<String, Value>>>,
    /// A layer's scale rebuilds the graph: sent once the slider rests
    scale_timer: slint::Timer,
    snapshot: RefCell<Value>,
    volume: Cell<f32>,
    muted: Cell<bool>,
    last_multiplier: Cell<i64>,
    open: RefCell<HashSet<String>>,
    /// The graphics card's time for a frame, the time a frame has, and the dearest NR layer (ms); None: not measured
    frame_time: Cell<Option<(f64, f64, f64)>>,
    cards: Rc<VecModel<ProCard>>,
    rows: RefCell<Vec<(String, Rc<VecModel<ProRow>>)>>,
    presets: RefCell<Vec<(u32, ProPreset)>>,
    /// The engine's own refusal shown last, so that it is not told twice
    told: RefCell<String>,
    /// VFG was picked without its runtime: the card offers it
    wants_vfg: Cell<bool>,
    #[cfg(feature = "engine")]
    engine: EngineLookup,
}

thread_local! {
    static REBUILD: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

/// The cards again (an optional runtime's fetch moved on)
pub fn refresh_open() {
    REBUILD.with(|r| {
        if let Some(f) = r.borrow().as_ref() {
            f();
        }
    });
}

/// A runtime that is not there: what it needs, and the button that fetches it
fn component_rows(id: &str, size: &str) -> Vec<ProRow> {
    if crate::settings::component_installed(id) && crate::settings::component_state(id).0.is_empty() {
        return Vec::new();
    }
    let (state, text) = crate::settings::component_state(id);
    let line = if text.is_empty() {
        i18n::tr_args("Bunun için ek bir NVIDIA bileşeni gerekiyor (yaklaşık %1). Bir kez indirilir.", &[size])
    } else {
        text
    };
    let mut b = row("button", &format!("component:{id}"), if state == "done" { "Yeniden başlat" } else { "Bileşeni indir" }, "");
    b.enabled = state != "working";
    vec![warn(&line), b]
}

/// Binds the ProState global of `win` (any window that embeds `ProPanel` and exports ProState)
pub fn bind<T>(win: &T, #[cfg(feature = "engine")] engine: EngineLookup) -> Rc<Pro<T>>
where
    T: ComponentHandle + 'static,
    for<'a> ProState<'a>: slint::Global<'a, T>,
{
    let pro = Rc::new(Pro {
        weak: win.as_weak(),
        settings: RefCell::new(default_settings()),
        presentation: RefCell::new(default_presentation()),
        layers: RefCell::new(vec![default_layer()]),
        scale_timer: slint::Timer::default(),
        snapshot: RefCell::new(Value::Null),
        volume: Cell::new(1.0),
        muted: Cell::new(false),
        last_multiplier: Cell::new(2),
        frame_time: Cell::new(None),
        // Every card starts closed: the page is read by its titles first
        open: RefCell::new(HashSet::new()),
        cards: Rc::new(VecModel::default()),
        rows: RefCell::new(Vec::new()),
        presets: RefCell::new(Vec::new()),
        told: RefCell::new(String::new()),
        wants_vfg: Cell::new(false),
        #[cfg(feature = "engine")]
        engine,
    });
    let p = pro.clone();
    REBUILD.with(|r| *r.borrow_mut() = Some(Box::new(move || p.rebuild(false))));
    let state = win.global::<ProState>();
    state.set_cards(ModelRc::from(pro.cards.clone()));
    let p = pro.clone();
    // The page was entered: its cards are closed again
    state.on_refresh(move || {
        p.open.borrow_mut().clear();
        p.refresh();
    });
    let p = pro.clone();
    state.on_poll(move || p.poll());
    let p = pro.clone();
    state.on_tab_picked(move |i| {
        p.with(|s| s.set_tab(i));
        p.refresh();
        p.rebuild(true);
    });
    let p = pro.clone();
    state.on_card_opened(move |id, open| {
        if open {
            p.open.borrow_mut().insert(id.to_string());
        } else {
            p.open.borrow_mut().remove(id.as_str());
        }
        p.rebuild(false);
    });
    let p = pro.clone();
    state.on_card_switched(move |id, on| p.card_switched(id.as_str(), on));
    let p = pro.clone();
    state.on_card_removed(move |id| {
        if let Some(layer) = NR_CARDS.iter().position(|c| *c == id.as_str())
            && layer < p.layers.borrow().len()
            && p.layers.borrow().len() > 1
        {
            p.layer_action(layer, NR_REMOVE);
        }
    });
    let p = pro.clone();
    state.on_edited(move |key, v| {
        // "layer:2/tone": the third layer's value
        match key.strip_prefix("layer:").and_then(|k| k.split_once('/')) {
            Some((i, k)) => p.layer_edited(i.parse().unwrap_or(0), k, v as f64),
            None => p.edited(key.as_str(), v as f64),
        }
    });
    let p = pro.clone();
    state.on_reset_page(move || p.reset_page());
    let p = pro.clone();
    state.on_save_name_edited(move |name| p.check_name(name.as_str()));
    let p = pro.clone();
    state.on_preset_apply(move |i| p.preset_apply(i));
    let p = pro.clone();
    state.on_preset_save(move || p.preset_save());
    let p = pro.clone();
    state.on_preset_erase(move |i| p.preset_erase(i));
    pro.refresh();
    pro
}

/// Something the user changed: kept for the next run
fn keep() {
    #[cfg(feature = "engine")]
    crate::keep::touch();
}

#[cfg(feature = "engine")]
fn read_layers(e: &crate::engine::EngineHandle) -> Option<Vec<Map<String, Value>>> {
    serde_json::from_str::<Vec<Map<String, Value>>>(&e.nr_layers_json().ok()?).ok().filter(|l| !l.is_empty())
}

impl<T> Pro<T>
where
    T: ComponentHandle + 'static,
    for<'a> ProState<'a>: slint::Global<'a, T>,
{
    fn with(&self, f: impl FnOnce(ProState<'_>)) {
        if let Some(win) = self.weak.upgrade() {
            f(win.global::<ProState>());
        }
    }

    fn set_notice(&self, text: &str, warn: bool) {
        self.with(|s| {
            s.set_notice(text.into());
            s.set_notice_warn(warn);
        });
    }

    /// Reads everything again from the engine (pending settings, presentation, snapshot, presets)
    pub fn refresh(&self) {
        #[cfg(feature = "engine")]
        {
            match (self.engine)() {
                Some(e) => {
                    if let Ok(Value::Object(m)) = e.settings_get_json(0).map(|t| serde_json::from_str(&t).unwrap_or(Value::Null)) {
                        *self.settings.borrow_mut() = m;
                    }
                    if let Some(l) = read_layers(&e) {
                        *self.layers.borrow_mut() = l;
                    }
                    if let Ok(Value::Object(m)) = e.presentation_get_json().map(|t| serde_json::from_str(&t).unwrap_or(Value::Null)) {
                        *self.presentation.borrow_mut() = m;
                    }
                    if let Ok(v) = e.snapshot_json().map(|t| serde_json::from_str(&t).unwrap_or(Value::Null)) {
                        *self.snapshot.borrow_mut() = v;
                    }
                    self.set_notice("", false);
                }
                None => self.set_notice(&i18n::tr("Görüntü motoru henüz başlamadı; değişiklikler yayın açıldığında uygulanır."), true),
            }
        }
        #[cfg(not(feature = "engine"))]
        self.set_notice(&i18n::tr("Bu derlemede görüntü motoru yok; ayarlar yalnızca bu pencerede değişir."), true);
        self.load_presets();
        self.rebuild(false);
    }

    /// While the panel shows: a change is applied beside the picture and can be refused seconds later
    fn poll(&self) {
        if self.scale_timer.running() {
            return;
        }
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            let read = |t: Result<String, crate::engine::EngineError>| t.ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
            let (Some(Value::Object(s)), Some(snap)) = (read(e.settings_get_json(0)), read(e.snapshot_json())) else { return };
            let warning = text_of(&snap, "backend_warning");
            let layers = read_layers(&e).unwrap_or_default();
            let time = read(e.frame_stats_json()).and_then(|f| frame_time(&f, layers.len()));
            // Only a change of what it says counts: the numbers move all the time
            let kind = |t: Option<(f64, f64, f64)>| t.map(|(total, budget, layer)| (total > budget, total + layer > budget));
            let time_moved = kind(time) != kind(self.frame_time.get());
            self.frame_time.set(time);
            let moved = time_moved
                || *self.settings.borrow() != s
                || *self.layers.borrow() != layers
                || self.snapshot.borrow().get("applying") != snap.get("applying")
                || self.snapshot.borrow().get("nr_auto_status") != snap.get("nr_auto_status");
            *self.settings.borrow_mut() = s;
            if !layers.is_empty() {
                *self.layers.borrow_mut() = layers;
            }
            *self.snapshot.borrow_mut() = snap;
            if *self.told.borrow() != warning {
                self.told.replace(warning.clone());
                if !warning.is_empty() {
                    self.set_notice(&warning, true);
                }
            }
            if moved {
                self.rebuild(false);
            }
        }
    }

    fn load_presets(&self) {
        #[allow(unused_mut)]
        let mut list: Vec<(u32, ProPreset)> = Vec::new();
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            if let Ok(Value::Array(items)) = e.presets_json().map(|t| serde_json::from_str(&t).unwrap_or(Value::Null)) {
                for it in items {
                    // Only list presets: the node editor is retired
                    if it.get("kind").and_then(Value::as_str) != Some("list") {
                        continue;
                    }
                    let s = |k: &str| it.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                    let b = |k: &str| it.get(k).and_then(Value::as_bool).unwrap_or(false);
                    let index = it.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
                    list.push((
                        index,
                        ProPreset { name: s("name").into(), note: s("note").into(), builtin: b("builtin"), is_default: b("default") },
                    ));
                }
            }
        }
        let names: Vec<SharedString> = list.iter().map(|(_, p)| p.name.clone()).collect();
        let shown: Vec<ProPreset> = list.iter().map(|(_, p)| p.clone()).collect();
        *self.presets.borrow_mut() = list;
        #[cfg(feature = "engine")]
        let available = (self.engine)().is_some();
        #[cfg(not(feature = "engine"))]
        let available = false;
        self.with(|s| {
            s.set_preset_names(ModelRc::new(VecModel::from(names)));
            s.set_presets(ModelRc::new(VecModel::from(shown)));
            s.set_presets_available(available);
        });
    }

    /// Sends a settings patch (keys without prefix) and/or a presentation patch; on success the local copy
    /// follows, then the engine's pending settings are read back
    fn patch(&self, settings: Map<String, Value>, presentation: Map<String, Value>) {
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            let mut ok = true;
            if !settings.is_empty() && e.settings_patch_json(&Value::Object(settings).to_string()).is_err() {
                ok = false;
            }
            if !presentation.is_empty() && e.presentation_patch_json(&Value::Object(presentation).to_string()).is_err() {
                ok = false;
            }
            self.refresh();
            if !ok {
                self.set_notice(&i18n::tr("Motor bu değişikliği kabul etmedi; önceki ayar korundu."), true);
            }
            keep();
            return;
        }
        let count = self.layers.borrow().len();
        if let (1, Some(on)) = (count, settings.get("nr")) {
            self.layers.borrow_mut()[0].insert("enabled".into(), on.clone());
        }
        self.settings.borrow_mut().extend(settings);
        self.presentation.borrow_mut().extend(presentation);
        self.rebuild(false);
    }

    fn set(&self, key: &str, v: Value) {
        let mut m = Map::new();
        m.insert(key.to_string(), v);
        self.patch(m, Map::new());
    }
    fn set_p(&self, key: &str, v: Value) {
        let mut m = Map::new();
        m.insert(key.to_string(), v);
        self.patch(Map::new(), m);
    }

    /// One value of one Neural Rendering layer
    fn layer_set(&self, layer: usize, key: &str, v: Value) {
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            let ok = e.nr_layer_patch_json(layer as u32, &json!({ key: v }).to_string()).is_ok();
            self.refresh();
            if !ok {
                self.set_notice(&i18n::tr("Motor bu değişikliği kabul etmedi; önceki ayar korundu."), true);
            }
            keep();
            return;
        }
        if let Some(l) = self.layers.borrow_mut().get_mut(layer) {
            l.insert(key.into(), v);
        }
        self.rebuild(false);
    }

    /// NR_ADD ... NR_CLEAR; the cards change, so the open ones move with their layers
    fn layer_action(&self, layer: usize, action: i32) {
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            let ok = e.nr_layer_action(layer as u32, action).is_ok();
            if ok {
                self.layers_moved(layer, action);
            }
            self.refresh();
            if !ok {
                self.set_notice(&i18n::tr("Motor bu değişikliği kabul etmedi; önceki ayar korundu."), true);
            }
            keep();
            return;
        }
        {
            let mut l = self.layers.borrow_mut();
            let plain = |from: &Map<String, Value>| {
                let mut n = default_layer();
                n.insert("enabled".into(), from["enabled"].clone());
                n
            };
            match action {
                NR_ADD => {
                    let n = plain(&l[0]);
                    l.push(n);
                }
                NR_COPY => {
                    let n = l[layer].clone();
                    l.insert(layer + 1, n);
                }
                NR_REMOVE => {
                    l.remove(layer);
                }
                NR_RESET => l[layer] = plain(&l[layer]),
                NR_CLEAR => *l = vec![plain(&l[0])],
                _ => {}
            }
        }
        self.layers_moved(layer, action);
        self.rebuild(false);
    }

    fn layers_moved(&self, layer: usize, action: i32) {
        let was: Vec<bool> = NR_CARDS.iter().map(|c| self.open.borrow().contains(*c)).collect();
        let mut now = was.clone();
        match action {
            NR_ADD => now[self.layers.borrow().len().min(NR_CARDS.len() - 1)] = true,
            NR_COPY => {
                now.insert(layer + 1, true);
            }
            NR_REMOVE => {
                now.remove(layer);
                now.push(false);
            }
            _ => return,
        }
        let mut open = self.open.borrow_mut();
        for (c, on) in NR_CARDS.iter().zip(now) {
            if on {
                open.insert(c.to_string());
            } else {
                open.remove(*c);
            }
        }
    }

    fn layer_edited(self: &Rc<Self>, layer: usize, key: &str, v: f64) {
        let Some(l) = self.layers.borrow().get(layer).cloned() else { return };
        let i = v.round() as i64;
        match key {
            "act" => {
                let count = self.layers.borrow().len();
                if let Some((_, action)) = nr_actions(count).get(i.max(0) as usize).copied() {
                    self.layer_action(layer, action);
                }
            }
            "auto_values" => self.layer_action(layer, NR_AUTO_VALUES),
            // Behind the fixed sizes: the scale in percent
            "size" => {
                let policy = NR_SIZES.get(i.max(0) as usize).map_or(200, |(_, id)| *id);
                self.layer_set(layer, "policy", json!(policy));
            }
            "pct" => {
                if let Some(l) = self.layers.borrow_mut().get_mut(layer) {
                    l.insert("policy".into(), json!(100 + i.clamp(25, 100)));
                }
                self.rebuild(false);
                let p = self.clone();
                self.scale_timer.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(300), move || {
                    p.layer_set(layer, "policy", json!(100 + i.clamp(25, 100)));
                });
            }
            "skin_mode" => self.layer_set(layer, "skin", json!(if i == 0 { -1.0 } else { num(&l, "skin").max(0.0) })),
            "correction_mode" => self.layer_set(layer, "correction.automatic", json!(i == 0)),
            "anti_flicker" => self.layer_set(layer, "anti_flicker", json!(i + 1)),
            k => self.layer_set(layer, k, json!(v)),
        }
    }

    fn card_switched(&self, id: &str, on: bool) {
        match id {
            "aa" => self.set("anti_alias.enabled", json!(on)),
            "sr" => self.set("sr", json!(on)),
            "vhdr" => self.set("video_hdr.enabled", json!(on)),
            "nr" if on && !crate::settings::component_installed("dlssnr") => {
                self.open.borrow_mut().insert("nr".into());
                self.rebuild(false);
            }
            "nr" => self.set("nr", json!(on)),
            id if let Some(layer) = NR_CARDS.iter().position(|c| *c == id) => {
                if on && !crate::settings::component_installed("dlssnr") {
                    self.open.borrow_mut().insert("nr".into());
                    self.rebuild(false);
                } else {
                    self.layer_set(layer, "enabled", json!(on));
                }
            }
            "hold" => self.set("nr_hold_strength", json!(if on { 0.8 } else { 0.0 })),
            "reuse" => self.set("nr_reuse", json!(on as i32)),
            "color" => self.set("color.enabled", json!(on)),
            "fg" => {
                let s = self.settings.borrow().clone();
                let m = if on {
                    let choices = fg_choices(int(&s, "frame_generation_backend"));
                    let want = self.last_multiplier.get();
                    if choices.contains(&want) { want } else { choices[0] }
                } else {
                    let cur = int(&s, "multiplier");
                    if cur > 1 {
                        self.last_multiplier.set(cur);
                    }
                    1
                };
                self.set("multiplier", json!(m));
            }
            "lowq" => self.set_p("low_queue", json!(on)),
            _ => {}
        }
    }

    fn edited(&self, key: &str, v: f64) {
        let s = self.settings.borrow().clone();
        let i = v.round() as i64;
        if let Some(k) = key.strip_prefix("s:") {
            // Integer fields come as whole numbers, the rest as given
            self.set(k, json!(v));
            return;
        }
        if let Some(k) = key.strip_prefix("p:") {
            self.set_p(k, json!(v));
            return;
        }
        if let Some(id) = key.strip_prefix("component:") {
            crate::settings::component_press(id);
            self.rebuild(false);
            return;
        }
        match key {
            "sr_algo" => {
                let q = int(&s, "video_sr_quality");
                self.set("video_sr_quality", json!(sr_quality_for(i, if rtx_sr(q) { sr_tier(q) } else { 2 })));
            }
            "sr_tier" | "dual_tier" => {
                let field = if key == "sr_tier" { "video_sr_quality" } else { "dual_sr_quality" };
                let q = int(&s, field);
                let (_, tiers) = tier_labels(q);
                if let Some(&t) = tiers.get(i as usize) {
                    self.set(field, json!(sr_quality_for(sr_algo_index(q), t)));
                }
            }
            "dual_algo" => {
                let q = int(&s, "dual_sr_quality");
                self.set("dual_sr_quality", json!(sr_quality_for(i, if rtx_sr(q) { sr_tier(q) } else { 2 })));
            }
            "sr_target" => self.set("sr_target", json!(TARGET_IDS[i.clamp(0, 5) as usize])),
            "dual_target" => self.set("dual_sr_target", json!(TARGET_IDS[i.clamp(0, 5) as usize])),
            "dual_on" => {
                let mut m = Map::new();
                m.insert("dual_sr_enabled".into(), json!(i != 0));
                // Enable: a kept supersample shrink is inactive under double SR; 1080p is the first reduction
                if i != 0 && int(&s, "sr_prescale") == 0 {
                    m.insert("sr_prescale".into(), json!(3));
                }
                self.patch(m, Map::new());
            }
            "prescale" => self.set("sr_prescale", json!(if i >= 4 { 100 + 75 } else { i + 1 })),
            "prescale_pct" => self.set("sr_prescale", json!(100 + i)),
            "nr_runtime" => self.set("nr_runtime", json!([2, 3, 4][i.clamp(0, 2) as usize])),
            "layer_add" => self.layer_action(0, NR_ADD),
            "nr_reuse" => self.set("nr_reuse", json!(i + 1)),
            "fg_backend" => {
                let backend = FG_IDS[i.clamp(0, 5) as usize];
                // Without its runtime the engine would only turn frame generation off: the runtime is offered instead
                self.wants_vfg.set(backend == 4 && !crate::settings::component_installed("vfg"));
                if self.wants_vfg.get() {
                    self.rebuild(false);
                    return;
                }
                let mut m = Map::new();
                m.insert("frame_generation_backend".into(), json!(backend));
                // The multiplier follows the new backend's ceiling (setFgBackendName clamps it)
                let cur = int(&s, "multiplier");
                if cur > 1 {
                    let choices = fg_choices(backend);
                    let fit = choices.iter().copied().filter(|&c| c <= cur).max().unwrap_or(choices[0]);
                    if fit != cur {
                        m.insert("multiplier".into(), json!(fit));
                        self.set_notice(&i18n::tr_args("Seçilen kare üretimi yönteminin çarpanı %1X olarak ayarlandı", &[&fit.to_string()]), false);
                    }
                }
                self.patch(m, Map::new());
            }
            "fg_mult" => {
                let choices = fg_choices(int(&s, "frame_generation_backend"));
                if let Some(&m) = choices.get(i as usize) {
                    self.last_multiplier.set(m);
                    self.set("multiplier", json!(m));
                }
            }
            "content_rate" => self.set("content_rate", json!(if i == 0 { 5 } else { 0 })),
            "volume" | "mute" => {
                if key == "volume" {
                    self.volume.set((v as f32 / 100.0).clamp(0.0, 1.0));
                } else {
                    self.muted.set(i != 0);
                }
                #[cfg(feature = "engine")]
                if let Some(e) = (self.engine)() {
                    let _ = e.set_volume(self.volume.get(), self.muted.get());
                }
                self.rebuild(false);
            }
            "color_reset" => {
                let mut m = Map::new();
                for k in COLOR_KEYS {
                    m.insert(format!("color.{k}"), json!(0));
                }
                m.insert("color.black_white".into(), json!(false));
                m.insert("color.lut_strength".into(), json!(100));
                self.patch(m, Map::new());
            }
            _ => {}
        }
    }

    fn reset_page(&self) {
        let d = default_settings();
        let tab = self.weak.upgrade().map(|w| w.global::<ProState>().get_tab()).unwrap_or(0);
        let pick = |keys: &[&str]| -> Map<String, Value> {
            keys.iter().filter_map(|k| d.get(*k).map(|v| (k.to_string(), v.clone()))).collect()
        };
        if tab == 0 {
            self.layer_action(0, NR_CLEAR);
        }
        match tab {
            0 => self.patch(
                d.iter()
                    .filter(|(k, _)| {
                        k.starts_with("anti_alias.") || k.starts_with("video_hdr.") || k.starts_with("sr") || k.starts_with("dual_sr") || k.starts_with("nr")
                            || ["video_sr_quality", "dlss_sr_model", "low_latency"].contains(&k.as_str())
                    })
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
                Map::new(),
            ),
            1 => self.patch(
                pick(&[
                    "multiplier", "frame_generation_backend", "content_rate", "vfg_quality", "fg_strict_admission", "fg_motion", "fg_motion_refine",
                    "dlssg_lite", "vfg_auto_regulate", "flow_quality", "optical_flow_backend", "amd_flow_half_resolution",
                ]),
                pick_p(&["low_queue"]),
            ),
            2 => self.patch(d.iter().filter(|(k, _)| k.starts_with("color.")).map(|(k, v)| (k.clone(), v.clone())).collect(), Map::new()),
            3 => {
                self.volume.set(1.0);
                self.muted.set(false);
                #[cfg(feature = "engine")]
                if let Some(e) = (self.engine)() {
                    let _ = e.set_volume(1.0, false);
                }
                self.patch(pick(&["audio_sync", "audio_offset_ms"]), Map::new());
            }
            _ => self.patch(
                pick(&["force_sdr_preview", "hdr_output_mode"]),
                pick_p(&["display_sync", "variable_refresh", "output_rate", "custom_fps", "nvidia_low_latency"]),
            ),
        }
    }

    // --- presets -------------------------------------------------------------------------------------------
    fn check_name(&self, name: &str) {
        let name = name.trim();
        let taken = self.presets.borrow().iter().any(|(_, p)| p.name.as_str() == name);
        let (text, warn) = if name.is_empty() {
            (i18n::tr("Ön ayarın bir ada ihtiyacı var"), true)
        } else if taken {
            (i18n::tr("Bu adda bir ön ayar zaten var; kaydetmek için başka bir ad seç"), true)
        } else {
            (i18n::tr("Kaydedilebilir"), false)
        };
        self.with(|s| {
            s.set_save_status(text.into());
            s.set_save_status_warn(warn);
        });
    }

    fn preset_save(&self) {
        let Some(win) = self.weak.upgrade() else { return };
        let s = win.global::<ProState>();
        let name = s.get_save_name().trim().to_string();
        let note = s.get_save_note().to_string();
        let mut contents = 0;
        for (on, bit) in [
            (s.get_save_chain(), PRESET_CHAIN),
            (s.get_save_color(), PRESET_COLOR),
            (s.get_save_fg(), PRESET_FG),
            (s.get_save_audio(), PRESET_AUDIO),
            (s.get_save_flow(), PRESET_FLOW),
        ] {
            if on {
                contents |= bit;
            }
        }
        let fail = |t: &str| {
            s.set_save_status(i18n::tr(t).into());
            s.set_save_status_warn(true);
        };
        if name.is_empty() {
            return fail("Ön ayarın bir ada ihtiyacı var");
        }
        if contents == 0 {
            return fail("En az bir öğe seç");
        }
        if self.presets.borrow().iter().any(|(_, p)| p.name.as_str() == name) {
            return fail("Bu adda bir ön ayar zaten var; kaydetmek için başka bir ad seç");
        }
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            if e.preset_save(&name, &note, contents, false).is_ok() {
                s.set_dialog(0);
                s.set_save_name(SharedString::default());
                self.load_presets();
                self.set_notice(&i18n::tr_args("\"%1\" kaydedildi", &[&name]), false);
                return;
            }
        }
        let _ = note;
        fail("Kaydedilemedi: ad zaten var olabilir");
    }

    fn preset_apply(&self, i: i32) {
        let Some(index) = self.presets.borrow().get(i as usize).map(|(idx, _)| *idx) else { return };
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            match e.preset_apply(index) {
                Ok(()) => {
                    self.refresh();
                    keep();
                    let name = self.presets.borrow().get(i as usize).map(|(_, p)| p.name.to_string()).unwrap_or_default();
                    self.set_notice(&i18n::tr_args("\"%1\" uygulandı", &[&name]), false);
                }
                Err(_) => self.set_notice(&i18n::tr("Ön ayar uygulanamadı"), true),
            }
        }
        let _ = index;
    }

    fn preset_erase(&self, i: i32) {
        let Some(index) = self.presets.borrow().get(i as usize).map(|(idx, _)| *idx) else { return };
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            match e.preset_erase(index) {
                Ok(()) => self.set_notice(&i18n::tr("Ön ayar silindi"), false),
                Err(_) => self.set_notice(&i18n::tr("Ön ayar silinemedi"), true),
            }
        }
        let _ = index;
        self.load_presets();
    }

    // --- cards ---------------------------------------------------------------------------------------------
    /// Builds the current tab's cards; `fresh` replaces the list, else rows are updated in place so a slider
    /// being dragged keeps its element
    fn rebuild(&self, fresh: bool) {
        let tab = self.weak.upgrade().map(|w| w.global::<ProState>().get_tab()).unwrap_or(0);
        self.quick_fg();
        let cards = {
            let s = self.settings.borrow();
            let p = self.presentation.borrow();
            let snap = self.snapshot.borrow();
            match tab {
                0 => self.quality_cards(&s, &snap),
                1 => self.fg_cards(&s, &p),
                2 => self.color_cards(&s, &snap),
                3 => self.audio_cards(&s, &snap),
                _ => self.display_cards(&s, &p),
            }
        };
        let open = self.open.borrow().clone();
        let mut rows = self.rows.borrow_mut();
        let same = !fresh && rows.len() == cards.len() && rows.iter().zip(&cards).all(|((id, _), c)| id == c.id);
        if !same {
            rows.clear();
            let list: Vec<ProCard> = cards
                .into_iter()
                .map(|c| {
                    let model = Rc::new(VecModel::from(c.rows.clone()));
                    rows.push((c.id.to_string(), model.clone()));
                    to_card(c, &open, model)
                })
                .collect();
            self.cards.set_vec(list);
            return;
        }
        for (n, c) in cards.into_iter().enumerate() {
            let model = rows[n].1.clone();
            let structure_same = model.row_count() == c.rows.len()
                && model.iter().zip(&c.rows).all(|(a, b)| a.key == b.key && a.kind == b.kind && a.label == b.label);
            if structure_same {
                for (k, r) in c.rows.iter().enumerate() {
                    if model.row_data(k).as_ref() != Some(r) {
                        model.set_row_data(k, r.clone());
                    }
                }
            } else {
                model.set_vec(c.rows.clone());
            }
            let pc = to_card(c, &open, model);
            if self.cards.row_data(n).as_ref() != Some(&pc) {
                self.cards.set_row_data(n, pc);
            }
        }
    }

    fn quality_cards(&self, s: &Map<String, Value>, snap: &Value) -> Vec<Card> {
        let mut out = Vec::new();
        // Kenar yumuşatma (AntiAliasEditor.qml)
        let mut c = card("aa", "Kenar yumuşatma", "Nesnelerin kenarlarındaki merdiven gibi tırtıkları yumuşatır", 0x7FD4FF);
        let method = int(s, "anti_alias.method");
        let aa_on = flag(s, "anti_alias.enabled");
        let methods = ["FXAA", "SMAA", "MLAA", "DLAA"];
        let quality = int(s, "anti_alias.quality");
        let qualities: &[&str] = match method {
            0 => &["Orta", "Yüksek", "Ultra"],
            1 => &["Düşük", "Orta", "Yüksek", "Ultra"],
            _ => &[],
        };
        c.switch = Some(aa_on);
        c.summary = if aa_on {
            let m = methods.get(method as usize).copied().unwrap_or("");
            match qualities.get(quality as usize) {
                Some(q) => format!("{m} · {}", i18n::tr(q)),
                None => m.to_string(),
            }
        } else {
            i18n::tr("Kapalı")
        };
        c.rows.push(note("Tırtıklı kenarları giderir; oyun görüntüsü, metin ve arayüz çizgileri için. Liste modunda NR açıkken NR'den sonra çalışır, böylece NR'nin yeniden çizdiği kenarlar da yumuşatılır; NR olmadan süper çözünürlükten önce kaynak çözünürlükte çalışır, böylece tırtıklar görüntüyle birlikte büyümez."));
        let hint = match method {
            0 => "FXAA: en hızlı, genel olarak biraz daha yumuşak",
            1 => "SMAA: daha doğru kenarlar, daha fazla ayrıntı korur",
            2 => "MLAA: eşiği ve gücü ayarlanabilen morfolojik kenar yumuşatma",
            _ => "DLAA: NVIDIA DLSS yerel çözünürlükte çalışır, kenarları optik akış boyunca kareler arasında yeniden oluşturur; DLSS SR modelini kullanır ve diğer yöntemlerden daha maliyetlidir. Yakalanan görüntülerde oyunlardaki gibi titreşimli örnekler yoktur, bu yüzden etki oyun içi DLAA'dan zayıftır",
        };
        c.rows.push(seg("s:anti_alias.method", "Yöntem", hint, &methods, method));
        if !qualities.is_empty() {
            c.rows.push(seg("s:anti_alias.quality", "Kalite", "", qualities, quality));
        }
        out.push(c);

        // Süper çözünürlük (ProPage.qml list-sr + SrStageEditor.qml)
        let mut c = card("sr", "Süper çözünürlük", "Görüntüyü ekran kartıyla ekranının çözünürlüğüne büyütüp keskinleştirir. Ekran kartını en çok çalıştıran ayardır.", 0x4F7BFF);
        let sr_on = flag(s, "sr");
        let q = int(s, "video_sr_quality");
        let dual = flag(s, "dual_sr_enabled");
        let dq = int(s, "dual_sr_quality");
        let prescale = int(s, "sr_prescale");
        let output = int(s, "sr_output");
        let target = target_index(int(s, "sr_target"));
        let dual_target = target_index(int(s, "dual_sr_target"));
        c.switch = Some(sr_on);
        let algo = sr_algo_index(q);
        let mut summary = if sr_on {
            i18n::tr(SR_ALGOS.get(algo as usize).copied().unwrap_or(""))
        } else {
            i18n::tr("Kapalı")
        };
        summary += &format!(" · {}", TARGET_LABELS[target as usize]);
        if !dual && output > 0 && rtx_sr(q) {
            let out_lbl = ["", "Kaynak boyutu", "2K", "4K", "5K", "6K", "7K"].get(output as usize).copied().unwrap_or("");
            summary += &format!("→{}", i18n::tr(out_lbl));
        }
        if dual && prescale > 0 {
            let pre = if prescale >= 150 { i18n::pct(prescale - 100) } else { ["", "720p", "900p", "1080p", "1440p"].get(prescale as usize).copied().unwrap_or("").to_string() };
            summary += &format!("→{pre}→{}", TARGET_LABELS[dual_target as usize]);
        }
        if rtx_sr(q) {
            summary += &format!(" · {}", sr_quality_label(q));
        }
        c.summary = summary;
        c.rows.push(select("sr_algo", "Büyütme algoritması", "", &SR_ALGOS, algo));
        if q == 0 || (dual && dq == 0) {
            c.rows.push(select(
                "s:dlss_sr_model",
                "DLSS modeli",
                "K orijinal modeli korur; M ve L DLSS 4.5 kullanır. L daha düşük giriş çözünürlüklerini hedefler. Kalite ve işlem süresi kaynağa bağlıdır.",
                &["DLSS 4 · K", "DLSS 4.5 · M", "DLSS 4.5 · L"],
                int(s, "dlss_sr_model"),
            ));
        }
        c.rows.push(seg("sr_target", "Hedef boyut", "Temel SR boyutu; küçültme ayarlıysa bu ara boyuttur.", &TARGET_LABELS, target));
        let srm = int(s, "sr_motion");
        c.rows.push(seg(
            "s:sr_motion",
            "Süper çözünürlük hareket kaynağı",
            "Sıfır hareket zamansal yeniden yapılandırmayı sınırlar; RTX Video Super Resolution bu girişi kullanmaz",
            &["Sıfır hareket", "Optik akış"],
            if srm <= 1 { srm } else { -1 },
        ));
        if rtx_sr(q) {
            let (labels, tiers) = tier_labels(q);
            let idx = tiers.iter().position(|&t| t == sr_tier(q)).map(|p| p as i64).unwrap_or(-1);
            c.rows.push(seg("sr_tier", "Kademe", "Yüksek kademeler daha keskin ve daha uzun sürer; Yayın'da yalnızca Orta ve Ultra var.", labels, idx));
            let mut r = select(
                "s:sr_output",
                "SR sonrası küçült",
                if dual {
                    "Çift SR açıkken kullanılmaz; çift SR kapatılınca geri gelir."
                } else {
                    "Süper örnekleme: önce hedefe SR, sonra tam küçültme. Daha doğal, biraz daha yumuşak; daha fazla video belleği. NR ve kare üretimi küçültülmüş boyutta çalışır."
                },
                &["Küçültme yok", "Kaynak boyutu", "2K", "4K", "5K", "6K", "7K"],
                output,
            );
            r.enabled = !dual;
            c.rows.push(r);
        }
        c.rows.push(toggle(
            "dual_on",
            "Çift süper çözünürlük",
            "Önce temel SR'yi tamamla, sonucu küçült, sonra SR'yi tekrar çalıştır. İki değerlendirme GPU süresini ve belleğini artırır.",
            dual,
        ));
        if dual {
            let manual = (150..=190).contains(&prescale);
            c.rows.push(select(
                "prescale",
                "İlk sonucu şuna küçült",
                "Bu, orijinal girişi değil temel SR sonucunu küçültür. Hem temel sonuçtan hem ikinci SR hedefinden küçük bir boyut seç.",
                &["720p", "900p", "1080p", "1440p", "Manuel"],
                if manual { 4 } else { (prescale - 1).clamp(-1, 3) },
            ));
            if manual {
                c.rows.push(slider("prescale_pct", "İkinci geçiş ölçeği", "", (prescale - 100) as f64, 50.0, 90.0, 5.0, 75.0, i18n::pct(prescale - 100)));
            }
            c.rows.push(seg("dual_target", "İkinci SR hedefi", "", &TARGET_LABELS, dual_target));
            c.rows.push(select(
                "dual_algo",
                "İkinci SR algoritması",
                "Temel SR'den bağımsız; her SR algoritması çalışır. İki DLSS SR geçişi de yukarıdaki DLSS modelini kullanır.",
                &SR_ALGOS,
                sr_algo_index(dq),
            ));
            if rtx_sr(dq) {
                let (labels, tiers) = tier_labels(dq);
                let idx = tiers.iter().position(|&t| t == sr_tier(dq)).map(|p| p as i64).unwrap_or(-1);
                c.rows.push(seg("dual_tier", "İkinci SR kademesi", "", labels, idx));
            }
        }
        c.rows = c.rows.into_iter().map(|r| disabled(r, !sr_on)).collect();
        out.push(c);

        // RTX Video HDR
        let mut c = card("vhdr", "RTX Video HDR", "Normal (SDR) görüntüyü HDR'ye çevirir; yalnız Windows'ta HDR açıkken çalışır", 0xE58BD9);
        let on = flag(s, "video_hdr.enabled");
        let status = text_of(snap, "video_hdr_status");
        c.switch = Some(on);
        c.summary = if on { if status.is_empty() { i18n::tr("Açık") } else { status } } else { i18n::tr("Kapalı") };
        for (key, label, min, max, def) in [
            ("contrast", "Kontrast", 0.0, 200.0, 125.0),
            ("saturation", "Doygunluk", 0.0, 200.0, 75.0),
            ("middle_gray", "Orta gri", 10.0, 100.0, 44.0),
            ("peak_nits", "Tepe parlaklık (nit)", 400.0, 2000.0, 1000.0),
        ] {
            let v = num(s, &format!("video_hdr.{key}"));
            c.rows.push(slider(&format!("s:video_hdr.{key}"), label, "", v, min, max, 1.0, def, format!("{}", v.round() as i64)));
        }
        out.push(c);

        // Neural Rendering (NR): what every layer shares, then a card per layer
        let layers = self.layers.borrow();
        let mut c = card("nr", "Neural Rendering (NR)", "Yapay zekayla görüntüdeki gürültüyü ve sıkıştırma izlerini temizler. RTX ekran kartı ve ek bileşen gerekir.", 0xFF8A3D);
        let nr_on = flag(s, "nr");
        let runtime = int(s, "nr_runtime");
        c.switch = Some(nr_on);
        c.summary = if nr_on {
            format!("{}{}", layers.len(), i18n::tr(" katman sırayla · her birinin kendi ayarları var"))
        } else {
            i18n::tr("Kapalı")
        };
        c.rows.push(select(
            "nr_runtime",
            "NR sürümü",
            "Tüm zincir paylaşır · değiştirmek NR hattını yeniden kurar",
            &["RTX 20–50 · SF 310.9.16", "RTX 50 · NVIDIA orijinal", "RX 7000 / 9000 · AMD NR (deneysel)"],
            match runtime {
                3 => 1,
                4 => 2,
                _ => 0,
            },
        ));
        if !crate::settings::component_installed("dlssnr") || !crate::settings::component_state("dlssnr").0.is_empty() {
            c.rows.extend(component_rows("dlssnr", "420 MB"));
        }
        let nrm = int(s, "nr_motion");
        c.rows.push(seg("s:nr_motion", "NR hareket kaynağı", "Tüm zincir paylaşır; titreme önleme açıkken yine optik akış gerekir", &["Sıfır hareket", "Optik akış"], if nrm <= 1 { nrm } else { -1 }));
        c.rows.push(toggle("s:low_latency", "NR → SR · tüm katmanlar", "Düşük gecikme sırası, yalnızca önizleme, tüm katmanlar senkron", flag(s, "low_latency")));
        c.rows.push(note(if layers.len() > 1 && runtime != 4 {
            "Birden çok NR katmanında önce 720p, en son 1080p dene; üç katmanda 480p / 720p / 1080p dene. Önceki katmanları düşürmek görüntüyü değiştirir. Video dışa aktarımı da her katmanın seçili çözünürlüğünü kullanır."
        } else {
            "Güç, çözünürlük, stil, renk ve titreme ayarları aşağıdaki katman kartında."
        }));
        if layers.len() < NR_CARDS.len() {
            c.rows.push(row("button", "layer_add", "+  NR katmanı ekle", ""));
        }
        // What the layers cost against the time a frame has
        if nr_on && let Some((total, budget, layer)) = self.frame_time.get() {
            let ms = |v: f64| format!("{v:.1}").replace('.', if i18n::current_language() == "en" { "." } else { "," });
            if total > budget {
                c.rows.push(warn(&i18n::tr_args("Bir kare %1 ms sürüyor, süresi %2 ms: kareler atlanır. Bir NR katmanını kaldır ya da çözünürlüğünü düşür.", &[&ms(total), &ms(budget)])));
            } else if layers.len() < NR_CARDS.len() && layer > 0.0 && total + layer > budget {
                c.rows.push(warn(&i18n::tr_args("Bir katman daha yaklaşık %1 ms ister, karede kalan süre %2 ms: eklersen kareler atlanır.", &[&ms(layer), &ms(budget - total)])));
            }
        }
        c.rows = c.rows.into_iter().map(|r| if r.key.starts_with("component:") { r } else { disabled(r, !nr_on) }).collect();
        out.push(c);
        for (i, l) in layers.iter().take(NR_CARDS.len()).enumerate() {
            out.push(nr_layer_card(i, layers.len(), l, runtime));
        }

        // Çıkış sabitleyici · titreme önleme
        let mut c = card("hold", "Çıkış sabitleyici · titreme önleme", "Durağan alanlardaki titremeyi bastırır; hareketli yerlere dokunmaz", 0xFF8A3D);
        let strength = num(s, "nr_hold_strength");
        c.switch = Some(strength > 0.0);
        c.summary = if strength > 0.0 {
            i18n::tr_args("Açık · güç %1", &[&format!("{strength:.2}")])
        } else {
            i18n::tr("Varsayılan olarak kapalı · yalnızca görüntünün değişmeyen kısımlarını sabitler; hareketli kısımlar iz bırakmaz")
        };
        c.rows.push(note("Kaynağı önceki kareyle karşılaştırır: belirgin değişim olmayan pikseller önceki çıkışı yeniden kullanır; belirgin değişen alanlar yeni sonucu doğrudan alır."));
        c.rows.push(note("Hareket tahmini kullanmaz, bu yüzden hareketli yerlerde iz kalmaz. Son NR katmanından sonra, süper çözünürlük ve kare üretiminden önce çalışır."));
        if strength > 0.0 {
            c.rows.push(slider("s:nr_hold_strength", "Sabitleme gücü", "Yüksek değer daha sabit; çok yüksek donuk görünür", strength, 0.1, 1.0, 0.01, 0.8, format!("{:.0}", strength * 100.0)));
            let tol = num(s, "nr_hold_tolerance");
            c.rows.push(slider("s:nr_hold_tolerance", "Değişim toleransı", "Küçük değer daha hassas; büyük değer daha sabit", tol, 0.005, 0.10, 0.005, 0.02, format!("{:.3}", tol)));
        }
        out.push(c);

        // NR kare atlama
        let mut c = card("reuse", "NR kare atlama", "Ekran kartı yetişemediğinde bazı karelerde NR işini atlayıp öncekini kullanır; akıcılık için biraz kaliteden verir", 0xFF8A3D);
        let reuse = int(s, "nr_reuse");
        c.switch = Some(reuse > 0);
        c.summary = match reuse {
            0 => i18n::tr("Varsayılan olarak kapalı · önizleme yetişemediğinde bazı kareler önceki karenin NR sonucunu yeniden kullanır"),
            1 => i18n::tr("Açık · otomatik"),
            n => i18n::tr_args("Açık · her %1 karede 1 atlanır", &[&n.to_string()]),
        };
        let unavailable = text_of(snap, "nr_reuse_unavailable");
        if !unavailable.is_empty() {
            c.rows.push(warn(&unavailable));
        }
        c.rows.push(note("Yalnızca canlı önizleme: yeniden kullanılan kare NR çıkarımını atlar ve optik akışla hizalanmış önceki karenin NR değişimini uygular; sonraki kare her zaman yeniden çıkarım yapar. Hizalamanın tutmadığı yerlerde orijinal görüntü gösterilir."));
        if reuse > 0 {
            c.rows.push(select(
                "nr_reuse",
                "Yeniden kullanım modu",
                "Otomatik: yalnızca önizleme yetişemediğinde yeniden kullanır, en fazla 2 karede 1. Elle: sabit oran",
                &["Otomatik", "Manuel 1/2 · 2 karede 1 yeniden kullan", "Manuel 1/3 · 3 karede 1 yeniden kullan", "Manuel 1/4 · 4 karede 1 yeniden kullan"],
                reuse - 1,
            ));
        }
        out.push(c);
        out
    }

    /// The switch of the quick page (ui/stream-menu.slint, Görüntü)
    fn quick_fg(&self) {
        let (mult, backend) = {
            let s = self.settings.borrow();
            (int(&s, "multiplier"), int(&s, "frame_generation_backend"))
        };
        let on = mult > 1;
        let applying = self.snapshot.borrow().get("applying").and_then(Value::as_bool).unwrap_or(false);
        let method = FG_IDS.iter().position(|&b| b == backend).map(|i| i18n::tr(FG_LABELS[i])).unwrap_or_default();
        let line = if !on {
            i18n::tr("Hareketi akıcılaştırır; biraz gecikme ekler")
        } else if applying {
            i18n::tr("hazırlanıyor, ilk seferinde yarım dakikayı bulabilir")
        } else {
            format!("{method} · {mult}X")
        };
        self.with(|s| {
            s.set_fg_on(on);
            s.set_fg_line(line.into());
        });
    }

    fn fg_cards(&self, s: &Map<String, Value>, p: &Map<String, Value>) -> Vec<Card> {
        let mut out = Vec::new();
        let mut c = card("fg", "Kare üretimi", "Gerçek karelerin arasına ara kare ekleyerek hareketi akıcılaştırır; biraz gecikme ekler", 0x6FDDA4);
        let mult = int(s, "multiplier");
        let backend = int(s, "frame_generation_backend");
        let on = mult > 1;
        let bi = FG_IDS.iter().position(|&b| b == backend).map(|p| p as i64).unwrap_or(-1);
        c.switch = Some(on);
        c.summary = format!(
            "{}{}",
            i18n::tr("Her zaman tüm görüntü efektlerinden sonra"),
            if on && self.snapshot.borrow().get("applying").and_then(Value::as_bool).unwrap_or(false) {
                format!(" · {}", i18n::tr("hazırlanıyor, ilk seferinde yarım dakikayı bulabilir"))
            } else if on {
                format!(" · {mult}X")
            } else { format!(" · {}", i18n::tr("Kapalı").to_lowercase()) }
        );
        c.rows.push(select("fg_backend", "Kare üretimi yöntemi", "", &FG_LABELS, if self.wants_vfg.get() { 5 } else { bi }));
        if self.wants_vfg.get() {
            c.rows.extend(component_rows("vfg", "255 MB"));
        }
        if backend != 4 {
            let fm = int(s, "fg_motion");
            c.rows.push(seg(
                "s:fg_motion",
                "Kare üretimi hareket kaynağı",
                "XeSS varsayılan olarak sıfır hareket kullanır; FSR yine kendi optik akışını hesaplar",
                // MotionSource: Zero, OpticalFlow, Automatic (the default: what suits the method)
                &["Sıfır hareket", "Optik akış", "Otomatik"],
                fm,
            ));
        }
        let choices = fg_choices(backend);
        let labels: Vec<String> = choices.iter().map(|m| format!("{m}X")).collect();
        let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let idx = choices.iter().position(|&m| m == mult).map(|p| p as i64).unwrap_or(-1);
        c.rows.push(seg("fg_mult", "Çarpan", "", &label_refs, idx));
        let cr = int(s, "content_rate");
        c.rows.push(seg(
            "content_rate",
            "Oyunun kare hızı",
            "PS5 her zaman 60 kare gönderir. Oyun 30 karede çalışıyorsa 30 FPS seç: her karenin kopyası bilerek atlanır (bunlar \"atlanan kare\" sayılmaz), kare üretimi gerçek karelerden çalışır ve ekran kartına kare başına iki kat süre kalır.",
            &["30 FPS", "60 FPS"],
            if cr == 5 { 0 } else { 1 },
        ));
        if backend == 0 {
            c.rows.push(toggle("s:dlssg_lite", "DLSS performans modu", "", flag(s, "dlssg_lite")));
        }
        if backend == 4 {
            let vq = int(s, "vfg_quality");
            c.rows.push(seg(
                "s:vfg_quality",
                "VFG kalitesi",
                "Yüksek kalite daha uzun sürer. Karma kademeler: her kaynak çiftinin ortadaki karesi ilk modeli, diğerleri ikinciyi kullanır.",
                &["Düşük", "Orta", "Yüksek", "Yüksek+Orta", "Yüksek+Düşük", "Orta+Düşük"],
                vq,
            ));
            let mut r = toggle(
                "s:vfg_auto_regulate",
                "VFG otomatik ayar",
                "2X canlı yakalamada mevcut seviye ekranın yenilenmesini sağlayamazsa o kare çifti bir sonraki hızlı seviyeyi kullanır: kare düşmez, gecikme eklenmez. Yaklaşık 2 GB daha fazla VRAM kullanır; VRAM yetersizse etkisizdir",
                flag(s, "vfg_auto_regulate"),
            );
            r.enabled = vq != 0 && mult == 2;
            c.rows.push(r);
        }
        c.rows.push(toggle("s:fg_strict_admission", "Katı kare üretimi zamanlaması", "Kare senkronizasyonu · varsayılan olarak kapalı", flag(s, "fg_strict_admission")));
        c.rows = c.rows.into_iter().map(|r| disabled(r, !on)).collect();
        out.push(c);

        let mut c = card("flow", "Optik akış · hareket tahmini", "", 0x7FD4FF);
        let fb = int(s, "optical_flow_backend");
        c.summary = i18n::tr("Kare üretimi ve NR ortak kullanır · girişten sonra bir kez hesaplanır");
        let mut r = select("s:optical_flow_backend", "Optik akış algoritması", "", &["NVIDIA NVOF", "AMD FidelityFX"], if fb <= 1 { fb } else { -1 });
        if fb == 2 {
            r.hint = i18n::tr("GPU DIS kaldırıldı; yeniden seç").into();
        }
        c.rows.push(r);
        c.rows.push(toggle(
            "s:fg_motion_refine",
            "Edge Aegis",
            "DLSS, FSR ve ANR kare üretimi ile optik akış hareket kaynaklı XeSS için: karakter kenarlarındaki jöle etkisini giderir, arka plan artık birlikte sürüklenmez",
            flag(s, "fg_motion_refine"),
        ));
        if fb == 1 {
            c.rows.push(toggle("s:amd_flow_half_resolution", "AMD performans", "Yarım genişlik ve yükseklikte optik akış: daha ucuz ama daha kaba", flag(s, "amd_flow_half_resolution")));
        }
        c.rows.push(seg("s:flow_quality", "Hareket tahmini kalitesi", "", &["Performans", "Denge", "Kalite"], int(s, "flow_quality")));
        out.push(c);

        let mut c = card("lowq", "Düşük gecikmeli kuyruk", "", 0xB79BFF);
        let lq = flag(p, "low_queue");
        c.switch = Some(lq);
        c.summary = i18n::tr("İşleme kuyruğu derinliğini azalt");
        out.push(c);
        out
    }

    fn color_cards(&self, s: &Map<String, Value>, snap: &Value) -> Vec<Card> {
        let mut c = card("color", "Renk", "", 0xFFB86B);
        let on = flag(s, "color.enabled");
        c.switch = Some(on);
        c.summary = if on {
            i18n::tr("Açık")
        } else {
            i18n::tr("Kapalı · ayarlar korunur ama uygulanmaz")
        };
        let status = text_of(snap, "color_status");
        if !status.is_empty() {
            c.rows.push(note(&status));
        }
        let add = |c: &mut Card, key: &str, label: &str, min: f64, max: f64, step: f64, def: f64| {
            let v = num(s, &format!("color.{key}"));
            let text = if step < 1.0 { format!("{:+.2}", v) } else { format!("{}", v.round() as i64) };
            c.rows.push(slider(&format!("s:color.{key}"), label, "", v, min, max, step, def, text));
        };
        // Colour.cpp kColourParams: the groups and ranges of the colour page
        c.rows.push(header("Aydınlık"));
        add(&mut c, "exposure", "Pozlama (EV)", -5.0, 5.0, 0.05, 0.0);
        add(&mut c, "contrast", "Kontrast", -100.0, 100.0, 1.0, 0.0);
        add(&mut c, "highlights", "Parlak alanlar", -100.0, 100.0, 1.0, 0.0);
        add(&mut c, "shadows", "Gölgeler", -100.0, 100.0, 1.0, 0.0);
        add(&mut c, "whites", "Beyaz", -100.0, 100.0, 1.0, 0.0);
        add(&mut c, "blacks", "Siyahlar", -100.0, 100.0, 1.0, 0.0);
        c.rows.push(header("Renk"));
        add(&mut c, "temperature", "Sıcaklık (göreli)", -100.0, 100.0, 1.0, 0.0);
        add(&mut c, "tint", "Renk tonu", -100.0, 100.0, 1.0, 0.0);
        add(&mut c, "vibrance", "Canlılık", -100.0, 100.0, 1.0, 0.0);
        add(&mut c, "saturation", "Doygunluk", -100.0, 100.0, 1.0, 0.0);
        c.rows.push(note("Sıcaklık görecelidir; yakalama kartında çekim beyaz dengesi yoktur."));
        c.rows.push(toggle("s:color.black_white", "Siyah beyaz", "", flag(s, "color.black_white")));
        c.rows.push(header("Efektler"));
        add(&mut c, "texture", "Doku", -100.0, 100.0, 1.0, 0.0);
        add(&mut c, "clarity", "Netlik", -100.0, 100.0, 1.0, 0.0);
        add(&mut c, "dehaze", "Pus giderme", -100.0, 100.0, 1.0, 0.0);
        c.rows.push(header("LUT"));
        add(&mut c, "lut_strength", "LUT gücü", 0.0, 100.0, 1.0, 100.0);
        c.rows.push(row("button", "color_reset", "Tümünü sıfırla", ""));
        c.rows = c.rows.into_iter().map(|r| disabled(r, !on)).collect();
        vec![c]
    }

    fn audio_cards(&self, s: &Map<String, Value>, snap: &Value) -> Vec<Card> {
        let mut out = Vec::new();
        let mut c = card("vol", "Ses düzeyi", "", 0xB79BFF);
        let vol = self.volume.get() as f64 * 100.0;
        c.summary = if self.muted.get() { i18n::tr("Sessiz") } else { i18n::pct(vol.round() as i64) };
        c.rows.push(slider("volume", "Ses düzeyi", "", vol, 0.0, 100.0, 1.0, 100.0, i18n::pct(vol.round() as i64)));
        c.rows.push(toggle("mute", "Sessiz", "", self.muted.get()));
        out.push(c);

        let mut c = card("sync", "Ses senkronu", "", 0xB79BFF);
        let mode = int(s, "audio_sync");
        let offset = int(s, "audio_offset_ms");
        c.summary = match mode {
            0 => i18n::tr("Otomatik tahmin · canlı yakalama kartı / PS5 girişinde geçerli"),
            1 => i18n::tr("Manuel kaydırma · canlı girişe uygulanır"),
            _ => i18n::tr("Telafi yok"),
        };
        c.rows.push(seg("s:audio_sync", "Ses senkronu", "", &["Otomatik tahmin", "Manuel", "Telafi yok"], mode));
        let mut r = slider("s:audio_offset_ms", "Ses kayması", "Pozitif değerler sesi geciktirir", offset as f64, -250.0, 250.0, 1.0, 0.0, format!("{offset} ms"));
        r.enabled = mode == 1;
        c.rows.push(r);
        out.push(c);

        let mut c = card("tracks", "Ses parçaları", "", 0xB79BFF);
        let tracks = snap.get("audio_tracks").and_then(Value::as_array).cloned().unwrap_or_default();
        let selected = snap.get("selected_audio_track").and_then(Value::as_i64).unwrap_or(-1);
        if tracks.is_empty() {
            c.rows.push(note("Bu kaynakta seçilebilir ses parçası yok."));
        }
        for t in &tracks {
            let idx = t.get("stream_index").and_then(Value::as_i64).unwrap_or(-1);
            let mut parts: Vec<String> = ["title", "language", "codec"]
                .iter()
                .filter_map(|k| t.get(*k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(String::from))
                .collect();
            if let Some(ch) = t.get("channels").and_then(Value::as_i64) {
                parts.push(i18n::tr_args("%1 kanal", &[&ch.to_string()]));
            }
            let mark = if idx == selected { "● " } else { "○ " };
            c.rows.push(note(&format!("{mark}{}", parts.join(" · "))));
        }
        c.summary = i18n::tr_args("%1 ses parçası", &[&tracks.len().to_string()]);
        out.push(c);
        out
    }

    fn display_cards(&self, s: &Map<String, Value>, p: &Map<String, Value>) -> Vec<Card> {
        let mut out = Vec::new();
        // ProPresentationRows.qml + NvidiaLowLatencyEditor.qml
        let mut c = card("pres", "Sunum", "", 0x4F7BFF);
        let sync = int(p, "display_sync");
        let rate = int(p, "output_rate");
        c.summary = format!(
            "{} · {}",
            i18n::tr(["Yırtılmaya izin ver", "V-Sync", "Otomatik"].get(sync as usize).copied().unwrap_or("")),
            i18n::tr(["Kapalı", "Ekranı takip et", "Özel"].get(rate as usize).copied().unwrap_or(""))
        );
        c.rows.push(seg(
            "p:display_sync",
            "Ekran senkronizasyonu",
            "Otomatik (önerilen): yırtılma yok, V-Sync beklemesi yok; her yenilemede en yeni kare gösterilir, gecikme en düşük · V-Sync: her kare yenilemeyi bekler, Otomatik'ten en fazla bir yenileme daha uzun · Yırtılmaya izin ver: yırtılma çizgileri görünebilir",
            &["Yırtılmaya izin ver", "V-Sync", "Otomatik"],
            sync,
        ));
        c.rows.push(toggle("p:variable_refresh", "Değişken yenileme", "", flag(p, "variable_refresh")));
        c.rows.push(seg("p:output_rate", "Çıkış sınırı", "", &["Kapalı", "Ekranı takip et", "Özel"], rate));
        if rate == 2 {
            let fps = num(p, "custom_fps");
            c.rows.push(slider("p:custom_fps", "Özel sınır", "", fps, 24.0, 360.0, 1.0, 60.0, format!("{:.3} FPS", fps)));
        }
        c.rows.push(seg("p:nvidia_low_latency", "NVIDIA Low Latency", "Video açıldığında uygulanır", &["Kapalı", "Açık"], int(p, "nvidia_low_latency")));
        out.push(c);

        let mut c = card("hdr", "HDR", "", 0xE58BD9);
        let sdr = flag(s, "force_sdr_preview");
        let mode = int(s, "hdr_output_mode");
        c.summary = if sdr {
            i18n::tr("SDR önizlemeyi zorla")
        } else {
            i18n::tr(["HDR10", "scRGB kayan nokta"].get(mode as usize).copied().unwrap_or(""))
        };
        c.rows.push(toggle(
            "s:force_sdr_preview",
            "SDR önizlemeyi zorla",
            "HDR kaynaklar da SDR olarak gösterilir; yakalama kartının “SDR olarak göster” ayarıyla aynıdır",
            sdr,
        ));
        c.rows.push(seg("s:hdr_output_mode", "HDR çıkış biçimi", "Kare üretimi yolu HDR10'a sabittir; Windows HDR açık olmalı", &["HDR10", "scRGB kayan nokta"], mode));
        out.push(c);
        out
    }
}

/// One Neural Rendering layer (NrLayerEditor.qml, its value lists)
fn nr_layer_card(i: usize, count: usize, l: &Map<String, Value>, runtime: i64) -> Card {
    let amd = runtime == 4;
    let on = flag(l, "enabled");
    let policy = int(l, "policy");
    let manual = (125..=200).contains(&policy);
    let key = |k: &str| format!("layer:{i}/{k}");
    let mut c = card(NR_CARDS[i], "", "", 0xFF8A3D);
    c.title = format!("{}{}", i18n::tr("NR katmanı "), i + 1);
    let look = format!("{} · {} {:.2}", nr_size_label(policy), i18n::tr("Model gücü").to_lowercase(), num(l, "intensity"));
    c.summary = if on { look } else { format!("{} · {look}", i18n::tr("Kapalı")) };
    // The only layer goes on and off with the card above
    c.switch = (count > 1).then_some(on);
    let mut rows = Vec::new();
    rows.push(select(
        &key("size"),
        "Dahili işleme çözünürlüğü",
        if amd { "AMD NR'nin piksel bütçesi en fazla 1080p" } else { "Dahili alt örnekleme · çıkış boyutu değişmez" },
        &NR_SIZES.iter().map(|(label, _)| *label).chain(["Manuel"]).collect::<Vec<_>>(),
        if manual { NR_SIZES.len() as i64 } else { NR_SIZES.iter().position(|(_, id)| *id == policy).map_or(-1, |p| p as i64) },
    ));
    if manual {
        rows.push(slider(&key("pct"), "İşleme ölçeği", "Bırakınca uygula · iki boyutu da ölçekle", (policy - 100) as f64, 25.0, 100.0, 1.0, 100.0, i18n::pct(policy - 100)));
    }
    let value = |(k, label, hint, max, def): NrValue| {
        let v = num(l, k);
        slider(&key(k), label, hint, v, 0.0, max, 0.01, def, format!("{v:.2}"))
    };
    rows.push(value(("intensity", "Model gücü", "", 1.0, 1.0)));
    if runtime != 3 {
        let hint = if amd {
            "Açık: Küçük model. Kapalı: Orijinal model. Her katman bağımsız seçer. Değiştirmek NR'yi yeniden oluşturur ve görüntüyü değiştirebilir."
        } else {
            "Açık: yeni model B. Kapalı: eski model A. Değiştirmek NR'yi yeniden oluşturur ve görüntüyü değiştirebilir."
        };
        rows.push(toggle(&key("performance"), "Performans modelini kullan", hint, flag(l, "performance")));
    }

    if !amd {
        rows.push(header("Model parametreleri"));
        rows.push(value(("tone", "Yerel ton", "", 1.0, 1.0)));
        rows.push(value(("structure", "Yerel yapı", "", 1.0, 1.0)));
        let skin = num(l, "skin");
        rows.push(seg(&key("skin_mode"), "Cilt · doğrulanmadı", "", &["Belirtilmedi", "Özel"], (skin >= 0.0) as i64));
        if skin >= 0.0 {
            rows.push(value(("skin", "Cilt değeri", "", 2.0, 0.0)));
        }
        rows.push(seg(&key("style"), "Stil · deneysel", "", &["0", "1", "2"], int(l, "style")));
        rows.push(toggle(&key("auto_mask"), "Otomatik maske · deneysel", "", flag(l, "auto_mask")));
        rows.push(toggle(&key("ui_correction"), "UI düzeltmesi · doğrulanmadı", "", flag(l, "ui_correction")));
    }

    rows.push(header("İyileştirme değişimi"));
    rows.extend(NR_CHANGE.map(value));

    let correction = flag(l, "correction.enabled");
    rows.push(header("Görüntü düzeltme"));
    rows.push(toggle(&key("correction.enabled"), "Düzeltmeyi etkinleştir", "Kapalıyken orijinal artık kazanç 5'e kadar korunur", correction));
    if correction {
        let automatic = flag(l, "correction.automatic");
        rows.push(seg(&key("correction_mode"), "Düzeltme modu", "", &["Otomatik", "Manuel"], !automatic as i64));
        if automatic {
            rows.push(value(("correction.amount", "Otomatik düzeltme miktarı", "0 ham değişiklikleri korur; 1 bu stilin tam düzeltmesini uygular", 1.0, 1.0)));
        } else {
            rows.extend(NR_CORRECTION.map(value));
            rows.push(row("button", &key("auto_values"), "Bu stilin otomatik değerlerini kullan", ""));
        }
        rows.push(note("Otomatik değerler 0/1/2 stillerine göre ayarlıdır. Elle ayarlar renk, açıklık ve gölgeleri ayrı ayrı korur ve ilgili değişimleri azaltır. Zamansal kararlılık optik akış kullanır; mod değiştirmek elle girilen değerleri korur."));
    }

    rows.push(header("Deneysel"));
    let temporal = flag(l, "temporal");
    let hint = if correction {
        "Zamansal kararlılığı görüntü düzeltme yönetiyor; düzeltme kapanınca bu ayar geri gelir"
    } else {
        "Optik akış gerekir; kapalıyken zamansal birikim yapılmaz"
    };
    rows.push(disabled(toggle(&key("temporal"), "Zamansal titreme önleme", hint, temporal), correction));
    if temporal {
        rows.push(disabled(
            select(
                &key("anti_flicker"),
                "Titreme önleme düzeyi",
                "Statik en kararlı, optik akış varsayılan, düşük frekans yüksek frekans ayrıntıyı korur",
                &["Statik birikim", "Birikimli akış · varsayılan", "Birikimli akış+", "Düşük frekanslı zamansal yeniden oluşturma"],
                int(l, "anti_flicker") - 1,
            ),
            correction,
        ));
    }
    if amd {
        rows.push(note("AMD NR (deneysel): RX 7000 / 9000 ayrı çalışma zamanları kullanır ve HIP 7 gerektirir. Performans modu Small'u, kapalı Original'i seçer. Dahili işleme 1080p piksel bütçesi içinde yüzdeleri destekler. RX 7000 varsayılan stili kullanır; RX 9000 çalışma zamanı yapılandırmasını korur. Yerel HDR tabanını korur ve SDR vekil iyileştirmesini yeniden oluşturur. RX 7000 donanım doğrulaması hâlâ gerekli."));
    }
    // Usable while the layer is off too: it can be set up first (NrLayerEditor.qml)
    c.rows = rows;
    c.removable = count > 1;
    let labels: Vec<&str> = nr_actions(count).iter().map(|(label, _)| *label).collect();
    c.rows.insert(0, ProRow { options: strings(&labels), ..row("actions", &key("act"), "", "") });
    c
}

fn pick_p(keys: &[&str]) -> Map<String, Value> {
    let d = default_presentation();
    keys.iter().filter_map(|k| d.get(*k).map(|v| (k.to_string(), v.clone()))).collect()
}

/// An engine status text, translated with the catalogue (the engine reports Chinese source strings)
fn text_of(snap: &Value, key: &str) -> String {
    let raw = snap.get(key).and_then(Value::as_str).unwrap_or("");
    if raw.is_empty() { String::new() } else { crate::i18n::text(raw) }
}

/// From the engine's frame statistics: total, budget, the dearest layer
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
fn frame_time(f: &Value, layers: usize) -> Option<(f64, f64, f64)> {
    let n = |v: Option<&Value>| v.and_then(Value::as_f64).filter(|v| *v > 0.005);
    let gpu = |k: &str| n(f.get("gpu").and_then(|g| g.get(k)));
    let shared = gpu("nr").map(|t| t / layers.max(1) as f64);
    let dearest = (0..4).filter_map(|k| gpu(&format!("nr{k}"))).fold(None, |a: Option<f64>, b| Some(a.map_or(b, |a| a.max(b))));
    Some((n(f.get("total_ms"))?, n(f.get("budget_ms"))?, dearest.or(shared).unwrap_or(0.0)))
}

fn to_card(c: Card, open: &HashSet<String>, rows: Rc<VecModel<ProRow>>) -> ProCard {
    ProCard {
        id: c.id.into(),
        title: c.title.into(),
        about: c.about.into(),
        summary: c.summary.into(),
        switchable: c.switch.is_some(),
        on: c.switch.unwrap_or(false),
        switch_enabled: true,
        removable: c.removable,
        open: open.contains(c.id),
        hue: c.hue,
        rows: ModelRc::from(rows),
    }
}

/// `--pro-shots <prefix>`: the panel alone in its own window, one picture per tab with every card open
/// (`<prefix>1-kalite.png` ...), taken with Window::take_snapshot; `--exit` quits after the last one
pub fn shots(prefix: String) -> Option<(crate::ProTestWindow, Rc<Pro<crate::ProTestWindow>>)> {
    // Honour `--data-dir` language preference when shooting the standalone Pro window
    let args: Vec<String> = std::env::args().collect();
    if let Some(dir) = args.windows(2).find(|w| w[0] == "--data-dir").map(|w| std::path::PathBuf::from(&w[1])) {
        let store = crate::prefs::Prefs::load(&dir);
        let lang = store.get("language").and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| "auto".into());
        i18n::set_language(&lang);
    }
    let win = crate::ProTestWindow::new().ok()?;
    let tr = win.global::<crate::Tr>();
    tr.on_lookup(|_rev, s| SharedString::from(i18n::tr(s.as_str())));
    tr.on_lookup1(|_rev, s, a| SharedString::from(i18n::tr_args(s.as_str(), &[a.as_str()])));
    tr.on_lookup2(|_rev, s, a, b| SharedString::from(i18n::tr_args(s.as_str(), &[a.as_str(), b.as_str()])));
    tr.set_lang(SharedString::from(i18n::current_language()));
    tr.set_rev(1);
    #[cfg(feature = "engine")]
    let pro = bind(&win, Rc::new(|| None));
    #[cfg(not(feature = "engine"))]
    let pro = bind(&win);
    pro.open.borrow_mut().extend(
        ["aa", "sr", "vhdr", "nr", "nr1", "hold", "reuse", "fg", "flow", "color", "vol", "sync", "tracks", "pres", "hdr"].iter().map(|s| s.to_string()),
    );
    win.show().ok()?;
    let names = ["1-kalite", "2-kare-uretimi", "3-renk", "4-ses", "5-ekran"];
    let exit = std::env::args().any(|a| a == "--exit");
    for (i, name) in names.iter().enumerate() {
        let (w, p) = (win.as_weak(), pro.clone());
        slint::Timer::single_shot(std::time::Duration::from_millis(1500 + i as u64 * 900), move || {
            if let Some(win) = w.upgrade() {
                win.global::<ProState>().set_tab(i as i32);
                p.rebuild(true);
            }
        });
        let (w, path) = (win.as_weak(), format!("{prefix}{name}.png"));
        let last = i + 1 == names.len();
        slint::Timer::single_shot(std::time::Duration::from_millis(1500 + i as u64 * 900 + 600), move || {
            if let Some(win) = w.upgrade() {
                if let Ok(img) = win.window().take_snapshot() {
                    let _ = save_rgba(&path, img.width(), img.height(), img.as_bytes());
                }
            }
            if last && exit {
                let _ = slint::quit_event_loop();
            }
        });
    }
    Some((win, pro))
}

fn save_rgba(path: &str, w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    let path = std::path::Path::new(path);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut wr = enc.write_header().map_err(|e| e.to_string())?;
    wr.write_image_data(rgba).map_err(|e| e.to_string())
}
