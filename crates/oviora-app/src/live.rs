// The home screen bound to the platform service: PlatformService and LAN discovery run on a tokio runtime of their
// own (worker threads); their events are marshalled to the Slint event loop with invoke_from_event_loop, where the
// Live global (ui/live.slint) is rebuilt from PlatformService::snapshot(). The texts and rules follow
// OvioraHome.qml (ps5Groups, psnStateLine, PsnActions, shareSummary, presenceLine, the popovers).
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use oviora_platform::discord::turkish_genitive;
use oviora_platform::server::{legal_url, parse_connection_code, Presence};
use oviora_platform::service::{PlatformEvent, PlatformService, PlatformSnapshot, ServerLink, ServiceConfig, SessionState};
use oviora_platform::util::{val_bool, val_i64, val_str};
use oviora_proto::discovery::{DiscoveryHost, HostState};
use serde_json::{Map, Value, json};
use slint::{Color, ComponentHandle, ModelRc, SharedString, VecModel};

use crate::i18n::{self, tr, tr_args};
use crate::lan::{self, LanState};
use crate::pair::SavedLan;
use crate::{ActionData, AppWindow, Diyalog, FriendData, GroupData, HistoryData, Live, NoteData, Prefs, PsnEntry, PsnRowData, StreamMenuState, SubRowData, Tema};

/// What "Oyna" asks for; the lead connects it to the Rust PS5 session (main.rs: play_requested)
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // read by the session hookup
pub enum PlayTarget {
    /// A PS5 over PSN (own, shared by a friend): lease it with `PlatformService::connect_to(host, duid)`,
    /// then connect with the returned `LeaseGrant`
    Psn { name: String, host: String, duid: String, mine: bool },
    /// A PS5 on this network; not `registered`: connecting starts the one-time registration ("Kaydet ve oyna").
    /// `pairing`: the id of the saved pairing (a PS5 can have one per PSN account), "" for the one at `address`
    Lan { name: String, address: String, host_id: String, ready: bool, running_app: String, registered: bool, pairing: String },
}

/// How the service starts (command line: --data-dir, --read-only, --client-version, --server-code)
pub struct Options {
    pub data_dir: PathBuf,
    /// Never writes the data folder, no messaging key, no update checks, no Discord (testing with a copied session)
    pub read_only: bool,
    pub version: Option<String>,
    pub server_code: Option<String>,
}

/// A console row's button or menu line (ids "a:<index>" point into Binder::actions, rebuilt with the view)
#[derive(Clone)]
enum RowAction {
    Play(PlayTarget),
    Kick { sid: String, busy: String },
    Queue { duid: String, name: String, on: bool },
    Rename { duid: String, name: String },
    CallFriends { duid: String, name: String, count: usize },
    CancelWait,
    LanHide { id: String, name: String },
    /// "Uyandır": the WAKEUP packet to a registered PS5 that is not seen on this network
    LanWake { host: String, credential: u64 },
    /// "Dinlenmeye al": a short session that only sends the rest command
    LanRest { console: SavedLan, address: String },
    LanName(SavedLan),
    LanAddress(SavedLan),
    LanAccount { console: SavedLan, address: String },
    LanDelete(SavedLan),
    /// The stream settings of this console only (a paired console's id or address, a PSN duid)
    StreamSettings(String),
}

/// A row's menu ("⋯" / right click), kept with the view as `actions`
#[derive(Clone, Default)]
struct RowMenu {
    title: String,
    items: Vec<MenuItem>,
}

#[derive(Clone)]
struct MenuItem {
    text: String,
    /// "Konsolu sil"
    danger: bool,
    disabled: bool,
    action: RowAction,
}

/// What the view collects while it builds the rows
#[derive(Default)]
struct RowActions {
    buttons: Vec<RowAction>,
    menus: Vec<RowMenu>,
}

impl RowActions {
    /// The id the row carries, empty for a menu without lines
    fn menu(&mut self, title: &str, items: Vec<MenuItem>) -> SharedString {
        if items.is_empty() {
            return SharedString::new();
        }
        self.menus.push(RowMenu { title: title.to_string(), items });
        ss((self.menus.len() - 1).to_string())
    }
}

fn menu_item(text: &str, action: RowAction) -> MenuItem {
    MenuItem { text: tr(text), danger: false, disabled: false, action }
}

/// Startup auto-connect state machine (`QmlPlayerBridge.cpp:93` + `StreamSession.cpp::tickAutoConnect`).
struct AutoConnectState {
    pending: String,
    deadline: Instant,
    woke: bool,
    /// Oyna on a resting console: wake it even when discovery does not see it yet, and again every
    /// WAKE_AGAIN while it is not ready (a PS5 still going into rest mode lets the first one pass)
    wake_unseen: bool,
    woke_at: Option<Instant>,
}

const WAKE_AGAIN: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
enum AutoConnectStep {
    Wait,
    Clear,
    Connect(PlayTarget),
    Wake { host: String, credential: u64 },
}

impl AutoConnectState {
    fn new(target: String, now: Instant) -> Self {
        Self {
            pending: target,
            deadline: now + Duration::from_secs(45),
            woke: false,
            wake_unseen: false,
            woke_at: None,
        }
    }

    /// Oyna on a registered PS5 that is not ready: wake it, connect once discovery says it is ready
    fn wake_and_play(target: String, now: Instant) -> Self {
        Self {
            pending: target,
            deadline: now + Duration::from_secs(60),
            woke: false,
            wake_unseen: true,
            woke_at: None,
        }
    }

    fn evaluate(
        &mut self,
        now: Instant,
        streaming: bool,
        pair_busy: bool,
        lan_hosts: &[DiscoveryHost],
        saved: &[crate::pair::SavedLan],
    ) -> AutoConnectStep {
        if self.pending.is_empty() {
            return AutoConnectStep::Clear;
        }
        if streaming || now > self.deadline {
            self.pending.clear();
            return AutoConnectStep::Clear;
        }
        if pair_busy {
            return AutoConnectStep::Wait;
        }
        if self.wake_unseen && self.woke_at.is_some_and(|t| now.duration_since(t) >= WAKE_AGAIN) {
            self.woke = false;
        }
        for c in saved {
            let matches_key = (!c.console_id.is_empty() && c.console_id.eq_ignore_ascii_case(&self.pending))
                || c.host.eq_ignore_ascii_case(&self.pending)
                || c.id.eq_ignore_ascii_case(&self.pending);
            if !matches_key {
                continue;
            }
            let Some(h) = lan_hosts.iter().find(|h| c.matches(h)) else {
                if self.wake_unseen && !self.woke && let Some(credential) = c.wake {
                    self.woke = true;
                    self.woke_at = Some(now);
                    return AutoConnectStep::Wake { host: c.host.clone(), credential };
                }
                continue;
            };
            let address = h.host_addr.clone().filter(|a| !a.is_empty()).unwrap_or_else(|| c.host.clone());
            let name = if !c.name.is_empty() && c.name != "PS5" {
                c.name.clone()
            } else {
                h.host_name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| "PS5".into())
            };
            if h.state == HostState::Ready {
                self.pending.clear();
                return AutoConnectStep::Connect(PlayTarget::Lan {
                    name,
                    address,
                    host_id: h.host_id.clone().unwrap_or_else(|| c.console_id.clone()),
                    ready: true,
                    running_app: h.running_app_name.clone().unwrap_or_default(),
                    registered: true,
                    pairing: c.id.clone(),
                });
            }
            if !self.woke && let Some(credential) = c.wake {
                self.woke = true;
                self.woke_at = Some(now);
                if !self.wake_unseen {
                    self.deadline = now + Duration::from_secs(60);
                }
                return AutoConnectStep::Wake { host: address, credential };
            }
            return AutoConnectStep::Wait;
        }
        AutoConnectStep::Wait
    }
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
    actions: RefCell<RowActions>,
    /// The open menu's lines: a copy, the rows are rebuilt while it is open
    menu_open: RefCell<Vec<RowAction>>,
    dialogs: RefCell<VecDeque<DialogItem>>,
    history: RefCell<History>,
    rebuild_queued: Cell<bool>,
    /// "Şimdi dene" was pressed: shown as asking until the answer
    link_asked: Cell<bool>,
    /// The server was lost since it last answered: its return is told
    link_lost: Cell<bool>,
    toast_timer: slint::Timer,
    minute_timer: slint::Timer,
    auto_connect_timer: slint::Timer,
    auto_connect: RefCell<AutoConnectState>,
    play: RefCell<Box<dyn Fn(PlayTarget)>>,
}

thread_local! {
    static BINDER: RefCell<Option<Rc<Binder>>> = const { RefCell::new(None) };
}

/// The PS5s discovery sees on this network now
pub fn lan_hosts() -> Vec<DiscoveryHost> {
    BINDER.with(|b| b.borrow().as_ref().map(|b| b.lan.hosts.lock().unwrap().clone())).unwrap_or_default()
}

/// What the PS5 at `address` said about its running game
pub fn lan_app(address: &str) -> crate::lan::AppSeen {
    BINDER.with(|b| b.borrow().as_ref().and_then(|b| b.lan.apps.lock().unwrap().get(address).copied())).unwrap_or_default()
}

/// "Ağda ara" as it is now, and switching it (the pairing steps look for consoles while they are open)
pub fn lan_search() -> bool {
    BINDER.with(|b| b.borrow().as_ref().is_some_and(|b| b.lan.enabled.load(Ordering::Relaxed)))
}

pub fn set_lan_search(on: bool) {
    if let Some(b) = BINDER.with(|b| b.borrow().clone()) {
        b.set_lan_search(on);
    }
}

/// A short notice at the top right of the page
pub fn say(title: &str, text: &str) {
    if let Some(b) = BINDER.with(|b| b.borrow().clone()) {
        b.toast(title, text);
    }
}

/// Rebuilds the home screen from outside `live.rs` (e.g. after language switch, unhide or console edit).
pub fn refresh_view() {
    if let Some(b) = BINDER.with(|b| b.borrow().clone()) {
        b.queue_rebuild();
    }
}

fn has_test_switch() -> bool {
    std::env::args().any(|a| {
        matches!(
            a.as_str(),
            "--test-video"
                | "--shots"
                | "--home-shots"
                | "--menu-shots"
                | "--dialog-shots"
                | "--settings-shots"
                | "--pro-shots"
                | "--ana-ekran-shots"
                | "--play-lan"
                | "--play-psn"
                | "--page"
        )
    })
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

/// The rest command goes over a Remote Play session (the console has no other door for it): connect, send it, leave
fn rest_over_session(target: oviora_rp::LanTarget) -> Result<(), String> {
    // The PS5 counts a stream that just ended as running for some seconds more
    let patience = Instant::now() + Duration::from_secs(30);
    loop {
        match rest_once(target.clone()) {
            Err(None) if Instant::now() < patience => std::thread::sleep(Duration::from_millis(1500)),
            Err(None) => return Err(tr("PS5 şu an kullanımda görünüyor. Birazdan yeniden dene.")),
            Err(Some(why)) => return Err(why),
            Ok(()) => return Ok(()),
        }
    }
}

/// `Err(None)`: the PS5 says it is in use
fn rest_once(target: oviora_rp::LanTarget) -> Result<(), Option<String>> {
    use oviora_rp::{RemotePlaySession, Resolution, RpEvent, RpInput, StreamProfile};
    let sp = StreamProfile { resolution: Resolution::P540, fps: 30, bitrate_kbps: 2_000, ..StreamProfile::default() };
    let session = RemotePlaySession::connect(target, sp).map_err(|e| Some(e.to_string()))?;
    let mut until = Instant::now() + Duration::from_secs(25);
    let mut sent = false;
    let result = loop {
        let left = until.saturating_duration_since(Instant::now());
        match session.events().recv_timeout(left) {
            Ok(RpEvent::Connected) if !sent => {
                session.send(RpInput::GotoBed);
                sent = true;
                until = Instant::now() + Duration::from_secs(5);
            }
            Ok(RpEvent::LoginPinRequest { .. }) => {
                break Err(Some(tr("PS5'teki hesap giriş kodu istiyor; konsolu kendisinden dinlenmeye al.")));
            }
            Ok(RpEvent::Closed { .. }) | Err(_) if sent => break Ok(()),
            Ok(RpEvent::Closed { reason, .. }) => {
                break Err((!matches!(reason, oviora_rp::QuitReason::SessionRequestRpInUse))
                    .then(|| tr("PS5'e bağlanılamadı. Konsolun açık ve aynı ağda olduğunu kontrol et.")));
            }
            Err(_) => break Err(Some(tr("PS5'e bağlanılamadı. Konsolun açık ve aynı ağda olduğunu kontrol et."))),
            Ok(_) => {}
        }
    };
    session.stop_and_join();
    result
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
        let initial_auto = if opts.read_only || has_test_switch() {
            String::new()
        } else {
            crate::prefs::Prefs::load(&opts.data_dir)
                .get("autoConnect")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default()
        };
        let binder = Rc::new(Binder {
            app: app.as_weak(),
            runtime: RefCell::new(Some(runtime)),
            handle: handle.clone(),
            service: service.clone(),
            lan: lan.clone(),
            actions: RefCell::new(RowActions::default()),
            menu_open: RefCell::new(Vec::new()),
            dialogs: RefCell::new(VecDeque::new()),
            history: RefCell::new(History::default()),
            rebuild_queued: Cell::new(false),
            link_asked: Cell::new(false),
            link_lost: Cell::new(false),
            toast_timer: slint::Timer::default(),
            minute_timer: slint::Timer::default(),
            auto_connect_timer: slint::Timer::default(),
            auto_connect: RefCell::new(AutoConnectState::new(initial_auto, Instant::now())),
            play: RefCell::new(Box::new(|t| eprintln!("play requested: {t:?}"))),
        });
        BINDER.with(|b| *b.borrow_mut() = Some(binder.clone()));
        binder.wire(app);
        crate::psn_web::init(app, opts.data_dir.clone());
        crate::home_dialogs::init(app, handle.clone(), service.clone());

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
        if !binder.auto_connect.borrow().pending.is_empty() {
            binder.start_auto_connect();
        }
        binder.rebuild();
        binder
    }

    fn start_auto_connect(&self) {
        let me = BINDER.with(|b| b.borrow().as_ref().map(Rc::downgrade));
        let Some(me) = me else { return };
        self.auto_connect_timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
            if let Some(b) = me.upgrade() {
                b.tick_auto_connect();
            }
        });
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
                    b.set_lan_search(on);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            live.on_initials_of(|name| ss(initials(&name)));
        live.on_open_menu(move |menu, x, y| {
                if let Some(b) = me.upgrade() {
                    b.open_menu(&menu, x, y);
                }
            });
        }
        live.on_retry_link(with(Box::new(|b| b.retry_link())));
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

    /// "Şimdi dene". A refused connection fails at once: the asking is seen for a moment all the same
    fn retry_link(&self) {
        let Some(s) = self.service.clone() else { return };
        if self.link_asked.replace(true) {
            return;
        }
        self.queue_rebuild();
        self.handle.spawn(async move {
            tokio::join!(s.retry_link(), tokio::time::sleep(Duration::from_millis(900)));
            on_ui(|b| {
                b.link_asked.set(false);
                b.queue_rebuild();
            });
        });
    }

    fn set_lan_search(&self, on: bool) {
        self.lan.enabled.store(on, Ordering::Relaxed);
        self.lan.wake.notify_waiters();
        if let Some(app) = self.app.upgrade() {
            app.global::<Live>().set_lan_search(on);
        }
        self.queue_rebuild();
    }

    /// Under the own picture, top right
    fn open_account_menu(&self, app: &AppWindow, x: f32, y: f32) {
        let live = app.global::<Live>();
        let row = |text: &str, id: &str, tone: Color, disabled: bool| ActionData { text: ss(tr(text)), kind: ss("quiet"), tone, id: ss(id), disabled };
        let tema = app.global::<Tema>();
        let idle = app.global::<Prefs>().get_session_idle();
        live.set_menu_title(ss(if streamer_mode(app) { "•••".to_string() } else { live.get_user().to_string() }));
        live.set_menu_items(model(vec![
            row("Hesap ayarları", "account-settings", tema.get_text(), false),
            row("Çıkış yap", "account-logout", tema.get_danger(), !idle),
        ]));
        live.set_menu_x(x);
        live.set_menu_y(y);
        live.set_menu_open(true);
    }

    fn open_menu(&self, menu: &str, x: f32, y: f32) {
        let Some(app) = self.app.upgrade() else { return };
        if menu == "account" {
            self.open_account_menu(&app, x, y);
            return;
        }
        let Some(m) = menu.parse::<usize>().ok().and_then(|n| self.actions.borrow().menus.get(n).cloned()) else { return };
        let tema = app.global::<Tema>();
        let items: Vec<ActionData> = m
            .items
            .iter()
            .enumerate()
            .map(|(i, it)| ActionData {
                text: ss(&it.text),
                kind: ss("quiet"),
                tone: if it.danger { tema.get_danger() } else { tema.get_text() },
                id: ss(format!("m:{i}")),
                disabled: it.disabled,
            })
            .collect();
        *self.menu_open.borrow_mut() = m.items.into_iter().map(|it| it.action).collect();
        let live = app.global::<Live>();
        live.set_menu_title(ss(&m.title));
        live.set_menu_items(model(items));
        live.set_menu_x(x);
        live.set_menu_y(y);
        live.set_menu_open(true);
    }

    // ------------------------------------------------------------ events

    fn on_event(&self, ev: PlatformEvent) {
        match ev {
            PlatformEvent::Message { title, text } => {
                self.set_waiting(false);
                // Over the picture cards.rs shows it
                if self.app.upgrade().is_none_or(|a| a.get_page() != "stream") {
                    self.dialog(tr(&title), tr(&text), None);
                }
            }
            PlatformEvent::Toast { title, text } => self.toast(&tr(&title), &tr(&text)),
            PlatformEvent::Notification { notification, announce } => {
                if announce {
                    self.toast(&tr(&notification.title), &tr(&notification.text));
                }
                self.queue_rebuild();
            }
            PlatformEvent::LinkChanged(link) => {
                match link {
                    ServerLink::Offline => self.link_lost.set(true),
                    ServerLink::Online => {
                        if self.link_lost.replace(false) && self.app.upgrade().is_some_and(|a| a.get_page() == "home") {
                            self.toast("Sunucuya bağlanıldı", "PSN, arkadaşlar ve mesajlar yeniden kullanılabilir.");
                        }
                    }
                    ServerLink::Connecting => {}
                }
                self.queue_rebuild();
            }
            PlatformEvent::SessionKicked { title, text, .. } => self.dialog(tr(&title), tr(&text), None),
            PlatformEvent::GroupCreated(id) => {
                self.queue_rebuild();
                if id > 0 {
                    crate::home_dialogs::open_group(id);
                }
            }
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
        live.set_toast_title(ss(tr(title)));
        live.set_toast_text(ss(tr(text)));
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
                live.set_dialog_title(ss(tr(&d.title)));
                live.set_dialog_text(ss(tr(&d.text)));
                live.set_dialog_confirm(ss(d.confirm.as_ref().map(|c| tr(&c.0)).unwrap_or_default()));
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
            self.dialog(tr("Kayıt olunamadı"), tr("Hesap açmak için Kullanım Koşulları'nı kabul etmelisin."), None);
            return;
        }
        if register && pass != pass2 {
            self.dialog(tr("Kayıt olunamadı"), tr("Şifreler aynı değil."), None);
            return;
        }
        let Some(s) = self.service.clone() else {
            self.dialog(tr("Giriş yapılamadı"), tr("Sunucu ayarlı değil."), None);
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
            let a = self.actions.borrow().buttons.get(n).cloned();
            if let Some(a) = a {
                self.row_action(a);
            }
            return;
        }
        if let Some(n) = id.strip_prefix("m:").and_then(|n| n.parse::<usize>().ok()) {
            let a = self.menu_open.borrow().get(n).cloned();
            if let Some(a) = a {
                self.row_action(a);
            }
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
                &tr("Arkadaşlıktan çıkar"),
                tr_args("%1 arkadaşlıktan çıkar; birbirinizin PS5'lerine erişiminiz kalkar.", &[&arg]),
                &tr("Çıkar"),
                move |b| b.remove_friend(arg),
            ),
            "friend-reject" => self.confirm(
                &tr("Reddet"),
                tr_args("%1 isteği reddedilsin mi?", &[&arg]),
                &tr("Reddet"),
                move |b| b.remove_friend(arg),
            ),
            "friend-cancel" => self.confirm(
                &tr("Geri al"),
                tr_args("%1 isteği geri alınsın mı?", &[&arg]),
                &tr("Geri al"),
                move |b| b.remove_friend(arg),
            ),
            "settings" => {
                if let Some(app) = self.app.upgrade() {
                    app.invoke_open_settings(SharedString::new());
                }
            }
            "chat" => crate::chat::open_peer(&arg),
            "group-chat" => {
                if let Ok(id) = arg.parse::<i32>() {
                    crate::chat::open_group(id);
                }
            }
            "group-create" => crate::home_dialogs::open_group_create(),
            "group-open" => {
                if let Ok(id) = arg.parse::<i32>() {
                    crate::home_dialogs::open_group(id);
                }
            }
            "share" => {
                if !arg.is_empty() {
                    crate::home_dialogs::open_share(arg);
                }
            }
            "invite" => crate::home_dialogs::open_invite(),
            "psn-add" => crate::home_dialogs::open_psn_link(),
            "account-settings" => {
                if let Some(app) = self.app.upgrade() {
                    app.invoke_open_settings(ss("account"));
                }
            }
            "account-logout" => self.dialog(
                tr("Hesaptan çık"),
                tr("Bu bilgisayardaki giriş kapansın mı?"),
                Some((
                    tr("Çıkış yap"),
                    Box::new(|b| {
                        if let Some(s) = b.service.clone() {
                            b.handle.spawn(async move { s.logout().await });
                        }
                    }),
                )),
            ),
            "psn-warm" => crate::psn_web::warm(""),
            "lan-add" => crate::pair::open(None),
            _ => {}
        }
    }

    fn remove_friend(&self, name: String) {
        if let Some(s) = self.service.clone() {
            self.handle.spawn(async move {
                let _ = s.remove_friend(&name).await;
            });
        }
    }

    fn row_action(&self, a: RowAction) {
        match &a {
            RowAction::Play(t) => {
                let t = t.clone();
                // diyalog: a PS5 on this network without a pairing (here or, read only, the installed app's)
                // opens "Kaydet ve oyna" (src/pair.rs); it plays once paired
                if let PlayTarget::Lan { registered: false, address, .. } = &t {
                    if !crate::pair::is_registered(address) {
                        crate::pair::open(Some(t));
                        return;
                    }
                }
                // A resting PS5 refuses the session: wake it first, play when it is ready (tick_auto_connect)
                if let PlayTarget::Lan { ready: false, registered: true, address, pairing, .. } = &t {
                    let which = if pairing.is_empty() { address } else { pairing };
                    *self.auto_connect.borrow_mut() = AutoConnectState::wake_and_play(which.clone(), Instant::now());
                    self.start_auto_connect();
                    self.tick_auto_connect();
                    return;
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
                let text = tr_args("%1 oturumu birkaç saniye içinde kapanır ve sen tekrar açana kadar bu PS5'e bağlanamaz.", &[busy]);
                self.confirm(&tr("Çıkar"), text, &tr("Çıkar"), move |b| b.call("kick", obj(&[("sid", json!(sid))]), None));
            }
            RowAction::Queue { duid, name, on } => {
                let (duid, on) = (duid.clone(), *on);
                if on {
                    self.call("queue", obj(&[("duid", json!(duid)), ("on", json!(true))]), None);
                } else {
                    let text = tr_args("%1 için sıradan çıkılsın mı?", &[name]);
                    self.confirm(&tr("Sıradan çık"), text, &tr("Çık"), move |b| {
                        b.call("queue", obj(&[("duid", json!(duid)), ("on", json!(false))]), None)
                    });
                }
            }
            RowAction::CallFriends { duid, name, count } => {
                let duid = duid.clone();
                let count_s = count.to_string();
                let text = tr_args("%1 paylaştığın %2 arkadaşına \"PS5'im boş, gel\" bildirimi gönderilsin mi?", &[name, &count_s]);
                self.confirm(&tr("Arkadaşlarını çağır"), text, &tr("Çağır"), move |b| {
                    b.call(
                        "play_invite",
                        obj(&[("duid", json!(duid))]),
                        Some(Box::new(|b, v| {
                            let sent = val_i64(v.get("sent")).to_string();
                            b.dialog(
                                tr("Arkadaşların çağrıldı"),
                                tr_args("%1 arkadaşına \"PS5'im boş, gel\" bildirimi gitti.", &[&sent]),
                                None,
                            );
                        })),
                    )
                });
            }
            RowAction::LanWake { host, credential } => {
                let sent = crate::pair::wake(host, *credential);
                if sent {
                    self.toast(&tr("Uyandırılıyor"), &tr("PS5'in açılması birkaç saniye sürebilir."));
                } else {
                    self.toast(&tr("Uyandırılamadı"), &tr("Uyandırma isteği gönderilemedi. Adresi kontrol et."));
                }
            }
            RowAction::Rename { duid, name } => {
                let (duid, name) = (duid.clone(), name.clone());
                crate::home_dialogs::open_rename(duid, name);
            }
            RowAction::LanRest { console, address } => {
                let (console, address) = (console.clone(), address.clone());
                let text = tr_args("%1 dinlenme moduna geçsin mi? O sırada açık olan oyun askıya alınır.", &[&console.name]);
                self.confirm(&tr("Dinlenmeye al"), text, &tr("Dinlenmeye al"), move |b| b.rest_console(&console, address));
            }
            RowAction::LanName(c) => crate::home_dialogs::open_lan_name(c.clone()),
            RowAction::LanAddress(c) => crate::home_dialogs::open_lan_address(c.clone()),
            RowAction::LanAccount { console, address } => crate::pair::open_change_account(console, address),
            RowAction::LanDelete(c) => {
                let c = c.clone();
                let text = tr_args("%1 bu bilgisayardan silinsin mi? Tekrar bağlanmak için yeniden kaydetmen gerekir.", &[&c.name]);
                self.confirm(&tr("Konsolu sil"), text, &tr("Sil"), move |b| {
                    crate::pair::delete_saved(&c);
                    b.queue_rebuild();
                });
            }
            RowAction::StreamSettings(id) => crate::settings::open_console_stream(id),
            RowAction::LanHide { id, name } => {
                let (id, name) = (id.clone(), name.clone());
                crate::settings::hide_lan_console(&id, &name);
                self.queue_rebuild();
            }
        }
    }

    fn rest_console(&self, console: &SavedLan, address: String) {
        let Some(mut target) = oviora_rp::profile::load(&console.file).ok().map(|c| c.lan_target()) else {
            self.toast(&tr("Dinlenmeye alınamadı"), &tr("Kayıt okunamadı."));
            return;
        };
        target.host = address;
        let started = std::thread::Builder::new().name("oviora-rest".into()).spawn(move || {
            let r = rest_over_session(target);
            on_ui(move |b| match r {
                Ok(()) => b.toast(&tr("Dinlenmeye alındı"), &tr("PS5 dinlenme moduna geçiyor.")),
                Err(why) => b.toast(&tr("Dinlenmeye alınamadı"), &why),
            });
        });
        if started.is_ok() {
            self.toast(&tr("Dinlenmeye alınıyor"), &tr("PS5'e bağlanılıyor, birkaç saniye sürebilir."));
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
        let streamer = streamer_mode(&app);
        let live = app.global::<Live>();
        let h = self.history.borrow();
        let rows: Vec<HistoryData> = h
            .rows
            .iter()
            .map(|r| {
                let other = val_str(r.get("other"));
                let title = match val_str(r.get("role")).as_str() {
                    "guest" => tr_args("%1'in PS5'inde oynadın", &[&other]),
                    "host" => tr_args("%1 senin PS5'inde oynadı", &[&other]),
                    _ => tr("Kendi PS5'inde oynadın"),
                };
                let live_now = val_bool(r.get("live"), false);
                let length = if live_now {
                    tr("şu an sürüyor")
                } else {
                    tr_args("%1 oynandı", &[&length_text(num(r.get("length")))])
                };
                HistoryData {
                    title: ss(title),
                    length: ss(length),
                    live: live_now,
                    meta: ss(format!("{} · {}", if streamer { "PS5".to_string() } else { val_str(r.get("console")) }, short_date(num(r.get("start"))))),
                }
            })
            .collect();
        live.set_history(model(rows));
        live.set_history_loading(h.loading);
        live.set_history_more(h.more);
    }

    fn tick_auto_connect(&self) {
        if self.auto_connect.borrow().pending.is_empty() {
            self.auto_connect_timer.stop();
            return;
        }
        let Some(app) = self.app.upgrade() else { return };
        let snap = self.service.as_ref().map(PlatformService::snapshot).unwrap_or_default();
        let streaming = app.get_page() == "stream" || snap.session.state != SessionState::Idle;
        let pair_busy = app.global::<Diyalog>().get_pair_busy();
        let lan_hosts: Vec<DiscoveryHost> = self.lan.hosts.lock().unwrap().clone();
        let saved = crate::pair::saved_consoles();
        let step = self
            .auto_connect
            .borrow_mut()
            .evaluate(Instant::now(), streaming, pair_busy, &lan_hosts, &saved);
        match step {
            AutoConnectStep::Wait => {}
            AutoConnectStep::Clear => {
                self.auto_connect_timer.stop();
            }
            AutoConnectStep::Connect(target) => {
                self.auto_connect_timer.stop();
                (self.play.borrow())(target);
            }
            AutoConnectStep::Wake { host, credential } => {
                if crate::pair::wake(&host, credential) {
                    self.toast(&tr("Uyandırılıyor"), &tr("PS5'in açılması birkaç saniye sürebilir."));
                }
            }
        }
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
        let streamer = streamer_mode(&app);
        crate::profile::follow(&snap, streamer);
        live.set_user_initial(ss(if streamer {
            "•".to_string()
        } else {
            initials(&snap.user).chars().next().map(String::from).unwrap_or_default()
        }));
        let (_, month, day, hour, _) = local_time(now_secs() * 1000);
        let name = if streamer || !snap.signed_in { "" } else { snap.user.trim() };
        live.set_greeting(ss(greeting(month, day, hour, app.global::<Prefs>().get_winter(), name)));
        live.set_unread(snap.unread_notifications);
        app.global::<StreamMenuState>().set_unread(snap.messages.unread_total);
        live.set_busy(snap.busy);
        live.set_loaded(snap.account.is_some());
        let lost = snap.signed_in && snap.configured && snap.link == ServerLink::Offline;
        let link = match snap.link {
            _ if !snap.signed_in || !snap.configured => "",
            ServerLink::Online => "",
            ServerLink::Offline if !self.link_asked.get() => "lost",
            _ => "wait",
        };
        live.set_no_network(lost && no_network());
        live.set_link(ss(link));

        let lan_hosts: Vec<DiscoveryHost> = self.lan.hosts.lock().unwrap().clone();
        let mut actions = RowActions::default();
        let view = View { snap: &snap, tema: &tema, streamer, hosts: &lan_hosts, lost: link != "" };
        let primary = view.primary_key(&lan_hosts);

        let empty = Vec::new();
        let account = snap.account.as_ref();
        let available = account.map(|a| &a.available).unwrap_or(&empty);
        let psn: Vec<PsnEntry> = ps5_groups(available).into_iter().map(|rows| view.psn_entry(&rows, &primary, &mut actions)).collect();
        live.set_psn(model(psn));
        live.set_psn_linked(account.is_some_and(|a| a.psn_linked || !a.psn_links.is_empty()));
        live.set_psn_can_add(account.is_some_and(|a| !a.psn_links.is_empty() && (a.psn_links.len() as i32) < a.psn_links_max));

        // The PS5s found here (excluding permanently hidden unregistered consoles), then registered ones not seen
        let saved = crate::pair::saved_consoles();
        let hidden: HashSet<String> = crate::settings::hidden_console_ids().into_iter().collect();
        let mut lan: Vec<PsnRowData> = lan_hosts
            .iter()
            .flat_map(|h| {
                // Registered with several PSN accounts: a row for each
                let mut rows: Vec<PsnRowData> = Vec::new();
                for c in saved.iter().filter(|c| c.matches(h)) {
                    let key = if rows.is_empty() { primary.as_str() } else { "" };
                    rows.push(view.lan_row(h, Some(c), key, &mut actions));
                }
                if rows.is_empty() {
                    let hid = lan_hide_id(h);
                    if hid.is_empty() || !hidden.contains(&hid) {
                        rows.push(view.lan_row(h, None, &primary, &mut actions));
                    }
                }
                rows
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
                    .map(|g| {
                        let total = g.members.len().to_string();
                        let playing_s = g.playing.to_string();
                        let summary = if g.playing > 0 {
                            tr_args("%1 kişi · %2 kişi oynuyor", &[&total, &playing_s])
                        } else {
                            tr_args("%1 kişi", &[&total])
                        };
                        GroupData {
                            id: g.id,
                            name: ss(&g.name),
                            initials: ss(initials(&g.name)),
                            summary: ss(summary),
                            playing: g.playing > 0,
                            unread: snap.messages.unread_by_group.get(&g.id).copied().unwrap_or(0),
                        }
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
                        online: !lost && presence_on(&f.presence),
                        playing: !lost && f.presence.state == "playing",
                        presence: ss(if lost { tr("Durumu bilinmiyor") } else { presence_text_i18n(&f.presence, streamer, now) }),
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
            .map(|n| NoteData { title: ss(tr(&n.title)), time: ss(note_time(n.at_ms)), text: ss(tr(&n.text)) })
            .collect();
        live.set_notifications(model(notes));
        *self.actions.borrow_mut() = actions;
        crate::home_dialogs::refresh_live();
        crate::pair::refresh_live();
        self.tick_auto_connect();
    }
}

struct View<'a> {
    snap: &'a PlatformSnapshot,
    tema: &'a Tema<'a>,
    /// Yayıncı modu: no addresses, no PSN account names
    streamer: bool,
    /// What answers on this network
    hosts: &'a [DiscoveryHost],
    /// The server does not answer: what it last said about the PS5s may be old, and nothing goes over it
    lost: bool,
}

/// No way out of this PC at all (cable out, Wi-Fi off). Only looks at the routes, sends nothing.
fn no_network() -> bool {
    let mut index = 0;
    // 1.1.1.1 reads the same in both byte orders
    unsafe { windows_sys::Win32::NetworkManagement::IpHelper::GetBestInterface(0x0101_0101, &mut index) != 0 }
}

/// The console's drawing beside its light bar
fn light_tone(t: &Tema, light: &str) -> slint::Color {
    match light {
        "on" | "playing" => t.get_ok(),
        "rest" => t.get_warm(),
        _ => t.get_faint(),
    }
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
        if let Some(a) = self.snap.account.as_ref().filter(|_| !self.lost) {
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
        if self.streamer || !val_bool(c.get("mine"), false) {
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
                SessionState::Asking => tr("bağlanılıyor…"),
                SessionState::Waiting => tr_args("%1 onayı bekleniyor…", &[&val_str(c.get("host"))]),
                _ => tr("bağlısın"),
            };
        }
        if self.lost {
            return tr("durumu bilinmiyor");
        }
        let busy = val_str(c.get("busy"));
        if !busy.is_empty() { tr_args("%1 oynuyor", &[&busy]) } else { tr("boşta") }
    }

    fn state_line(&self, c: &Value, state: &str, app: Option<&Value>) -> String {
        let mine = val_bool(c.get("mine"), false);
        let mut line = if mine {
            tr_args("Senin konsolun, %1", &[state])
        } else {
            tr_args("%1 paylaşıyor, %2", &[&val_str(c.get("host")), state])
        };
        if !mine {
            let mut rules = Vec::new();
            let limit = val_i64(c.get("limit_min"));
            if limit > 0 {
                rules.push(duration_text_i18n(limit));
            }
            if val_bool(c.get("ask_first"), false) {
                rules.push(tr("önce sorulur"));
            }
            let games: Vec<String> = c.get("allowed_games").and_then(Value::as_array).map(|a| a.iter().map(|g| val_str(Some(g))).collect()).unwrap_or_default();
            if !games.is_empty() {
                rules.push(tr_args("yalnız: %1", &[&games.join(", ")]));
            }
            let hours = val_str(c.get("hours_text"));
            if !hours.is_empty() {
                rules.push(if c.get("open_now") == Some(&Value::Bool(false)) {
                    tr_args("şu an kapalı (%1)", &[&hours])
                } else {
                    hours
                });
            }
            if !rules.is_empty() {
                line += &format!(" · {}", rules.join(" · "));
            }
        }
        let app_name = app.filter(|_| !self.lost).map(|a| val_str(a.get("name"))).unwrap_or_default();
        if !app_name.is_empty() {
            line += &format!(" · {}", tr_args("Şu an açık: %1", &[&app_name]));
        }
        line
    }

    fn act(&self, actions: &mut RowActions, text: &str, kind: &str, tone: Color, disabled: bool, a: RowAction) -> ActionData {
        actions.buttons.push(a);
        ActionData { text: ss(text), kind: ss(kind), tone: tone.into(), id: ss(format!("a:{}", actions.buttons.len() - 1)), disabled }
    }

    /// OvioraHome.qml's PsnActions for one row (kick: false on a PS5 card's sub-rows, the card has its own)
    fn psn_actions(&self, c: &Value, kick: bool, primary: &str, actions: &mut RowActions) -> Vec<ActionData> {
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
                out.push(self.act(actions, &tr("Çıkar"), "quiet", t.get_warm(), false, RowAction::Kick { sid, busy: busy.clone() }));
            }
        }
        if can_queue {
            let pos = val_i64(c.get("queue_pos"));
            let len = val_i64(c.get("queue_len"));
            let text = if queued {
                if pos > 0 { tr_args("Sıradasın (%1.)", &[&pos.to_string()]) } else { tr("Sıradasın") }
            } else if len > 0 {
                tr_args("Sıraya gir (%1 kişi)", &[&len.to_string()])
            } else {
                tr("Sıraya gir")
            };
            let (kind, tone) = if queued { ("quiet", t.get_accent_text()) } else { ("secondary", t.get_text()) };
            out.push(self.act(actions, &text, kind, tone, false, RowAction::Queue { duid: duid.clone(), name: name.clone(), on: !queued }));
        }
        if let Some(m) = mine {
            let shared = m.get("shared").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
            if kick && !taken && shared > 0 {
                out.push(self.act(
                    actions,
                    &tr("Arkadaşlarını çağır"),
                    "quiet",
                    t.get_accent_text(),
                    false,
                    RowAction::CallFriends { duid: duid.clone(), name: name.clone(), count: shared },
                ));
            }
        }
        if waiting_here {
            out.push(self.act(actions, &tr("Vazgeç"), "secondary", t.get_text(), false, RowAction::CancelWait));
        }
        if !can_queue && !waiting_here {
            let kind = if !taken && primary == format!("psn:{duid}") { "primary" } else { "secondary" };
            let text = if taken {
                tr("Dolu")
            } else if val_i64(c.get("turn")) > 0 {
                tr("Oyna (sıra sende)")
            } else {
                tr("Oyna")
            };
            let target = PlayTarget::Psn { name, host, duid, mine: is_mine };
            out.push(self.act(actions, &text, kind, t.get_text(), taken || !idle, RowAction::Play(target)));
        }
        if self.lost {
            out.iter_mut().for_each(|a| a.disabled = true);
        }
        out
    }

    /// A PSN row's menu: my own PS5's name, and the stream settings of this console
    fn psn_menu(&self, c: &Value, actions: &mut RowActions) -> SharedString {
        let (duid, name) = (val_str(c.get("duid")), val_str(c.get("name")));
        if duid.is_empty() {
            return SharedString::new();
        }
        let mut items = Vec::new();
        if val_bool(c.get("mine"), false) {
            let mut it = menu_item("Adını değiştir", RowAction::Rename { duid: duid.clone(), name: name.clone() });
            it.disabled = self.snap.busy;
            items.push(it);
        }
        items.push(menu_item("Yayın ayarları", RowAction::StreamSettings(duid)));
        actions.menu(&name, items)
    }

    /// The PSN account a console was registered with, by its name on the linked accounts (OvioraHome.qml lanAccountName):
    /// it tells the two rows of a PS5 registered with two accounts apart
    fn account_name(&self, c: &SavedLan) -> String {
        if self.streamer { String::new() } else { psn_name(self.snap, &c.account) }
    }

    /// A paired console's menu; `seen`: its address and state on this network now
    fn lan_menu(&self, c: &SavedLan, title: &str, seen: Option<(&str, HostState)>, actions: &mut RowActions) -> SharedString {
        let mut c = c.clone();
        c.name = title.to_string();
        let address = seen.map(|(a, _)| a).filter(|a| !a.is_empty()).unwrap_or(&c.host).to_string();
        let idle = self.snap.session.state == SessionState::Idle;
        let mut items = vec![
            menu_item("Adını değiştir", RowAction::LanName(c.clone())),
            menu_item("IP adresini değiştir", RowAction::LanAddress(c.clone())),
            menu_item("PSN hesabını değiştir", RowAction::LanAccount { console: c.clone(), address: address.clone() }),
            menu_item("Yayın ayarları", RowAction::StreamSettings(c.key().to_string())),
        ];
        if seen.is_some_and(|(_, s)| s == HostState::Ready) {
            let mut it = menu_item("Dinlenmeye al", RowAction::LanRest { console: c.clone(), address });
            it.disabled = !idle;
            items.push(it);
        } else if let Some(credential) = c.wake {
            items.push(menu_item("Uyandır", RowAction::LanWake { host: address, credential }));
        }
        let mut it = menu_item("Konsolu sil", RowAction::LanDelete(c));
        it.danger = true;
        items.push(it);
        actions.menu(title, items)
    }

    fn address_text(&self, address: &str) -> String {
        if self.streamer { tr("adres gizli") } else { address.to_string() }
    }

    /// The light of a PS5 over PSN: on, in rest mode, or "off" when it is off or nobody says ("boşta" only means that
    /// nobody plays). What tells: a session on it, a game running, the server's "awake", or the same PS5 on this network
    fn psn_light(&self, rows: &[&Value]) -> &'static str {
        let any = |f: &dyn Fn(&Value) -> bool| !self.lost && rows.iter().any(|c| f(c));
        if any(&|c| !val_str(c.get("busy")).is_empty() || self.session_here(&val_str(c.get("duid")))) {
            return "playing";
        }
        let running = |c: &Value| c.get("app").is_some_and(|a| !val_str(a.get("name")).is_empty());
        if any(&|c| running(c) || c.get("awake") == Some(&Value::Bool(true))) {
            return "on";
        }
        let own: Vec<String> =
            rows.iter().filter(|c| val_bool(c.get("mine"), false)).map(|c| val_str(c.get("name"))).filter(|n| !n.is_empty()).collect();
        let mut seen = self.hosts.iter().filter(|h| h.host_name.as_ref().is_some_and(|n| own.contains(n)));
        // Two consoles of one name: which one it is stays open
        match (seen.next().map(|h| &h.state), seen.next()) {
            (Some(HostState::Ready), None) => "on",
            (Some(HostState::Standby), None) => "rest",
            _ => "off",
        }
    }

    fn psn_entry(&self, rows: &[&Value], primary: &str, actions: &mut RowActions) -> PsnEntry {
        let t = self.tema;
        if rows.len() == 1 {
            let c = rows[0];
            let taken = !val_str(c.get("busy")).is_empty();
            let acts = self.psn_actions(c, true, primary, actions);
            return PsnEntry {
                card: false,
                name: ss(val_str(c.get("name"))),
                note: ss(self.psn_of(c)),
                state_text: ss(self.state_line(c, &self.state_word(c), c.get("app"))),
                light: ss(self.psn_light(rows)),
                tone: light_tone(t, self.psn_light(rows)),
                taken,
                actions: model(acts),
                rows: model(Vec::new()),
                menu: self.psn_menu(c, actions),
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
                head.push(self.act(actions, &tr("Çıkar"), "quiet", t.get_warm(), false, RowAction::Kick { sid, busy: val_str(lead.get("busy")) }));
            }
        }
        let subs: Vec<SubRowData> = rows
            .iter()
            .map(|c| SubRowData {
                name: ss(val_str(c.get("name"))),
                psn: ss(self.psn_of(c)),
                here: self.session_here(&val_str(c.get("duid"))),
                actions: model(self.psn_actions(c, false, primary, actions)),
                menu: self.psn_menu(c, actions),
            })
            .collect();
        PsnEntry {
            card: true,
            name: ss(ps5_title(rows)),
            note: SharedString::default(),
            state_text: ss(self.state_line(lead, &self.state_word(lead), app)),
            light: ss(self.psn_light(rows)),
            tone: light_tone(t, self.psn_light(rows)),
            taken: taken || here,
            actions: model(head),
            rows: model(subs),
            menu: SharedString::default(),
        }
    }

    fn lan_row(&self, h: &DiscoveryHost, reg: Option<&crate::pair::SavedLan>, primary: &str, actions: &mut RowActions) -> PsnRowData {
        let t = self.tema;
        let ready = h.state == HostState::Ready;
        let resting = h.state == HostState::Standby;
        let discovered_name = h.host_name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| "PS5".into());
        let name = reg
            .and_then(|r| (!r.name.is_empty() && r.name != "PS5").then(|| r.name.clone()))
            .unwrap_or(discovered_name);
        let address = h.host_addr.clone().unwrap_or_default();
        let app = h.running_app_name.clone().unwrap_or_default();
        let mut parts = vec![tr(if ready { "Açık" } else if resting { "Dinlenme modunda" } else { "Durumu bilinmiyor" })];
        if !app.is_empty() {
            parts.push(tr_args("Şu an açık: %1", &[&app]));
        }
        if !address.is_empty() {
            parts.push(self.address_text(&address));
        }
        let registered = reg.is_some();
        if !registered {
            parts.push(tr("bu bilgisayara kayıtlı değil"));
        }
        let id = h.host_id.clone().unwrap_or_default();
        let hide_id = lan_hide_id(h);
        let mut buttons = Vec::new();
        if !registered && !hide_id.is_empty() {
            buttons.push(self.act(
                actions,
                &tr("Gizle"),
                "quiet",
                t.get_muted(),
                false,
                RowAction::LanHide { id: hide_id, name: name.clone() },
            ));
        }
        let kind = if primary == format!("lan:{id}") { "primary" } else { "secondary" };
        let target = PlayTarget::Lan { name: name.clone(), address: address.clone(), host_id: id, ready, running_app: app, registered, pairing: reg.map(|r| r.id.clone()).unwrap_or_default() };
        let menu = match reg {
            Some(c) => self.lan_menu(c, &name, Some((&address, h.state)), actions),
            None => actions.menu(&name, vec![menu_item("Kaydet", RowAction::Play(target.clone()))]),
        };
        let label = tr(if registered { "Oyna" } else { "Kaydet ve oyna" });
        buttons.push(self.act(actions, &label, kind, t.get_text(), self.snap.session.state != SessionState::Idle, RowAction::Play(target)));
        PsnRowData {
            name: ss(name),
            note: ss(reg.map(|r| self.account_name(r)).unwrap_or_default()),
            state_text: ss(parts.join(", ")),
            light: ss(if ready { "on" } else if resting { "rest" } else { "off" }),
            tone: if ready { t.get_ok() } else if resting { t.get_warm() } else { t.get_faint() },
            actions: model(buttons),
            menu,
        }
    }

    /// A registered PS5 that is not seen on this network: "Ağda görünmüyor", Uyandır and Oyna
    fn saved_lan_row(&self, c: &crate::pair::SavedLan, actions: &mut RowActions) -> PsnRowData {
        let t = self.tema;
        let mut buttons = Vec::new();
        if let Some(credential) = c.wake {
            buttons.push(self.act(actions, &tr("Uyandır"), "secondary", t.get_text(), false, RowAction::LanWake { host: c.host.clone(), credential }));
        }
        let target = PlayTarget::Lan {
            name: c.name.clone(),
            address: c.host.clone(),
            host_id: c.console_id.clone(),
            ready: false,
            running_app: String::new(),
            registered: true,
            pairing: c.id.clone(),
        };
        buttons.push(self.act(actions, &tr("Oyna"), "secondary", t.get_text(), self.snap.session.state != SessionState::Idle, RowAction::Play(target)));
        PsnRowData {
            name: ss(c.name.clone()),
            note: ss(self.account_name(c)),
            state_text: ss(format!("{}, {}", tr("Ağda görünmüyor"), self.address_text(&c.host))),
            light: ss("off"),
            tone: t.get_faint(),
            actions: model(buttons),
            menu: self.lan_menu(c, &c.name, None, actions),
        }
    }
}

/// The name of the linked PSN account with this id (base64), "" when it is not one of them
pub(crate) fn psn_name(snap: &PlatformSnapshot, account_id: &str) -> String {
    let links = snap.account.as_ref().map(|a| a.psn_links.as_slice()).unwrap_or_default();
    links
        .iter()
        .find(|l| !account_id.is_empty() && l.account_id.trim() == account_id)
        .map(|l| if l.online_id.trim().is_empty() { l.name.trim() } else { l.online_id.trim() }.to_string())
        .unwrap_or_default()
}

/// "Yayıncı modu" (Ayarlar › Genel › Gizlilik)
pub(crate) fn streamer_mode(app: &AppWindow) -> bool {
    app.global::<Prefs>().invoke_get_bool(0, "streamerMode".into(), false)
}

/// The home's title by the local date and hour; `name` empty: nobody signed in, or streamer mode
pub(crate) fn greeting(month: u32, day: u32, hour: u32, winter: bool, name: &str) -> String {
    let new_year = winter && matches!((month, day), (12, 31) | (1, 1) | (1, 2));
    let (with_name, alone) = if new_year {
        ("Mutlu yıllar, %1", "Mutlu yıllar")
    } else {
        match hour {
            5..=11 => ("Günaydın, %1", "Günaydın"),
            12..=17 => ("İyi günler, %1", "İyi günler"),
            18..=23 => ("İyi akşamlar, %1", "İyi akşamlar"),
            _ => ("Merhaba, %1", "Merhaba"),
        }
    };
    if name.is_empty() { tr(alone) } else { tr_args(with_name, &[&name.to_string()]) }
}

/// Stable identifier used in `hiddenConsoles` (`RemotePlay.cpp:477`: lowercase consoleId, else host address).
fn lan_hide_id(h: &DiscoveryHost) -> String {
    if let Some(cid) = h.host_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cid.to_ascii_lowercase()
    } else {
        h.host_addr.clone().unwrap_or_default().trim().to_string()
    }
}

pub(crate) fn ps5_groups_pub(list: &[Value]) -> Vec<Vec<&Value>> {
    ps5_groups(list)
}

pub(crate) fn ps5_title_pub(rows: &[&Value]) -> String {
    ps5_title(rows)
}

pub(crate) fn initials_of(name: &str) -> String {
    initials(name)
}

pub(crate) fn duration_text_i18n(min: i64) -> String {
    let (h, m) = (min / 60, min % 60);
    if h == 0 {
        tr_args("%1 dk", &[&m.to_string()])
    } else if m == 0 {
        tr_args("%1 saat", &[&h.to_string()])
    } else {
        tr_args("%1 sa %2 dk", &[&h.to_string(), &m.to_string()])
    }
}

/// Translated friend/member presence line (`OvioraServer::presenceText`), respecting the active UI language.
pub(crate) fn presence_text_i18n(p: &Presence, hide_names: bool, now_secs: i64) -> String {
    if p.state == "playing" {
        let game = p.game.split_whitespace().collect::<Vec<_>>().join(" ");
        let host = p.host.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut line = if p.own {
            if game.is_empty() { tr("Kendi PS5'inde oynuyor") } else { tr_args("Kendi PS5'inde oynuyor: %1", &[&game]) }
        } else {
            let mut l = if game.is_empty() { tr("Oynuyor") } else { tr_args("Oynuyor: %1", &[&game]) };
            if !host.is_empty() {
                let where_text = if hide_names {
                    tr("Bir arkadaşının PS5'inde")
                } else if i18n::current_language() == "tr" {
                    format!("{} PS5'inde", turkish_genitive(&host))
                } else {
                    tr_args("%1'in PS5'inde", &[&host])
                };
                l.push_str(" · ");
                l.push_str(&where_text);
            }
            l
        };
        if p.since > 0 && now_secs > p.since {
            let m = ((now_secs - p.since) / 60).max(1);
            let h = m / 60;
            line.push_str(" · ");
            if h > 0 {
                if m % 60 != 0 {
                    line.push_str(&tr_args("%1 sa %2 dk", &[&h.to_string(), &(m % 60).to_string()]));
                } else {
                    line.push_str(&tr_args("%1 sa", &[&h.to_string()]));
                }
            } else {
                line.push_str(&tr_args("%1 dk", &[&m.to_string()]));
            }
        }
        return line;
    }
    if p.state == "online" {
        return tr("Çevrimiçi");
    }
    if p.since <= 0 || now_secs < p.since {
        return tr("Çevrimdışı");
    }
    let ago = now_secs - p.since;
    let when = if ago < 60 {
        tr("az önce")
    } else if ago < 3600 {
        tr_args("%1 dk önce", &[&(ago / 60).to_string()])
    } else if ago < 86_400 {
        tr_args("%1 sa önce", &[&(ago / 3600).to_string()])
    } else {
        tr_args("%1 gün önce", &[&(ago / 86_400).to_string()])
    };
    format!("{} · {when}", tr("Çevrimdışı"))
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
        0 => tr("PS5 paylaşılmıyor"),
        1 | 2 => tr_args("Paylaşılan: %1", &[&names.join(", ")]),
        n => tr_args("%1 PS5 paylaşılıyor", &[&n.to_string()]),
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

fn length_text(sec: i64) -> String {
    let m = ((sec as f64 / 60.0).round() as i64).max(1);
    let h = m / 60;
    if h > 0 {
        if m % 60 != 0 {
            tr_args("%1 sa %2 dk", &[&h.to_string(), &(m % 60).to_string()])
        } else {
            tr_args("%1 sa", &[&h.to_string()])
        }
    } else {
        tr_args("%1 dk", &[&m.to_string()])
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
        0 => tr_args("bugün %1", &[&time]),
        1 => tr_args("dün %1", &[&time]),
        n if n < 300 => format!("{d} {} {time}", crate::i18n::tr_ctx(MONTHS[(mo as usize).saturating_sub(1).min(11)], "month")),
        _ => format!("{d} {} {y} {time}", crate::i18n::tr_ctx(MONTHS[(mo as usize).saturating_sub(1).min(11)], "month")),
    }
}

fn obj(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs.iter().map(|(k, v)| ((*k).to_string(), v.clone())).collect()
}

/// The terms / privacy pages open in the browser
pub fn open_url(url: &str) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_host(state: HostState) -> DiscoveryHost {
        DiscoveryHost {
            state,
            host_addr: Some("192.168.1.20".into()),
            host_id: Some("a1b2c3d4e5f6".into()),
            host_name: Some("Salon PS5".into()),
            running_app_name: None,
            running_app_titleid: None,
            host_type: Some("PS5".into()),
            host_request_port: 9295,
            system_version: None,
            device_discovery_protocol_version: None,
        }
    }

    fn sample_saved() -> crate::pair::SavedLan {
        crate::pair::SavedLan {
            id: "0123456789abcdef0123456789abcdef".into(),
            name: "Salon PS5".into(),
            host: "192.168.1.20".into(),
            console_id: "a1b2c3d4e5f6".into(),
            account: String::new(),
            wake: Some(42),
            file: PathBuf::new(),
        }
    }

    #[test]
    fn greeting_follows_hour_date_and_winter() {
        assert_eq!(greeting(12, 27, 4, true, "Can"), "Merhaba, Can");
        assert_eq!(greeting(12, 27, 5, true, "Can"), "Günaydın, Can");
        assert_eq!(greeting(12, 27, 11, true, "Can"), "Günaydın, Can");
        assert_eq!(greeting(12, 27, 12, true, "Can"), "İyi günler, Can");
        assert_eq!(greeting(12, 27, 17, true, "Can"), "İyi günler, Can");
        assert_eq!(greeting(12, 27, 18, true, "Can"), "İyi akşamlar, Can");
        assert_eq!(greeting(12, 27, 0, true, "Can"), "Merhaba, Can");
        // Around new year with the winter mode on, by the hour with it off
        for (m, d) in [(12, 31), (1, 1), (1, 2)] {
            assert_eq!(greeting(m, d, 9, true, "Can"), "Mutlu yıllar, Can");
            assert_eq!(greeting(m, d, 9, false, "Can"), "Günaydın, Can");
        }
        assert_eq!(greeting(1, 3, 9, true, "Can"), "Günaydın, Can");
        // Streamer mode / signed out: no name
        assert_eq!(greeting(12, 27, 20, true, ""), "İyi akşamlar");
        assert_eq!(greeting(1, 1, 20, true, ""), "Mutlu yıllar");
    }

    #[test]
    fn streamer_mode_hides_the_ps5_owner() {
        let p = Presence { state: "playing".into(), host: "Mert".into(), ..Default::default() };
        assert!(presence_text_i18n(&p, false, 0).contains("Mert"));
        assert!(!presence_text_i18n(&p, true, 0).contains("Mert"));
    }

    #[test]
    fn auto_connect_state_machine_matches_qt_rules() {
        let t0 = Instant::now();
        let saved = vec![sample_saved()];

        // 1) Ready console connects immediately and clears pending
        let mut st = AutoConnectState::new("a1b2c3d4e5f6".into(), t0);
        let step = st.evaluate(t0 + Duration::from_secs(2), false, false, &[sample_host(HostState::Ready)], &saved);
        assert!(matches!(step, AutoConnectStep::Connect(PlayTarget::Lan { registered: true, .. })));
        assert!(st.pending.is_empty());

        // 2) Standby console wakes once, extends deadline by 60s, then connects when Ready
        let mut st = AutoConnectState::new("a1b2c3d4e5f6".into(), t0);
        let step = st.evaluate(t0 + Duration::from_secs(5), false, false, &[sample_host(HostState::Standby)], &saved);
        assert_eq!(step, AutoConnectStep::Wake { host: "192.168.1.20".into(), credential: 42 });
        // Second standby tick waits (does not spam wake)
        let step2 = st.evaluate(t0 + Duration::from_secs(10), false, false, &[sample_host(HostState::Standby)], &saved);
        assert_eq!(step2, AutoConnectStep::Wait);
        // Past original 45s but within extended 60s deadline: connects when ready
        let step3 = st.evaluate(t0 + Duration::from_secs(50), false, false, &[sample_host(HostState::Ready)], &saved);
        assert!(matches!(step3, AutoConnectStep::Connect(_)));

        // 3) Timeout after 45s without discovery clears pending
        let mut st = AutoConnectState::new("a1b2c3d4e5f6".into(), t0);
        assert_eq!(st.evaluate(t0 + Duration::from_secs(46), false, false, &[], &saved), AutoConnectStep::Clear);
        assert!(st.pending.is_empty());

        // 4) Another stream starting cancels waiting
        let mut st = AutoConnectState::new("a1b2c3d4e5f6".into(), t0);
        assert_eq!(st.evaluate(t0 + Duration::from_secs(1), true, false, &[], &saved), AutoConnectStep::Clear);

        // 5) Oyna on a console discovery does not see: wakes it once by its saved address, then waits
        let mut st = AutoConnectState::wake_and_play("192.168.1.20".into(), t0);
        assert_eq!(st.evaluate(t0, false, false, &[], &saved), AutoConnectStep::Wake { host: "192.168.1.20".into(), credential: 42 });
        assert_eq!(st.evaluate(t0 + Duration::from_secs(3), false, false, &[], &saved), AutoConnectStep::Wait);
        // Still resting 10 s later: once more
        assert!(matches!(st.evaluate(t0 + Duration::from_secs(10), false, false, &[sample_host(HostState::Standby)], &saved), AutoConnectStep::Wake { .. }));
        assert_eq!(st.evaluate(t0 + Duration::from_secs(12), false, false, &[sample_host(HostState::Standby)], &saved), AutoConnectStep::Wait);
        assert!(matches!(st.evaluate(t0 + Duration::from_secs(20), false, false, &[sample_host(HostState::Ready)], &saved), AutoConnectStep::Connect(_)));
        // The startup auto-connect keeps the Qt rule: no wake for a console that is not seen
        let mut st = AutoConnectState::new("192.168.1.20".into(), t0);
        assert_eq!(st.evaluate(t0, false, false, &[], &saved), AutoConnectStep::Wait);
    }
}
