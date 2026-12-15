// Oviora's settings store for the Rust app, in the files and formats the C++ app writes, but always in the Rust
// app's own data folder (never the installed app's):
//   * qml-preferences.v1.json: the `oviora.preferences` map (QmlPlayerBridge_p.h loadPrefs / savePrefs, the keys
//     and checks of bridge/Preferences.cpp setPreference); also "volume" (0..1) as the C++ app keeps it;
//   * remoteplay/settings.ini: the PS5 stream sets (`oviora.ps5` / ps5Set, bridge/RemotePlay.cpp): [Stream],
//     [StreamInternet], [RemotePlay];
//   * altyazi.json: the subtitle page's config (subtitle/SubtitleTranslator.cpp defaultConfig / saveConfig).
// Keys from the settings screens: plain ("hideCursor"), "ps5.<form key>" ("ps5.remoteBitrateMbps"),
// "sub.<config key>", "mouseAim.<field>" (one field of the mouseAim object) and "padMenuButtons.<0..3>".
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use oviora_platform::ini::IniDoc;
use serde_json::{json, Map, Value};

/// The PS5 bit rate steps of older windows (kPs5Bitrates, Mbps)
const PS5_BITRATES: [i64; 8] = [5, 10, 15, 20, 30, 50, 80, 100];

/// PS5 video profile resolved from `[Stream]` (home) or `[StreamInternet]` (internet), matching
/// `src/ui/bridge/RemotePlay.cpp` `ps5Video`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamSettings {
    pub resolution_height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec_h265: bool,
    pub hdr: bool,
}

const DEFAULT_HOME_STREAM: StreamSettings = StreamSettings {
    resolution_height: 1080,
    fps: 60,
    bitrate_kbps: 15_000,
    codec_h265: false,
    hdr: false,
};

const DEFAULT_INTERNET_STREAM: StreamSettings = StreamSettings {
    resolution_height: 720,
    fps: 60,
    bitrate_kbps: 8_000,
    codec_h265: true,
    hdr: false,
};

static ACTIVE_STREAM_SETTINGS: Mutex<[StreamSettings; 2]> =
    Mutex::new([DEFAULT_HOME_STREAM, DEFAULT_INTERNET_STREAM]);

/// Current PS5 stream settings for the home network (`internet = false`) or internet (`internet = true`).
/// Updated whenever `Prefs` loads or a `ps5.*` setting changes.
#[allow(dead_code)]
static ACTIVE_MIC: Mutex<(bool, String)> = Mutex::new((false, String::new()));

/// Ayarlar → Ses: (microphone on when a stream starts, the chosen microphone; "" = Windows default).
pub fn mic_settings() -> (bool, String) {
    ACTIVE_MIC.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn stream_settings(internet: bool) -> StreamSettings {
    ACTIVE_STREAM_SETTINGS.lock().unwrap_or_else(|e| e.into_inner())[usize::from(internet)]
}

/// Tuşlar → Fareyle nişan alma: the stored map over these (KeysPage.qml mouseAimDefaults; F8 = Qt::Key_F8)
pub fn mouse_aim_defaults() -> Map<String, Value> {
    let v = json!({ "enabled": false, "sensitivity": 50, "accel": 30, "invert_y": false, "left": 1, "right": 2, "middle": 5,
                    "x1": 0, "x2": 0, "wheel_up": 0, "wheel_down": 0, "ads": 100, "deadzone": 18, "toggle_key": 0x0100_0037 });
    v.as_object().cloned().unwrap_or_default()
}

/// altyazi.json's defaults (SubtitleTranslator.cpp defaultConfig)
fn subtitle_defaults() -> Map<String, Value> {
    let v = json!({
        "enabled": false, "engine": 0, "deeplKey": "", "llmUrl": "http://127.0.0.1:11434/api/chat",
        "llmModel": "translategemma:4b", "llmKey": "", "sourceLang": "en", "targetLang": "tr",
        "regionX": 0.10, "regionY": 0.78, "regionW": 0.80, "regionH": 0.17, "threshold": 180,
        "requireOutline": true, "centeredOnly": true, "debugDump": false, "useDictionary": true,
        "sharedMemory": true, "intervalMs": 100, "fontRel": 1.0, "boxOpacity": 0, "coverOriginal": true,
        "showRegion": false, "showSource": false
    });
    v.as_object().cloned().unwrap_or_default()
}

/// Qt key codes the mouse-aim release key may take (F6..F10, Scroll Lock, Pause)
pub const AIM_TOGGLE_KEYS: [i64; 7] = [0x0100_0035, 0x0100_0036, 0x0100_0037, 0x0100_0038, 0x0100_0039, 0x0100_0026, 0x0100_0008];

pub struct Prefs {
    dir: PathBuf,
    qml: Map<String, Value>,
    sub: Map<String, Value>,
    ini: IniDoc,
    dirty: [bool; 3], // qml, sub, ini
}

fn read_json(path: &Path) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => Some(m),
        // A damaged file is kept and the defaults used (loadPrefs)
        _ => None,
    }
}

/// QSaveFile's way: a temporary next to the target, then a rename over it
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// QJsonDocument::Indented: four spaces, keys in order (serde_json's map is sorted like QJsonObject)
fn json_bytes(map: &Map<String, Value>) -> Vec<u8> {
    // serde_json indents by two; strings hold no raw line breaks, so doubling each line's indent is exact
    let text = serde_json::to_string_pretty(map).unwrap_or_else(|_| "{}".into());
    let mut out = String::with_capacity(text.len() * 5 / 4);
    for line in text.lines() {
        let body = line.trim_start_matches(' ');
        out.push_str(&" ".repeat((line.len() - body.len()) * 2));
        out.push_str(body);
        out.push('\n');
    }
    out.into_bytes()
}

fn as_int(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)).or_else(|| v.as_bool().map(i64::from))
}

fn int_in(v: &Value, low: i64, high: i64) -> Option<Value> {
    as_int(v).filter(|n| (low..=high).contains(n)).map(Value::from)
}

fn choice(v: &Value, allowed: &[&str]) -> Option<Value> {
    v.as_str().filter(|s| allowed.contains(s)).map(Value::from)
}

impl Prefs {
    pub fn load(data_dir: &Path) -> Prefs {
        let qml = read_json(&data_dir.join("qml-preferences.v1.json")).unwrap_or_default();
        let mut sub = subtitle_defaults();
        if let Some(saved) = read_json(&data_dir.join("altyazi.json")) {
            for (k, d) in sub.iter_mut() {
                if let Some(v) = saved.get(k) {
                    // Kept only in the default's type (loadConfig converts)
                    let same = matches!((&*d, v), (Value::Bool(_), Value::Bool(_)) | (Value::Number(_), Value::Number(_)) | (Value::String(_), Value::String(_)));
                    if same {
                        *d = v.clone();
                    }
                }
            }
        }
        let ini = std::fs::read_to_string(data_dir.join("remoteplay").join("settings.ini")).map(|t| IniDoc::parse(&t)).unwrap_or_default();
        Prefs { dir: data_dir.to_path_buf(), qml, sub, ini, dirty: [false; 3] }
    }

    #[allow(dead_code)]
    pub fn is_dirty(&self) -> bool {
        self.dirty.iter().any(|d| *d)
    }

    /// Writes what changed; the first failure is returned (the rest are still tried)
    pub fn save(&mut self) -> std::io::Result<()> {
        let mut result = Ok(());
        if self.dirty[0] {
            let r = write_atomic(&self.dir.join("qml-preferences.v1.json"), &json_bytes(&self.qml));
            self.dirty[0] = r.is_err();
            result = result.and(r);
        }
        if self.dirty[1] {
            // The migration marks saveConfig always writes, so the C++ app does not migrate our values again
            let mut all = self.sub.clone();
            for k in ["speed2", "speed3", "cleanCover"] {
                all.insert(k.into(), Value::Bool(true));
            }
            let r = write_atomic(&self.dir.join("altyazi.json"), &json_bytes(&all));
            self.dirty[1] = r.is_err();
            result = result.and(r);
        }
        if self.dirty[2] {
            let r = write_atomic(&self.dir.join("remoteplay").join("settings.ini"), self.ini.to_text().as_bytes());
            self.dirty[2] = r.is_err();
            result = result.and(r);
        }
        result
    }

    // ------------------------------------------------------------------ reading

    pub fn get(&self, key: &str) -> Option<Value> {
        if let Some(k) = key.strip_prefix("ps5.") {
            return self.ps5_get(k);
        }
        if let Some(k) = key.strip_prefix("sub.") {
            return self.sub.get(k).cloned();
        }
        if let Some(k) = key.strip_prefix("mouseAim.") {
            return self.mouse_aim().get(k).cloned();
        }
        if let Some(n) = key.strip_prefix("padMenuButtons.").and_then(|n| n.parse::<usize>().ok()) {
            return Some(Value::from(self.pad_menu_buttons().get(n).copied().unwrap_or(0)));
        }
        self.qml.get(key).cloned()
    }

    /// The mouseAim object with its defaults filled in
    pub fn mouse_aim(&self) -> Map<String, Value> {
        let mut m = mouse_aim_defaults();
        if let Some(Value::Object(saved)) = self.qml.get("mouseAim") {
            for (k, v) in saved {
                m.insert(k.clone(), v.clone());
            }
        }
        m
    }

    fn pad_menu_buttons(&self) -> Vec<i64> {
        match self.qml.get("padMenuButtons") {
            Some(Value::Array(a)) if a.len() == 4 => a.iter().map(|v| as_int(v).unwrap_or(0)).collect(),
            _ => vec![9, 10, 11, 12],
        }
    }

    /// The saved keyMap: old button value -> Qt key, only the changed ones
    pub fn key_map(&self) -> Map<String, Value> {
        match self.qml.get("keyMap") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        }
    }

    pub fn pad_button_map_len(&self) -> usize {
        match self.qml.get("padButtonMap") {
            Some(Value::Object(m)) => m.len(),
            _ => 0,
        }
    }

    /// Hidden LAN consoles (`hiddenConsoles`: array of `{id, name}`)
    pub fn hidden_consoles(&self) -> Vec<(String, String)> {
        let Some(Value::Array(arr)) = self.qml.get("hiddenConsoles") else {
            return Vec::new();
        };
        arr.iter()
            .filter_map(|v| {
                let obj = v.as_object()?;
                let id = obj.get("id")?.as_str()?.to_string();
                if id.is_empty() {
                    return None;
                }
                let name = obj.get("name").and_then(Value::as_str).unwrap_or("PS5").to_string();
                Some((id, if name.is_empty() { "PS5".to_string() } else { name }))
            })
            .collect()
    }

    pub fn unhide_console(&mut self, id: &str) -> bool {
        let Some(Value::Array(arr)) = self.qml.get("hiddenConsoles") else {
            return false;
        };
        let next: Vec<Value> = arr
            .iter()
            .filter(|v| v.as_object().and_then(|o| o.get("id")).and_then(Value::as_str) != Some(id))
            .cloned()
            .collect();
        if next.len() == arr.len() {
            return false;
        }
        self.put("hiddenConsoles", Value::Array(next))
    }

    /// Resolves `[Stream]` (`internet = false`) or `[StreamInternet]` (`internet = true`) into the
    /// exact video parameters `bridge/RemotePlay.cpp::ps5Video` sends to the PS5.
    pub fn stream_settings(&self, internet: bool) -> StreamSettings {
        let (q_key, c_key, a_key, m_key) = if internet {
            ("remoteQuality", "remoteCodec", "remoteBitrateAuto", "remoteBitrateMbps")
        } else {
            ("quality", "codec", "bitrateAuto", "bitrateMbps")
        };
        let q = self.ps5_get(q_key).and_then(|v| v.as_i64()).unwrap_or(if internet { 1 } else { 3 }).clamp(0, 3);
        let resolution_height = if q < 2 { 720 } else { 1080 };
        let fps = if q == 0 || q == 2 { 30 } else { 60 };
        let codec = self.ps5_get(c_key).and_then(|v| v.as_i64()).unwrap_or(if internet { 1 } else { 0 }).clamp(0, 2);
        let automatic = self.ps5_get(a_key).and_then(|v| v.as_bool()).unwrap_or(true);
        let bitrate_kbps = if automatic {
            if internet {
                8_000
            } else if resolution_height == 1080 {
                15_000
            } else {
                10_000
            }
        } else {
            let mbps = self.ps5_get(m_key).and_then(|v| v.as_i64()).unwrap_or(if internet { 10 } else { 15 }).clamp(2, 100);
            (mbps as u32) * 1_000
        };
        StreamSettings {
            resolution_height,
            fps,
            bitrate_kbps,
            codec_h265: codec >= 1,
            hdr: codec == 2,
        }
    }

    /// Publishes both home and internet stream settings to the module-level cache read by `prefs::stream_settings`.
    pub fn publish_stream_settings(&self) {
        let mut g = ACTIVE_STREAM_SETTINGS.lock().unwrap_or_else(|e| e.into_inner());
        g[0] = self.stream_settings(false);
        g[1] = self.stream_settings(true);
        // The microphone choices the stream reads (stream.rs)
        let start = self.get("micStartOn").and_then(|v| v.as_bool()).unwrap_or(false);
        let device = self.get("micDevice").and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        *ACTIVE_MIC.lock().unwrap_or_else(|e| e.into_inner()) = (start, device);
    }

    fn ini_int(&self, section: &str, key: &str) -> Option<i64> {
        // GetPrivateProfileInt: the leading number, -1 / absent when there is none
        let s = self.ini.get(section, key)?;
        let digits: String = s.trim().chars().enumerate().take_while(|(i, c)| c.is_ascii_digit() || (*i == 0 && *c == '-')).map(|(_, c)| c).collect();
        digits.parse().ok()
    }

    /// `oviora.ps5` as ps5Load builds it (the defaults, the old step index, the automatic bit rate)
    fn ps5_get(&self, key: &str) -> Option<Value> {
        let stream = |k: &str| self.ini_int("Stream", k).filter(|v| *v >= 0);
        let internet = |k: &str, fallback: i64, high: i64| self.ini_int("StreamInternet", k).filter(|v| (0..=high).contains(v)).unwrap_or(fallback);
        let mbps = |section: &str, step: i64| {
            self.ini_int(section, "mbps").filter(|v| (2..=100).contains(v)).unwrap_or(PS5_BITRATES[step.clamp(0, 7) as usize])
        };
        let v = match key {
            "quality" => Value::from(stream("quality").unwrap_or(3).clamp(0, 3)),
            "codec" => Value::from(stream("codec").unwrap_or(0).clamp(0, 2)),
            "viewOnly" => Value::Bool(stream("viewOnly").unwrap_or(0) != 0),
            "bitrateAuto" => Value::Bool(match stream("bitrateAuto") {
                Some(v) => v != 0,
                None => self.ini_int("Stream", "bitrate").unwrap_or(100) == 100,
            }),
            "bitrateMbps" => Value::from(mbps("Stream", stream("bitrate").unwrap_or(2))),
            "remoteQuality" => Value::from(internet("quality", 1, 3)),
            "remoteCodec" => Value::from(internet("codec", 1, 2)),
            "remoteBitrateAuto" => Value::Bool(internet("bitrateAuto", 1, 1) != 0),
            "remoteBitrateMbps" => Value::from(mbps("StreamInternet", internet("bitrate", 1, 7))),
            "adaptive" => Value::Bool(stream("adaptive").unwrap_or(0) > 0),
            "smoothing" => Value::Bool(self.ini_int("Stream", "smoothing").unwrap_or(1) != 0),
            "decode" => Value::from(self.ini_int("RemotePlay", "DecodeMode").unwrap_or(0).clamp(0, 2)),
            "sampling" => Value::from(self.ini_int("RemotePlay", "FineSampling").unwrap_or(1).clamp(0, 1)),
            _ => return None,
        };
        Some(v)
    }

    // ------------------------------------------------------------------ writing

    /// Sets a value after the C++ app's checks; false when refused or unchanged
    pub fn set(&mut self, key: &str, value: Value) -> bool {
        if let Some(k) = key.strip_prefix("ps5.") {
            return self.ps5_set(k, &value);
        }
        if let Some(k) = key.strip_prefix("sub.") {
            return self.sub_set(k, value);
        }
        if let Some(k) = key.strip_prefix("mouseAim.") {
            let Some(v) = check_mouse_aim(k, &value) else { return false };
            let mut m = self.mouse_aim();
            if m.get(k) == Some(&v) {
                return false;
            }
            m.insert(k.to_string(), v);
            return self.put("mouseAim", Value::Object(m));
        }
        if let Some(n) = key.strip_prefix("padMenuButtons.").and_then(|n| n.parse::<usize>().ok()) {
            let (Some(b), true) = (int_in(&value, 0, 16), n < 4) else { return false };
            let mut list = self.pad_menu_buttons();
            list[n] = b.as_i64().unwrap_or(0);
            return self.put("padMenuButtons", Value::from(list));
        }
        if key == "volume" {
            let Some(f) = value.as_f64() else { return false };
            if !f.is_finite() {
                return false;
            }
            return self.set_volume(f);
        }
        let Some(v) = check_preference(key, &value) else {
            eprintln!("prefs: {key}={value} refused");
            return false;
        };
        self.put(key, v)
    }

    /// Applies several mouseAim fields at once (for the ready-made layouts on Tuşlar)
    pub fn set_mouse_aim_fields(&mut self, fields: &[(&str, Value)]) -> bool {
        let mut m = self.mouse_aim();
        let mut changed = false;
        for (k, raw) in fields {
            let Some(v) = check_mouse_aim(k, raw) else { return false };
            if m.get(*k) != Some(&v) {
                m.insert((*k).to_string(), v);
                changed = true;
            }
        }
        if !changed {
            return false;
        }
        self.put("mouseAim", Value::Object(m))
    }

    fn put(&mut self, key: &str, v: Value) -> bool {
        if self.qml.get(key) == Some(&v) {
            return false;
        }
        self.qml.insert(key.to_string(), v);
        self.dirty[0] = true;
        true
    }

    /// Kept like oviora.volume: 0..1, saved with the preferences
    pub fn set_volume(&mut self, v: f64) -> bool {
        self.put("volume", json!((v.clamp(0.0, 1.0) * 1000.0).round() / 1000.0))
    }

    fn sub_set(&mut self, key: &str, value: Value) -> bool {
        let Some(default) = self.sub.get(key) else { return false };
        let v = match (default, &value) {
            (Value::Bool(_), Value::Bool(_)) => value,
            (Value::String(_), Value::String(s)) => match key {
                "targetLang" | "sourceLang" => Value::String(s.trim().to_lowercase()),
                "deeplKey" | "llmUrl" | "llmModel" | "llmKey" => Value::String(s.trim().to_string()),
                _ => value,
            },
            // Whole numbers stay whole (threshold, intervalMs, boxOpacity, engine); fontRel and the region are real
            (Value::Number(d), _) if d.is_i64() => {
                let Some(n) = as_int(&value) else { return false };
                let valid = match key {
                    "engine" => (0..=4).contains(&n),
                    "threshold" => (50..=250).contains(&n),
                    "intervalMs" => (50..=1000).contains(&n),
                    "boxOpacity" => (0..=100).contains(&n),
                    _ => true,
                };
                if !valid {
                    return false;
                }
                Value::from(n)
            }
            (Value::Number(_), _) => {
                let Some(f) = value.as_f64() else { return false };
                if !f.is_finite() {
                    return false;
                }
                let rounded = (f * 1000.0).round() / 1000.0;
                let valid = match key {
                    "fontRel" => (0.5..=2.0).contains(&rounded),
                    "regionX" | "regionY" | "regionW" | "regionH" => (0.0..=1.0).contains(&rounded),
                    _ => true,
                };
                if !valid {
                    return false;
                }
                json!(rounded)
            }
            _ => return false,
        };
        if self.sub.get(key) == Some(&v) {
            return false;
        }
        self.sub.insert(key.to_string(), v);
        self.dirty[1] = true;
        true
    }

    /// Altyazı → Varsayılana döndür (SubtitleTranslator::resetDefaults): everything but enabled, deeplKey and llmKey
    pub fn reset_subtitles(&mut self) {
        let enabled = self.sub.get("enabled").cloned().unwrap_or(Value::Bool(false));
        let deepl_key = self.sub.get("deeplKey").cloned().unwrap_or_else(|| Value::String(String::new()));
        let llm_key = self.sub.get("llmKey").cloned().unwrap_or_else(|| Value::String(String::new()));
        self.sub = subtitle_defaults();
        self.sub.insert("enabled".into(), enabled);
        self.sub.insert("deeplKey".into(), deepl_key);
        self.sub.insert("llmKey".into(), llm_key);
        self.dirty[1] = true;
    }

    fn ini_put(&mut self, section: &str, key: &str, value: i64) {
        self.ini.set(section, key, &value.to_string());
        self.dirty[2] = true;
    }

    /// ps5Set: which keys go to which [section]
    fn ps5_set(&mut self, key: &str, value: &Value) -> bool {
        let as_bool = |v: &Value| v.as_bool().or_else(|| as_int(v).map(|n| n != 0));
        match key {
            "quality" | "codec" | "decode" | "sampling" | "remoteQuality" | "remoteCodec" => {
                let high = match key {
                    "quality" | "remoteQuality" => 3,
                    "sampling" => 1,
                    _ => 2,
                };
                let Some(n) = as_int(value).filter(|n| (0..=high).contains(n)) else { return false };
                if self.ps5_get(key) == Some(Value::from(n)) {
                    return false;
                }
                match key {
                    "quality" | "codec" => self.ini_put("Stream", key, n),
                    "remoteQuality" => self.ini_put("StreamInternet", "quality", n),
                    "remoteCodec" => self.ini_put("StreamInternet", "codec", n),
                    "decode" => self.ini_put("RemotePlay", "DecodeMode", n),
                    _ => self.ini_put("RemotePlay", "FineSampling", n),
                }
            }
            "bitrateMbps" | "remoteBitrateMbps" => {
                let Some(n) = as_int(value).filter(|n| (2..=100).contains(n)) else { return false };
                let auto_key = if key == "bitrateMbps" { "bitrateAuto" } else { "remoteBitrateAuto" };
                let was_auto = self.ps5_get(auto_key) == Some(Value::Bool(true));
                if !was_auto && self.ps5_get(key) == Some(Value::from(n)) {
                    return false;
                }
                let section = if key == "bitrateMbps" { "Stream" } else { "StreamInternet" };
                self.ini_put(section, "mbps", n);
                // A typed or slid rate leaves "Otomatik"
                self.ini_put(section, "bitrateAuto", 0);
            }
            "bitrateAuto" | "remoteBitrateAuto" => {
                let Some(b) = as_bool(value) else { return false };
                if self.ps5_get(key) == Some(Value::Bool(b)) {
                    return false;
                }
                self.ini_put(if key == "bitrateAuto" { "Stream" } else { "StreamInternet" }, "bitrateAuto", i64::from(b));
            }
            "viewOnly" | "adaptive" | "smoothing" => {
                let Some(b) = as_bool(value) else { return false };
                if self.ps5_get(key) == Some(Value::Bool(b)) {
                    return false;
                }
                self.ini_put("Stream", key, i64::from(b));
            }
            _ => return false,
        }
        true
    }
}

fn check_mouse_aim(k: &str, v: &Value) -> Option<Value> {
    match k {
        "enabled" | "invert_y" => v.as_bool().map(Value::Bool),
        "sensitivity" => int_in(v, 1, 100),
        "accel" => int_in(v, 0, 100),
        "left" | "right" | "middle" | "x1" | "x2" | "wheel_up" | "wheel_down" => int_in(v, 0, 16),
        "ads" => int_in(v, 20, 100),
        "deadzone" => int_in(v, 0, 35),
        "toggle_key" => as_int(v).filter(|n| AIM_TOGGLE_KEYS.contains(n)).map(Value::from),
        _ => None,
    }
}

/// bridge/Preferences.cpp setPreference: the keys the settings screens write, with the same checks
fn check_preference(key: &str, v: &Value) -> Option<Value> {
    const FLAGS: [&str; 17] = [
        "padMenuCombo", "keyboardMouse", "keyboardPlay", "mouseTouch", "padBackground", "legacyPads", "showStreamStats",
        "ambientBarsOn", "micStartOn", "fullscreenDoubleClick", "hideCursor", "audioForceStereo", "streamerMode",
        "discordPresence", "subtitleEnabled", "fgHintShown", "holdCompare",
    ];
    if FLAGS.contains(&key) {
        return v.as_bool().map(Value::Bool);
    }
    match key {
        "disconnectAction" => choice(v, &["ask", "sleep", "nothing"]),
        "suspendAction" => choice(v, &["sleep", "nothing"]),
        "streamWindow" => choice(v, &["normal", "maximized", "fullscreen"]),
        "streamMenuSide" => choice(v, &["right", "left"]),
        "gyroAim" => choice(v, &["off", "l2", "always"]),
        "language" => choice(v, &["auto", "tr", "en", "de"]),
        "winterMode" => choice(v, &["on", "off"]),
        "weakLinkWarning" => int_in(v, 1, 20),
        "hideCursorSeconds" => int_in(v, 1, 10),
        "ambientBars" => int_in(v, 10, 100),
        "rumbleStrength" => int_in(v, 0, 5),
        "hapticStrength" => int_in(v, 0, 200),
        "gyroAimSens" => int_in(v, 2, 40),
        "micDevice" => v.as_str().filter(|s| s.chars().count() <= 256).map(Value::from),
        "audioDevice" | "autoConnect" => v.as_str().map(Value::from),
        // PS5 button (0..15) -> the pad button that presses it; only changed ones
        "padButtonMap" => {
            let m = v.as_object()?;
            let mut out = Map::new();
            for (k, val) in m {
                let b: i64 = k.parse().ok()?;
                let src = as_int(val)?;
                if !(0..=15).contains(&b) || !(0..=15).contains(&src) {
                    return None;
                }
                if b != src {
                    out.insert(k.clone(), Value::from(src));
                }
            }
            Some(Value::Object(out))
        }
        // Old button value (1 << 0 .. 1 << 25) -> Qt key; only the keys changed from the defaults
        "keyMap" => {
            let m = v.as_object()?;
            let mut out = Map::new();
            for (k, val) in m {
                let b: u64 = k.parse().ok()?;
                let code = as_int(val)?;
                if b == 0 || b > (1 << 25) || b & (b - 1) != 0 || code <= 0 || code == 0x01ff_ffff {
                    return None;
                }
                out.insert(k.clone(), Value::from(code));
            }
            Some(Value::Object(out))
        }
        // Görüntü → Dikey eşitleme: the C++ app keeps it in the engine's presentation (ui-session); the Rust app
        // keeps the choice here until the engine is wired to its own session store
        "displaySync" => int_in(v, 0, 2),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("oviora-prefs-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn round_trip_all_three_files() {
        let dir = temp_dir("rt");
        let mut p = Prefs::load(&dir);
        assert_eq!(p.get("ps5.quality"), Some(json!(3)));
        assert_eq!(p.get("ps5.bitrateAuto"), Some(json!(true)));
        assert_eq!(p.get("ps5.remoteBitrateMbps"), Some(json!(10)));
        assert!(p.set("hideCursor", json!(true)));
        assert!(!p.set("hideCursorSeconds", json!(99)));
        assert!(p.set("mouseAim.sensitivity", json!(70)));
        assert!(p.set("padMenuButtons.2", json!(1)));
        assert!(p.set("ps5.bitrateMbps", json!(40)));
        assert!(p.set("sub.fontRel", json!(1.2)));
        p.save().unwrap();
        let q = Prefs::load(&dir);
        assert_eq!(q.get("hideCursor"), Some(json!(true)));
        assert_eq!(q.get("mouseAim.sensitivity"), Some(json!(70)));
        assert_eq!(q.get("mouseAim.ads"), Some(json!(100)));
        assert_eq!(q.get("padMenuButtons.2"), Some(json!(1)));
        assert_eq!(q.get("ps5.bitrateMbps"), Some(json!(40)));
        assert_eq!(q.get("ps5.bitrateAuto"), Some(json!(false)));
        assert_eq!(q.get("sub.fontRel"), Some(json!(1.2)));
        let ini = std::fs::read_to_string(dir.join("remoteplay/settings.ini")).unwrap();
        assert!(ini.contains("[Stream]\r\nmbps=40\r\nbitrateAuto=0"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_map_rules() {
        let dir = temp_dir("km");
        let mut p = Prefs::load(&dir);
        assert!(p.set("keyMap", json!({ "8": 0x56 })));
        assert!(!p.set("keyMap", json!({ "3": 0x56 })));
        assert!(!p.set("keyMap", json!({ "8": 0 })));
        assert!(!p.set("keyMap", json!({ "8": 0x01ff_ffff })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stream_settings_home_and_internet() {
        let dir = temp_dir("stream");
        let mut p = Prefs::load(&dir);
        assert_eq!(
            p.stream_settings(false),
            StreamSettings { resolution_height: 1080, fps: 60, bitrate_kbps: 15_000, codec_h265: false, hdr: false }
        );
        assert_eq!(
            p.stream_settings(true),
            StreamSettings { resolution_height: 720, fps: 60, bitrate_kbps: 8_000, codec_h265: true, hdr: false }
        );

        // Switching home to 720p30 keeps auto bitrate -> 10 Mbps
        assert!(p.set("ps5.quality", json!(0)));
        assert_eq!(
            p.stream_settings(false),
            StreamSettings { resolution_height: 720, fps: 30, bitrate_kbps: 10_000, codec_h265: false, hdr: false }
        );
        // Setting bitrateMbps even equal to default step leaves auto
        assert!(p.set("ps5.bitrateMbps", json!(15)));
        assert_eq!(p.get("ps5.bitrateAuto"), Some(json!(false)));
        assert_eq!(p.stream_settings(false).bitrate_kbps, 15_000);

        // HDR codec
        assert!(p.set("ps5.codec", json!(2)));
        let home = p.stream_settings(false);
        assert!(home.codec_h265 && home.hdr);

        // Internet custom bitrate + 1080p30 + H.264
        assert!(p.set("ps5.remoteQuality", json!(2)));
        assert!(p.set("ps5.remoteCodec", json!(0)));
        assert!(p.set("ps5.remoteBitrateMbps", json!(25)));
        assert_eq!(
            p.stream_settings(true),
            StreamSettings { resolution_height: 1080, fps: 30, bitrate_kbps: 25_000, codec_h265: false, hdr: false }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn boundaries_and_defaults() {
        let dir = temp_dir("bounds");
        let mut p = Prefs::load(&dir);
        // Out-of-range values refused
        assert!(!p.set("weakLinkWarning", json!(0)));
        assert!(!p.set("weakLinkWarning", json!(21)));
        assert!(p.set("weakLinkWarning", json!(1)));
        assert!(p.set("weakLinkWarning", json!(20)));

        assert!(!p.set("ambientBars", json!(5)));
        assert!(!p.set("ambientBars", json!(105)));
        assert!(p.set("ambientBars", json!(10)));

        assert!(!p.set("rumbleStrength", json!(6)));
        assert!(!p.set("hapticStrength", json!(201)));
        assert!(!p.set("gyroAimSens", json!(1)));
        assert!(!p.set("gyroAimSens", json!(41)));
        assert!(!p.set("displaySync", json!(3)));
        assert!(p.set("displaySync", json!(0)));

        assert!(!p.set("language", json!("fr")));
        assert!(p.set("language", json!("de")));

        assert!(!p.set("ps5.bitrateMbps", json!(1)));
        assert!(!p.set("ps5.bitrateMbps", json!(101)));

        // Volume clamps into 0..=1
        assert!(p.set("volume", json!(1.5)));
        assert_eq!(p.get("volume"), Some(json!(1.0)));
        assert!(p.set("volume", json!(-0.2)));
        assert_eq!(p.get("volume"), Some(json!(0.0)));

        // Subtitle bounds & reset preserves enabled + API keys
        assert!(!p.set("sub.threshold", json!(49)));
        assert!(!p.set("sub.intervalMs", json!(1001)));
        assert!(!p.set("sub.fontRel", json!(2.5)));
        assert!(p.set("sub.enabled", json!(true)));
        assert!(p.set("sub.deeplKey", json!("  secret:fx  ")));
        assert_eq!(p.get("sub.deeplKey"), Some(json!("secret:fx")));
        assert!(p.set("sub.targetLang", json!(" DE ")));
        assert_eq!(p.get("sub.targetLang"), Some(json!("de")));
        assert!(p.set("sub.threshold", json!(200)));
        p.reset_subtitles();
        assert_eq!(p.get("sub.enabled"), Some(json!(true)));
        assert_eq!(p.get("sub.deeplKey"), Some(json!("secret:fx")));
        assert_eq!(p.get("sub.threshold"), Some(json!(180)));
        assert_eq!(p.get("sub.targetLang"), Some(json!("tr")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mouse_aim_and_pad_map() {
        let dir = temp_dir("aim");
        let mut p = Prefs::load(&dir);
        assert!(p.set_mouse_aim_fields(&[("left", json!(1)), ("x1", json!(4)), ("ads", json!(70))]));
        assert_eq!(p.get("mouseAim.x1"), Some(json!(4)));
        assert_eq!(p.get("mouseAim.ads"), Some(json!(70)));
        assert!(!p.set("mouseAim.toggle_key", json!(0x41)));
        assert!(p.set("mouseAim.toggle_key", json!(0x0100_0035)));

        // padButtonMap strips identity entries and rejects out-of-range
        assert!(p.set("padButtonMap", json!({ "0": 1, "2": 2 })));
        assert_eq!(p.pad_button_map_len(), 1);
        assert!(!p.set("padButtonMap", json!({ "0": 16 })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dirty_tracking_and_hidden_consoles() {
        let dir = temp_dir("hidden");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("qml-preferences.v1.json"),
            r#"{"hiddenConsoles":[{"id":"aa11bb22cc33","name":"Salon PS5"},{"id":"dd44ee55ff66","name":""}]}"#,
        )
        .unwrap();
        let mut p = Prefs::load(&dir);
        assert!(!p.is_dirty());
        assert_eq!(
            p.hidden_consoles(),
            vec![
                ("aa11bb22cc33".to_string(), "Salon PS5".to_string()),
                ("dd44ee55ff66".to_string(), "PS5".to_string()),
            ]
        );
        assert!(!p.unhide_console("missing"));
        assert!(p.unhide_console("aa11bb22cc33"));
        assert!(p.is_dirty());
        p.save().unwrap();
        assert!(!p.is_dirty());

        let q = Prefs::load(&dir);
        assert_eq!(q.hidden_consoles(), vec![("dd44ee55ff66".to_string(), "PS5".to_string())]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
