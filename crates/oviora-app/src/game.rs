//! The game that runs on the PS5 of the stream (Main.qml currentGame, gameProfile; apps/oviora-qml/main.cpp for
//! Discord): on this network from the console's own discovery answer, over PSN from what the Oviora server knows.
//! It names the shared subtitle memory's shelf, loads and stores the per-game profile (Ctrl+O > Bu oyun için
//! kaydet: subtitle area, picture settings, mouse aim) and is Discord's "Playing". Driven by stream_page.rs's timer.
//!
//! A game that ends with its settings changed: a card asks for ten seconds whether to keep them (`Question`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use oviora_platform::PlatformService;
use oviora_platform::discord::ActivityInput;
use oviora_platform::service::{PlatformSnapshot, SessionState};
use serde_json::{Map, Value, json};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::i18n::{tr, tr_args};
use crate::live::{self, PlayTarget};
use crate::{AppWindow, Delik, GameLine, Kartlar, Prefs, SavedGame, StreamMenuState, settings};

const EVERY: std::time::Duration = std::time::Duration::from_secs(2);
const MAX_PROFILES: usize = 50;
/// Looks (2 s each) without the game before it counts as closed
const CLOSED_AFTER: u32 = 4;
const QUESTION: Duration = Duration::from_secs(10);
/// Settings of the engine that belong to this PC, not to a game
#[cfg(feature = "engine")]
const NOT_THE_GAMES: [&str; 4] = ["audio_sync", "audio_offset_ms", "force_sdr_preview", "hdr_output_mode"];
const AREA: [&str; 4] = ["regionX", "regionY", "regionW", "regionH"];

type Settings = Map<String, Value>;

/// The game on screen with its settings as they were when it came, and as they are now
struct Watch {
    game: Playing,
    first: Settings,
    now: Settings,
    missing: u32,
}

/// A game that is over, and what is different since it began
#[derive(Debug, PartialEq)]
struct Ended {
    game: Playing,
    settings: Settings,
    changed: Vec<&'static str>,
}

/// "Son değişiklikler kaydedilsin mi?"
struct Question {
    ended: Ended,
    /// Runs from the moment the card is seen
    since: Option<Instant>,
}

/// `id`: a PS5 title id (ABCD12345) or empty; `name` may be known without it
#[derive(Clone, Default, Debug, PartialEq)]
struct Playing {
    id: String,
    name: String,
}

struct State {
    service: Option<PlatformService>,
    #[cfg(feature = "engine")]
    engine: crate::stream_menu::EngineLookup,
    target: Option<PlayTarget>,
    /// What discovery said last: a streaming PS5 may stop answering
    lan: Playing,
    lan_id: String,
    /// Answers of that PS5 that named a game, before this stream
    lan_named: u32,
    /// The game discovery saw closed: the account may still show it for minutes
    closed: String,
    /// The account showed the running game in this stream
    psn_seen: bool,
    now: Playing,
    watch: Option<Watch>,
    question: Option<Question>,
    lines: Vec<GameLine>,
    saved: Vec<SavedGame>,
    /// A row taken out is still closing: the list stays until then
    folding: bool,
    /// The profile loaded in this stream
    applied: String,
    looked: Option<Instant>,
    started_ms: i64,
    streaming: bool,
    told: Option<ActivityInput>,
    names: Option<HashMap<String, String>>,
}

thread_local! {
    static GAME: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    GAME.with(|g| g.borrow_mut().as_mut().map(f))
}

pub fn init(app: &AppWindow, service: Option<PlatformService>, #[cfg(feature = "engine")] engine: crate::stream_menu::EngineLookup) {
    GAME.with(|g| {
        *g.borrow_mut() = Some(State {
            service,
            #[cfg(feature = "engine")]
            engine,
            target: None,
            lan: Playing::default(),
            lan_id: String::new(),
            lan_named: 0,
            closed: String::new(),
            psn_seen: false,
            now: Playing::default(),
            watch: None,
            question: None,
            lines: Vec::new(),
            saved: Vec::new(),
            folding: false,
            applied: String::new(),
            looked: None,
            started_ms: 0,
            streaming: false,
            told: None,
            names: None,
        })
    });
    let weak = app.as_weak();
    app.global::<StreamMenuState>().on_save_game(move || {
        if let Some(app) = weak.upgrade() {
            save(&app);
            show_saved(&app);
        }
    });
    let weak = app.as_weak();
    let folded = slint::Timer::default();
    app.global::<StreamMenuState>().on_forget_game(move |id| {
        let mut all = profiles();
        all.remove(id.as_str());
        settings::set_value("gameProfiles", Value::Object(all));
        // Its row closes first (ui/stream-menu.slint); a new list would take it out at once
        with(|s| s.folding = true);
        let weak = weak.clone();
        folded.start(slint::TimerMode::SingleShot, Duration::from_millis(300), move || {
            with(|s| s.folding = false);
            if let Some(app) = weak.upgrade() {
                show_saved(&app);
            }
        });
    });
    let weak = app.as_weak();
    app.global::<StreamMenuState>().on_show_games(move || {
        if let Some(app) = weak.upgrade() {
            show_saved(&app);
        }
    });
    let weak = app.as_weak();
    app.global::<Kartlar>().on_save_done(move |yes| {
        if let Some(app) = weak.upgrade() {
            answer(&app, yes);
        }
    });
}

/// "Oyna": the PS5 the stream comes from
pub fn begin(target: &PlayTarget) {
    with(|s| {
        s.target = Some(target.clone());
        s.lan = match target {
            PlayTarget::Lan { running_app, .. } => Playing { id: String::new(), name: running_app.clone() },
            PlayTarget::Psn { .. } => Playing::default(),
        };
        s.lan_id.clear();
        s.lan_named = match target {
            PlayTarget::Lan { address, .. } => live::lan_app(address).named,
            PlayTarget::Psn { .. } => 0,
        };
        s.closed.clear();
        s.psn_seen = false;
        s.applied.clear();
        s.looked = None;
    });
}

/// Every 100 ms; `shows`: the picture is on screen
pub fn tick(app: &AppWindow, shows: bool) {
    let on_stream = app.get_page() == "stream";
    let looked = with(|s| s.look(app, on_stream, shows)).flatten();
    // Outside the borrow: the settings call back into other modules
    let ended = match &looked {
        Some(game) => {
            let now = (shows && !game.id.is_empty()).then(snapshot);
            with(|s| Watch::see(&mut s.watch, game, now)).flatten()
        }
        None if !on_stream => with(|s| s.watch.take().and_then(Watch::end)).flatten(),
        None => None,
    };
    if let Some(e) = ended.filter(|_| asks()) {
        ask(app, e);
    }
    follow_question(app, on_stream, shows);
    let Some(game) = looked else { return };
    let g = app.global::<StreamMenuState>();
    g.set_game_name(if game.id.is_empty() { "".into() } else { game.name.as_str().into() });
    g.set_game_saved(!game.id.is_empty() && profiles().contains_key(&game.id));
    crate::subtitle::set_game(if game.id.is_empty() { &game.name } else { &game.id });
    if shows && !game.id.is_empty() {
        apply(app, &game);
        if with(|s| s.watch.is_none()) == Some(true) {
            let first = snapshot();
            with(|s| s.watch = Some(Watch { game: game.clone(), now: first.clone(), first, missing: 0 }));
        }
    }
    if app.get_overlay_open() {
        show_saved(app);
    }
}

impl Watch {
    /// One look: `game` is on (or none), `now` its settings. The game that ended, if its settings were changed
    fn see(watch: &mut Option<Watch>, game: &Playing, now: Option<Settings>) -> Option<Ended> {
        let w = watch.as_mut()?;
        if w.game.id == game.id {
            w.missing = 0;
            if let Some(now) = now {
                w.now = now;
            }
            return None;
        }
        // None at all may be a gap in the answers; another game is an answer
        w.missing += 1;
        if game.id.is_empty() && w.missing < CLOSED_AFTER {
            return None;
        }
        watch.take().and_then(Watch::end)
    }

    fn end(self) -> Option<Ended> {
        let changed = changes(&self.first, &self.now);
        (!changed.is_empty()).then_some(Ended { game: self.game, settings: self.now, changed })
    }
}

/// What differs, in the card's words. The preset's name says nothing of its own: its settings are in "picture"
fn changes(a: &Settings, b: &Settings) -> Vec<&'static str> {
    let differs = |k: &str| a.get(k) != b.get(k);
    let mut out = Vec::new();
    if differs("subtitle") {
        out.push("altyazı alanı");
    }
    if differs("picture") || differs("layers") {
        out.push("görüntü ayarları");
    }
    if differs("mouseAim") {
        out.push("fareyle nişan");
    }
    out
}

/// Ctrl+O › the gear of the saving row: whether the card comes at all
fn asks() -> bool {
    settings::value("gameAskSave").and_then(|v| v.as_bool()).unwrap_or(true)
}

fn ask(app: &AppWindow, ended: Ended) {
    let g = app.global::<Kartlar>();
    g.set_save_title(tr_args("%1 oyununun ayarlarını değiştirdin", &[&ended.game.name]).into());
    let what: Vec<String> = ended.changed.iter().map(|w| tr(w)).collect();
    g.set_save_what(tr_args("Değişen: %1", &[&what.join(", ")]).into());
    g.set_save_left(1.0);
    g.set_save_shown(false);
    with(|s| s.question = Some(Question { ended, since: None }));
}

/// The card comes once it can be seen, over the game or on the page after it, and goes after its ten seconds
fn follow_question(app: &AppWindow, on_stream: bool, shows: bool) {
    let seen = if on_stream { shows } else { !app.global::<Delik>().get_shown() };
    let left = with(|s| {
        let q = s.question.as_mut()?;
        if q.since.is_none() && !seen {
            return None;
        }
        Some(1.0 - q.since.get_or_insert_with(Instant::now).elapsed().as_secs_f32() / QUESTION.as_secs_f32())
    });
    let Some(Some(left)) = left else { return };
    let g = app.global::<Kartlar>();
    if left <= 0.0 {
        answer(app, false);
        return;
    }
    g.set_save_left(left);
    if !g.get_save_shown() {
        g.set_save_shown(true);
    }
}

fn answer(app: &AppWindow, yes: bool) {
    app.global::<Kartlar>().set_save_shown(false);
    if let Some(q) = with(|s| s.question.take()).flatten()
        && yes
        && store(app, &q.ended.game, q.ended.settings)
    {
        show_saved(app);
    }
}

impl State {
    /// None: nothing to do now
    fn look(&mut self, app: &AppWindow, on_stream: bool, shows: bool) -> Option<Playing> {
        if self.streaming != on_stream {
            self.streaming = on_stream;
            self.looked = None;
            if let Some(svc) = &self.service {
                svc.set_streaming(on_stream);
            }
        }
        // A short reconnect keeps the start time
        let live = on_stream && (shows || self.started_ms != 0);
        if !live && self.started_ms != 0 {
            self.started_ms = 0;
            self.told = None;
            if let Some(svc) = &self.service {
                svc.discord_set_idle();
            }
        }
        if live && self.started_ms == 0 {
            self.started_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
            self.looked = None;
        }
        if !on_stream || self.looked.is_some_and(|t| t.elapsed() < EVERY) {
            return None;
        }
        self.looked = Some(Instant::now());
        let snap = self.service.as_ref().map(|s| s.snapshot());
        self.see_lan();
        let game = test_game(self.started_ms).unwrap_or_else(|| self.find(snap.as_ref()));
        if live {
            self.tell_discord(app, snap.as_ref(), &game);
        }
        self.now = game.clone();
        Some(game)
    }

    fn see_lan(&mut self) {
        let Some(PlayTarget::Lan { address, .. }) = &self.target else { return };
        for h in live::lan_hosts() {
            if h.host_addr.as_deref() != Some(address.as_str()) {
                continue;
            }
            self.lan_id = h.host_id.unwrap_or_default();
            // Its answers may pause while it streams: an empty one takes nothing away by itself
            if let Some(id) = h.running_app_titleid.filter(|t| !t.is_empty()) {
                self.closed.clear();
                self.lan = Playing { id, name: h.running_app_name.unwrap_or_default() };
            }
        }
        // It named its game during this stream and says now that none runs: the game was closed
        let seen = live::lan_app(address);
        if seen.none > 0 && seen.named > self.lan_named && !self.lan.id.is_empty() {
            self.closed = title_id(&self.lan.id).unwrap_or_default();
            self.lan = Playing::default();
        }
    }

    /// The PS5 named no game in this stream: discovery cannot tell when it ends
    fn target_silent(&self) -> bool {
        matches!(&self.target, Some(PlayTarget::Lan { address, .. }) if live::lan_app(address).named <= self.lan_named)
    }

    fn find(&mut self, snap: Option<&PlatformSnapshot>) -> Playing {
        let mut p = Playing::default();
        let leased = snap.filter(|s| s.session.state == SessionState::Playing && !s.session.duid.is_empty());
        if let Some(s) = leased {
            if let Some(app) = row(s, &s.session.duid).and_then(|c| c.get("app")) {
                p = Playing { id: text(app, "title_id"), name: text(app, "name") };
            }
        } else {
            let mine = snap.and_then(|s| own_playing(s, 0));
            let same = |v: &Value| title_id(&text(v, "title_id")).is_some_and(|id| title_id(&self.lan.id).as_ref() == Some(&id));
            // A PS5 that says nothing of its game while it streams: the account saw it, and sees it no more
            if mine.is_some_and(same) {
                self.psn_seen = true;
            } else if self.psn_seen && snap.is_some_and(|s| s.account_raw.is_some()) && self.target_silent() {
                self.psn_seen = false;
                self.lan = Playing::default();
            }
            p = self.lan.clone();
            // Some games never give a title id there: what an own PSN account plays now
            if title_id(&p.id).is_none()
                && let Some(mine) = mine.filter(|m| title_id(&text(m, "title_id")).is_none_or(|id| id != self.closed))
            {
                let id = text(mine, "title_id");
                if !id.is_empty() {
                    p.id = id;
                }
                if p.name.is_empty() {
                    p.name = text(mine, "game");
                }
            }
        }
        match title_id(&p.id) {
            Some(id) => Playing { name: if p.name.is_empty() { id.clone() } else { p.name }, id },
            None => Playing { id: String::new(), name: p.name },
        }
    }

    fn tell_discord(&mut self, app: &AppWindow, snap: Option<&PlatformSnapshot>, game: &Playing) {
        let (Some(svc), Some(snap)) = (self.service.clone(), snap) else { return };
        let leased = snap.session.state == SessionState::Playing && !snap.session.duid.is_empty();
        let duid = if leased { snap.session.duid.as_str() } else { self.lan_id.as_str() };
        let mut a = ActivityInput { started_ms: self.started_ms, display_type: true, ..Default::default() };
        a.game = if game.name == game.id { String::new() } else { game.name.clone() };
        let mut link = 0;
        if let Some(c) = row(snap, duid) {
            if let Some(on) = c.get("app") {
                if a.game.is_empty() {
                    a.game = text(on, "name");
                }
                a.icon_url = text(on, "icon");
            }
            link = c.get("psn_link").and_then(Value::as_i64).unwrap_or(0);
            if leased && c.get("mine").is_some_and(|m| m.as_bool() == Some(false)) {
                a.friend_console = true;
                a.owner = text(c, "host");
            }
        }
        // An own PS5: PSN's word is the freshest
        if !a.friend_console
            && (link != 0 || !leased)
            && let Some(p) = own_playing(snap, if leased { link } else { 0 })
        {
            a.game = text(p, "game");
            a.icon_url = text(p, "icon");
        }
        if a.game.is_empty() && !game.id.is_empty() {
            a.game = self.names.get_or_insert_with(term_names).get(&game.id).cloned().unwrap_or_default();
        }
        // Streamer mode hides account names: "a friend's PS5" without the name
        if app.global::<Prefs>().invoke_get_bool(0, "streamerMode".into(), false) {
            a.owner.clear();
        }
        if self.told.as_ref() != Some(&a) {
            svc.discord_set_playing(a.clone());
            self.told = Some(a);
        }
    }
}

/// OVIORA_TEST_GAME="PPSA01234|Name|40": that game runs for the first 40 seconds of the stream, then none
fn test_game(started_ms: i64) -> Option<Playing> {
    let v = std::env::var("OVIORA_TEST_GAME").ok()?;
    let mut parts = v.split('|');
    let (id, name) = (parts.next()?.to_string(), parts.next()?.to_string());
    let seconds: i64 = parts.next()?.parse().ok()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    Some(if now - started_ms < seconds * 1000 { Playing { id, name } } else { Playing::default() })
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

/// "ppsa01234_00" -> "PPSA01234"; None when it is no title id
fn title_id(raw: &str) -> Option<String> {
    let id = raw.split('_').next().unwrap_or("").to_uppercase();
    let b = id.as_bytes();
    (b.len() == 9 && b[..4].iter().all(u8::is_ascii_uppercase) && b[4..].iter().all(u8::is_ascii_digit)).then_some(id)
}

/// The console's row in the account
fn row<'a>(snap: &'a PlatformSnapshot, duid: &str) -> Option<&'a Value> {
    let a = snap.account.as_ref().filter(|_| !duid.is_empty())?;
    let is = |c: &&Value| c.get("duid").and_then(Value::as_str).is_some_and(|d| d.eq_ignore_ascii_case(duid));
    // The entry that knows the game first
    let mut all = a.available.iter().chain(&a.consoles).filter(is);
    let first = all.next()?;
    let has = |c: &&Value| c.get("app").is_some_and(Value::is_object);
    if has(&first) { Some(first) } else { all.find(has).or(Some(first)) }
}

/// What an own PSN account plays now (`psn_links[].playing`); `link` 0: the first one that plays
fn own_playing(snap: &PlatformSnapshot, link: i64) -> Option<&Value> {
    let links = snap.account_raw.as_ref()?.get("psn_links")?.as_array()?;
    links
        .iter()
        .filter(|l| link == 0 || l.get("id").and_then(Value::as_i64) == Some(link))
        .filter_map(|l| l.get("playing"))
        .find(|p| p.get("game").and_then(Value::as_str).is_some_and(|g| !g.is_empty()))
}

/// Title id -> name, from the subtitle term lists
fn term_names() -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(dir) = std::fs::read_dir(crate::subtitle::runtime_dir().join("altyazi").join("terim")) else { return out };
    for f in dir.flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "json")) {
        let Some(v) = std::fs::read(&f).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        let name = text(&v, "game").trim().to_string();
        if name.is_empty() {
            continue;
        }
        for id in v.get("titleIds").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            out.insert(id.to_uppercase(), name.clone());
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------- the profiles

fn profiles() -> Map<String, Value> {
    match settings::value("gameProfiles") {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

fn say(app: &AppWindow, template: &str, game: &str) {
    notice(app, &tr_args(template, &[game]));
}

fn notice(app: &AppWindow, line: &str) {
    if app.get_page() == "stream" {
        crate::cards::note(app, "Oviora", line);
    } else {
        live::say("Oviora", line);
    }
}

/// The running game's own settings, once per game and stream
fn apply(app: &AppWindow, game: &Playing) {
    if game.id.is_empty() || with(|s| std::mem::replace(&mut s.applied, game.id.clone()) == game.id) != Some(false) {
        return;
    }
    let Some(p) = profiles().remove(&game.id) else { return };
    let prefs = app.global::<Prefs>();
    if let Some(area) = p.get("subtitle") {
        for k in AREA {
            if let Some(v) = area.get(k).and_then(Value::as_f64) {
                prefs.invoke_set_float(format!("sub.{k}").into(), v as f32);
            }
        }
    }
    // Profiles of before 27 December (and the Qt app's) know the preset's name only
    if let Some(p) = p.as_object().filter(|p| p.contains_key("picture")) {
        apply_picture(p);
    } else if let Some(name) = p.get("preset").and_then(Value::as_str) {
        apply_preset(name);
    }
    if let Some(Value::Object(aim)) = p.get("mouseAim") {
        for (k, v) in aim {
            settings::set_value(&format!("mouseAim.{k}"), v.clone());
        }
    }
    let name = p.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(&game.name);
    say(app, "%1 için kaydettiğin ayarlar yüklendi", name);
}

/// The settings a game's profile holds, as they are now
fn snapshot() -> Settings {
    let mut p = Map::new();
    let area: Map<String, Value> = AREA
        .iter()
        .filter_map(|k| Some((k.to_string(), settings::value(&format!("sub.{k}")).filter(|v| v.as_f64().is_some_and(|f| (0.0..=1.0).contains(&f)))?)))
        .collect();
    if area.len() == AREA.len() && area["regionW"].as_f64() > Some(0.0) {
        p.insert("subtitle".into(), Value::Object(area));
    }
    add_picture(&mut p);
    if let Some(aim) = settings::value("mouseAim").filter(Value::is_object) {
        p.insert("mouseAim".into(), aim);
    }
    p
}

/// Ctrl+O > Bu oyun için kaydet
fn save(app: &AppWindow) {
    let Some(game) = with(|s| s.now.clone()).filter(|g| !g.id.is_empty()) else { return };
    let now = snapshot();
    if store(app, &game, now.clone()) {
        with(|s| {
            s.applied = game.id.clone();
            // Kept already: nothing to ask at the game's end
            if let Some(w) = s.watch.as_mut().filter(|w| w.game.id == game.id) {
                w.first = now.clone();
                w.now = now;
            }
        });
        app.global::<StreamMenuState>().set_game_saved(true);
    }
}

fn store(app: &AppWindow, game: &Playing, mut p: Settings) -> bool {
    p.insert("name".into(), json!(game.name.chars().take(128).collect::<String>()));
    let mut all = profiles();
    all.insert(game.id.clone(), Value::Object(p));
    if all.len() > MAX_PROFILES {
        notice(app, &tr("En çok 50 oyun için ayar saklanabilir"));
        return false;
    }
    settings::set_value("gameProfiles", Value::Object(all));
    if !profiles().contains_key(&game.id) {
        eprintln!("game profile: refused");
        return false;
    }
    say(app, "%1 için ayarlar kaydedildi: altyazı alanı, görüntü ayarı, fare", &game.name);
    true
}

// ------------------------------------------------------------------------------ what the gear of that row shows

/// A profile in words: the subtitle area, the picture, the mouse
fn describe(p: &Settings) -> GameLine {
    let percent = |k: &str| p.get("subtitle").and_then(|a| a.get(k)).and_then(Value::as_f64).map(|f| (f * 100.0).round() as i64);
    let area = match (percent("regionW"), percent("regionH"), percent("regionX"), percent("regionY")) {
        (Some(w), Some(h), Some(x), Some(y)) => tr_args("%1 × %2, soldan %3, üstten %4", &[&pc(w), &pc(h), &pc(x), &pc(y)]),
        _ => "—".into(),
    };
    let aim = p.get("mouseAim");
    let mouse = if aim.and_then(|a| a.get("enabled")).and_then(Value::as_bool) == Some(true) {
        let speed = aim.and_then(|a| a.get("sensitivity")).and_then(Value::as_i64).unwrap_or(50);
        tr_args("Açık, hassasiyet %1", &[&speed.to_string()])
    } else {
        tr("Kapalı")
    };
    GameLine { area: area.into(), picture: picture_words(p).into(), mouse: mouse.into() }
}

/// 45 -> "%45", as the language writes it
fn pc(n: i64) -> String {
    crate::i18n::pct(n)
}

fn picture_words(p: &Settings) -> String {
    let on = |k: &str| p.get("picture").and_then(|v| v.get(k)).is_some_and(|v| v.as_bool().unwrap_or(v.as_f64().is_some_and(|f| f != 0.0)));
    let preset = p.get("preset").and_then(Value::as_str).unwrap_or("");
    let mut parts = Vec::new();
    if on("nr") {
        parts.push(tr("Neural Rendering (NR)"));
    }
    if on("sr") {
        parts.push(tr("Süper çözünürlük"));
    }
    let times = p.get("picture").and_then(|v| v.get("multiplier")).and_then(Value::as_i64).unwrap_or(1);
    if times > 1 {
        parts.push(format!("{} {times}X", tr("Kare üretimi")));
    }
    if on("video_hdr.enabled") {
        parts.push("RTX HDR".into());
    }
    if on("anti_alias.enabled") {
        parts.push(tr("Kenar yumuşatma"));
    }
    if on("color.enabled") {
        parts.push(tr("Renk"));
    }
    let list = parts.join(" · ");
    match (preset.is_empty(), list.is_empty()) {
        (true, true) => tr("Standart"),
        (true, false) => list,
        (false, true) => preset.into(),
        (false, false) => format!("{preset} ({list})"),
    }
}

/// The lists under the gear: the settings now, and every game's saved ones (the running game first)
fn show_saved(app: &AppWindow) {
    let now = vec![describe(&snapshot())];
    let running = with(|s| s.now.id.clone()).unwrap_or_default();
    let mut saved: Vec<SavedGame> = profiles()
        .into_iter()
        .map(|(id, p)| {
            let empty = Map::new();
            let p = p.as_object().unwrap_or(&empty);
            let name = p.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(&id);
            SavedGame { name: name.into(), running: id == running, line: describe(p), id: id.into() }
        })
        .collect();
    saved.sort_by_key(|g| (!g.running, g.name.to_lowercase()));
    let m = app.global::<StreamMenuState>();
    m.set_game_saved(!running.is_empty() && saved.iter().any(|g| g.running));
    // Only what changed: the rows would lose the pointer
    let new = with(|s| {
        let new = (s.lines != now, s.saved != saved && !s.folding);
        s.lines.clone_from(&now);
        if new.1 {
            s.saved.clone_from(&saved);
        }
        new
    });
    let Some((lines, games)) = new else { return };
    if lines {
        m.set_game_now(now[0].clone());
    }
    if games {
        m.set_saved_games(ModelRc::from(Rc::new(VecModel::from(saved))));
    }
}

#[cfg(feature = "engine")]
fn presets() -> Option<(crate::engine::EngineHandle, Vec<Value>)> {
    let e = with(|s| s.engine.clone()).and_then(|f| f())?;
    let list = serde_json::from_str::<Vec<Value>>(&e.presets_json().ok()?).ok()?;
    Some((e, list))
}

/// The saved preset the picture is set to; none when its settings are nobody's
#[cfg(feature = "engine")]
fn current_preset() -> Option<String> {
    let (_, list) = presets()?;
    list.iter().find(|p| p.get("current").and_then(Value::as_bool) == Some(true)).map(|p| text(p, "name"))
}

#[cfg(feature = "engine")]
fn apply_preset(name: &str) {
    let Some((e, list)) = presets() else { return };
    let Some(p) = list.iter().find(|p| text(p, "name") == name) else { return };
    if p.get("current").and_then(Value::as_bool) == Some(true) {
        return;
    }
    let Some(index) = p.get("index").and_then(Value::as_u64) else { return };
    match e.preset_apply(index as u32) {
        // The chain is rebuilt: a fresh key frame from the PS5 instead of waiting for the next one
        Ok(()) => crate::stream::request_idr(),
        Err(err) => eprintln!("game profile: preset {name}: {err}"),
    }
}

/// The engine's settings into the profile: "picture", its Neural Rendering "layers", and the preset's name if they
/// are one's
#[cfg(feature = "engine")]
fn add_picture(p: &mut Settings) {
    let Some(e) = with(|s| s.engine.clone()).and_then(|f| f()) else { return };
    if let Some(Value::Object(mut s)) = e.settings_get_json(0).ok().and_then(|t| serde_json::from_str(&t).ok()) {
        s.retain(|k, _| !NOT_THE_GAMES.contains(&k.as_str()));
        p.insert("picture".into(), Value::Object(s));
    }
    if let Some(l) = e.nr_layers_json().ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        p.insert("layers".into(), l);
    }
    if let Some(name) = current_preset() {
        p.insert("preset".into(), json!(name));
    }
}

/// The entries of `to` that `from` has otherwise (true and 1 are the same to the engine)
fn patch(from: Option<&Value>, to: &Value) -> Settings {
    let n = |v: &Value| v.as_f64().or_else(|| v.as_bool().map(|b| f64::from(u8::from(b))));
    let mut out = Map::new();
    for (k, v) in to.as_object().into_iter().flatten() {
        if let Some(old) = from.and_then(|f| f.get(k))
            && n(old) != n(v)
        {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

#[cfg(feature = "engine")]
fn apply_picture(p: &Settings) {
    use crate::settings::component_installed;
    let Some(e) = with(|s| s.engine.clone()).and_then(|f| f()) else { return };
    let mut now = Map::new();
    add_picture(&mut now);
    let mut want = p.get("picture").cloned().unwrap_or(Value::Null);
    // An effect whose runtime is not on this PC (any more) stays off
    let nr = component_installed("dlssnr");
    let vfg = want.get("frame_generation_backend").and_then(Value::as_i64) == Some(4);
    if let Some(w) = want.as_object_mut() {
        w.retain(|k, _| !NOT_THE_GAMES.contains(&k.as_str()));
        if !nr {
            w.insert("nr".into(), json!(false));
        }
        if vfg && !component_installed("vfg") {
            w.insert("multiplier".into(), json!(1));
        }
    }
    let mut changed = false;
    let all = patch(now.get("picture"), &want);
    if !all.is_empty() {
        changed = true;
        if e.settings_patch_json(&Value::Object(all.clone()).to_string()).is_err() {
            // One value the engine refuses must not cost the others
            for (k, v) in all {
                if e.settings_patch_json(&json!({ &k: v }).to_string()).is_err() {
                    eprintln!("game profile: {k} was refused");
                }
            }
        }
    }
    if let Some(layers) = p.get("layers").and_then(Value::as_array).filter(|l| nr && !l.is_empty()) {
        // ADD 0, REMOVE 2 (oviora_engine_c.h)
        let count = || e.nr_layers_json().ok().and_then(|t| serde_json::from_str::<Vec<Value>>(&t).ok()).unwrap_or_default();
        for _ in 0..4 {
            let have = count().len();
            let done = match have.cmp(&layers.len()) {
                std::cmp::Ordering::Less => e.nr_layer_action(0, 0),
                std::cmp::Ordering::Greater => e.nr_layer_action(have as u32 - 1, 2),
                std::cmp::Ordering::Equal => break,
            };
            changed = true;
            if done.is_err() {
                break;
            }
        }
        for (i, (have, want)) in count().iter().zip(layers).enumerate() {
            let one = patch(Some(have), want);
            if !one.is_empty() {
                changed = true;
                if let Err(err) = e.nr_layer_patch_json(i as u32, &Value::Object(one).to_string()) {
                    eprintln!("game profile: layer {i}: {err}");
                }
            }
        }
    }
    if changed {
        crate::keep::touch();
        // The chain is rebuilt: a fresh key frame from the PS5 instead of waiting for the next one
        crate::stream::request_idr();
    }
}

#[cfg(not(feature = "engine"))]
fn add_picture(_p: &mut Settings) {}

#[cfg(not(feature = "engine"))]
fn apply_picture(_p: &Settings) {}

#[cfg(not(feature = "engine"))]
fn apply_preset(_name: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(area: f64, nr: bool) -> Settings {
        let v = json!({ "subtitle": { "regionW": area }, "picture": { "nr": nr }, "preset": if nr { "A" } else { "B" } });
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn a_game_that_ends_with_changed_settings_asks() {
        let game = Playing { id: "PPSA01234".into(), name: "X".into() };
        let none = Playing::default();
        let new = || Some(Watch { game: game.clone(), first: set(0.5, false), now: set(0.5, false), missing: 0 });
        // Nothing changed: nothing to ask
        let mut w = new();
        assert_eq!(Watch::see(&mut w, &game, Some(set(0.5, false))), None);
        for _ in 0..CLOSED_AFTER {
            assert_eq!(Watch::see(&mut w, &none, None), None);
        }
        assert!(w.is_none());
        // A gap in the answers is no end
        let mut w = new();
        Watch::see(&mut w, &game, Some(set(0.6, false)));
        for _ in 1..CLOSED_AFTER {
            assert_eq!(Watch::see(&mut w, &none, None), None);
        }
        assert_eq!(Watch::see(&mut w, &game, Some(set(0.6, true))), None);
        for _ in 1..CLOSED_AFTER {
            assert_eq!(Watch::see(&mut w, &none, None), None);
        }
        let e = Watch::see(&mut w, &none, None).expect("the game is over");
        assert_eq!((e.changed, e.settings), (vec!["altyazı alanı", "görüntü ayarları"], set(0.6, true)));
        // Another game ends it at once
        let mut w = new();
        Watch::see(&mut w, &game, Some(set(0.5, true)));
        let other = Playing { id: "PPSA05678".into(), name: "Y".into() };
        assert_eq!(Watch::see(&mut w, &other, Some(set(0.9, false))).map(|e| e.settings), Some(set(0.5, true)));
    }

    #[test]
    fn only_what_differs_is_set() {
        let have = json!({ "nr": true, "multiplier": 1, "sr": false });
        let want = json!({ "nr": 1, "multiplier": 2, "sr": false, "unknown": 3 });
        assert_eq!(Value::Object(patch(Some(&have), &want)), json!({ "multiplier": 2 }));
    }

    #[test]
    fn title_ids() {
        assert_eq!(title_id("ppsa01234_00").as_deref(), Some("PPSA01234"));
        assert_eq!(title_id("PPSA01234").as_deref(), Some("PPSA01234"));
        assert_eq!(title_id("NPXS1234"), None);
        assert_eq!(title_id("1PSA01234"), None);
        assert_eq!(title_id(""), None);
    }

    #[test]
    fn playing_from_the_account() {
        let raw = json!({ "psn_links": [
            { "id": 3, "playing": null },
            { "id": 7, "playing": { "game": "Astro Bot", "title_id": "PPSA21564_00" } },
        ] });
        let snap = PlatformSnapshot { account_raw: Some(raw), ..Default::default() };
        assert_eq!(own_playing(&snap, 0).map(|p| text(p, "game")).as_deref(), Some("Astro Bot"));
        assert!(own_playing(&snap, 3).is_none());
        assert!(own_playing(&snap, 7).is_some());
    }

    #[test]
    fn the_row_that_knows_the_game() {
        let account = oviora_platform::server::AccountView {
            available: vec![json!({ "duid": "AB", "mine": true })],
            consoles: vec![json!({ "duid": "ab", "app": { "name": "X", "title_id": "CUSA00001_00" } })],
            ..Default::default()
        };
        let snap = PlatformSnapshot { account: Some(account), ..Default::default() };
        assert_eq!(row(&snap, "ab").and_then(|c| c.get("app")).map(|a| text(a, "name")).as_deref(), Some("X"));
        assert!(row(&snap, "").is_none());
    }
}
