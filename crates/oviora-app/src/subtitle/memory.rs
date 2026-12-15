//! Shared translation memory client (`tm_pack`, `tm_lookup`, `tm_submit`, `tm_correct`),
//! ported from `src/platform/subtitle/TranslationMemory.cpp` over `PlatformService::call`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use oviora_platform::service::PlatformService;
use oviora_subtitle::{game_key, line_sha};
use serde_json::{Map, Value, json};

const CACHE_MS: i64 = 7 * 24 * 3600 * 1000;
const PAUSE_MS: i64 = 60 * 1000;
const MAX_LOOKUP: usize = 200;
const MAX_SUBMIT: usize = 100;
const MAX_CACHE: usize = 20_000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Debug, Default)]
pub struct Hit {
    pub id: i64,
    pub tr: String,
    pub source: String,
    pub score: i32,
    pub mine: i32,
}

#[derive(Clone)]
struct PendingOffer {
    en: String,
    tr: String,
    source: String,
}

pub type FoundCallback = Arc<dyn Fn(String, String) + Send + Sync>;

struct Inner {
    cache_file: PathBuf,
    read_only: bool,
    enabled: bool,
    loaded: bool,
    dirty: bool,
    game: String,
    hits: HashMap<String, Hit>,
    hit_at: HashMap<String, i64>,
    misses: HashSet<String>,
    asking: HashSet<String>,
    lookup_queue: HashSet<String>,
    offer_queue: HashMap<String, PendingOffer>,
    offer_waiting: HashMap<String, PendingOffer>,
    #[allow(dead_code)]
    pack_rev: HashMap<String, String>,
    lookup_paused_until: i64,
    offer_paused_until: i64,
    lookup_scheduled: bool,
    offer_scheduled: bool,
}

impl Inner {
    fn cache_key(&self, sha: &str) -> String {
        format!("{}|{sha}", self.game)
    }

    fn load_disk(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let Ok(text) = std::fs::read_to_string(&self.cache_file) else { return };
        let Ok(Value::Object(all)) = serde_json::from_str::<Value>(&text) else { return };
        let now = now_ms();
        for (k, v) in all {
            let Some(o) = v.as_object() else { continue };
            let at = o.get("at").and_then(Value::as_f64).unwrap_or(0.0) as i64;
            if now - at > CACHE_MS {
                continue;
            }
            let tr = o.get("tr").and_then(Value::as_str).unwrap_or("").to_string();
            if tr.is_empty() {
                continue;
            }
            let hit = Hit {
                id: o.get("id").and_then(Value::as_f64).unwrap_or(0.0) as i64,
                tr,
                source: o.get("source").and_then(Value::as_str).unwrap_or("").to_string(),
                score: o.get("score").and_then(Value::as_i64).unwrap_or(0) as i32,
                mine: o.get("mine").and_then(Value::as_i64).unwrap_or(0) as i32,
            };
            self.hits.insert(k.clone(), hit);
            self.hit_at.insert(k, at);
        }
    }

    fn save_disk(&mut self) {
        if !self.dirty || self.read_only {
            return;
        }
        self.dirty = false;
        let mut order: Vec<(i64, String)> = self.hit_at.iter().map(|(k, &at)| (at, k.clone())).collect();
        order.sort_by(|a, b| b.0.cmp(&a.0));
        let now = now_ms();
        let mut all = Map::new();
        for (at, k) in order.into_iter().take(MAX_CACHE) {
            if now - at > CACHE_MS {
                continue;
            }
            if let Some(h) = self.hits.get(&k) {
                all.insert(
                    k,
                    json!({
                        "id": h.id,
                        "tr": h.tr,
                        "source": h.source,
                        "score": h.score,
                        "mine": h.mine,
                        "at": at,
                    }),
                );
            }
        }
        if let Some(parent) = self.cache_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(&Value::Object(all)) {
            let _ = std::fs::write(&self.cache_file, bytes);
        }
    }
}

#[derive(Clone)]
pub struct SharedMemory {
    inner: Arc<Mutex<Inner>>,
    service: Option<PlatformService>,
    rt: tokio::runtime::Handle,
    on_found: FoundCallback,
}

impl SharedMemory {
    pub fn new(
        data_dir: &Path,
        read_only: bool,
        service: Option<PlatformService>,
        rt: tokio::runtime::Handle,
        on_found: FoundCallback,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                cache_file: data_dir.join("ceviri_hafizasi.json"),
                read_only,
                enabled: true,
                loaded: false,
                dirty: false,
                game: "genel".to_string(),
                hits: HashMap::new(),
                hit_at: HashMap::new(),
                misses: HashSet::new(),
                asking: HashSet::new(),
                lookup_queue: HashSet::new(),
                offer_queue: HashMap::new(),
                offer_waiting: HashMap::new(),
                pack_rev: HashMap::new(),
                lookup_paused_until: 0,
                offer_paused_until: 0,
                lookup_scheduled: false,
                offer_scheduled: false,
            })),
            service,
            rt,
            on_found,
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).enabled = enabled;
    }

    pub fn active(&self) -> bool {
        let on = self.inner.lock().unwrap_or_else(|e| e.into_inner()).enabled;
        if !on {
            return false;
        }
        let Some(svc) = &self.service else { return false };
        svc.snapshot().signed_in
    }

    #[allow(dead_code)]
    pub fn set_game(&self, title_id: &str) {
        let key = game_key(title_id);
        let rev = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.game == key {
                return;
            }
            g.game = key.clone();
            g.lookup_queue.clear();
            g.offer_queue.clear();
            g.offer_waiting.clear();
            g.asking.clear();
            g.load_disk();
            g.pack_rev.get(&key).cloned().unwrap_or_default()
        };
        if key == "genel" || !self.active() {
            return;
        }
        let Some(svc) = self.service.clone() else { return };
        let me = self.clone();
        self.rt.spawn(async move {
            let mut body = Map::new();
            body.insert("game".into(), json!(key));
            body.insert("rev".into(), json!(rev));
            let Ok(r) = svc.call("tm_pack", body).await else { return };
            let mut g = me.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(new_rev) = r.get("rev").and_then(Value::as_str) {
                g.pack_rev.insert(key.clone(), new_rev.to_string());
            }
            if r.get("same").and_then(Value::as_bool).unwrap_or(false) {
                return;
            }
            let Some(lines) = r.get("lines").and_then(Value::as_array) else { return };
            let now = now_ms();
            let mut added = false;
            for item in lines {
                let Some(arr) = item.as_array() else { continue };
                if arr.len() < 5 {
                    continue;
                }
                let sha = arr[0].as_str().unwrap_or("");
                let tr = arr[2].as_str().unwrap_or("");
                if sha.len() != 64 || tr.is_empty() {
                    continue;
                }
                let ck = format!("{key}|{sha}");
                let hit = Hit {
                    id: arr[1].as_f64().unwrap_or(0.0) as i64,
                    tr: tr.to_string(),
                    source: arr[3].as_str().unwrap_or("").to_string(),
                    score: arr[4].as_i64().unwrap_or(0) as i32,
                    mine: 0,
                };
                g.hits.insert(ck.clone(), hit);
                g.hit_at.insert(ck.clone(), now);
                g.misses.remove(&ck);
                added = true;
            }
            g.dirty = g.dirty || added;
        });
    }

    pub fn cached(&self, english: &str) -> Option<String> {
        let sha = line_sha(english);
        if sha.is_empty() {
            return None;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.load_disk();
        let ck = g.cache_key(&sha);
        let at = *g.hit_at.get(&ck)?;
        if now_ms() - at > CACHE_MS {
            return None;
        }
        g.hits.get(&ck).map(|h| h.tr.clone())
    }

    pub fn lookup(&self, english: &str) {
        if !self.active() {
            return;
        }
        let sha = line_sha(english);
        if sha.is_empty() {
            return;
        }
        let schedule = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.load_disk();
            let ck = g.cache_key(&sha);
            let fresh_hit = g.hits.contains_key(&ck)
                && g.hit_at.get(&ck).is_some_and(|&at| now_ms() - at <= CACHE_MS);
            if fresh_hit || g.misses.contains(&ck) || g.asking.contains(&ck) {
                return;
            }
            g.lookup_queue.insert(sha);
            if g.lookup_scheduled {
                false
            } else {
                g.lookup_scheduled = true;
                true
            }
        };
        if schedule {
            let me = self.clone();
            self.rt.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    if !me.send_lookups_once().await {
                        break;
                    }
                }
            });
        }
    }

    async fn send_lookups_once(&self) -> bool {
        let (game, sent, more) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.lookup_scheduled = false;
            if g.lookup_queue.is_empty() || !self.active() {
                return false;
            }
            if now_ms() < g.lookup_paused_until {
                g.lookup_queue.clear();
                return false;
            }
            let sent: Vec<String> = g.lookup_queue.iter().take(MAX_LOOKUP).cloned().collect();
            for sha in &sent {
                g.lookup_queue.remove(sha);
                let ck = g.cache_key(sha);
                g.asking.insert(ck);
            }
            let more = !g.lookup_queue.is_empty();
            if more {
                g.lookup_scheduled = true;
            }
            (g.game.clone(), sent, more)
        };
        let Some(svc) = self.service.clone() else { return false };
        let mut body = Map::new();
        body.insert("game".into(), json!(game));
        body.insert("lines".into(), json!(sent));
        let res = svc.call("tm_lookup", body).await;

        let mut found_list = Vec::new();
        let mut schedule_offers = false;
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for sha in &sent {
                g.asking.remove(&format!("{game}|{sha}"));
            }
            let r = match res {
                Ok(v) => v,
                Err(_) => {
                    g.lookup_paused_until = now_ms() + PAUSE_MS;
                    return false;
                }
            };
            if g.game != game {
                return more;
            }
            let found_hits = r.get("hits").and_then(Value::as_object);
            let now = now_ms();
            for sha in sent {
                let ck = g.cache_key(&sha);
                let h = found_hits.and_then(|m| m.get(&sha)).and_then(Value::as_object);
                let Some(h) = h.filter(|o| !o.is_empty()) else {
                    g.misses.insert(ck.clone());
                    if let Some(w) = g.offer_waiting.remove(&ck) {
                        g.offer_queue.insert(sha, w);
                        if !g.offer_scheduled {
                            g.offer_scheduled = true;
                            schedule_offers = true;
                        }
                    }
                    continue;
                };
                g.offer_waiting.remove(&ck);
                let tr = h.get("tr").and_then(Value::as_str).unwrap_or("").to_string();
                if tr.is_empty() {
                    continue;
                }
                let hit = Hit {
                    id: h.get("id").and_then(Value::as_f64).unwrap_or(0.0) as i64,
                    tr: tr.clone(),
                    source: h.get("source").and_then(Value::as_str).unwrap_or("").to_string(),
                    score: h.get("score").and_then(Value::as_i64).unwrap_or(0) as i32,
                    mine: h.get("mine").and_then(Value::as_i64).unwrap_or(0) as i32,
                };
                g.hits.insert(ck.clone(), hit);
                g.hit_at.insert(ck, now);
                g.dirty = true;
                found_list.push((sha, tr));
            }
        }
        if schedule_offers {
            self.spawn_offer_loop();
        }
        for (sha, tr) in found_list {
            (self.on_found)(sha, tr);
        }
        more
    }

    fn spawn_offer_loop(&self) {
        let me = self.clone();
        self.rt.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(2000)).await;
                if !me.send_offers_once().await {
                    break;
                }
            }
        });
    }

    pub fn offer(&self, english: &str, translation: &str, source: &str) {
        if !self.active() || translation.trim().is_empty() || english.len() > 500 || translation.len() > 600 {
            return;
        }
        let sha = line_sha(english);
        if sha.is_empty() {
            return;
        }
        let (schedule_offer, need_lookup) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let ck = g.cache_key(&sha);
            if g.hits.contains_key(&ck) {
                return;
            }
            let p = PendingOffer {
                en: english.to_string(),
                tr: translation.to_string(),
                source: source.to_string(),
            };
            if g.misses.contains(&ck) {
                g.offer_queue.insert(sha, p);
                if g.offer_scheduled {
                    (false, false)
                } else {
                    g.offer_scheduled = true;
                    (true, false)
                }
            } else {
                g.offer_waiting.insert(ck.clone(), p);
                (false, !g.asking.contains(&ck))
            }
        };
        if need_lookup {
            self.lookup(english);
        }
        if schedule_offer {
            self.spawn_offer_loop();
        }
    }

    async fn send_offers_once(&self) -> bool {
        let (game, items, more) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.offer_scheduled = false;
            if g.offer_queue.is_empty() || !self.active() {
                return false;
            }
            if now_ms() < g.offer_paused_until {
                g.offer_queue.clear();
                return false;
            }
            let keys: Vec<String> = g.offer_queue.keys().take(MAX_SUBMIT).cloned().collect();
            let mut items = Vec::with_capacity(keys.len());
            for sha in keys {
                if let Some(p) = g.offer_queue.remove(&sha) {
                    items.push(json!({ "sha": sha, "en": p.en, "tr": p.tr, "source": p.source }));
                }
            }
            let more = !g.offer_queue.is_empty();
            if more {
                g.offer_scheduled = true;
            }
            (g.game.clone(), items, more)
        };
        let no_submit = std::env::var("OVIORA_TEST_TM_NO_SUBMIT")
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
            .is_some_and(|v| v > 0);
        if no_submit || items.is_empty() {
            return more;
        }
        let Some(svc) = self.service.clone() else { return false };
        let mut body = Map::new();
        body.insert("game".into(), json!(game));
        body.insert("items".into(), Value::Array(items));
        if svc.call("tm_submit", body).await.is_err() {
            self.inner.lock().unwrap_or_else(|e| e.into_inner()).offer_paused_until = now_ms() + PAUSE_MS;
            return false;
        }
        more
    }

    pub fn correct(&self, english: &str, translation: &str) {
        let sha = line_sha(english);
        let text = translation.trim().to_string();
        if sha.is_empty() || text.is_empty() || !self.active() {
            return;
        }
        let game = self.inner.lock().unwrap_or_else(|e| e.into_inner()).game.clone();
        let Some(svc) = self.service.clone() else { return };
        let en = english.chars().take(500).collect::<String>();
        let tr = text.chars().take(600).collect::<String>();
        let me = self.clone();
        self.rt.spawn(async move {
            let mut body = Map::new();
            body.insert("game".into(), json!(game));
            body.insert("sha".into(), json!(sha));
            body.insert("tr".into(), json!(tr));
            body.insert("en".into(), json!(en));
            if let Ok(r) = svc.call("tm_correct", body).await {
                if let Some(list) = r.get("variants").and_then(Value::as_array) {
                    let shown = r.get("shown").and_then(Value::as_f64).unwrap_or(0.0) as i64;
                    for v in list {
                        if v.get("id").and_then(Value::as_f64).unwrap_or(0.0) as i64 == shown {
                            let new_tr = v.get("tr").and_then(Value::as_str).unwrap_or("").to_string();
                            if !new_tr.is_empty() {
                                let mut g = me.inner.lock().unwrap_or_else(|e| e.into_inner());
                                let ck = g.cache_key(&sha);
                                g.hits.insert(
                                    ck.clone(),
                                    Hit {
                                        id: shown,
                                        tr: new_tr.clone(),
                                        source: v.get("source").and_then(Value::as_str).unwrap_or("").into(),
                                        score: v.get("score").and_then(Value::as_i64).unwrap_or(0) as i32,
                                        mine: v.get("mine").and_then(Value::as_i64).unwrap_or(0) as i32,
                                    },
                                );
                                g.hit_at.insert(ck.clone(), now_ms());
                                g.misses.remove(&ck);
                                g.dirty = true;
                                drop(g);
                                (me.on_found)(sha.clone(), new_tr);
                            }
                            break;
                        }
                    }
                }
            }
        });
    }

    pub fn save(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).save_disk();
    }
}
