// The home screen bound to the platform service: PlatformService and LAN discovery run on a tokio runtime of their
// own (worker threads); their events are marshalled to the Slint event loop with invoke_from_event_loop, where the
// Live global (ui/live.slint) is rebuilt from PlatformService::snapshot(). The texts and rules follow
// OvioraHome.qml (ps5Groups, psnStateLine, PsnActions, shareSummary, presenceLine, the popovers).
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use oviora_platform::server::{legal_url, parse_connection_code, presence_text, Presence};
use oviora_platform::service::{PlatformEvent, PlatformService, PlatformSnapshot, ServiceConfig, SessionState};
use oviora_platform::util::{val_bool, val_i64, val_str};
use oviora_proto::discovery::{DiscoveryHost, HostState};
use serde_json::{Map, Value, json};
use slint::{Color, ComponentHandle, ModelRc, SharedString, VecModel};

use crate::lan::{self, LanState};
use crate::{ActionData, AppWindow, FriendData, GroupData, HistoryData, Live, NoteData, PsnEntry, PsnRowData, SubRowData, Tema};

/// What "Oyna" asks for; the lead connects it to the Rust PS5 session (main.rs: play_requested)
#[derive(Debug, Clone)]
#[allow(dead_code)] // read by the session hookup
pub enum PlayTarget {
    /// A PS5 over PSN (own, shared by a friend): lease it with `PlatformService::connect_to(host, duid)`,
    /// then connect with the returned `LeaseGrant`
    Psn { name: String, host: String, duid: String, mine: bool },
    /// A PS5 found on this network. `registered` is always false for now: the Rust app keeps no registrations yet,
    /// so connecting starts the one-time registration (the C++ "Kaydet ve oyna")
    Lan { name: String, address: String, host_id: String, ready: bool, running_app: String, registered: bool },
}

/// How the service starts (command line: --data-dir, --read-only, --client-version, --server-code)
pub struct Options {
    pub data_dir: PathBuf,
    /// Never writes the data folder, no messaging key, no update checks, no Discord (testing with a copied session)
    pub read_only: bool,
    pub version: Option<String>,
    pub server_code: Option<String>,
}

/// A console row's button (ids "a:<index>" point into Binder::actions, rebuilt with the view)
enum RowAction {
    Play(PlayTarget),
    Kick { sid: String, busy: String },
    Queue { duid: String, name: String, on: bool },
    Rename,
    CallFriends { duid: String, name: String, count: usize },
    CancelWait,
    LanHide,
    /// "Uyandır": the WAKEUP packet to a registered PS5 that is not seen on this network
    LanWake { host: String, credential: u64 },
}

struct DialogItem {
    title: String,
    text: String,
    confirm: Option<(String, Box<dyn FnOnce(&Binder)>)>,
}

#[derive(Default)]
struct History {
    rows: Vec<Value>,
    more: bool,
    next_before: i64,
    loading: bool,
}

pub struct Binder {
    app: slint::Weak<AppWindow>,
    runtime: RefCell<Option<tokio::runtime::Runtime>>,
    handle: tokio::runtime::Handle,
    service: Option<PlatformService>,
    lan: Arc<LanState>,
    actions: RefCell<Vec<RowAction>>,
    dialogs: RefCell<VecDeque<DialogItem>>,
    history: RefCell<History>,
    rebuild_queued: Cell<bool>,
    toast_timer: slint::Timer,
    minute_timer: slint::Timer,
    play: RefCell<Box<dyn Fn(PlayTarget)>>,
}

thread_local! {
    static BINDER: RefCell<Option<Rc<Binder>>> = const { RefCell::new(None) };
}

/// Runs `f` on the UI thread with the binder (from any thread)
fn on_ui(f: impl FnOnce(&Binder) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(b) = BINDER.with(|b| b.borrow().clone()) {
            f(&b);
        }
    });
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl Binder {
    /// Starts the runtime, the service and discovery, and binds the Live global. Keep the Rc until the event loop
    /// ends, then call `shutdown`.
    pub fn start(app: &AppWindow, opts: Options) -> Rc<Binder> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("oviora-platform")
            .enable_all()
            .build()
            .expect("tokio runtime");
        let handle = runtime.handle().clone();
        let _ = std::fs::create_dir_all(&opts.data_dir);
        let mut cfg = ServiceConfig::new(&opts.data_dir);
        cfg.installed_version = opts.version.clone();
        cfg.server = opts.server_code.as_deref().and_then(|c| parse_connection_code(c.trim()));
        // paket: the shipped program downloads and installs releases (src/update.rs)
        cfg.update_install = crate::update::install_enabled(opts.read_only);
        if opts.read_only {
            cfg.read_only = true;
            cfg.messaging = false;
            cfg.update_checks = false;
            cfg.discord = false;
        }
        // PlatformService::start spawns its loops: inside the runtime
        let service = match handle.block_on(async { PlatformService::start(cfg) }) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("platform service: {e}");
                None
            }
        };
        let lan = Arc::new(LanState::default());
        lan.enabled.store(true, Ordering::Relaxed);
        let binder = Rc::new(Binder {
            app: app.as_weak(),
            runtime: RefCell::new(Some(runtime)),
            handle: handle.clone(),
            service: service.clone(),
            lan: lan.clone(),
            actions: RefCell::new(Vec::new()),
            dialogs: RefCell::new(VecDeque::new()),
            history: RefCell::new(History::default()),
            rebuild_queued: Cell::new(false),
            toast_timer: slint::Timer::default(),
            minute_timer: slint::Timer::default(),
            play: RefCell::new(Box::new(|t| eprintln!("play requested: {t:?}"))),
        });
        BINDER.with(|b| *b.borrow_mut() = Some(binder.clone()));
        binder.wire(app);

        if let Some(service) = service {
            let mut rx = service.subscribe();
            handle.spawn(async move {
                use tokio::sync::broadcast::error::RecvError;
                loop {
                    match rx.recv().await {
                        Ok(ev) => on_ui(move |b| b.on_event(ev)),
                        Err(RecvError::Lagged(_)) => on_ui(|b| b.queue_rebuild()),
                        Err(RecvError::Closed) => break,
                    }
                }
            });
        }
        handle.spawn(lan::run(lan, || on_ui(|b| b.queue_rebuild())));
        // Presence times ("25 dk", "2 sa önce") move on between the account's refreshes
        {
            let me = Rc::downgrade(&binder);
            binder.minute_timer.start(slint::TimerMode::Repeated, Duration::from_secs(60), move || {
                if let Some(b) = me.upgrade() {
                    b.queue_rebuild();
                }
            });
        }
        binder.rebuild();
        binder
    }

    /// For the session hookup: `connect_to` (the lease) and `end_session`
    #[allow(dead_code)]
    pub fn service(&self) -> Option<&PlatformService> {
        self.service.as_ref()
    }

    #[allow(dead_code)]
    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.handle
    }

    /// Who handles "Oyna" (main.rs::play_requested)
    pub fn on_play_requested(&self, f: impl Fn(PlayTarget) + 'static) {
        *self.play.borrow_mut() = Box::new(f);
    }

    /// The window came to the front / went away: the service refreshes at once when back after a while
    #[allow(dead_code)]
    pub fn set_foreground(&self, front: bool) {
        if let Some(s) = &self.service {
            let _g = self.handle.enter();
            s.set_foreground(front);
        }
    }

    pub fn shutdown(&self) {
        if let Some(s) = &self.service {
            s.shutdown();
        }
        BINDER.with(|b| b.borrow_mut().take());
        if let Some(rt) = self.runtime.borrow_mut().take() {
            rt.shutdown_timeout(Duration::from_millis(500));
        }
    }

    fn wire(self: &Rc<Self>, app: &AppWindow) {
        let live = app.global::<Live>();
        let weak = Rc::downgrade(self);
        let with = move |f: Box<dyn Fn(&Binder)>| {
            let weak = weak.clone();
            move || {
                if let Some(b) = weak.upgrade() {
                    f(&b)
                }
            }
        };
        {
            let me = Rc::downgrade(self);
            live.on_action(move |id| {
                if let Some(b) = me.upgrade() {
                    b.action(&id);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            live.on_submit(move |register, user, pass, pass2, invite, terms| {
                if let Some(b) = me.upgrade() {
                    b.submit(register, &user, &pass, &pass2, &invite, terms);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            live.on_open_legal(move |page| {
                if let Some(b) = me.upgrade() {
                    let server = b.service.as_ref().map(|s| s.snapshot().server_url).unwrap_or_default();
                    open_url(&legal_url(&server, &page));
                }
            });
        }
        live.on_notifications_opened(with(Box::new(|b| {
            if let Some(s) = &b.service {
                s.mark_notifications_read();
            }
        })));
        live.on_history_opened(with(Box::new(|b| b.load_history(false))));
        live.on_history_next(with(Box::new(|b| b.load_history(true))));
        {
            let me = Rc::downgrade(self);
            live.on_set_lan_search(move |on| {
                if let Some(b) = me.upgrade() {
                    b.lan.enabled.store(on, Ordering::Relaxed);
                    b.lan.wake.notify_waiters();
                    if let Some(app) = b.app.upgrade() {
                        app.global::<Live>().set_lan_search(on);
                    }
                    b.queue_rebuild();
                }
            });
        }
        live.on_refresh_consoles(with(Box::new(|b| {
            if let Some(s) = b.service.clone() {
                b.handle.spawn(async move {
                    let _ = s.refresh_consoles(0).await;
                });
            }
        })));
        {
            let me = Rc::downgrade(self);
            live.on_add_friend(move |name| {
                let Some(b) = me.upgrade() else { return };
                let name = name.trim().to_string();
                if name.is_empty() {
                    return;
                }
                if let Some(s) = b.service.clone() {
                    b.handle.spawn(async move {
                        let _ = s.add_friend(&name).await;
                    });
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            live.on_dialog_done(move |confirmed| {
                if let Some(b) = me.upgrade() {
                    b.dialog_done(confirmed);
                }
            });
        }
    }

    // ------------------------------------------------------------ events

    fn on_event(&self, ev: PlatformEvent) {
        match ev {
            PlatformEvent::Message { title, text } => {
                self.set_waiting(false);
                self.dialog(title, text, None);
            }
            PlatformEvent::Toast { title, text } => self.toast(&title, &text),
            PlatformEvent::Notification { notification, announce } => {
                if announce {
                    self.toast(&notification.title, &notification.text);
                }
                self.queue_rebuild();
            }
            PlatformEvent::SessionKicked { title, text, .. } => self.dialog(title, text, None),
            PlatformEvent::SignedIn { .. } | PlatformEvent::SignedOut { .. } => {
                self.set_waiting(false);
                *self.history.borrow_mut() = History::default();
                self.queue_rebuild();
            }
            _ => self.queue_rebuild(),
        }
    }

    fn set_waiting(&self, on: bool) {
        if let Some(app) = self.app.upgrade() {
            app.global::<Live>().set_waiting(on);
        }
    }

    /// Bursts of events (a refresh brings me + groups + events) make one rebuild
    fn queue_rebuild(&self) {
        if self.rebuild_queued.replace(true) {
            return;
        }
        slint::Timer::single_shot(Duration::from_millis(30), || {
            if let Some(b) = BINDER.with(|b| b.borrow().clone()) {
                b.rebuild_queued.set(false);
                b.rebuild();
            }
        });
    }

    fn toast(&self, title: &str, text: &str) {
        let Some(app) = self.app.upgrade() else { return };
        let live = app.global::<Live>();
        live.set_toast_title(ss(title));
        live.set_toast_text(ss(text));
        live.set_toast_shown(true);
        let weak = self.app.clone();
        self.toast_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(5), move || {
            if let Some(app) = weak.upgrade() {
                app.global::<Live>().set_toast_shown(false);
            }
        });
    }

    fn dialog(&self, title: String, text: String, confirm: Option<(String, Box<dyn FnOnce(&Binder)>)>) {
        self.dialogs.borrow_mut().push_back(DialogItem { title, text, confirm });
        if self.dialogs.borrow().len() == 1 {
            self.show_dialog();
        }
    }

    fn confirm(&self, title: &str, text: String, button: &str, then: impl FnOnce(&Binder) + 'static) {
        self.dialog(title.to_string(), text, Some((button.to_string(), Box::new(then))));
    }

    fn show_dialog(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let live = app.global::<Live>();
        let q = self.dialogs.borrow();
        match q.front() {
            Some(d) => {
                live.set_dialog_title(ss(&d.title));
                live.set_dialog_text(ss(&d.text));
                live.set_dialog_confirm(ss(d.confirm.as_ref().map(|c| c.0.as_str()).unwrap_or("")));
                live.set_dialog_open(true);
            }
            None => live.set_dialog_open(false),
        }
    }

    fn dialog_done(&self, confirmed: bool) {
        let item = self.dialogs.borrow_mut().pop_front();
        self.show_dialog();
        if let Some(DialogItem { confirm: Some((_, then)), .. }) = item
            && confirmed
        {
            then(self);
        }
    }

    // ------------------------------------------------------------ actions

    fn submit(&self, register: bool, user: &str, pass: &str, pass2: &str, invite: &str, terms: bool) {
        if user.trim().is_empty() || pass.is_empty() {
            return;
        }
        if register && !terms {
            self.dialog("Kayıt olunamadı".into(), "Hesap açmak için Kullanım Koşulları'nı kabul etmelisin.".into(), None);
            return;
        }
        if register && pass != pass2 {
            self.dialog("Kayıt olunamadı".into(), "Şifreler aynı değil.".into(), None);
            return;
        }
        let Some(s) = self.service.clone() else {
            self.dialog("Giriş yapılamadı".into(), "Sunucu ayarlı değil.".into(), None);
            return;
        };
        self.set_waiting(true);
        let (user, pass, invite) = (user.to_string(), pass.to_string(), invite.to_string());
        self.handle.spawn(async move {
            let r = if register { s.register(&user, &pass, &invite).await } else { s.login(&user, &pass, &invite).await };
            // Failures arrive as a Message event (the dialog); either way the button comes back
            let _ = r;
            on_ui(|b| b.set_waiting(false));
        });
    }

    /// A server action whose failure is shown by the service (Message event)
    fn call(&self, action: &'static str, body: Map<String, Value>, done: Option<Box<dyn FnOnce(&Binder, Value) + Send>>) {
        let Some(s) = self.service.clone() else { return };
        self.handle.spawn(async move {
            if let Ok(v) = s.call(action, body).await {
                if let Some(done) = done {
                    on_ui(move |b| done(b, v));
                }
                s.refresh().await;
            }
        });
    }

    fn action(&self, id: &str) {
        if let Some(n) = id.strip_prefix("a:").and_then(|n| n.parse::<usize>().ok()) {
            self.row_action(n);
            return;
        }
        let (verb, arg) = id.split_once(':').unwrap_or((id, ""));
        let arg = arg.to_string();
        match verb {
            "friend-accept" => {
                if let Some(s) = self.service.clone() {
                    self.handle.spawn(async move {
                        let _ = s.accept_friend(&arg).await;
                    });
                }
            }
            "friend-remove" => self.confirm(
                "Arkadaşlıktan çıkar",
                format!("{arg} arkadaşlıktan çıkar; birbirinizin PS5'lerine erişiminiz kalkar."),
                "Çıkar",
                move |b| b.remove_friend(arg),
            ),
            "friend-reject" => self.confirm("Reddet", format!("{arg} isteği reddedilsin mi?"), "Reddet", move |b| b.remove_friend(arg)),
            "friend-cancel" => self.confirm("Geri al", format!("{arg} isteği geri alınsın mı?"), "Geri al", move |b| b.remove_friend(arg)),
            "settings" => { if let Some(app) = self.app.upgrade() { app.invoke_open_settings(SharedString::new()); } }
            // diyalog: a conversation (src/chat.rs) and "Konsol ekle" (the pairing dialog, src/pair.rs)
            "chat" => crate::chat::open_peer(&arg),
            "group-chat" => {
                if let Ok(id) = arg.parse::<i32>() {
                    crate::chat::open_group(id);
                }
            }
            "lan-add" => crate::pair::open(None),
            _ => self.dialog("Henüz yok".into(), "Bu bölüm Oviora'nın Rust sürümüne henüz taşınmadı.".into(), None),
        }
    }

    fn remove_friend(&self, name: String) {
        if let Some(s) = self.service.clone() {
            self.handle.spawn(async move {
                let _ = s.remove_friend(&name).await;
            });
        }
    }

    fn row_action(&self, n: usize) {
        let actions = self.actions.borrow();
        let Some(a) = actions.get(n) else { return };
        match a {
            RowAction::Play(t) => {
                let t = t.clone();
                drop(actions);
                // diyalog: a PS5 on this network without a pairing (here or, read only, the installed app's)
                // opens "Kaydet ve oyna" (src/pair.rs); it plays once paired
                if let PlayTarget::Lan { registered: false, address, .. } = &t {
                    if !crate::pair::is_registered(address) {
                        crate::pair::open(Some(t));
                        return;
                    }
                }
                (self.play.borrow())(t);
            }
            RowAction::CancelWait => {
                if let Some(s) = &self.service {
                    s.cancel_waiting();
                }
            }
            RowAction::Kick { sid, busy } => {
                let sid = sid.clone();
                let text = format!("{busy} oturumu birkaç saniye içinde kapanır ve sen tekrar açana kadar bu PS5'e bağlanamaz.");
                drop(actions);
                self.confirm("Çıkar", text, "Çıkar", move |b| b.call("kick", obj(&[("sid", json!(sid))]), None));
            }
            RowAction::Queue { duid, name, on } => {
                let (duid, on) = (duid.clone(), *on);
                if on {
                    drop(actions);
                    self.call("queue", obj(&[("duid", json!(duid)), ("on", json!(true))]), None);
                } else {
                    let text = format!("{name} için sıradan çıkılsın mı?");
                    drop(actions);
                    self.confirm("Sıradan çık", text, "Çık", move |b| {
                        b.call("queue", obj(&[("duid", json!(duid)), ("on", json!(false))]), None)
                    });
                }
            }
            RowAction::CallFriends { duid, name, count } => {
                let duid = duid.clone();
                let text = format!("{name} paylaştığın {count} arkadaşına \"PS5'im boş, gel\" bildirimi gönderilsin mi?");
                drop(actions);
                self.confirm("Arkadaşlarını çağır", text, "Çağır", move |b| {
                    b.call(
                        "play_invite",
                        obj(&[("duid", json!(duid))]),
                        Some(Box::new(|b, v| {
                            let sent = val_i64(v.get("sent"));
                            b.dialog("Arkadaşların çağrıldı".into(), format!("{sent} arkadaşına \"PS5'im boş, gel\" bildirimi gitti."), None);
                        })),
                    )
                });
            }
            RowAction::LanWake { host, credential } => {
                let sent = crate::pair::wake(host, *credential);
                drop(actions);
                if sent {
                    self.toast("Uyandırılıyor", "PS5'in açılması birkaç saniye sürebilir.");
                } else {
                    self.toast("Uyandırılamadı", "Uyandırma isteği gönderilemedi. Adresi kontrol et.");
                }
            }
            RowAction::Rename | RowAction::LanHide => {
                drop(actions);
                self.dialog("Henüz yok".into(), "Bu bölüm Oviora'nın Rust sürümüne henüz taşınmadı.".into(), None);
            }
        }
    }

    fn load_history(&self, more: bool) {
        let Some(s) = self.service.clone() else { return };
        let before = {
            let mut h = self.history.borrow_mut();
            if h.loading || (more && !h.more) {
                return;
            }
            h.loading = true;
            (more && h.next_before > 0).then_some(h.next_before)
        };
        self.push_history();
        let mut body = obj(&[("limit", json!(30))]);
        if let Some(b) = before {
            body.insert("before".into(), json!(b));
        }
        self.handle.spawn(async move {
            let r = s.call("history", body).await;
            on_ui(move |b| {
                {
                    let mut h = b.history.borrow_mut();
                    h.loading = false;
                    if let Ok(v) = r {
                        if !more {
                            h.rows.clear();
                        }
                        h.rows.extend(v.get("sessions").and_then(Value::as_array).cloned().unwrap_or_default());
                        h.more = val_bool(v.get("more"), false);
                        h.next_before = val_i64(v.get("next_before"));
                    }
                }
                b.push_history();
            });
        });
    }

    fn push_history(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let live = app.global::<Live>();
        let h = self.history.borrow();
        let rows: Vec<HistoryData> = h
            .rows
            .iter()
            .map(|r| {
                let other = val_str(r.get("other"));
                let title = match val_str(r.get("role")).as_str() {
                    "guest" => format!("{other}'in PS5'inde oynadın"),
                    "host" => format!("{other} senin PS5'inde oynadı"),
                    _ => "Kendi PS5'inde oynadın".to_string(),
                };
                let live_now = val_bool(r.get("live"), false);
                HistoryData {
                    title: ss(title),
                    length: ss(if live_now { "şu an sürüyor".to_string() } else { format!("{} oynandı", length_text(num(r.get("length")))) }),
                    live: live_now,
                    meta: ss(format!("{} · {}", val_str(r.get("console")), short_date(num(r.get("start"))))),
                }
            })
            .collect();
        live.set_history(model(rows));
        live.set_history_loading(h.loading);
        live.set_history_more(h.more);
    }

    // ------------------------------------------------------------ the view

    fn rebuild(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let live = app.global::<Live>();
        let tema = app.global::<Tema>();
        let snap = self.service.as_ref().map(PlatformService::snapshot).unwrap_or_default();
        live.set_configured(snap.configured);
        live.set_signed_in(snap.signed_in);
        live.set_user(ss(&snap.user));
        live.set_user_initial(ss(initials(&snap.user).chars().next().map(String::from).unwrap_or_default()));
        live.set_unread(snap.unread_notifications);
        live.set_busy(snap.busy);
        live.set_loaded(snap.account.is_some());

        let lan_hosts: Vec<DiscoveryHost> = self.lan.hosts.lock().unwrap().clone();
        let mut actions: Vec<RowAction> = Vec::new();
        let view = View { snap: &snap, tema: &tema };
        let primary = view.primary_key(&lan_hosts);

        let empty = Vec::new();
        let account = snap.account.as_ref();
        let available = account.map(|a| &a.available).unwrap_or(&empty);
        let psn: Vec<PsnEntry> = ps5_groups(available).into_iter().map(|rows| view.psn_entry(&rows, &primary, &mut actions)).collect();
        live.set_psn(model(psn));
        live.set_psn_linked(account.is_some_and(|a| a.psn_linked || !a.psn_links.is_empty()));
        live.set_psn_can_add(account.is_some_and(|a| !a.psn_links.is_empty() && (a.psn_links.len() as i32) < a.psn_links_max));

        // The PS5s found here, then the registered ones not seen on this network (OvioraHome.qml's lanConsoles)
        let saved = crate::pair::saved_consoles();
        let mut lan: Vec<PsnRowData> = lan_hosts
            .iter()
            .map(|h| {
                let reg = saved.iter().find(|c| c.matches(h));
                view.lan_row(h, reg, &primary, &mut actions)
            })
            .collect();
        for c in saved.iter().filter(|c| !lan_hosts.iter().any(|h| c.matches(h))) {
            lan.push(view.saved_lan_row(c, &mut actions));
        }
        live.set_lan_count(lan.len() as i32);
        live.set_lan(model(lan));
        live.set_lan_search(self.lan.enabled.load(Ordering::Relaxed));

        let groups = snap.groups.as_ref();
        let group_rows: Vec<GroupData> = groups
            .map(|g| {
                g.groups
                    .iter()
                    .map(|g| GroupData {
                        id: g.id,
                        name: ss(&g.name),
                        initials: ss(initials(&g.name)),
                        summary: ss(if g.playing > 0 {
                            format!("{} kişi · {} kişi oynuyor", g.members.len(), g.playing)
                        } else {
                            format!("{} kişi", g.members.len())
                        }),
                        playing: g.playing > 0,
                        unread: snap.messages.unread_by_group.get(&g.id).copied().unwrap_or(0),
                    })
                    .collect()
            })
            .unwrap_or_default();
        live.set_groups_can_add(groups.is_none_or(|g| (g.groups.len() as i32) < g.groups_max));
        live.set_groups(model(group_rows));

        let now = now_secs();
        let consoles = account.map(|a| &a.consoles).unwrap_or(&empty);
        let friends: Vec<FriendData> = account
            .map(|a| {
                a.friends
                    .iter()
                    .map(|f| FriendData {
                        name: ss(&f.name),
                        initials: ss(initials(&f.name)),
                        online: presence_on(&f.presence),
                        playing: f.presence.state == "playing",
                        presence: ss(presence_text(&f.presence, false, now)),
                        share_summary: ss(share_summary(consoles, &f.name)),
                        share_shown: !consoles.is_empty(),
                        shares: ss(f.shares.join(", ")),
                        unread: snap.messages.unread_by_peer.get(&f.name.to_lowercase()).copied().unwrap_or(0),
                    })
                    .collect()
            })
            .unwrap_or_default();
        live.set_friends(model(friends));
        live.set_incoming(model(account.map(|a| a.incoming.iter().map(ss).collect()).unwrap_or_default()));
        live.set_outgoing(model(account.map(|a| a.outgoing.iter().map(ss).collect()).unwrap_or_default()));

        let notes: Vec<NoteData> = snap
            .notifications
            .iter()
            .map(|n| NoteData { title: ss(&n.title), time: ss(note_time(n.at_ms)), text: ss(&n.text) })
            .collect();
        live.set_notifications(model(notes));
        *self.actions.borrow_mut() = actions;
    }
}

struct View<'a> {
    snap: &'a PlatformSnapshot,
    tema: &'a Tema<'a>,
}

impl View<'_> {
    fn session_here(&self, duid: &str) -> bool {
        self.snap.session.state != SessionState::Idle && !duid.is_empty() && self.snap.session.duid == duid
    }

    fn my_console(&self, duid: &str) -> Option<&Value> {
        self.snap.account.as_ref()?.consoles.iter().find(|c| val_str(c.get("duid")) == duid)
    }

    /// The one filled button: the "Oyna" of the first PS5 that can be played now ("psn:<duid>", "lan:<id>")
    fn primary_key(&self, lan: &[DiscoveryHost]) -> String {
        if self.snap.session.state != SessionState::Idle {
            return String::new();
        }
        if let Some(a) = &self.snap.account {
            for rows in ps5_groups(&a.available) {
                for c in rows {
                    if val_str(c.get("busy")).is_empty() && c.get("open_now") != Some(&Value::Bool(false)) {
                        return format!("psn:{}", val_str(c.get("duid")));
                    }
                }
            }
        }
        let key = |h: &DiscoveryHost| format!("lan:{}", h.host_id.clone().unwrap_or_default());
        lan.iter()
            .find(|h| h.state == HostState::Ready)
            .or_else(|| lan.iter().find(|h| h.state == HostState::Standby))
            .map(key)
            .unwrap_or_default()
    }

    /// The PSN account my own PS5 belongs to, shown after its name
    fn psn_of(&self, c: &Value) -> String {
        if !val_bool(c.get("mine"), false) {
            return String::new();
        }
        let mut name = val_str(c.get("psn_name"));
        if name.is_empty() {
            name = self.my_console(&val_str(c.get("duid"))).map(|m| val_str(m.get("psn_name"))).unwrap_or_default();
        }
        name.trim().to_string()
    }

    fn state_word(&self, c: &Value) -> String {
        let duid = val_str(c.get("duid"));
        if self.session_here(&duid) {
            return match self.snap.session.state {
                SessionState::Asking => "bağlanılıyor…".into(),
                SessionState::Waiting => format!("{} onayı bekleniyor…", val_str(c.get("host"))),
                _ => "bağlısın".into(),
            };
        }
        let busy = val_str(c.get("busy"));
        if !busy.is_empty() { format!("{busy} oynuyor") } else { "boşta".into() }
    }

    fn state_line(&self, c: &Value, state: &str, app: Option<&Value>) -> String {
        let mine = val_bool(c.get("mine"), false);
        let mut line = if mine { format!("Senin konsolun, {state}") } else { format!("{} paylaşıyor, {state}", val_str(c.get("host"))) };
        if !mine {
            let mut rules = Vec::new();
            let limit = val_i64(c.get("limit_min"));
            if limit > 0 {
                rules.push(duration_text(limit));
            }
            if val_bool(c.get("ask_first"), false) {
                rules.push("önce sorulur".to_string());
            }
            let games: Vec<String> = c.get("allowed_games").and_then(Value::as_array).map(|a| a.iter().map(|g| val_str(Some(g))).collect()).unwrap_or_default();
            if !games.is_empty() {
                rules.push(format!("yalnız: {}", games.join(", ")));
            }
            let hours = val_str(c.get("hours_text"));
            if !hours.is_empty() {
                rules.push(if c.get("open_now") == Some(&Value::Bool(false)) { format!("şu an kapalı ({hours})") } else { hours });
            }
            if !rules.is_empty() {
                line += &format!(" · {}", rules.join(" · "));
            }
        }
        let app_name = app.map(|a| val_str(a.get("name"))).unwrap_or_default();
        if !app_name.is_empty() {
            line += &format!(" · Şu an açık: {app_name}");
        }
        line
    }

    fn act(&self, actions: &mut Vec<RowAction>, text: &str, kind: &str, tone: Color, disabled: bool, a: RowAction) -> ActionData {
        actions.push(a);
        ActionData { text: ss(text), kind: ss(kind), tone: tone.into(), id: ss(format!("a:{}", actions.len() - 1)), disabled }
    }

    /// OvioraHome.qml's PsnActions for one row (kick: false on a PS5 card's sub-rows, the card has its own)
    fn psn_actions(&self, c: &Value, kick: bool, primary: &str, actions: &mut Vec<RowAction>) -> Vec<ActionData> {
        let t = self.tema;
        let duid = val_str(c.get("duid"));
        let name = val_str(c.get("name"));
        let host = val_str(c.get("host"));
        let busy = val_str(c.get("busy"));
        let is_mine = val_bool(c.get("mine"), false);
        let mine = if is_mine { self.my_console(&duid) } else { None };
        let here = self.session_here(&duid);
        let taken = !busy.is_empty();
        let can_queue = taken && !here && !is_mine && c.get("queued").is_some();
        let queued = c.get("queued").is_some_and(|q| q.as_bool().unwrap_or(false) || q.as_i64().is_some_and(|n| n != 0));
        let waiting_here = self.snap.session.state == SessionState::Waiting && self.snap.session.duid == duid;
        let idle = self.snap.session.state == SessionState::Idle;
        let mut out = Vec::new();
        if let Some(m) = mine {
            let sid = val_str(m.get("sid"));
            if kick && taken && !sid.is_empty() {
                out.push(self.act(actions, "Çıkar", "quiet", t.get_warm(), false, RowAction::Kick { sid, busy: busy.clone() }));
            }
        }
        if can_queue {
            let pos = val_i64(c.get("queue_pos"));
            let len = val_i64(c.get("queue_len"));
            let text = if queued {
                if pos > 0 { format!("Sıradasın ({pos}.)") } else { "Sıradasın".into() }
            } else if len > 0 {
                format!("Sıraya gir ({len} kişi)")
            } else {
                "Sıraya gir".into()
            };
            let (kind, tone) = if queued { ("quiet", t.get_accent_text()) } else { ("secondary", t.get_text()) };
            out.push(self.act(actions, &text, kind, tone, false, RowAction::Queue { duid: duid.clone(), name: name.clone(), on: !queued }));
        }
        if is_mine {
            out.push(self.act(actions, "Adını değiştir", "quiet", t.get_muted(), self.snap.busy, RowAction::Rename));
        }
        if let Some(m) = mine {
            let shared = m.get("shared").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
            if kick && !taken && shared > 0 {
                out.push(self.act(
                    actions,
                    "Arkadaşlarını çağır",
                    "quiet",
                    t.get_accent_text(),
                    false,
                    RowAction::CallFriends { duid: duid.clone(), name: name.clone(), count: shared },
                ));
            }
        }
        if waiting_here {
            out.push(self.act(actions, "Vazgeç", "secondary", t.get_text(), false, RowAction::CancelWait));
        }
        if !can_queue && !waiting_here {
            let kind = if !taken && primary == format!("psn:{duid}") { "primary" } else { "secondary" };
            let text = if taken {
                "Dolu"
            } else if val_i64(c.get("turn")) > 0 {
                "Oyna (sıra sende)"
            } else {
                "Oyna"
            };
            let target = PlayTarget::Psn { name, host, duid, mine: is_mine };
            out.push(self.act(actions, text, kind, t.get_text(), taken || !idle, RowAction::Play(target)));
        }
        out
    }

    fn psn_entry(&self, rows: &[&Value], primary: &str, actions: &mut Vec<RowAction>) -> PsnEntry {
        let t = self.tema;
        if rows.len() == 1 {
            let c = rows[0];
            let here = self.session_here(&val_str(c.get("duid")));
            let taken = !val_str(c.get("busy")).is_empty();
            let acts = self.psn_actions(c, true, primary, actions);
            return PsnEntry {
                card: false,
                name: ss(val_str(c.get("name"))),
                note: ss(self.psn_of(c)),
                state_text: ss(self.state_line(c, &self.state_word(c), c.get("app"))),
                light: ss(if taken || here {
                    "playing"
                } else if c.get("open_now") == Some(&Value::Bool(false)) {
                    "off"
                } else {
                    "on"
                }),
                tone: if taken && !here { t.get_warm() } else { t.get_ok() },
                taken,
                actions: model(acts),
                rows: model(Vec::new()),
            };
        }
        // One PS5 on several PSN accounts: the state follows the row this PC is connected over, else the first
        let lead = rows.iter().copied().find(|c| self.session_here(&val_str(c.get("duid")))).unwrap_or(rows[0]);
        let here = self.session_here(&val_str(lead.get("duid")));
        let taken = !val_str(lead.get("busy")).is_empty();
        let app = rows.iter().find_map(|c| c.get("app").filter(|a| !val_str(a.get("name")).is_empty()));
        let mut head = Vec::new();
        if val_bool(rows[0].get("mine"), false) && taken {
            let sid = rows.iter().find_map(|c| {
                self.my_console(&val_str(c.get("duid"))).map(|m| val_str(m.get("sid"))).filter(|s| !s.is_empty())
            });
            if let Some(sid) = sid {
                head.push(self.act(actions, "Çıkar", "quiet", t.get_warm(), false, RowAction::Kick { sid, busy: val_str(lead.get("busy")) }));
            }
        }
        let subs: Vec<SubRowData> = rows
            .iter()
            .map(|c| SubRowData {
                name: ss(val_str(c.get("name"))),
                psn: ss(self.psn_of(c)),
                here: self.session_here(&val_str(c.get("duid"))),
                actions: model(self.psn_actions(c, false, primary, actions)),
            })
            .collect();
        PsnEntry {
            card: true,
            name: ss(ps5_title(rows)),
            note: SharedString::default(),
            state_text: ss(self.state_line(lead, &self.state_word(lead), app)),
            light: ss(if taken || here { "playing" } else { "on" }),
            tone: if taken && !here { t.get_warm() } else { t.get_ok() },
            taken: taken || here,
            actions: model(head),
            rows: model(subs),
        }
    }

    fn lan_row(&self, h: &DiscoveryHost, reg: Option<&crate::pair::SavedLan>, primary: &str, actions: &mut Vec<RowAction>) -> PsnRowData {
        let t = self.tema;
        let ready = h.state == HostState::Ready;
        let resting = h.state == HostState::Standby;
        let name = h.host_name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| "PS5".into());
        let address = h.host_addr.clone().unwrap_or_default();
        let app = h.running_app_name.clone().unwrap_or_default();
        let mut parts = vec![if ready { "Açık" } else if resting { "Dinlenme modunda" } else { "Durumu bilinmiyor" }.to_string()];
        if !app.is_empty() {
            parts.push(format!("Şu an açık: {app}"));
        }
        if !address.is_empty() {
            parts.push(address.clone());
        }
        let registered = reg.is_some();
        if !registered {
            parts.push("bu bilgisayara kayıtlı değil".into());
        }
        let id = h.host_id.clone().unwrap_or_default();
        let mut buttons = Vec::new();
        if !registered {
            buttons.push(self.act(actions, "Gizle", "quiet", t.get_muted(), false, RowAction::LanHide));
        }
        let kind = if primary == format!("lan:{id}") { "primary" } else { "secondary" };
        let target = PlayTarget::Lan { name: name.clone(), address, host_id: id, ready, running_app: app, registered };
        let label = if registered { "Oyna" } else { "Kaydet ve oyna" };
        buttons.push(self.act(actions, label, kind, t.get_text(), self.snap.session.state != SessionState::Idle, RowAction::Play(target)));
        PsnRowData {
            name: ss(name),
            note: SharedString::default(),
            state_text: ss(parts.join(", ")),
            light: ss(if ready { "on" } else if resting { "rest" } else { "off" }),
            tone: if ready { t.get_ok() } else if resting { t.get_warm() } else { t.get_faint() },
            actions: model(buttons),
        }
    }

    /// A registered PS5 that is not seen on this network: "Ağda görünmüyor", Uyandır and Oyna
    fn saved_lan_row(&self, c: &crate::pair::SavedLan, actions: &mut Vec<RowAction>) -> PsnRowData {
        let t = self.tema;
        let mut buttons = Vec::new();
        if let Some(credential) = c.wake {
            buttons.push(self.act(actions, "Uyandır", "secondary", t.get_text(), false, RowAction::LanWake { host: c.host.clone(), credential }));
        }
        let target = PlayTarget::Lan {
            name: c.name.clone(),
            address: c.host.clone(),
            host_id: c.console_id.clone(),
            ready: false,
            running_app: String::new(),
            registered: true,
        };
        buttons.push(self.act(actions, "Oyna", "secondary", t.get_text(), self.snap.session.state != SessionState::Idle, RowAction::Play(target)));
        PsnRowData {
            name: ss(c.name.clone()),
            note: SharedString::default(),
            state_text: ss(format!("Ağda görünmüyor, {}", c.host)),
            light: ss("off"),
            tone: t.get_faint(),
            actions: model(buttons),
        }
    }
}

/// The rows of one physical PS5 together: rows with the same `ps5` key and owner (mine, or per host); a row
/// without the key (an older server) is a PS5 of its own. In the order of each group's first row.
fn ps5_groups(list: &[Value]) -> Vec<Vec<&Value>> {
    let mut groups: Vec<Vec<&Value>> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for (i, c) in list.iter().enumerate() {
        if c.is_null() {
            continue;
        }
        let ps5 = match c.get("ps5") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        let key = if ps5.is_empty() {
            format!("row:{i}")
        } else {
            let owner = if val_bool(c.get("mine"), false) { "me".to_string() } else { format!("f:{}", val_str(c.get("host"))) };
            format!("{owner}/{ps5}")
        };
        match at.get(&key) {
            Some(&n) => groups[n].push(c),
            None => {
                at.insert(key, groups.len());
                groups.push(vec![c]);
            }
        }
    }
    groups
}

/// A PS5 card's title: the name most of its rows have, else the first row's
fn ps5_title(rows: &[&Value]) -> String {
    let mut count: HashMap<String, usize> = HashMap::new();
    let mut best = rows.first().map(|c| val_str(c.get("name"))).unwrap_or_default();
    let mut most = 1;
    for c in rows {
        let n = val_str(c.get("name"));
        let k = count.entry(n.clone()).or_insert(0);
        *k += 1;
        if *k > most {
            most = *k;
            best = n;
        }
    }
    best
}

/// "Paylaşılan: Salon PS5", "3 PS5 paylaşılıyor", "PS5 paylaşılmıyor" (per physical PS5)
fn share_summary(consoles: &[Value], friend: &str) -> String {
    let mut names = Vec::new();
    for g in ps5_groups(consoles) {
        let rows: Vec<&Value> = g
            .into_iter()
            .filter(|c| c.get("shared").and_then(Value::as_array).is_some_and(|s| s.iter().any(|x| x.as_str() == Some(friend))))
            .collect();
        if !rows.is_empty() {
            names.push(ps5_title(&rows));
        }
    }
    match names.len() {
        0 => "PS5 paylaşılmıyor".into(),
        1 | 2 => format!("Paylaşılan: {}", names.join(", ")),
        n => format!("{n} PS5 paylaşılıyor"),
    }
}

fn presence_on(p: &Presence) -> bool {
    p.state == "playing" || p.state == "online"
}

/// Two letters for a name's circle, upper-cased the Turkish way (i -> İ)
fn initials(name: &str) -> String {
    let s = name.trim();
    if s.is_empty() {
        return "?".into();
    }
    s.chars()
        .take(2)
        .flat_map(|c| match c {
            'i' => vec!['İ'],
            'ı' => vec!['I'],
            c => c.to_uppercase().collect(),
        })
        .collect()
}

fn duration_text(min: i64) -> String {
    let (h, m) = (min / 60, min % 60);
    if h == 0 {
        format!("{m} dk")
    } else if m == 0 {
        format!("{h} saat")
    } else {
        format!("{h} sa {m} dk")
    }
}

fn length_text(sec: i64) -> String {
    let m = ((sec as f64 / 60.0).round() as i64).max(1);
    let h = m / 60;
    if h > 0 {
        if m % 60 != 0 { format!("{h} sa {} dk", m % 60) } else { format!("{h} sa") }
    } else {
        format!("{m} dk")
    }
}

fn num(v: Option<&Value>) -> i64 {
    v.and_then(Value::as_f64).map(|f| f as i64).unwrap_or(0)
}

/// Local time of a Unix time in milliseconds: (year, month, day, hour, minute)
fn local_time(ms: i64) -> (i32, u32, u32, u32, u32) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
        let t = (ms.max(0) as u64) * 10_000 + 116_444_736_000_000_000;
        let ft = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
        let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
        let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe {
            if FileTimeToSystemTime(&ft, &mut utc) != 0 && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0 {
                return (local.wYear as i32, local.wMonth as u32, local.wDay as u32, local.wHour as u32, local.wMinute as u32);
            }
        }
    }
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000) / 1000;
    let (y, m, d) = civil_from_days(days);
    (y, m, d, (rem / 3600) as u32, ((rem % 3600) / 60) as u32)
}

fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((if m <= 2 { y + 1 } else { y }) as i32, m, d)
}

fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y as i64 - 1 } else { y as i64 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A notification's time as the C++ shows it: "dd.MM HH:mm"
fn note_time(ms: i64) -> String {
    let (_, mo, d, h, mi) = local_time(ms);
    format!("{d:02}.{mo:02} {h:02}:{mi:02}")
}

/// A session's start in the history: "bugün 21:04", "dün 21:04", "3 Ara 21:04", older than 300 days with the year
fn short_date(sec: i64) -> String {
    const MONTHS: [&str; 12] = ["Oca", "Şub", "Mar", "Nis", "May", "Haz", "Tem", "Ağu", "Eyl", "Eki", "Kas", "Ara"];
    let (y, mo, d, h, mi) = local_time(sec * 1000);
    let (ny, nmo, nd, _, _) = local_time(now_secs() * 1000);
    let days = days_from_civil(ny, nmo, nd) - days_from_civil(y, mo, d);
    let time = format!("{h:02}:{mi:02}");
    match days {
        0 => format!("bugün {time}"),
        1 => format!("dün {time}"),
        n if n < 300 => format!("{d} {} {time}", MONTHS[(mo as usize).saturating_sub(1).min(11)]),
        _ => format!("{d} {} {y} {time}", MONTHS[(mo as usize).saturating_sub(1).min(11)]),
    }
}

fn obj(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs.iter().map(|(k, v)| ((*k).to_string(), v.clone())).collect()
}

/// The terms / privacy pages open in the browser
fn open_url(url: &str) {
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
            ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
        }
    }
}
