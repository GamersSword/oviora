// Oviora's settings store for the Rust app, in the files and formats the C++ app writes, but always in the Rust
// app's own data folder (never the installed app's):
//   * qml-preferences.v1.json: the `oviora.preferences` map (QmlPlayerBridge_p.h loadPrefs / savePrefs, the keys
//     and checks of bridge/Preferences.cpp setPreference); also "volume" (0..1) as the C++ app keeps it;
//   * remoteplay/settings.ini: the PS5 stream sets (`oviora.ps5` / ps5Set, bridge/RemotePlay.cpp): [Stream],
//     [StreamInternet], [RemotePlay];
//   * altyazi.json: the subtitle page's config (subtitle/SubtitleTranslator.cpp defaultConfig / saveConfig).
// Keys from the settings screens: plain ("hideCursor"), "ps5.<form key>" ("ps5.remoteBitrateMbps"),
// "sub.<config key>", "mouseAim.<field>" (one field of the mouseAim object) and "padMenuButtons.<0..3>".
use std::collections::HashMap;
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

/// Per-console stream quality overrides (`consoleQualityProfiles`), indexed by console id.
static ACTIVE_CONSOLE_STREAM_SETTINGS: Mutex<Option<HashMap<String, [StreamSettings; 2]>>> = Mutex::new(None);

/// Yayın › Yayın sonu › Kötü geçen yayından sonra kalite öner (`suggestLowerQuality`, default true).
static ACTIVE_SUGGEST_LOWER_QUALITY: Mutex<bool> = Mutex::new(true);

/// Current PS5 stream settings for the home network (`internet = false`) or internet (`internet = true`).
/// Updated whenever `Prefs` loads or a `ps5.*` setting changes.
#[allow(dead_code)]
static ACTIVE_MIC: Mutex<(bool, String)> = Mutex::new((false, String::new()));

/// Ctrl+O › Ayarlar › Oviora banner'ı & Banner konumu: `None` when turned off, else `"tl"|"tr"|"bl"|"br"`.
static ACTIVE_BANNER_CORNER: Mutex<Option<&'static str>> = Mutex::new(Some("tr"));

/// Ayarlar → Ses: (microphone on when a stream starts, the chosen microphone; "" = Windows default).
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
pub fn mic_settings() -> (bool, String) {
    ACTIVE_MIC.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Ctrl+O › Ayarlar: corner of the Oviora banner (`"tl"`, `"tr"`, `"bl"`, `"br"`), or `None` when off.
#[allow(dead_code)]
pub fn banner_corner() -> Option<&'static str> {
    *ACTIVE_BANNER_CORNER.lock().unwrap_or_else(|e| e.into_inner())
}

/// Yayın › Yayın sonu: whether to suggest lowering quality after a poor stream.
#[allow(dead_code)]
pub fn suggest_lower_quality() -> bool {
    *ACTIVE_SUGGEST_LOWER_QUALITY.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn stream_settings(internet: bool) -> StreamSettings {
    ACTIVE_STREAM_SETTINGS.lock().unwrap_or_else(|e| e.into_inner())[usize::from(internet)]
}

/// Resolves stream settings for an optional console id, falling back to the global profile.
pub fn stream_settings_for_console(internet: bool, console_id: Option<&str>) -> StreamSettings {
    if let Some(id) = console_id.filter(|s| !s.is_empty())
        && let Some(map) = ACTIVE_CONSOLE_STREAM_SETTINGS.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        && let Some(pair) = map.get(id)
    {
        return pair[usize::from(internet)];
    }
    stream_settings(internet)
}

/// Tuşlar → Fareyle nişan alma: the stored map over these (KeysPage.qml mouseAimDefaults; F8 = Qt::Key_F8)
pub fn mouse_aim_defaults() -> Map<String, Value> {
    let v = json!({ "enabled": false, "sensitivity": 50, "accel": 30, "invert_y": false, "left": 1, "right": 2, "middle": 5,
                    "x1": 0, "x2": 0, "wheel_up": 0, "wheel_down": 0, "ads": 100, "deadzone": 18, "toggle_key": 0x0100_0037 });
    v.as_object().cloned().unwrap_or_default()
}

/// The fields of altyazi.json that are secrets
const SUB_KEYS: [&str; 2] = ["deeplKey", "llmKey"];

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

pub struct Prefs {
    dir: PathBuf,
    qml: Map<String, Value>,
    sub: Map<String, Value>,
    ini: IniDoc,
    dirty: [bool; 3], // qml, sub, ini
}

fn read_json(path: &Path) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    match serde_json::from_str::<Value>(text) {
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
                        // The user's paid keys are kept encrypted for this Windows user; an older file has them plain
                        *d = match v.as_str() {
                            Some(s) if SUB_KEYS.contains(&k.as_str()) => Value::from(oviora_platform::secret::unprotect(s).as_str()),
                            _ => v.clone(),
                        };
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
            for k in SUB_KEYS {
                if let Some(Value::String(s)) = all.get_mut(k) {
                    *s = oviora_platform::secret::protect(s);
                }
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

    pub fn hide_console(&mut self, id: &str, name: &str) -> bool {
        let id = id.trim();
        if id.is_empty() {
            return false;
        }
        let mut arr = match self.qml.get("hiddenConsoles") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        if arr
            .iter()
            .any(|v| v.as_object().and_then(|o| o.get("id")).and_then(Value::as_str) == Some(id))
        {
            return false;
        }
        let label = if name.trim().is_empty() { "PS5" } else { name.trim() };
        arr.push(json!({ "id": id, "name": label }));
        self.put("hiddenConsoles", Value::Array(arr))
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

    /// Reads a quality profile field for `console_id` (`consoleQualityProfiles`), falling back to global `ps5.*`.
    pub fn console_quality_get(&self, console_id: &str, key: &str) -> Option<Value> {
        if !console_id.is_empty()
            && let Some(Value::Object(all)) = self.qml.get("consoleQualityProfiles")
            && let Some(Value::Object(entry)) = all.get(console_id)
            && let Some(v) = entry.get(key)
        {
            return Some(v.clone());
        }
        self.ps5_get(key)
    }

    /// Whether `console_id` has any custom quality overrides.
    pub fn console_quality_has(&self, console_id: &str) -> bool {
        !console_id.is_empty()
            && self
                .qml
                .get("consoleQualityProfiles")
                .and_then(Value::as_object)
                .and_then(|all| all.get(console_id))
                .and_then(Value::as_object)
                .is_some_and(|m| !m.is_empty())
    }

    /// Writes a quality profile field for `console_id` (validated like `ps5_set`).
    pub fn console_quality_set(&mut self, console_id: &str, key: &str, value: &Value) -> bool {
        let id = console_id.trim();
        if id.is_empty() || id.chars().count() > 128 {
            return false;
        }
        let validated = match check_console_quality_field(key, value) {
            Some(v) => v,
            None => return false,
        };
        let mut all = match self.qml.get("consoleQualityProfiles") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        if !all.contains_key(id) && all.len() >= 64 {
            return false;
        }
        let mut entry = all.get(id).and_then(Value::as_object).cloned().unwrap_or_default();
        let mut changed = entry.get(key) != Some(&validated);
        entry.insert(key.to_string(), validated);
        if key == "bitrateMbps" && entry.get("bitrateAuto") != Some(&Value::Bool(false)) {
            entry.insert("bitrateAuto".to_string(), Value::Bool(false));
            changed = true;
        } else if key == "remoteBitrateMbps" && entry.get("remoteBitrateAuto") != Some(&Value::Bool(false)) {
            entry.insert("remoteBitrateAuto".to_string(), Value::Bool(false));
            changed = true;
        }
        if !changed {
            return false;
        }
        all.insert(id.to_string(), Value::Object(entry));
        self.put("consoleQualityProfiles", Value::Object(all))
    }

    /// Clears custom quality overrides for `console_id` so it inherits global stream settings again.
    pub fn console_quality_reset(&mut self, console_id: &str) -> bool {
        let Some(Value::Object(mut all)) = self.qml.get("consoleQualityProfiles").cloned() else {
            return false;
        };
        if all.remove(console_id).is_none() {
            return false;
        }
        self.put("consoleQualityProfiles", Value::Object(all))
    }

    /// Resolves `[Stream]` (`internet = false`) or `[StreamInternet]` (`internet = true`) into the
    /// exact video parameters `bridge/RemotePlay.cpp::ps5Video` sends to the PS5.
    pub fn stream_settings(&self, internet: bool) -> StreamSettings {
        self.stream_settings_for(internet, None)
    }

    /// Resolves stream settings for an optional console id (inheriting unset fields from global settings).
    pub fn stream_settings_for(&self, internet: bool, console_id: Option<&str>) -> StreamSettings {
        let (q_key, c_key, a_key, m_key) = if internet {
            ("remoteQuality", "remoteCodec", "remoteBitrateAuto", "remoteBitrateMbps")
        } else {
            ("quality", "codec", "bitrateAuto", "bitrateMbps")
        };
        let read = |k: &str| match console_id {
            Some(id) if !id.is_empty() => self.console_quality_get(id, k),
            _ => self.ps5_get(k),
        };
        let q = read(q_key).and_then(|v| v.as_i64()).unwrap_or(if internet { 1 } else { 3 }).clamp(0, 3);
        let resolution_height = if q < 2 { 720 } else { 1080 };
        let fps = if q == 0 || q == 2 { 30 } else { 60 };
        let codec = read(c_key).and_then(|v| v.as_i64()).unwrap_or(if internet { 1 } else { 0 }).clamp(0, 2);
        let automatic = read(a_key).and_then(|v| v.as_bool()).unwrap_or(true);
        let bitrate_kbps = if automatic {
            if internet {
                8_000
            } else if resolution_height == 1080 {
                15_000
            } else {
                10_000
            }
        } else {
            let mbps = read(m_key).and_then(|v| v.as_i64()).unwrap_or(if internet { 10 } else { 15 }).clamp(2, 100);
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

    /// Ctrl+O › Ayarlar › Oviora banner'ı: `None` when `"banner" == "off"`, else `"tl"|"tr"|"bl"|"br"`
    /// (default `"tr"`, matching `bridge/StreamSession.cpp::tickBanner`).
    pub fn banner_corner(&self) -> Option<&'static str> {
        if self.qml.get("banner").and_then(Value::as_str) == Some("off") {
            return None;
        }
        Some(match self.qml.get("bannerCorner").and_then(Value::as_str) {
            Some("tl") => "tl",
            Some("bl") => "bl",
            Some("br") => "br",
            _ => "tr",
        })
    }

    /// Publishes both home and internet stream settings to the module-level cache read by `prefs::stream_settings`.
    pub fn publish_stream_settings(&self) {
        let mut g = ACTIVE_STREAM_SETTINGS.lock().unwrap_or_else(|e| e.into_inner());
        g[0] = self.stream_settings(false);
        g[1] = self.stream_settings(true);
        drop(g);
        let mut per_console = HashMap::new();
        if let Some(Value::Object(all)) = self.qml.get("consoleQualityProfiles") {
            for id in all.keys() {
                per_console.insert(
                    id.clone(),
                    [self.stream_settings_for(false, Some(id)), self.stream_settings_for(true, Some(id))],
                );
            }
        }
        *ACTIVE_CONSOLE_STREAM_SETTINGS.lock().unwrap_or_else(|e| e.into_inner()) = Some(per_console);
        *ACTIVE_SUGGEST_LOWER_QUALITY.lock().unwrap_or_else(|e| e.into_inner()) = self
            .get("suggestLowerQuality")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        // The microphone choices the stream reads (stream.rs)
        let start = self.get("micStartOn").and_then(|v| v.as_bool()).unwrap_or(false);
        let device = self.get("micDevice").and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        *ACTIVE_MIC.lock().unwrap_or_else(|e| e.into_inner()) = (start, device);
        // Ctrl+O › Ayarlar › Oviora banner'ı
        *ACTIVE_BANNER_CORNER.lock().unwrap_or_else(|e| e.into_inner()) = self.banner_corner();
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
        // Any key without modifiers
        "toggle_key" => as_int(v).filter(|n| (1..0x0200_0000).contains(n)).map(Value::from),
        _ => None,
    }
}

fn check_console_quality_field(k: &str, v: &Value) -> Option<Value> {
    let as_bool = |v: &Value| v.as_bool().or_else(|| as_int(v).map(|n| n != 0));
    match k {
        "quality" | "remoteQuality" => int_in(v, 0, 3),
        "codec" | "remoteCodec" => int_in(v, 0, 2),
        "bitrateAuto" | "remoteBitrateAuto" => as_bool(v).map(Value::Bool),
        "bitrateMbps" | "remoteBitrateMbps" => int_in(v, 2, 100),
        _ => None,
    }
}

/// An object of engine settings: only numbers and switches
fn numbers(v: &Value) -> bool {
    v.as_object().is_some_and(|m| !m.is_empty() && m.len() <= 100 && m.iter().all(|(k, v)| k.len() <= 40 && (v.is_number() || v.is_boolean())))
}

/// bridge/Preferences.cpp setPreference: the keys the settings screens write, with the same checks
fn check_preference(key: &str, v: &Value) -> Option<Value> {
    const FLAGS: [&str; 20] = [
        "padMenuCombo", "keyboardMouse", "keyboardPlay", "mouseTouch", "padBackground", "legacyPads", "showStreamStats",
        "ambientBarsOn", "micStartOn", "fullscreenDoubleClick", "hideCursor", "audioForceStereo", "streamerMode",
        "discordPresence", "subtitleEnabled", "fgHintShown", "holdCompare", "suggestLowerQuality", "connectTips",
        "gameAskSave",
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
        "banner" => choice(v, &["on", "off"]),
        // İstatistikler: the whole panel or the strip; its place, 0..1 of the free room (ui/stats.slint)
        "statsView" => choice(v, &["full", "strip"]),
        "statsX" | "statsY" => v.as_f64().filter(|f| (0.0..=1.0).contains(f)).map(Value::from),
        // Ctrl+O: the shortcuts (src/shortcuts.rs: a Qt key with its modifiers, 0 none), the volume before it was muted,
        // and where the screenshots go
        "screenshotDir" => v.as_str().filter(|s| s.chars().count() <= 1024).map(Value::from),
        "muteKey" | "shortcutMenu" | "shortcutChat" | "shortcutFullscreen" | "shortcutShot" | "shortcutSub" | "shortcutRegion"
        | "shortcutArea" | "shortcutLog" => as_int(v).filter(|k| (0..0x1000_0000).contains(k)).map(Value::from),
        "volumeBefore" => v.as_f64().filter(|f| (0.0..=1.0).contains(f)).map(Value::from),
        "bannerCorner" => choice(v, &["tl", "tr", "bl", "br"]),
        // "1280x720" or "last"; the last one is written when the window closes (stream_page.rs)
        "windowSize" | "lastWindow" => v
            .as_str()
            .filter(|s| (key == "windowSize" && *s == "last") || s.split_once('x').is_some_and(|(w, h)| w.parse::<u16>().is_ok() && h.parse::<u16>().is_ok()))
            .map(Value::from),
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
        // Ctrl+O > Bu oyun için kaydet: per PS5 title id its name, subtitle area, preset and mouse aim (Preferences.cpp)
        "gameProfiles" => {
            let m = v.as_object().filter(|m| m.len() <= 50)?;
            let mut out = Map::new();
            for (id, p) in m {
                let b = id.as_bytes();
                if b.len() != 9 || !b[..4].iter().all(u8::is_ascii_uppercase) || !b[4..].iter().all(u8::is_ascii_digit) {
                    return None;
                }
                let short = |k: &str| p.get(k).and_then(Value::as_str).map(|s| Value::from(s.chars().take(128).collect::<String>()));
                let mut g = Map::new();
                g.insert("name".into(), short("name").unwrap_or_else(|| Value::from("")));
                if let Some(r) = p.get("subtitle") {
                    let mut area = Map::new();
                    for k in ["regionX", "regionY", "regionW", "regionH"] {
                        area.insert(k.into(), Value::from(r.get(k).and_then(Value::as_f64).filter(|f| (0.0..=1.0).contains(f))?));
                    }
                    g.insert("subtitle".into(), Value::Object(area));
                }
                if let Some(name) = short("preset") {
                    g.insert("preset".into(), name);
                }
                if let Some(aim) = p.get("mouseAim").filter(|a| a.is_object()) {
                    g.insert("mouseAim".into(), aim.clone());
                }
                // The engine's own settings at that moment, and its Neural Rendering layers (src/game.rs)
                if let Some(picture) = p.get("picture").filter(|v| numbers(v)) {
                    g.insert("picture".into(), picture.clone());
                }
                let layers = p.get("layers").and_then(Value::as_array).filter(|l| (1..=4).contains(&l.len()) && l.iter().all(numbers));
                if let Some(l) = layers {
                    g.insert("layers".into(), Value::Array(l.clone()));
                }
                out.insert(id.clone(), Value::Object(g));
            }
            Some(Value::Object(out))
        }
        // Konsollar: hidden LAN consoles [{id, name}]
        "hiddenConsoles" => {
            let arr = v.as_array()?;
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let obj = item.as_object()?;
                let id = obj.get("id")?.as_str()?.trim();
                if id.is_empty() {
                    return None;
                }
                let name = obj.get("name").and_then(Value::as_str).unwrap_or("PS5").trim();
                out.push(json!({ "id": id, "name": if name.is_empty() { "PS5" } else { name } }));
            }
            Some(Value::Array(out))
        }
        // Yayın: per-console quality profile overrides
        "consoleQualityProfiles" => {
            let m = v.as_object()?;
            if m.len() > 64 {
                return None;
            }
            let mut out = Map::new();
            for (cid, entry_v) in m {
                let cid = cid.trim();
                if cid.is_empty() || cid.chars().count() > 128 {
                    return None;
                }
                let entry_m = entry_v.as_object()?;
                let mut clean = Map::new();
                for (k, val) in entry_m {
                    clean.insert(k.clone(), check_console_quality_field(k, val)?);
                }
                if !clean.is_empty() {
                    out.insert(cid.to_string(), Value::Object(clean));
                }
            }
            Some(Value::Object(out))
        }
        // Görüntü → Dikey eşitleme; written into "presentation" too, where the C++ app keeps it
        "displaySync" => int_in(v, 0, 2),
        // The picture settings outside the effect chain, under the C++ app's names (keep.rs, QmlPlayerBridge.cpp)
        "edgeAegis" | "dlssgPerformance" | "vfgAutoRegulate" | "captureForceSdr" | "hdrFgCompatibility" => v.as_bool().map(Value::Bool),
        "audioSync" => int_in(v, 0, 2),
        "aspect" => int_in(v, 0, 6),
        "viewZoom" => v.as_f64().filter(|f| (1.0..=5.0).contains(f)).map(Value::from),
        "audioOffsetMs" => int_in(v, -250, 250),
        "contentRate" => int_in(v, 0, 5),
        "nrReuse" => int_in(v, 0, 4),
        "nrHoldStrength" | "nrHoldTolerance" => v.as_f64().filter(|f| (0.0..=1.0).contains(f)).map(Value::from),
        "presentation" => {
            let m = v.as_object()?;
            let mut out = Map::new();
            for (k, val) in m {
                let ok = match k.as_str() {
                    "lowQueue" | "vrr" => val.is_boolean(),
                    "nvidiaLowLatency" => int_in(val, 0, 1).is_some(),
                    "display" | "outputRate" => int_in(val, 0, 2).is_some(),
                    "customFps" => val.as_f64().is_some_and(|f| (1.0..=1000.0).contains(&f)),
                    _ => false,
                };
                if !ok {
                    return None;
                }
                out.insert(k.clone(), val.clone());
            }
            Some(Value::Object(out))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The published settings are one for the whole program: tests on them take turns
    static PUBLISHED: Mutex<()> = Mutex::new(());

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
        let _turn = PUBLISHED.lock().unwrap_or_else(|e| e.into_inner());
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

        // Banner preference and corner reader (unset = on, corner = tr)
        assert_eq!(p.banner_corner(), Some("tr"));
        assert!(!p.set("banner", json!("maybe")));
        assert!(!p.set("bannerCorner", json!("center")));
        assert!(p.set("bannerCorner", json!("bl")));
        assert_eq!(p.banner_corner(), Some("bl"));
        assert!(p.set("banner", json!("off")));
        assert_eq!(p.banner_corner(), None);
        assert!(p.set("banner", json!("on")));
        assert_eq!(p.banner_corner(), Some("bl"));
        p.publish_stream_settings();
        assert_eq!(banner_corner(), Some("bl"));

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

        // The key is encrypted in the file, and comes back; an older file has it plain
        p.save().unwrap();
        let file = dir.join("altyazi.json");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!cfg!(windows) || (!text.contains("secret:fx") && text.contains("dpapi1:")));
        assert_eq!(Prefs::load(&dir).get("sub.deeplKey"), Some(json!("secret:fx")));
        std::fs::write(&file, r#"{"deeplKey":"old:fx","llmKey":""}"#).unwrap();
        assert_eq!(Prefs::load(&dir).get("sub.deeplKey"), Some(json!("old:fx")));
        assert_eq!(Prefs::load(&dir).get("sub.llmKey"), Some(json!("")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mouse_aim_and_pad_map() {
        let dir = temp_dir("aim");
        let mut p = Prefs::load(&dir);
        assert!(p.set_mouse_aim_fields(&[("left", json!(1)), ("x1", json!(4)), ("ads", json!(70))]));
        assert_eq!(p.get("mouseAim.x1"), Some(json!(4)));
        assert_eq!(p.get("mouseAim.ads"), Some(json!(70)));
        assert!(!p.set("mouseAim.toggle_key", json!(0)));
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

    #[test]
    fn hide_console_suggest_lower_and_console_quality_profiles() {
        let _turn = PUBLISHED.lock().unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("faz11_prefs");
        let mut p = Prefs::load(&dir);

        // hide_console adds once, ignores duplicate id, and persists across reload
        assert!(p.hide_console("aa11bb22cc33", "Salon PS5"));
        assert!(!p.hide_console("aa11bb22cc33", "Salon PS5"));
        assert!(!p.hide_console("aa11bb22cc33", "Oda PS5"));
        assert_eq!(p.hidden_consoles(), vec![("aa11bb22cc33".to_string(), "Salon PS5".to_string())]);

        // suggestLowerQuality defaults to true and validates as bool
        p.publish_stream_settings();
        assert!(suggest_lower_quality());
        assert!(!p.set("suggestLowerQuality", json!("yes")));
        assert!(p.set("suggestLowerQuality", json!(false)));
        p.publish_stream_settings();
        assert!(!suggest_lower_quality());

        // Per-console quality profile overrides global ps5.* for that console only
        assert!(!p.console_quality_has("console-1"));
        assert!(p.console_quality_set("console-1", "quality", &json!(2))); // 1080p30
        assert!(p.console_quality_set("console-1", "bitrateMbps", &json!(24)));
        assert!(p.console_quality_set("console-1", "codec", &json!(2))); // H.265 HDR
        assert!(p.console_quality_has("console-1"));
        assert_eq!(p.console_quality_get("console-1", "quality"), Some(json!(2)));
        // Global remains untouched (default 1080p60)
        assert_eq!(p.stream_settings(false).fps, 60);
        // Console override applied
        assert_eq!(
            p.stream_settings_for(false, Some("console-1")),
            StreamSettings { resolution_height: 1080, fps: 30, bitrate_kbps: 24_000, codec_h265: true, hdr: true }
        );
        p.publish_stream_settings();
        assert_eq!(
            stream_settings_for_console(false, Some("console-1")),
            StreamSettings { resolution_height: 1080, fps: 30, bitrate_kbps: 24_000, codec_h265: true, hdr: true }
        );
        // Unknown console falls back to global
        assert_eq!(stream_settings_for_console(false, Some("other")), p.stream_settings(false));

        // Reset removes console override
        assert!(p.console_quality_reset("console-1"));
        assert!(!p.console_quality_has("console-1"));
        assert!(!p.console_quality_reset("console-1"));

        p.save().unwrap();
        let q = Prefs::load(&dir);
        assert_eq!(q.get("suggestLowerQuality"), Some(json!(false)));
        assert_eq!(q.hidden_consoles(), vec![("aa11bb22cc33".to_string(), "Salon PS5".to_string())]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
