// Binds the Slint `Prefs` global (ui/settings-bridge.slint) to `src/prefs.rs`, applies changes to
// the engine (V-Sync, volume), i18n language, winter mode, Discord presence and stream settings,
// and keeps the account, audio device and key-mapping views updated.
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use oviora_platform::service::{PlatformService, PlatformSnapshot, SessionState};
use oviora_platform::update_check::UpdateStatus;
use serde_json::{Map, Value, json};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::i18n;
use crate::live;
use crate::prefs::Prefs as PrefsStore;
use crate::{AppWindow, HiddenConsoleData, KeyGroupData, KeyRowData, Live, Prefs, ProState, PsnLinkData, RegisteredConsoleData, Tr};

#[cfg(feature = "engine")]
pub type EngineLookup = Rc<dyn Fn() -> Option<crate::engine::EngineHandle>>;

/// Keeps the settings state alive until shutdown and lets `main.rs` push saved defaults into the
/// engine once the native video child window is created.
pub struct SettingsHandle {
    state: Rc<SettingsState>,
}

/// A stored setting as it is, for the ones that are objects (game.rs)
pub fn value(key: &str) -> Option<Value> {
    with_settings(|s| s.prefs.borrow().get(key)).flatten()
}

thread_local! {
    /// The game's picture is on screen
    static PICTURE_SHOWS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The game's picture came on screen or left it (src/stream_page.rs)
pub fn picture_shows(on: bool) {
    if PICTURE_SHOWS.replace(on) != on {
        with_settings(|s| s.apply_ambient());
    }
}

pub fn set_value(key: &str, v: Value) {
    with_settings(|s| s.set_pref(key, v));
}

impl SettingsHandle {
    /// Applies saved engine-side preferences (V-Sync, volume) to a freshly created engine.
    pub fn apply_engine_defaults(&self) {
        self.state.apply_display_sync();
        self.state.apply_volume();
        self.state.apply_ambient();
    }
}

struct PendingKey {
    button: u32,
    key: i32,
    other: u32,
    old_key: i32,
}

#[derive(Clone)]
struct RegisteredConsole {
    id: String,
    name: String,
    host: String,
    file: PathBuf,
    /// The console's own id, else its address (what the stream settings know it by)
    key: String,
    /// The PSN account it was registered with, by name
    account: String,
}

struct SettingsState {
    app: slint::Weak<AppWindow>,
    prefs: RefCell<PrefsStore>,
    data_dir: PathBuf,
    read_only: bool,
    binder: Rc<live::Binder>,
    #[cfg(feature = "engine")]
    engine: EngineLookup,
    audio_ids: RefCell<Vec<String>>,
    mics: RefCell<Vec<String>>,
    registered: RefCell<Vec<RegisteredConsole>>,
    stream_console_ids: RefCell<Vec<String>>,
    stream_console_index: Cell<usize>,
    pad_draft: RefCell<[i32; 16]>,
    capturing: Cell<i32>,
    pending: RefCell<Option<PendingKey>>,
    confirm_action: RefCell<Option<Box<dyn FnOnce(&SettingsState)>>>,
    rev: Cell<i32>,
    tr_rev: Cell<i32>,
}

thread_local! {
    static SETTINGS: RefCell<Option<std::rc::Weak<SettingsState>>> = const { RefCell::new(None) };
}

fn with_settings<R>(f: impl FnOnce(&SettingsState) -> R) -> Option<R> {
    let s = SETTINGS.with(|cell| cell.borrow().as_ref().and_then(|w| w.upgrade()))?;
    Some(f(&s))
}

/// An optional NVIDIA runtime ("vfg", "dlssnr") is in the program's folder
pub fn component_installed(id: &str) -> bool {
    oviora_platform::update_install::component_installed(&exe_dir(), id)
}

/// What the fetch of `id` stands at: ("working" | "error" | "done" | "", its line)
pub fn component_state(id: &str) -> (String, String) {
    with_settings(|s| {
        let app = s.app.upgrade()?;
        let g = app.global::<Prefs>();
        (g.get_component_id() == id).then(|| (g.get_component_state().to_string(), g.get_component_text().to_string()))
    })
    .flatten()
    .unwrap_or_default()
}

/// İndir, or Yeniden başlat once it is there (the image settings' button)
pub fn component_press(id: &str) {
    if component_state(id).0 == "done" {
        restart_app();
        return;
    }
    if let Some(s) = SETTINGS.with(|cell| cell.borrow().as_ref().and_then(|w| w.upgrade())) {
        s.install_component(id.to_string());
    }
}

/// The program again: the runtimes are looked up when it starts
fn restart_app() {
    if let Ok(exe) = std::env::current_exe() {
        match std::process::Command::new(&exe).current_dir(exe_dir()).spawn() {
            Ok(_) => {
                let _ = slint::quit_event_loop();
            }
            Err(e) => eprintln!("restart: {e}"),
        }
    }
}

/// Permanently hides an unregistered LAN console from the home screen (same `hiddenConsoles` list as
/// Ayarlar › Konsollar › Gizlenen konsollar).
pub fn hide_lan_console(id: &str, name: &str) {
    with_settings(|s| {
        if s.prefs.borrow_mut().hide_console(id, name) {
            s.save_if_writable();
            s.rebuild_hidden_consoles();
            s.bump_rev();
        }
    });
}

/// IDs of LAN consoles currently hidden from the home screen.
pub fn hidden_console_ids() -> Vec<String> {
    with_settings(|s| s.prefs.borrow().hidden_consoles().into_iter().map(|(id, _)| id).collect()).unwrap_or_default()
}

/// Refreshes the registered consoles and per-console stream profile lists after an edit/pair.
pub fn refresh_consoles() {
    with_settings(|s| {
        s.rebuild_registered_consoles();
        s.rebuild_stream_consoles();
        s.bump_rev();
    });
}

/// The home menu's "Yayın ayarları": Ayarlar › Yayın with this console picked (`id`: a paired console's id or
/// address, or a PSN console's duid); what is changed there is kept for it alone.
pub fn open_console_stream(id: &str) {
    let app = with_settings(|s| {
        s.rebuild_registered_consoles();
        s.rebuild_stream_consoles();
        let at = s.stream_console_ids.borrow().iter().position(|x| x.eq_ignore_ascii_case(id));
        s.stream_console_index.set(at.unwrap_or(0));
        s.sync_stream_console_flags();
        s.bump_rev();
        s.app.upgrade()
    });
    if let Some(app) = app.flatten() {
        app.invoke_open_settings("stream".into());
    }
}

/// Clears `autoConnect` if it pointed to a deleted console and refreshes lists.
pub fn on_console_deleted(pairing: &str, console_id: &str) {
    with_settings(|s| {
        let cur_auto = s
            .prefs
            .borrow()
            .get("autoConnect")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        if !cur_auto.is_empty() && [pairing, console_id].iter().any(|k| cur_auto.eq_ignore_ascii_case(k)) {
            s.set_pref("autoConnect", Value::String(String::new()));
        }
        s.rebuild_registered_consoles();
        s.rebuild_stream_consoles();
        s.bump_rev();
    });
}

fn on_ui(f: impl FnOnce(&SettingsState) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(s) = SETTINGS.with(|cell| cell.borrow().as_ref().and_then(|w| w.upgrade())) {
            f(&s);
        }
    });
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Binds the `Prefs` global on `app` to `data_dir` (never the installed app's folder; `--read-only`
/// never writes anything).
pub fn bind(
    app: &AppWindow,
    data_dir: PathBuf,
    read_only: bool,
    binder: Rc<live::Binder>,
    #[cfg(feature = "engine")] engine: EngineLookup,
) -> SettingsHandle {
    let store = PrefsStore::load(&data_dir);
    store.publish_stream_settings();
    #[cfg(feature = "engine")]
    crate::game_input::publish(&store);

    // Apply initial language before any engine status text arrives
    let lang = store
        .get("language")
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "auto".to_string());
    let active_lang = i18n::set_language(&lang);

    // Apply initial Discord presence preference
    if let Some(svc) = binder.service() {
        let discord_on = store.get("discordPresence").and_then(|v| v.as_bool()).unwrap_or(true);
        svc.discord_set_enabled(discord_on);
    }

    let state = Rc::new(SettingsState {
        app: app.as_weak(),
        prefs: RefCell::new(store),
        data_dir,
        read_only,
        binder: binder.clone(),
        #[cfg(feature = "engine")]
        engine,
        audio_ids: RefCell::new(vec![String::new()]),
        mics: RefCell::new(vec![String::new()]),
        registered: RefCell::new(Vec::new()),
        stream_console_ids: RefCell::new(vec![String::new()]),
        stream_console_index: Cell::new(0),
        pad_draft: RefCell::new([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]),
        capturing: Cell::new(-1),
        pending: RefCell::new(None),
        confirm_action: RefCell::new(None),
        rev: Cell::new(0),
        tr_rev: Cell::new(0),
    });

    SETTINGS.with(|cell| *cell.borrow_mut() = Some(Rc::downgrade(&state)));
    state.wire_tr(app, active_lang);
    state.wire(app);
    state.reset_net_labels();
    state.refresh_audio_devices();
    state.refresh_static_info();
    state.refresh_winter();
    state.rebuild_keys();
    state.rebuild_registered_consoles();
    state.rebuild_hidden_consoles();
    state.sync_platform();
    state.rebuild_stream_consoles();
    state.bump_rev();
    // The home was built before the settings: the snow (new year's greeting) and streamer mode are known only now
    crate::live::refresh_view();

    // Keep AccountPage properties in sync with PlatformService events
    if let Some(svc) = binder.service().cloned() {
        let mut rx = svc.subscribe();
        binder.runtime().spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match rx.recv().await {
                    Ok(_) | Err(RecvError::Lagged(_)) => on_ui(|s| s.sync_platform()),
                    Err(RecvError::Closed) => break,
                }
            }
        });
    }

    SettingsHandle { state }
}

impl SettingsState {
    fn wire_tr(&self, app: &AppWindow, active_lang: &'static str) {
        let tr = app.global::<Tr>();
        tr.on_lookup(|_rev, s| ss(i18n::tr(s.as_str())));
        tr.on_lookup_ctx(|_rev, s, ctx| ss(i18n::tr_ctx(s.as_str(), ctx.as_str())));
        tr.on_lookup1(|_rev, s, a| ss(i18n::tr_args(s.as_str(), &[a.as_str()])));
        tr.on_lookup2(|_rev, s, a, b| ss(i18n::tr_args(s.as_str(), &[a.as_str(), b.as_str()])));
        self.bump_tr(active_lang);
    }

    fn bump_tr(&self, active_lang: &'static str) {
        let next = self.tr_rev.get().wrapping_add(1);
        self.tr_rev.set(next);
        if let Some(app) = self.app.upgrade() {
            let tr = app.global::<Tr>();
            tr.set_lang(ss(active_lang));
            tr.set_rev(next);
        }
    }

    fn reset_net_labels(&self) {
        if let Some(app) = self.app.upgrade() {
            let g = app.global::<Prefs>();
            if !g.get_net_running() && !g.get_net_done() {
                g.set_net_title(ss(i18n::tr("Testi başlat")));
                g.set_net_help(ss(i18n::tr("Birkaç saniye sürer; oyun açıkken değil, şimdi dene")));
            }
        }
    }

    fn wire(self: &Rc<Self>, app: &AppWindow) {
        let g = app.global::<Prefs>();

        {
            let me = Rc::downgrade(self);
            g.on_get_bool(move |_rev, key, default| {
                let Some(s) = me.upgrade() else { return default };
                s.get_bool(&key, default)
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_get_int(move |_rev, key, default| {
                let Some(s) = me.upgrade() else { return default };
                s.get_int(&key, default)
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_get_float(move |_rev, key, default| {
                let Some(s) = me.upgrade() else { return default };
                s.get_float(&key, default)
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_get_str(move |_rev, key, default| {
                let Some(s) = me.upgrade() else { return default };
                s.get_str(&key, default)
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_set_bool(move |key, val| {
                if let Some(s) = me.upgrade() {
                    s.set_bool(&key, val);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_set_int(move |key, val| {
                if let Some(s) = me.upgrade() {
                    s.set_pref(&key, Value::from(val as i64));
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_set_float(move |key, val| {
                if let Some(s) = me.upgrade() {
                    s.set_pref(&key, json!(val as f64));
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_set_str(move |key, val| {
                if let Some(s) = me.upgrade() {
                    s.set_pref(&key, Value::String(val.to_string()));
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_component_install(|id| component_press(id.as_str()));
            g.on_restart_app(restart_app);
            g.on_action(move |id| {
                if let Some(s) = me.upgrade() {
                    s.handle_action(&id);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_confirm_done(move |ok| {
                if let Some(s) = me.upgrade() {
                    s.confirm_done(ok);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_key_capture(move |button| {
                if let Some(s) = me.upgrade() {
                    s.start_key_capture(button);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_key_cancel(move || {
                if let Some(s) = me.upgrade() {
                    s.cancel_key_capture();
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_key_pressed(move |button, text| {
                if let Some(s) = me.upgrade() {
                    s.on_key_pressed(button, &text);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_key_reset(move |button| {
                if let Some(s) = me.upgrade() {
                    s.reset_single_key(button);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_key_swap(move || {
                if let Some(s) = me.upgrade() {
                    s.swap_pending_key();
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_key_keep(move || {
                if let Some(s) = me.upgrade() {
                    s.keep_pending_key();
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_key_drop(move || {
                if let Some(s) = me.upgrade() {
                    s.drop_pending_key();
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_report_send(move |note| {
                if let Some(s) = me.upgrade() {
                    s.send_report(note.to_string());
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_delete_submit(move |pass| {
                if let Some(s) = me.upgrade() {
                    s.submit_delete_account(pass.to_string());
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_pad_map_set(move |idx, val| {
                if let Some(s) = me.upgrade() {
                    s.pad_map_set(idx, val);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_pad_map_reset_draft(move || {
                if let Some(s) = me.upgrade() {
                    s.pad_map_reset_draft();
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_pad_map_save(move || {
                if let Some(s) = me.upgrade() {
                    s.pad_map_save();
                }
            });
        }
    }

    // ------------------------------------------------------------------ getters / setters

    fn active_stream_console(&self) -> String {
        let idx = self.stream_console_index.get();
        self.stream_console_ids.borrow().get(idx).cloned().unwrap_or_default()
    }

    /// "ps5.active.": of the console chosen on the page; "ps5.playing.": of the one that streams, if it has settings
    /// of its own. An empty console: everybody's.
    fn console_field<'a>(&self, key: &'a str) -> Option<(String, &'a str)> {
        if let Some(field) = key.strip_prefix("ps5.active.") {
            return Some((self.active_stream_console(), field));
        }
        let field = key.strip_prefix("ps5.playing.")?;
        #[cfg(feature = "engine")]
        let id = crate::stream::console();
        #[cfg(not(feature = "engine"))]
        let id = String::new();
        let own = self.prefs.borrow().console_quality_has(&id);
        Some((if own { id } else { String::new() }, field))
    }

    fn get_bool(&self, key: &str, default: bool) -> bool {
        if let Some(event) = key.strip_prefix("notify.") {
            return self
                .binder
                .service()
                .map(|svc| svc.notify_enabled(event))
                .unwrap_or(default);
        }
        if let Some((cid, field)) = self.console_field(key) {
            let v = if cid.is_empty() {
                self.prefs.borrow().get(&format!("ps5.{field}"))
            } else {
                self.prefs.borrow().console_quality_get(&cid, field)
            };
            return match v {
                Some(Value::Bool(b)) => b,
                Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
                _ => default,
            };
        }
        match self.prefs.borrow().get(key) {
            Some(Value::Bool(b)) => b,
            Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
            _ => default,
        }
    }

    fn get_int(&self, key: &str, default: i32) -> i32 {
        if let Some((cid, field)) = self.console_field(key) {
            let v = if cid.is_empty() {
                self.prefs.borrow().get(&format!("ps5.{field}"))
            } else {
                self.prefs.borrow().console_quality_get(&cid, field)
            };
            return match v {
                Some(Value::Number(n)) => n
                    .as_i64()
                    .or_else(|| n.as_f64().map(|f| f.round() as i64))
                    .unwrap_or(default as i64) as i32,
                Some(Value::Bool(b)) => i32::from(b),
                _ => default,
            };
        }
        match key {
            "audioDevice#index" => {
                let chosen = self
                    .prefs
                    .borrow()
                    .get("audioDevice")
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_default();
                let ids = self.audio_ids.borrow();
                ids.iter().position(|id| id == &chosen).unwrap_or(0) as i32
            }
            "micDevice#index" => {
                let chosen = self
                    .prefs
                    .borrow()
                    .get("micDevice")
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_default();
                let mics = self.mics.borrow();
                mics.iter().position(|m| m == &chosen).unwrap_or(0) as i32
            }
            "padButtonMap#count" => self.prefs.borrow().pad_button_map_len() as i32,
            _ => match self.prefs.borrow().get(key) {
                Some(Value::Number(n)) => n
                    .as_i64()
                    .or_else(|| n.as_f64().map(|f| f.round() as i64))
                    .unwrap_or(default as i64) as i32,
                Some(Value::Bool(b)) => i32::from(b),
                _ => default,
            },
        }
    }

    fn get_float(&self, key: &str, default: f32) -> f32 {
        match self.prefs.borrow().get(key) {
            Some(Value::Number(n)) => n.as_f64().map(|f| f as f32).unwrap_or(default),
            _ => default,
        }
    }

    fn get_str(&self, key: &str, default: SharedString) -> SharedString {
        match self.prefs.borrow().get(key) {
            Some(Value::String(s)) => SharedString::from(s),
            _ => default,
        }
    }

    fn set_bool(&self, key: &str, val: bool) {
        if let Some(event) = key.strip_prefix("notify.") {
            if let Some(svc) = self.binder.service() {
                svc.set_notify_enabled(event, val);
                // AccountPage.qml: toggling friend_request toggles friend_accepted together
                if event == "friend_request" {
                    svc.set_notify_enabled("friend_accepted", val);
                }
            }
            self.bump_rev();
            return;
        }
        self.set_pref(key, Value::Bool(val));
    }

    fn set_pref(&self, key: &str, value: Value) {
        if let Some((cid, field)) = self.console_field(key) {
            if cid.is_empty() {
                self.set_pref(&format!("ps5.{field}"), value);
                return;
            }
            let changed = self.prefs.borrow_mut().console_quality_set(&cid, field, &value);
            if !changed {
                return;
            }
            self.save_if_writable();
            self.prefs.borrow().publish_stream_settings();
            self.sync_stream_console_flags();
            self.bump_rev();
            return;
        }
        let changed = self.prefs.borrow_mut().set(key, value);
        if !changed {
            return;
        }
        self.save_if_writable();
        self.apply_key(key);
        self.bump_rev();
    }

    fn save_if_writable(&self) {
        if self.read_only {
            return;
        }
        if let Err(e) = self.prefs.borrow_mut().save() {
            eprintln!("prefs save failed: {e}");
        }
    }

    fn bump_rev(&self) {
        let next = self.rev.get().wrapping_add(1);
        self.rev.set(next);
        if let Some(app) = self.app.upgrade() {
            app.global::<Prefs>().set_rev(next);
        }
    }

    // ------------------------------------------------------------------ side effects

    fn apply_key(&self, key: &str) {
        #[cfg(feature = "engine")]
        crate::game_input::publish(&self.prefs.borrow());
        if key.starts_with("ps5.")
            || key == "micStartOn"
            || key == "micDevice"
            || key == "banner"
            || key == "bannerCorner"
            || key == "suggestLowerQuality"
            || key == "consoleQualityProfiles"
        {
            self.prefs.borrow().publish_stream_settings();
            if key.starts_with("ps5.")
                || key == "banner"
                || key == "bannerCorner"
                || key == "suggestLowerQuality"
                || key == "consoleQualityProfiles"
            {
                return;
            }
        }
        // The names of the shortcuts in the menus (once the preference is written)
        #[cfg(feature = "engine")]
        if key.starts_with("shortcut") || matches!(key, "muteKey" | "mouseAim.toggle_key" | "language") {
            let _ = slint::invoke_from_event_loop(crate::shortcuts::refresh);
        }
        // altyazi: forward subtitle config changes to the subtitle translator
        if key.starts_with("sub.") {
            crate::subtitle::on_pref_changed(key);
            return;
        }
        match key {
            "language" => {
                let pref = self
                    .prefs
                    .borrow()
                    .get("language")
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_else(|| "auto".into());
                let code = i18n::set_language(&pref);
                self.bump_tr(code);
                self.reset_net_labels();
                self.refresh_audio_devices();
                self.refresh_static_info();
                self.rebuild_keys();
                self.rebuild_registered_consoles();
                self.rebuild_hidden_consoles();
                self.sync_platform();
                self.rebuild_stream_consoles();
                crate::live::refresh_view();
                if let Some(app) = self.app.upgrade() {
                    app.global::<ProState>().invoke_refresh();
                }
            }
            "winterMode" => {
                self.refresh_winter();
                crate::live::refresh_view();
            }
            "discordPresence" => {
                let on = self
                    .prefs
                    .borrow()
                    .get("discordPresence")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if let Some(svc) = self.binder.service() {
                    svc.discord_set_enabled(on);
                }
            }
            "streamerMode" => {
                self.sync_platform();
                self.rebuild_registered_consoles();
                crate::live::refresh_view();
            }
            "autoConnect" => self.rebuild_registered_consoles(),
            "lanSearch" => {
                let on = self
                    .prefs
                    .borrow()
                    .get("lanSearch")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if let Some(app) = self.app.upgrade() {
                    app.global::<Live>().invoke_set_lan_search(on);
                }
            }
            "displaySync" => {
                self.apply_display_sync();
                #[cfg(feature = "engine")]
                crate::keep::touch();
            }
            "volume" => self.apply_volume(),
            "ambientBars" | "ambientBarsOn" => self.apply_ambient(),
            "keyMap" => self.rebuild_keys(),
            "hiddenConsoles" => self.rebuild_hidden_consoles(),
            _ => {}
        }
    }

    fn apply_display_sync(&self) {
        let sync = self
            .prefs
            .borrow()
            .get("displaySync")
            .and_then(|v| v.as_i64())
            .or_else(|| self.prefs.borrow().get("presentation")?.get("display")?.as_i64())
            .unwrap_or(2)
            .clamp(0, 2);
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            let patch = format!(r#"{{"display_sync":{sync}}}"#);
            if let Err(err) = e.presentation_patch_json(&patch) {
                eprintln!("settings: display_sync={sync} patch failed: {err}");
            }
        }
        #[cfg(not(feature = "engine"))]
        let _ = sync;
    }

    fn apply_volume(&self) {
        let vol = self
            .prefs
            .borrow()
            .get("volume")
            .and_then(|v| v.as_f64())
            .unwrap_or(1.0)
            .clamp(0.0, 1.0);
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            if let Err(err) = e.set_volume(vol as f32, false) {
                eprintln!("settings: set_volume({vol:.3}) failed: {err}");
            }
        }
        #[cfg(not(feature = "engine"))]
        let _ = vol;
    }

    /// Kenar ambiyansı (Preferences.cpp): the strength from Görüntü while it is on in Ctrl+O, else black bars
    fn apply_ambient(&self) {
        let p = self.prefs.borrow();
        let on = p.get("ambientBarsOn").and_then(|v| v.as_bool()).unwrap_or(false);
        // Before the picture is on screen the light waits, then it spreads out of it
        let on = on && PICTURE_SHOWS.get();
        let percent = if on { p.get("ambientBars").and_then(|v| v.as_i64()).unwrap_or(50) as i32 } else { 0 };
        drop(p);
        #[cfg(feature = "engine")]
        if let Some(e) = (self.engine)() {
            let reduced = self.app.upgrade().is_some_and(|a| a.global::<crate::Tema>().get_reduced());
            if let Err(err) = e.set_ambient_bars(percent, reduced) {
                eprintln!("settings: set_ambient_bars({percent}) failed: {err}");
            }
        }
        #[cfg(not(feature = "engine"))]
        let _ = percent;
    }

    // ------------------------------------------------------------------ winter, static info, audio

    fn refresh_winter(&self) {
        let mode = self
            .prefs
            .borrow()
            .get("winterMode")
            .and_then(|v| v.as_str().map(String::from));
        let active = match mode.as_deref() {
            Some("on") => true,
            Some("off") => false,
            _ => is_winter_season(),
        };
        if let Some(app) = self.app.upgrade() {
            app.global::<Prefs>().set_winter(active);
        }
    }

    /// Ek bileşenler → İndir
    fn install_component(self: &Rc<Self>, id: String) {
        let (Some(app), Some(svc)) = (self.app.upgrade(), self.binder.service().cloned()) else { return };
        let g = app.global::<Prefs>();
        if g.get_component_state() == "working" {
            return;
        }
        g.set_component_id(ss(&id));
        g.set_component_state(ss("working"));
        g.set_component_text(ss(i18n::tr("Sunucuya soruluyor…")));
        g.set_component_progress(0.0);
        let weak = self.app.clone();
        self.binder.runtime().spawn(async move {
            let shown = std::sync::atomic::AtomicI64::new(-1);
            let told = weak.clone();
            let result = svc
                .install_component(&id, move |done, total| {
                    // Whole megabytes only: hundreds of pieces come a second
                    let mb = (done / 1_048_576) as i64;
                    if shown.swap(mb, std::sync::atomic::Ordering::Relaxed) == mb {
                        return;
                    }
                    let _ = told.upgrade_in_event_loop(move |app| {
                        let g = app.global::<Prefs>();
                        g.set_component_progress(done as f32 / total.max(1) as f32);
                        g.set_component_text(ss(i18n::tr_args("İndiriliyor: %1 / %2 MB", &[&mb.to_string(), &(total / 1_048_576).to_string()])));
                        crate::pro::refresh_open();
                    });
                })
                .await;
            let _ = weak.upgrade_in_event_loop(move |app| {
                let g = app.global::<Prefs>();
                match result {
                    Ok(()) => {
                        g.set_component_state(ss("done"));
                        g.set_component_progress(1.0);
                        g.set_component_text(ss(i18n::tr("Yüklendi. Kullanmak için Oviora'yı yeniden başlat.")));
                    }
                    Err(e) => {
                        g.set_component_state(ss("error"));
                        g.set_component_text(ss(i18n::tr(&e)));
                    }
                }
                with_settings(|s| s.refresh_static_info());
                crate::pro::refresh_open();
            });
        });
    }

    fn refresh_static_info(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<Prefs>();
        let root = exe_dir();

        // altyazi: Subtitle OCR files (exe_dir/runtime or dev fallback runtime/altyazi/ocr)
        g.set_sub_available(crate::subtitle::ocr_available());

        // Local AI install check
        let ai_exe = self.data_dir.join("altyazi").join("ai").join("ollama.exe");
        let ai_state = if ai_exe.is_file() { "installed" } else { "missing" };
        g.set_ai_state(ss(ai_state));
        g.set_ai_status(SharedString::new());

        // GPU vendor for Local AI estimate box (LocalAi.cpp::gpu)
        let (gpu_label, gpu_good) = detect_gpu_vendor();
        g.set_gpu(ss(if gpu_good { gpu_label.to_string() } else { i18n::tr(gpu_label) }));
        g.set_gpu_good(gpu_good);

        // Optional NVIDIA components (VideoPage.qml / OvioraServer.cpp componentList)
        let rt = root.join("runtime");
        let vfg_ok = ["NVVideoEffects.dll", "NVCVImage.dll", "nvVFXVideoFrameGeneration.dll"]
            .iter()
            .all(|f| rt.join("vfg").join(f).is_file() || rt.join("nvidia-vfg").join(f).is_file())
            || dir_has_files(&rt.join("nvidia-vfg"));
        let dlssnr_ok = rt.join("anr").join("nvngx_dlssg.dll").is_file()
            || rt.join("dlssnr").join("nvngx_dlssnr.dll").is_file()
            || dir_has_files(&rt.join("experimental").join("nr-ampere"))
            || dir_has_files(&rt.join("experimental").join("nr-original"));
        g.set_vfg_installed(vfg_ok);
        g.set_dlssnr_installed(dlssnr_ok);
    }

    fn refresh_audio_devices(&self) {
        let render = enumerate_audio_endpoints(false);
        let capture = enumerate_audio_endpoints(true);

        let chosen_render = self
            .prefs
            .borrow()
            .get("audioDevice")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();

        let auto_label = i18n::tr("Otomatik");
        let default_suffix = i18n::tr(" · mevcut varsayılan");
        let mut labels = vec![ss(&auto_label)];
        let mut ids = vec![String::new()];
        let mut listed = chosen_render.is_empty();
        for ep in render {
            if ep.id == chosen_render {
                listed = true;
            }
            let label = if ep.is_default {
                format!("{}{}", ep.name, default_suffix)
            } else {
                ep.name
            };
            labels.push(ss(label));
            ids.push(ep.id);
        }
        // Unplugged saved device stays visible, marked, instead of vanishing (Preferences.cpp)
        if !listed {
            labels.push(ss(i18n::tr("Kayıtlı cihaz (bağlı değil)")));
            ids.push(chosen_render);
        }

        let mut mic_labels = vec![ss(&auto_label)];
        let mut mic_names = vec![String::new()];
        for ep in capture {
            if !ep.name.is_empty() && !mic_names.contains(&ep.name) {
                mic_labels.push(ss(&ep.name));
                mic_names.push(ep.name);
            }
        }
        let chosen_mic = self
            .prefs
            .borrow()
            .get("micDevice")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        if !chosen_mic.is_empty() && !mic_names.contains(&chosen_mic) {
            mic_labels.push(ss(&chosen_mic));
            mic_names.push(chosen_mic);
        }

        *self.audio_ids.borrow_mut() = ids.clone();
        *self.mics.borrow_mut() = mic_names;

        if let Some(app) = self.app.upgrade() {
            let g = app.global::<Prefs>();
            g.set_audio_devices(model(labels));
            g.set_audio_device_ids(model(ids.into_iter().map(ss).collect()));
            g.set_microphones(model(mic_labels));
        }
    }

    fn rebuild_registered_consoles(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let short_label = |cid: &str| match cid.get(cid.len().saturating_sub(6)..) {
            Some(tail) if !tail.is_empty() => format!("PS5 · {tail}"),
            _ => "PS5".to_string(),
        };
        let snap = self.binder.service().map(PlatformService::snapshot).unwrap_or_default();
        let rows: Vec<RegisteredConsole> = crate::pair::pairings()
            .into_iter()
            .map(|crate::pair::Pairing { console: s, file }| RegisteredConsole {
                id: s.id.clone(),
                key: if s.console_id.is_empty() { s.host.clone() } else { s.console_id.clone() },
                name: crate::pair::saved_name(&file).unwrap_or_else(|| short_label(&s.console_id)),
                host: s.host.clone(),
                file,
                account: crate::live::psn_name(&snap, &oviora_remoteplay::validation::account_id_to_base64(&s.account)),
            })
            .collect();
        let auto_key = self
            .prefs
            .borrow()
            .get("autoConnect")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        // Kept as the pairing's id (as the Qt app does); an earlier Rust version kept the console's id. One switch is on
        let auto_id = rows
            .iter()
            .find(|r| r.id == auto_key)
            .or_else(|| rows.iter().find(|r| [&r.key, &r.host].iter().any(|k| !auto_key.is_empty() && auto_key.eq_ignore_ascii_case(k))))
            .map(|r| &r.id);
        let streamer = self
            .prefs
            .borrow()
            .get("streamerMode")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let hidden_addr = i18n::tr("adres gizli");
        let items: Vec<RegisteredConsoleData> = rows
            .iter()
            .map(|r| RegisteredConsoleData {
                id: ss(&r.id),
                name: ss(&r.name),
                address: ss(if r.host.is_empty() {
                    String::new()
                } else if streamer {
                    hidden_addr.clone()
                } else {
                    r.host.clone()
                }),
                account: ss(if streamer { "" } else { &r.account }),
                auto_connect: auto_id == Some(&r.id),
            })
            .collect();
        *self.registered.borrow_mut() = rows;
        app.global::<Prefs>().set_registered_consoles(model(items));
    }

    fn rebuild_stream_consoles(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let prev_id = self.active_stream_console();
        let mut ids = vec![String::new()];
        let mut labels = vec![ss(i18n::tr("Varsayılan (tüm konsollar)"))];
        for r in self.registered.borrow().iter() {
            if !r.key.is_empty() && !ids.iter().any(|x| x.eq_ignore_ascii_case(&r.key)) {
                ids.push(r.key.clone());
                labels.push(ss(&r.name));
            }
        }
        if let Some(snap) = self.binder.service().map(PlatformService::snapshot)
            && let Some(acc) = snap.account.as_ref()
        {
            for c in &acc.available {
                let duid = oviora_platform::util::val_str(c.get("duid"));
                let name = oviora_platform::util::val_str(c.get("name"));
                if !duid.is_empty() && !ids.iter().any(|x| x.eq_ignore_ascii_case(&duid)) {
                    ids.push(duid);
                    labels.push(ss(if name.is_empty() { "PS5" } else { name.as_str() }));
                }
            }
        }
        let next_idx = ids.iter().position(|x| x == &prev_id).unwrap_or(0);
        *self.stream_console_ids.borrow_mut() = ids;
        self.stream_console_index.set(next_idx);
        let g = app.global::<Prefs>();
        g.set_stream_consoles(model(labels));
        self.sync_stream_console_flags();
    }

    fn sync_stream_console_flags(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let idx = self.stream_console_index.get();
        let cid = self.active_stream_console();
        let custom = !cid.is_empty() && self.prefs.borrow().console_quality_has(&cid);
        let g = app.global::<Prefs>();
        g.set_stream_console_index(idx as i32);
        g.set_stream_console_custom(custom);
    }

    fn rebuild_hidden_consoles(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let items: Vec<HiddenConsoleData> = self
            .prefs
            .borrow()
            .hidden_consoles()
            .into_iter()
            .map(|(id, name)| HiddenConsoleData { id: ss(id), name: ss(name) })
            .collect();
        app.global::<Prefs>().set_hidden_consoles(model(items));
    }

    // ------------------------------------------------------------------ platform / AccountPage

    fn sync_platform(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<Prefs>();
        let snap: PlatformSnapshot = self
            .binder
            .service()
            .map(PlatformService::snapshot)
            .unwrap_or_default();

        g.set_user(ss(&snap.user));
        let ver = if !snap.installed_version.is_empty() {
            snap.installed_version.clone()
        } else {
            env!("CARGO_PKG_VERSION").to_string()
        };
        g.set_version(ss(ver));
        let update_text = match &snap.update {
            UpdateStatus::Checking => i18n::tr("Güncelleme denetleniyor…"),
            UpdateStatus::None { text } | UpdateStatus::Error { text } if !text.is_empty() => i18n::tr(text),
            UpdateStatus::Available { version, .. } => i18n::tr_args("Yeni sürüm hazır: %1", &[version]),
            _ => i18n::tr("Güncellemeler kendiliğinden gelir"),
        };
        g.set_update_text(ss(update_text));
        g.set_busy(snap.busy);
        g.set_session_idle(snap.session.state == SessionState::Idle);

        let streamer_mode = self
            .prefs
            .borrow()
            .get("streamerMode")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if let Some(acc) = snap.account.as_ref() {
            let total = acc.psn_links.len();
            let links: Vec<PsnLinkData> = acc
                .psn_links
                .iter()
                .map(|l| {
                    let base = if streamer_mode || l.name.is_empty() {
                        format!("PSN {}", if l.n > 0 { l.n } else { 1 })
                    } else {
                        l.name.clone()
                    };
                    let title = if l.primary && total > 1 {
                        i18n::tr_args("%1 (ana hesap)", &[&base])
                    } else {
                        base
                    };
                    let help = if l.consoles > 0 {
                        i18n::tr_args("%1 PS5", &[&l.consoles.to_string()])
                    } else {
                        i18n::tr("Bu hesapta PS5 yok")
                    };
                    let wide = if l.wide.is_empty() {
                        String::new()
                    } else {
                        l.wide.clone()
                    };
                    PsnLinkData {
                        id: l.id,
                        title: ss(title),
                        help: ss(help),
                        wide: ss(wide),
                    }
                })
                .collect();
            g.set_psn_links(model(links));
            g.set_psn_links_max(acc.psn_links_max.max(1));
        } else {
            g.set_psn_links(model(Vec::new()));
            g.set_psn_links_max(1);
        }
        self.rebuild_stream_consoles();
    }

    // ------------------------------------------------------------------ confirm & actions

    fn ask_confirm(&self, title: &str, text: &str, then: impl FnOnce(&SettingsState) + 'static) {
        *self.confirm_action.borrow_mut() = Some(Box::new(then));
        if let Some(app) = self.app.upgrade() {
            let g = app.global::<Prefs>();
            g.set_confirm_title(ss(i18n::tr(title)));
            g.set_confirm_text(ss(i18n::tr(text)));
            g.set_confirm_open(true);
        }
    }

    fn confirm_done(&self, ok: bool) {
        if let Some(app) = self.app.upgrade() {
            app.global::<Prefs>().set_confirm_open(false);
        }
        let action = self.confirm_action.borrow_mut().take();
        if ok && let Some(f) = action {
            f(self);
        }
    }

    fn info_dialog(&self, title: &str, text: &str) {
        if let Some(app) = self.app.upgrade() {
            let live = app.global::<Live>();
            live.set_dialog_title(ss(i18n::tr(title)));
            live.set_dialog_text(ss(i18n::tr(text)));
            live.set_dialog_confirm(SharedString::new());
            live.set_dialog_open(true);
        }
    }

    fn handle_action(&self, id: &str) {
        if let Some(idx) = id.strip_prefix("stream-console:").and_then(|n| n.parse::<usize>().ok()) {
            let count = self.stream_console_ids.borrow().len();
            if idx < count {
                self.stream_console_index.set(idx);
                self.sync_stream_console_flags();
                self.bump_rev();
            }
            return;
        }
        if id == "stream-console-reset" {
            let cid = self.active_stream_console();
            if !cid.is_empty() && self.prefs.borrow_mut().console_quality_reset(&cid) {
                self.save_if_writable();
                self.prefs.borrow().publish_stream_settings();
                self.sync_stream_console_flags();
                self.bump_rev();
            }
            return;
        }
        if let Some(idx) = id.strip_prefix("audio-device:").and_then(|n| n.parse::<usize>().ok()) {
            let dev_id = self.audio_ids.borrow().get(idx).cloned().unwrap_or_default();
            self.set_pref("audioDevice", Value::String(dev_id));
            return;
        }
        if let Some(idx) = id.strip_prefix("mic-device:").and_then(|n| n.parse::<usize>().ok()) {
            let name = self.mics.borrow().get(idx).cloned().unwrap_or_default();
            self.set_pref("micDevice", Value::String(name));
            return;
        }
        if let Some(idx) = id.strip_prefix("aim-layout:").and_then(|n| n.parse::<usize>().ok()) {
            // Ready-made mouse-aim layouts (KeysPage.qml mouseAimLayouts)
            let layout: &[(&str, Value)] = match idx {
                0 => &[
                    ("left", json!(1)), ("right", json!(2)), ("middle", json!(5)),
                    ("x1", json!(4)), ("x2", json!(3)), ("wheel_up", json!(10)),
                    ("wheel_down", json!(10)), ("ads", json!(70)), ("deadzone", json!(18)),
                ],
                1 => &[
                    ("left", json!(1)), ("right", json!(2)), ("middle", json!(5)),
                    ("x1", json!(7)), ("x2", json!(9)), ("wheel_up", json!(11)),
                    ("wheel_down", json!(12)), ("ads", json!(80)), ("deadzone", json!(16)),
                ],
                2 => &[
                    ("left", json!(1)), ("right", json!(2)), ("middle", json!(0)),
                    ("x1", json!(4)), ("x2", json!(3)), ("wheel_up", json!(0)),
                    ("wheel_down", json!(0)), ("ads", json!(100)), ("deadzone", json!(12)),
                ],
                _ => return,
            };
            if self.prefs.borrow_mut().set_mouse_aim_fields(layout) {
                self.save_if_writable();
                self.bump_rev();
            }
            return;
        }
        if let Some(url) = id.strip_prefix("open:") {
            open_https_url(url);
            return;
        }
        if let Some(link_id) = id.strip_prefix("confirm:psn-unlink:").and_then(|n| n.parse::<i32>().ok()) {
            let link_name = self.psn_link_display_name(link_id);
            let msg = i18n::tr_args(
                "%1 kaldırılsın mı? Bu hesabın PS5'leri ve arkadaşlarınla paylaşımları da kaldırılır; o PS5'lerde oynayan varsa çıkar.",
                &[&link_name],
            );
            self.ask_confirm(&i18n::tr("PSN hesabını kaldır"), &msg, move |s| {
                if let Some(svc) = s.binder.service().cloned() {
                    s.binder.runtime().spawn(async move {
                        let mut body = Map::new();
                        if link_id > 0 {
                            body.insert("psn_link".into(), json!(link_id));
                        }
                        let _ = svc.call("psn_unlink", body).await;
                        svc.refresh().await;
                    });
                }
            });
            return;
        }
        if let Some(link_id) = id.strip_prefix("psn-wide:").and_then(|n| n.parse::<i32>().ok()) {
            let wide = self.psn_link_wide(link_id);
            let link_name = self.psn_link_display_name(link_id);
            if wide == "ok" {
                if let Some(svc) = self.binder.service().cloned() {
                    self.binder.runtime().spawn(async move {
                        let mut body = Map::new();
                        body.insert("psn_link".into(), json!(link_id));
                        let _ = svc.call("psn_wide_unlink", body).await;
                        svc.refresh().await;
                    });
                }
            } else if wide == "expired" {
                crate::home_dialogs::open_psn_wide(link_id, link_name);
            } else {
                let msg = i18n::tr(
                    "Arkadaşların PS5'te ne oynadığını görsün diye Oviora, Sony'ye bu PSN hesabıyla giriş yapar ve çevrimiçi durumunu okur. Giriş bilgin sunucuda güçlü şifrelemeyle saklanır ve yalnız bunun için kullanılır. İstediğin zaman kapatabilirsin.",
                );
                self.ask_confirm(&i18n::tr("Oyun bilgisi"), &msg, move |_s| {
                    crate::home_dialogs::open_psn_wide(link_id, link_name);
                });
            }
            return;
        }
        if let Some(cid) = id.strip_prefix("ps5-edit:") {
            if let Some(r) = self.registered.borrow().iter().find(|r| r.id == cid).cloned() {
                crate::pair::open_edit(r.file, r.key, r.name, r.host);
            }
            return;
        }
        if let Some(cid) = id.strip_prefix("confirm:ps5-forget:") {
            let found = self.registered.borrow().iter().find(|r| r.id == cid).cloned();
            let Some(RegisteredConsole { id: rid, key, name, file, .. }) = found else { return };
            let msg = i18n::tr_args(
                "%1 bu bilgisayardan silinsin mi? Tekrar bağlanmak için yeniden kaydetmen gerekir.",
                &[&name],
            );
            self.ask_confirm(&i18n::tr("Konsolu sil"), &msg, move |_s| {
                crate::pair::forget(&file);
                on_console_deleted(&rid, &key);
                crate::live::refresh_view();
            });
            return;
        }
        if let Some(cid) = id.strip_prefix("confirm:unhide:") {
            let cid = cid.to_string();
            let name = self
                .prefs
                .borrow()
                .hidden_consoles()
                .into_iter()
                .find(|(k, _)| k == &cid)
                .map(|(_, n)| n)
                .unwrap_or_else(|| "PS5".to_string());
            let msg = i18n::tr_args("%1 ana ekranda yeniden görünsün mü?", &[&name]);
            self.ask_confirm(&i18n::tr("Konsolu göster"), &msg, move |s| {
                if s.prefs.borrow_mut().unhide_console(&cid) {
                    s.save_if_writable();
                    s.rebuild_hidden_consoles();
                    s.bump_rev();
                    crate::live::refresh_view();
                }
            });
            return;
        }

        match id {
            "refresh-settings" => {
                self.refresh_audio_devices();
                self.refresh_static_info();
                self.rebuild_registered_consoles();
                self.rebuild_hidden_consoles();
                self.rebuild_stream_consoles();
            }
            "license" => {
                let text = format!(
                    "{}\n\n{}",
                    i18n::tr("Açık kaynaklı bir uzaktan oynatma projesi üzerine kurulmuştur. GNU Affero Genel Kamu Lisansı sürüm 3 ile dağıtılan özgür yazılımdır; hiçbir garanti verilmez."),
                    i18n::tr("Lisansın tam metni gnu.org/licenses/agpl-3.0 adresinde."),
                );
                self.info_dialog(&i18n::tr("Lisans"), &text);
            }
            "ps5-register" => {
                crate::pair::open(None);
            }
            "report" => {
                if let Some(app) = self.app.upgrade() {
                    let g = app.global::<Prefs>();
                    g.set_report_text(SharedString::new());
                    g.set_report_sending(false);
                    g.set_report_open(true);
                }
            }
            "delete-account" => {
                if let Some(app) = self.app.upgrade() {
                    let g = app.global::<Prefs>();
                    g.set_delete_pass(SharedString::new());
                    g.set_delete_error(SharedString::new());
                    g.set_delete_sending(false);
                    g.set_delete_open(true);
                }
            }
            "pad-map" => {
                self.open_pad_map();
            }
            "sub-reset" => {
                self.prefs.borrow_mut().reset_subtitles();
                self.save_if_writable();
                self.bump_rev();
                // altyazi: reload reset subtitle parameters
                crate::subtitle::on_pref_changed("sub-reset");
            }
            "pad-map-reset" => {
                self.set_pref("padButtonMap", Value::Object(Map::new()));
            }
            "confirm:keys-reset" => {
                self.ask_confirm(
                    &i18n::tr("Tuşları sıfırla"),
                    &i18n::tr("Bütün tuşlar ilk hallerine dönsün mü?"),
                    |s| {
                        s.capturing.set(-1);
                        *s.pending.borrow_mut() = None;
                        s.set_pref("keyMap", Value::Object(Map::new()));
                        s.rebuild_keys();
                    },
                );
            }
            "confirm:logout" => {
                self.ask_confirm(
                    &i18n::tr("Hesaptan çık"),
                    &i18n::tr("Bu bilgisayardaki giriş kapansın mı?"),
                    |s| {
                        if let Some(svc) = s.binder.service().cloned() {
                            s.binder.runtime().spawn(async move {
                                svc.logout().await;
                            });
                        }
                    },
                );
            }
            "confirm:ai-uninstall" => {
                self.ask_confirm(
                    &i18n::tr("Yerel çeviri yapay zekası"),
                    &i18n::tr("Ollama ve çeviri modeli bu klasörden silinsin mi? Altyazılar Google ile çevrilmeye devam eder; istediğinde tekrar indirebilirsin."),
                    |s| {
                        s.set_pref("sub.engine", json!(0));
                        if !s.read_only {
                            let ai_dir = s.data_dir.join("altyazi").join("ai");
                            let _ = std::fs::remove_dir_all(&ai_dir);
                        }
                        s.refresh_static_info();
                    },
                );
            }
            "nettest" => {
                self.run_network_test();
            }
            "ai-install" => {
                if let Some(app) = self.app.upgrade() {
                    let g = app.global::<Prefs>();
                    g.set_ai_state(ss("error"));
                    g.set_ai_status(ss(i18n::tr("Ollama bulunamadı. Ollama'yı kurup Oviora'yı yeniden aç.")));
                }
            }
            "ai-cancel" => {
                self.refresh_static_info();
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------------ report, delete account, pad map, nettest

    fn send_report(&self, note: String) {
        let Some(svc) = self.binder.service().cloned() else { return };
        if let Some(app) = self.app.upgrade() {
            let g = app.global::<Prefs>();
            if g.get_report_sending() {
                return;
            }
            g.set_report_sending(true);
        }
        let ver = svc.snapshot().installed_version;
        let app_ver = if ver.is_empty() { env!("CARGO_PKG_VERSION").to_string() } else { ver };
        let trimmed: String = note.chars().take(2000).collect();
        self.binder.runtime().spawn(async move {
            let mut body = Map::new();
            body.insert("note".into(), json!(trimmed));
            body.insert("kind".into(), json!("diger"));
            body.insert("files".into(), json!([]));
            body.insert(
                "device".into(),
                json!({
                    "platform": "windows",
                    "model": std::env::consts::ARCH,
                    "os": "Windows",
                    "app_version": app_ver,
                }),
            );
            let res = svc.call("report", body).await;
            on_ui(move |s| {
                if let Some(app) = s.app.upgrade() {
                    let g = app.global::<Prefs>();
                    g.set_report_sending(false);
                    g.set_report_open(false);
                }
                match res {
                    Ok(v) => {
                        let id = v
                            .get("id")
                            .and_then(|x| x.as_str().map(String::from).or_else(|| x.as_i64().map(|n| n.to_string())))
                            .unwrap_or_default();
                        let msg = i18n::tr_args("Bildirimin gönderildi (no. %1). Teşekkürler.", &[&id]);
                        s.info_dialog(&i18n::tr("Gönderildi"), &msg);
                    }
                    Err(e) => {
                        s.info_dialog(&i18n::tr("Gönderilemedi"), &e);
                    }
                }
            });
        });
    }

    fn submit_delete_account(&self, pass: String) {
        if pass.is_empty() {
            return;
        }
        let Some(svc) = self.binder.service().cloned() else { return };
        if let Some(app) = self.app.upgrade() {
            let g = app.global::<Prefs>();
            if g.get_delete_sending() {
                return;
            }
            g.set_delete_sending(true);
            g.set_delete_error(SharedString::new());
        }
        self.binder.runtime().spawn(async move {
            let mut body = Map::new();
            body.insert("pass".into(), json!(pass));
            let res = svc.call("account_delete", body).await;
            match res {
                Ok(v) if v.get("deleted").and_then(Value::as_bool) == Some(true) => {
                    svc.logout().await;
                    on_ui(|s| {
                        if let Some(app) = s.app.upgrade() {
                            let g = app.global::<Prefs>();
                            g.set_delete_sending(false);
                            g.set_delete_open(false);
                            g.set_delete_pass(SharedString::new());
                            app.set_page(ss("home"));
                        }
                    });
                }
                Ok(_) => {
                    on_ui(|s| {
                        if let Some(app) = s.app.upgrade() {
                            let g = app.global::<Prefs>();
                            g.set_delete_sending(false);
                            g.set_delete_error(ss(i18n::tr("Hesap silinemedi.")));
                        }
                    });
                }
                Err(e) => {
                    on_ui(move |s| {
                        if let Some(app) = s.app.upgrade() {
                            let g = app.global::<Prefs>();
                            g.set_delete_sending(false);
                            g.set_delete_error(ss(i18n::tr(&e)));
                        }
                    });
                }
            }
        });
    }

    fn saved_pad_map(&self) -> [i32; 16] {
        let mut out = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        if let Some(Value::Object(map)) = self.prefs.borrow().get("padButtonMap") {
            for (k, v) in map {
                if let (Ok(idx), Some(val)) = (k.parse::<usize>(), v.as_i64())
                    && idx < 16
                    && (0..16).contains(&val)
                {
                    out[idx] = val as i32;
                }
            }
        }
        out
    }

    fn sync_pad_map_ui(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let draft = *self.pad_draft.borrow();
        let saved = self.saved_pad_map();
        let g = app.global::<Prefs>();
        g.set_pad_map_draft(model(draft.to_vec()));
        g.set_pad_map_altered(draft != saved);
    }

    fn open_pad_map(&self) {
        *self.pad_draft.borrow_mut() = self.saved_pad_map();
        self.sync_pad_map_ui();
        if let Some(app) = self.app.upgrade() {
            app.global::<Prefs>().set_pad_map_open(true);
        }
    }

    fn pad_map_set(&self, idx: i32, val: i32) {
        if (0..16).contains(&idx) && (0..16).contains(&val) {
            self.pad_draft.borrow_mut()[idx as usize] = val;
            self.sync_pad_map_ui();
        }
    }

    fn pad_map_reset_draft(&self) {
        *self.pad_draft.borrow_mut() = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        self.sync_pad_map_ui();
    }

    fn pad_map_save(&self) {
        let draft = *self.pad_draft.borrow();
        let mut map = Map::new();
        for (i, &v) in draft.iter().enumerate() {
            if v != i as i32 {
                map.insert(i.to_string(), Value::from(v as i64));
            }
        }
        self.set_pref("padButtonMap", Value::Object(map));
        if let Some(app) = self.app.upgrade() {
            app.global::<Prefs>().set_pad_map_open(false);
        }
    }

    fn run_network_test(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<Prefs>();
        if g.get_net_running() {
            return;
        }
        let url = self
            .binder
            .service()
            .map(|svc| svc.snapshot().server_url)
            .unwrap_or_default();
        g.set_net_running(true);
        g.set_net_done(false);
        g.set_net_title(ss(i18n::tr("Testi başlat")));
        g.set_net_help(ss(i18n::tr("Ölçülüyor…")));

        self.binder.runtime().spawn(async move {
            let mut rtts: Vec<f64> = Vec::new();
            let mut lost: u32 = 0;
            if !url.is_empty()
                && let Ok(client) = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(3))
                    .build()
            {
                for i in 0..8 {
                    let t0 = std::time::Instant::now();
                    let res = client
                        .post(&url)
                        .header("content-type", "application/json")
                        .body(r#"{"action":"net_test"}"#)
                        .send()
                        .await;
                    let ms = t0.elapsed().as_secs_f64() * 1000.0;
                    if res.is_ok() {
                        rtts.push(ms);
                    } else {
                        lost += 1;
                    }
                    if i < 7 {
                        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                    }
                }
            }
            on_ui(move |s| {
                let mut rtt = 0.0f64;
                let mut jitter = 0.0f64;
                if !rtts.is_empty() {
                    let mut sorted = rtts.clone();
                    sorted.sort_by(|a, b| a.total_cmp(b));
                    rtt = sorted[sorted.len() / 2];
                    for w in rtts.windows(2) {
                        jitter += (w[1] - w[0]).abs();
                    }
                    if rtts.len() > 1 {
                        jitter /= (rtts.len() - 1) as f64;
                    }
                }
                let rtt_i = rtt.round() as i64;
                let jitter_i = jitter.round() as i64;
                let mut advice: Vec<String> = Vec::new();
                if rtts.is_empty() {
                    advice.push(i18n::tr("Oviora sunucusuna ulaşılamadı: internet bağlantın kopmuş ya da sunucu bir süreliğine kapalı olabilir."));
                } else {
                    if jitter > 15.0 {
                        advice.push(i18n::tr_args(
                            "Bağlantı dalgalı (ortalama ±%1 ms): arka planda indirme, güncelleme ya da yayın varsa durdur.",
                            &[&jitter_i.to_string()],
                        ));
                    }
                    if rtt > 120.0 {
                        advice.push(i18n::tr_args(
                            "İnternet gecikmesi yüksek (%1 ms); internet üzerinden oynarken 720p ve daha düşük bit hızı daha akıcı olur.",
                            &[&rtt_i.to_string()],
                        ));
                    }
                    if lost > 0 {
                        advice.push(i18n::tr_args(
                            "%1 istek cevapsız kaldı; bağlantıda kopmalar olabilir.",
                            &[&lost.to_string()],
                        ));
                    }
                }
                let verdict = if advice.is_empty() {
                    i18n::tr("Bağlantın oyun için uygun görünüyor.")
                } else {
                    i18n::tr("Akışı etkileyebilecek şeyler var:")
                };
                let mut help = i18n::tr_args(
                    "gecikme %1 ms, dalgalanma ±%2 ms",
                    &[&rtt_i.to_string(), &jitter_i.to_string()],
                );
                if !advice.is_empty() {
                    help.push_str("\n• ");
                    help.push_str(&advice.join("\n• "));
                }
                if let Some(app) = s.app.upgrade() {
                    let g = app.global::<Prefs>();
                    g.set_net_running(false);
                    g.set_net_done(true);
                    g.set_net_title(ss(verdict));
                    g.set_net_help(ss(help));
                }
            });
        });
    }

    fn psn_link_display_name(&self, link_id: i32) -> String {
        let streamer = self
            .prefs
            .borrow()
            .get("streamerMode")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let snap = self
            .binder
            .service()
            .map(PlatformService::snapshot)
            .unwrap_or_default();
        if let Some(acc) = snap.account.as_ref()
            && let Some(l) = acc.psn_links.iter().find(|l| l.id == link_id)
        {
            if streamer || l.name.is_empty() {
                return format!("PSN {}", if l.n > 0 { l.n } else { 1 });
            }
            return l.name.clone();
        }
        "PSN".to_string()
    }

    fn psn_link_wide(&self, link_id: i32) -> String {
        let snap = self
            .binder
            .service()
            .map(PlatformService::snapshot)
            .unwrap_or_default();
        snap.account
            .as_ref()
            .and_then(|acc| acc.psn_links.iter().find(|l| l.id == link_id))
            .map(|l| l.wide.clone())
            .unwrap_or_default()
    }

    // ------------------------------------------------------------------ Tuşlar (KeysPage)

    fn current_key_code(&self, button: u32) -> i32 {
        let custom = self.prefs.borrow().key_map();
        if let Some(v) = custom.get(&button.to_string()).and_then(|v| v.as_i64()) {
            return v as i32;
        }
        default_key_for(button)
    }

    fn users_of_key(&self, code: i32, except: Option<u32>) -> Vec<u32> {
        let mut out = Vec::new();
        for b in KEY_BUTTONS {
            if Some(b.button) != except && self.current_key_code(b.button) == code {
                out.push(b.button);
            }
        }
        out
    }

    fn assign_key(&self, button: u32, key: i32) {
        let mut map = self.prefs.borrow().key_map();
        if key == default_key_for(button) {
            map.remove(&button.to_string());
        } else {
            map.insert(button.to_string(), Value::from(key as i64));
        }
        self.set_pref("keyMap", Value::Object(map));
    }

    fn start_key_capture(&self, button: i32) {
        *self.pending.borrow_mut() = None;
        self.capturing.set(button);
        self.rebuild_keys();
    }

    fn cancel_key_capture(&self) {
        if self.capturing.get() < 0 {
            return;
        }
        self.capturing.set(-1);
        self.rebuild_keys();
    }

    fn on_key_pressed(&self, button: i32, text: &str) {
        self.capturing.set(-1);
        let Some(code) = slint_key_to_qt(text) else {
            self.rebuild_keys();
            return;
        };
        let b = button as u32;
        let current = self.current_key_code(b);
        if code == current {
            self.rebuild_keys();
            return;
        }
        let others = self.users_of_key(code, Some(b));
        if let Some(&other) = others.first() {
            *self.pending.borrow_mut() = Some(PendingKey {
                button: b,
                key: code,
                other,
                old_key: current,
            });
            self.rebuild_keys();
            return;
        }
        self.assign_key(b, code);
    }

    fn reset_single_key(&self, button: i32) {
        let b = button as u32;
        let def = default_key_for(b);
        if def == 0 || def == self.current_key_code(b) {
            return;
        }
        let others = self.users_of_key(def, Some(b));
        if let Some(&other) = others.first() {
            *self.pending.borrow_mut() = Some(PendingKey {
                button: b,
                key: def,
                other,
                old_key: self.current_key_code(b),
            });
            self.rebuild_keys();
            return;
        }
        self.assign_key(b, def);
    }

    fn swap_pending_key(&self) {
        let Some(p) = self.pending.borrow_mut().take() else { return };
        let mut map = self.prefs.borrow().key_map();
        if p.key == default_key_for(p.button) {
            map.remove(&p.button.to_string());
        } else {
            map.insert(p.button.to_string(), Value::from(p.key as i64));
        }
        if p.old_key == default_key_for(p.other) {
            map.remove(&p.other.to_string());
        } else {
            map.insert(p.other.to_string(), Value::from(p.old_key as i64));
        }
        self.set_pref("keyMap", Value::Object(map));
        self.rebuild_keys();
    }

    fn keep_pending_key(&self) {
        let Some(p) = self.pending.borrow_mut().take() else { return };
        self.assign_key(p.button, p.key);
        self.rebuild_keys();
    }

    fn drop_pending_key(&self) {
        *self.pending.borrow_mut() = None;
        self.rebuild_keys();
    }

    fn rebuild_keys(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<Prefs>();

        let mut seen = std::collections::HashMap::<i32, usize>::new();
        let mut changed = 0i32;
        for b in KEY_BUTTONS {
            let code = self.current_key_code(b.button);
            *seen.entry(code).or_insert(0) += 1;
            if code != b.default_key {
                changed += 1;
            }
        }
        let duplicates = seen.values().filter(|&&c| c >= 2).count() as i32;

        let capturing = self.capturing.get();
        let pending = self.pending.borrow();

        let build_group = |title: &str, desc: &str, buttons: &[u32]| -> KeyGroupData {
            let rows: Vec<KeyRowData> = buttons
                .iter()
                .filter_map(|&btn| KEY_BUTTONS.iter().find(|k| k.button == btn))
                .map(|info| {
                    let code = self.current_key_code(info.button);
                    let is_default = code == info.default_key;
                    let is_capturing = capturing == info.button as i32;
                    let is_pending = pending.as_ref().is_some_and(|p| p.button == info.button);
                    let clashes = self.users_of_key(code, Some(info.button));
                    let clash = !clashes.is_empty();
                    let note = if let Some(&other_btn) = clashes.first() {
                        let other_name = i18n::tr(full_name_for(other_btn));
                        i18n::tr_args("Aynı tuş %1 için de atanmış", &[&other_name])
                    } else {
                        i18n::tr(info.hint)
                    };
                    let key_text = if is_pending {
                        i18n::tr(&qt_key_pretty(pending.as_ref().unwrap().key))
                    } else {
                        i18n::tr(&qt_key_pretty(code))
                    };
                    let pending_text = if is_pending {
                        let p = pending.as_ref().unwrap();
                        let pk = i18n::tr(&qt_key_pretty(p.key));
                        let oname = i18n::tr(full_name_for(p.other));
                        let oldk = i18n::tr(&qt_key_pretty(p.old_key));
                        i18n::tr_args(
                            "%1 tuşu şu an %2 için kullanılıyor. Takas edersen %3 tuşu %4 olur.",
                            &[&pk, &oname, &oname, &oldk],
                        )
                    } else {
                        String::new()
                    };
                    let def_pretty = i18n::tr(&qt_key_pretty(info.default_key));
                    let reset_tip = i18n::tr_args("Varsayılana döndür (%1)", &[&def_pretty]);
                    KeyRowData {
                        button: info.button as i32,
                        glyph: ss(info.glyph),
                        name: ss(i18n::tr(info.name)),
                        note: ss(note),
                        clash,
                        key_text: ss(key_text),
                        is_default,
                        capturing: is_capturing,
                        pending: is_pending,
                        pending_text: ss(pending_text),
                        reset_tip: ss(reset_tip),
                    }
                })
                .collect();
            KeyGroupData {
                title: ss(i18n::tr(title)),
                description: ss(i18n::tr(desc)),
                rows: model(rows),
            }
        };

        let left = vec![
            build_group("Yön tuşları", "Kumandanın solundaki dört yön", &[64, 128, 16, 32]),
            build_group("Eylem tuşları", "Sağdaki dört simgeli tuş", &[1, 2, 4, 8]),
            build_group("Omuz ve tetik tuşları", "Üstteki L ve R tuşları", &[256, 65536, 512, 131072]),
        ];
        let right = vec![
            build_group("Sol çubuk", "Yürümek ve menülerde gezinmek için", &[1048576, 2097152, 524288, 262144, 1024]),
            build_group("Sağ çubuk", "Genelde kamerayı çevirir", &[16777216, 33554432, 8388608, 4194304, 2048]),
            build_group("Sistem tuşları", "Menü, paylaşım ve ana menü düğmesi", &[4096, 8192, 16384, 32768]),
        ];

        g.set_key_groups_left(model(left));
        g.set_key_groups_right(model(right));
        g.set_keys_changed(changed);
        g.set_keys_duplicates(duplicates);
        g.set_key_capturing(capturing >= 0);
    }
}

// ------------------------------------------------------------------ PlayStation key table (KeysPage.qml)

struct KeyButtonInfo {
    button: u32,
    default_key: i32,
    glyph: &'static str,
    name: &'static str,
    full_name: &'static str,
    hint: &'static str,
}

const KEY_BUTTONS: &[KeyButtonInfo] = &[
    KeyButtonInfo { button: 1, default_key: 0x0100_0004, glyph: "cross", name: "Çarpı", full_name: "Çarpı", hint: "Menülerde onaylar" },
    KeyButtonInfo { button: 2, default_key: 0x0100_0003, glyph: "circle", name: "Daire", full_name: "Daire", hint: "Menülerde geri döner" },
    KeyButtonInfo { button: 4, default_key: 0x5C, glyph: "square", name: "Kare", full_name: "Kare", hint: "" },
    KeyButtonInfo { button: 8, default_key: 0x43, glyph: "triangle", name: "Üçgen", full_name: "Üçgen", hint: "" },
    KeyButtonInfo { button: 16, default_key: 0x0100_0012, glyph: "dpad-left", name: "Sol", full_name: "yön sol", hint: "" },
    KeyButtonInfo { button: 32, default_key: 0x0100_0014, glyph: "dpad-right", name: "Sağ", full_name: "yön sağ", hint: "" },
    KeyButtonInfo { button: 64, default_key: 0x0100_0013, glyph: "dpad-up", name: "Yukarı", full_name: "yön yukarı", hint: "" },
    KeyButtonInfo { button: 128, default_key: 0x0100_0015, glyph: "dpad-down", name: "Aşağı", full_name: "yön aşağı", hint: "" },
    KeyButtonInfo { button: 256, default_key: 0x32, glyph: "l1", name: "L1", full_name: "L1", hint: "Sol omuz tuşu" },
    KeyButtonInfo { button: 512, default_key: 0x33, glyph: "r1", name: "R1", full_name: "R1", hint: "Sağ omuz tuşu" },
    KeyButtonInfo { button: 1024, default_key: 0x35, glyph: "l3", name: "L3", full_name: "L3", hint: "Sol çubuğa basmak" },
    KeyButtonInfo { button: 2048, default_key: 0x36, glyph: "r3", name: "R3", full_name: "R3", hint: "Sağ çubuğa basmak" },
    KeyButtonInfo { button: 4096, default_key: 0x4F, glyph: "options", name: "Options", full_name: "Options", hint: "Oyunun menüsünü açar" },
    KeyButtonInfo { button: 8192, default_key: 0x46, glyph: "create", name: "Create", full_name: "Create", hint: "Ekran görüntüsü ve paylaşım" },
    KeyButtonInfo { button: 16384, default_key: 0x54, glyph: "touchpad", name: "Dokunmatik yüzey", full_name: "dokunmatik yüzey", hint: "Yüzeye basmak" },
    KeyButtonInfo { button: 32768, default_key: 0x0100_0000, glyph: "ps", name: "Ana menü düğmesi", full_name: "Ana menü düğmesi", hint: "Konsolun ana menüsü" },
    KeyButtonInfo { button: 65536, default_key: 0x31, glyph: "l2", name: "L2", full_name: "L2", hint: "Sol tetik, tam basılır" },
    KeyButtonInfo { button: 131072, default_key: 0x34, glyph: "r2", name: "R2", full_name: "R2", hint: "Sağ tetik, tam basılır" },
    KeyButtonInfo { button: 262144, default_key: 0x5D, glyph: "ls-right", name: "Sağa itme", full_name: "sol çubuk sağ", hint: "" },
    KeyButtonInfo { button: 524288, default_key: 0x5B, glyph: "ls-left", name: "Sola itme", full_name: "sol çubuk sol", hint: "" },
    KeyButtonInfo { button: 1048576, default_key: 0x0100_0006, glyph: "ls-up", name: "Yukarı itme", full_name: "sol çubuk yukarı", hint: "" },
    KeyButtonInfo { button: 2097152, default_key: 0x0100_0007, glyph: "ls-down", name: "Aşağı itme", full_name: "sol çubuk aşağı", hint: "" },
    KeyButtonInfo { button: 4194304, default_key: 0x3D, glyph: "rs-right", name: "Sağa itme", full_name: "sağ çubuk sağ", hint: "" },
    KeyButtonInfo { button: 8388608, default_key: 0x2D, glyph: "rs-left", name: "Sola itme", full_name: "sağ çubuk sol", hint: "" },
    KeyButtonInfo { button: 16777216, default_key: 0x0100_0016, glyph: "rs-up", name: "Yukarı itme", full_name: "sağ çubuk yukarı", hint: "" },
    KeyButtonInfo { button: 33554432, default_key: 0x0100_0017, glyph: "rs-down", name: "Aşağı itme", full_name: "sağ çubuk aşağı", hint: "" },
];

fn default_key_for(button: u32) -> i32 {
    KEY_BUTTONS.iter().find(|k| k.button == button).map(|k| k.default_key).unwrap_or(0)
}

fn full_name_for(button: u32) -> &'static str {
    KEY_BUTTONS.iter().find(|k| k.button == button).map(|k| k.full_name).unwrap_or("")
}

/// Converts Slint's `KeyEvent.text` into a Qt `Qt::Key` code so `keyMap` stays binary-compatible
/// with the C++ app's `qml-preferences.v1.json`.
pub fn slint_key_to_qt(text: &str) -> Option<i32> {
    use slint::platform::Key;
    let mut chars = text.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    if ch == char::from(Key::Escape) {
        return None;
    }
    if ch == char::from(Key::Return) || ch == '\r' || ch == '\n' {
        return Some(0x0100_0004);
    }
    if ch == char::from(Key::Backspace) {
        return Some(0x0100_0003);
    }
    if ch == char::from(Key::Tab) {
        return Some(0x0100_0001);
    }
    if ch == char::from(Key::Backtab) {
        return Some(0x0100_0002);
    }
    if ch == char::from(Key::Insert) {
        return Some(0x0100_0006);
    }
    if ch == char::from(Key::Delete) {
        return Some(0x0100_0007);
    }
    if ch == char::from(Key::Pause) {
        return Some(0x0100_0008);
    }
    if ch == char::from(Key::Home) {
        return Some(0x0100_0010);
    }
    if ch == char::from(Key::End) {
        return Some(0x0100_0011);
    }
    if ch == char::from(Key::LeftArrow) {
        return Some(0x0100_0012);
    }
    if ch == char::from(Key::UpArrow) {
        return Some(0x0100_0013);
    }
    if ch == char::from(Key::RightArrow) {
        return Some(0x0100_0014);
    }
    if ch == char::from(Key::DownArrow) {
        return Some(0x0100_0015);
    }
    if ch == char::from(Key::PageUp) {
        return Some(0x0100_0016);
    }
    if ch == char::from(Key::PageDown) {
        return Some(0x0100_0017);
    }
    if ch == char::from(Key::Shift) || ch == char::from(Key::ShiftR) {
        return Some(0x0100_0020);
    }
    if ch == char::from(Key::Control) || ch == char::from(Key::ControlR) {
        return Some(0x0100_0021);
    }
    if ch == char::from(Key::Alt) || ch == char::from(Key::AltGr) {
        return Some(0x0100_0023);
    }
    if ch == char::from(Key::CapsLock) {
        return Some(0x0100_0024);
    }
    if ch == char::from(Key::ScrollLock) {
        return Some(0x0100_0026);
    }
    if ch == char::from(Key::Space) {
        return Some(0x20);
    }
    let fkeys = [
        (Key::F1, 0x0100_0030), (Key::F2, 0x0100_0031), (Key::F3, 0x0100_0032), (Key::F4, 0x0100_0033),
        (Key::F5, 0x0100_0034), (Key::F6, 0x0100_0035), (Key::F7, 0x0100_0036), (Key::F8, 0x0100_0037),
        (Key::F9, 0x0100_0038), (Key::F10, 0x0100_0039), (Key::F11, 0x0100_003A), (Key::F12, 0x0100_003B),
    ];
    for (k, qt) in fkeys {
        if ch == char::from(k) {
            return Some(qt);
        }
    }
    // Printable ASCII: Qt stores uppercase letters 0x41..=0x5A and ASCII symbols directly
    if ch.is_ascii_graphic() {
        return Some(ch.to_ascii_uppercase() as i32);
    }
    // Turkish letters / extended Latin (Qt uses Unicode code point for uppercase)
    if ch.is_alphabetic() {
        let up = ch.to_uppercase().next().unwrap_or(ch) as u32;
        if up > 0 && up <= 0xFFFF {
            return Some(up as i32);
        }
    }
    None
}

/// Formats a Qt key code for Turkish keyboards (matching `KeysPage.qml::pretty`).
pub fn qt_key_pretty(code: i32) -> String {
    match code {
        0 => "Yok".into(),
        0x20 => "Boşluk".into(),
        0x0100_0000 => "Esc".into(),
        0x0100_0001 | 0x0100_0002 => "Tab".into(),
        0x0100_0003 => "Backspace".into(),
        0x0100_0004 => "Enter".into(),
        0x0100_0005 => "Enter (sayısal)".into(),
        0x0100_0006 => "Insert".into(),
        0x0100_0007 => "Delete".into(),
        0x0100_0008 => "Pause".into(),
        0x0100_0010 => "Home".into(),
        0x0100_0011 => "End".into(),
        0x0100_0012 => "←".into(),
        0x0100_0013 => "↑".into(),
        0x0100_0014 => "→".into(),
        0x0100_0015 => "↓".into(),
        0x0100_0016 => "Page Up".into(),
        0x0100_0017 => "Page Down".into(),
        0x0100_0020 => "Shift".into(),
        0x0100_0021 => "Ctrl".into(),
        0x0100_0023 => "Alt".into(),
        0x0100_0024 => "Caps Lock".into(),
        0x0100_0026 => "Scroll Lock".into(),
        0x0100_0030..=0x0100_0047 => format!("F{}", code - 0x0100_0030 + 1),
        c if (0x21..=0x7E).contains(&c) => (c as u8 as char).to_string(),
        c if c > 0x7E && c <= 0xFFFF => char::from_u32(c as u32).map(|ch| ch.to_string()).unwrap_or_else(|| format!("#{c:X}")),
        _ => "Yok".into(),
    }
}

// ------------------------------------------------------------------ Windows helpers (winter, GPU, URL, WASAPI)

fn dir_has_files(dir: &Path) -> bool {
    std::fs::read_dir(dir).ok().and_then(|mut rd| rd.next()).is_some()
}

fn is_winter_season() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe { GetLocalTime(&mut st) };
        // 1 December to end of February (Theme.qml winterSeason)
        matches!(st.wMonth, 12 | 1 | 2)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn detect_gpu_vendor() -> (&'static str, bool) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Graphics::Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW};
        let mut found_amd = false;
        for i in 0..16u32 {
            let mut dev: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
            dev.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
            if unsafe { EnumDisplayDevicesW(std::ptr::null(), i, &mut dev, 0) } == 0 {
                break;
            }
            let len = dev.DeviceString.iter().position(|&c| c == 0).unwrap_or(dev.DeviceString.len());
            let name = String::from_utf16_lossy(&dev.DeviceString[..len]).to_ascii_uppercase();
            if name.contains("NVIDIA") {
                return ("NVIDIA (CUDA)", true);
            }
            if name.contains("AMD") || name.contains("RADEON") {
                found_amd = true;
            }
        }
        if found_amd {
            return ("AMD (ROCm)", true);
        }
    }
    ("Vulkan (yavaş olabilir)", false)
}

fn open_https_url(url: &str) {
    if !url.starts_with("https://") {
        return;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (verb, file) = (wide("open"), wide(url));
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }
}

struct AudioEndpoint {
    id: String,
    name: String,
    is_default: bool,
}

/// Enumerates active Windows WASAPI render (`capture = false`) or capture (`capture = true`)
/// endpoints via `IMMDeviceEnumerator`, matching `WasapiAudioSink.cpp::enumerateRenderEndpoints`.
#[cfg(windows)]
fn enumerate_audio_endpoints(capture: bool) -> Vec<AudioEndpoint> {
    use std::ffi::c_void;

    #[repr(C)]
    struct Guid {
        d1: u32,
        d2: u16,
        d3: u16,
        d4: [u8; 8],
    }

    #[repr(C)]
    struct PropertyKey {
        fmtid: Guid,
        pid: u32,
    }

    #[repr(C)]
    struct PropVariant {
        vt: u16,
        r1: u16,
        r2: u16,
        r3: u16,
        ptr: *mut u16,
        pad: usize,
    }

    const CLSID_MM_DEVICE_ENUMERATOR: Guid = Guid {
        d1: 0xBCDE0395, d2: 0xE52F, d3: 0x467C, d4: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
    };
    const IID_IMM_DEVICE_ENUMERATOR: Guid = Guid {
        d1: 0xA95664D2, d2: 0x9614, d3: 0x4F35, d4: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
    };
    const PKEY_DEVICE_FRIENDLY_NAME: PropertyKey = PropertyKey {
        fmtid: Guid { d1: 0xA45C254E, d2: 0xDF1C, d3: 0x4EFD, d4: [0x80, 0x20, 0x67, 0xD1, 0x46, 0xA8, 0x50, 0xE0] },
        pid: 14,
    };

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const CLSCTX_ALL: u32 = 0x17;
    const DEVICE_STATE_ACTIVE: u32 = 0x1;
    const VT_LPWSTR: u16 = 31;

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            outer: *mut c_void,
            clsctx: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> i32;
        fn CoTaskMemFree(pv: *mut c_void);
        fn PropVariantClear(pvar: *mut PropVariant) -> i32;
    }

    unsafe fn release(obj: *mut c_void) {
        if !obj.is_null() {
            let vtbl = unsafe { *(obj as *const *const usize) };
            let f: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe { std::mem::transmute(*vtbl.add(2)) };
            unsafe { f(obj) };
        }
    }

    unsafe fn wstr_to_string(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while unsafe { *p.add(len) } != 0 {
            len += 1;
        }
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
    }

    unsafe fn device_id(dev: *mut c_void) -> String {
        let vtbl = unsafe { *(dev as *const *const usize) };
        let get_id: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32 =
            unsafe { std::mem::transmute(*vtbl.add(5)) };
        let mut raw: *mut u16 = std::ptr::null_mut();
        if unsafe { get_id(dev, &mut raw) } >= 0 && !raw.is_null() {
            let s = unsafe { wstr_to_string(raw) };
            unsafe { CoTaskMemFree(raw as *mut c_void) };
            s
        } else {
            String::new()
        }
    }

    unsafe fn device_name(dev: *mut c_void) -> String {
        let vtbl = unsafe { *(dev as *const *const usize) };
        let open_props: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 =
            unsafe { std::mem::transmute(*vtbl.add(4)) };
        let mut props: *mut c_void = std::ptr::null_mut();
        if unsafe { open_props(dev, 0, &mut props) } < 0 || props.is_null() {
            return String::new();
        }
        let pvtbl = unsafe { *(props as *const *const usize) };
        let get_value: unsafe extern "system" fn(*mut c_void, *const PropertyKey, *mut PropVariant) -> i32 =
            unsafe { std::mem::transmute(*pvtbl.add(5)) };
        let mut pv: PropVariant = unsafe { std::mem::zeroed() };
        let name = if unsafe { get_value(props, &PKEY_DEVICE_FRIENDLY_NAME, &mut pv) } >= 0
            && pv.vt == VT_LPWSTR
            && !pv.ptr.is_null()
        {
            unsafe { wstr_to_string(pv.ptr) }
        } else {
            String::new()
        };
        unsafe {
            PropVariantClear(&mut pv);
            release(props);
        }
        name
    }

    let mut out = Vec::new();
    let com_hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED) };
    let mut enumerator: *mut c_void = std::ptr::null_mut();
    let ok = unsafe {
        CoCreateInstance(
            &CLSID_MM_DEVICE_ENUMERATOR,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IMM_DEVICE_ENUMERATOR,
            &mut enumerator,
        )
    };
    if ok >= 0 && !enumerator.is_null() {
        let flow = if capture { 1u32 } else { 0u32 }; // eCapture : eRender
        let evtbl = unsafe { *(enumerator as *const *const usize) };
        let enum_eps: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 =
            unsafe { std::mem::transmute(*evtbl.add(3)) };
        let get_def: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 =
            unsafe { std::mem::transmute(*evtbl.add(4)) };

        let mut def_dev: *mut c_void = std::ptr::null_mut();
        let default_id = if unsafe { get_def(enumerator, flow, 0, &mut def_dev) } >= 0 && !def_dev.is_null() {
            let id = unsafe { device_id(def_dev) };
            unsafe { release(def_dev) };
            id
        } else {
            String::new()
        };

        let mut coll: *mut c_void = std::ptr::null_mut();
        if unsafe { enum_eps(enumerator, flow, DEVICE_STATE_ACTIVE, &mut coll) } >= 0 && !coll.is_null() {
            let cvtbl = unsafe { *(coll as *const *const usize) };
            let get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
                unsafe { std::mem::transmute(*cvtbl.add(3)) };
            let item: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 =
                unsafe { std::mem::transmute(*cvtbl.add(4)) };
            let mut count = 0u32;
            if unsafe { get_count(coll, &mut count) } >= 0 {
                for i in 0..count {
                    let mut dev: *mut c_void = std::ptr::null_mut();
                    if unsafe { item(coll, i, &mut dev) } >= 0 && !dev.is_null() {
                        let id = unsafe { device_id(dev) };
                        let name = unsafe { device_name(dev) };
                        unsafe { release(dev) };
                        if !id.is_empty() && !name.is_empty() {
                            let is_default = id == default_id;
                            out.push(AudioEndpoint { id, name, is_default });
                        }
                    }
                }
            }
            unsafe { release(coll) };
        }
        unsafe { release(enumerator) };
    }
    if com_hr >= 0 {
        unsafe { CoUninitialize() };
    }
    out
}

#[cfg(not(windows))]
fn enumerate_audio_endpoints(_capture: bool) -> Vec<AudioEndpoint> {
    Vec::new()
}

/// Checks whether the OCR directory exists at `exe_dir/runtime/altyazi/ocr` (helper for tests).
#[allow(dead_code)]
pub fn ocr_available_in(root: &Path) -> bool {
    let ocr = root.join("runtime").join("altyazi").join("ocr");
    ["onnxruntime.dll", "det.onnx", "rec.onnx", "dict.txt"]
        .iter()
        .all(|f| ocr.join(f).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::Key;

    #[test]
    fn key_conversion_and_pretty_names() {
        assert_eq!(slint_key_to_qt("a"), Some(0x41));
        assert_eq!(slint_key_to_qt("Z"), Some(0x5A));
        assert_eq!(slint_key_to_qt("5"), Some(0x35));
        assert_eq!(slint_key_to_qt(" "), Some(0x20));
        assert_eq!(slint_key_to_qt(&char::from(Key::Return).to_string()), Some(0x0100_0004));
        assert_eq!(slint_key_to_qt(&char::from(Key::UpArrow).to_string()), Some(0x0100_0013));
        assert_eq!(slint_key_to_qt(&char::from(Key::F8).to_string()), Some(0x0100_0037));
        assert_eq!(slint_key_to_qt(&char::from(Key::Escape).to_string()), None);

        assert_eq!(qt_key_pretty(0x0100_0004), "Enter");
        assert_eq!(qt_key_pretty(0x20), "Boşluk");
        assert_eq!(qt_key_pretty(0x0100_0013), "↑");
        assert_eq!(qt_key_pretty(0x0100_0037), "F8");
        assert_eq!(qt_key_pretty(0x43), "C");
    }

    #[test]
    fn wasapi_enumeration_does_not_crash() {
        let _ = enumerate_audio_endpoints(false);
        let _ = enumerate_audio_endpoints(true);
    }
}
