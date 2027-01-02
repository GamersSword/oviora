//! `PlatformService`: the running platform client (`OvioraServer` + `MessageCenter` + `DiscordPresence`)
//! on tokio. The UI reads [`PlatformSnapshot`] at any time and listens to [`PlatformEvent`]s; actions
//! are async methods that also report failures as `PlatformEvent::Message` like the C++ dialogs.
//!
//! Cadence (as in the C++): the account (`me`), groups and notifications every 10 s; while streaming or
//! not in front only notifications, the rest every third tick (30 s); back in front after > 5 s a refresh
//! at once. Update check 8 s after sign-in, then every 10 minutes. Messages every 10 s (2 s with a chat
//! open). A leased session is polled every 3 s.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, broadcast};
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use crate::discord::ActivityInput;
use crate::discord_ipc::{DiscordCommand, DiscordHandle, DiscordLink};
use crate::http::{ApiClient, ApiReply, github_client};
use crate::messaging::{DeliveryStatus, KeyStore, Message, MessageState};
use crate::server::{
    AccountView, ConnectionCode, GroupsView, InviteFeedback, InviteReply, InviteResult, PS5_TARGET, PendingAsk,
    SessionPollInfo, ShareRulesRequest, ShareTitle, action_failure_title, format_invite_result, invite_code,
    is_events_unsupported, is_groups_unsupported, lease_should_retry_on_conflict, parse_account_view, parse_event,
    parse_groups_view, parse_session_poll, validate_npsso,
};
use crate::store::{DEFAULT_CERT_SHA256, DEFAULT_SERVER_URL, DataStore, OLD_SERVER_URL, current_address};
use crate::update::{GITHUB_PUBLISHER_PUB, GITHUB_RELEASES_URL, format_update_retry_text, update_retry_delay_secs};
use crate::update_check::{GithubLimit, SignedRelease, UpdateStatus, check_for_update_release};
// paket: downloading and installing (update_install.rs)
use crate::update_install::{self, HashCache};
use crate::util::val_str;

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 16 lowercase hex digits from the system RNG (session ids, message ids, device ids).
pub(crate) fn random_hex16() -> String {
    format!("{:016x}", getrandom::u64().unwrap_or_else(|_| now_ms() as u64))
}

/// Timers (the C++ values by default; tests shorten them).
#[derive(Debug, Clone)]
pub struct Timing {
    pub account: Duration,
    /// After the first unanswered `me` of a working connection
    pub link_recheck: Duration,
    pub first_update: Duration,
    pub update: Duration,
    pub messages: Duration,
    pub messages_open: Duration,
    pub session_poll: Duration,
    pub lease_wait: Duration,
    pub lease_wait_max: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            account: Duration::from_millis(crate::server::ACCOUNT_MS as u64),
            link_recheck: Duration::from_secs(2),
            first_update: Duration::from_secs(8),
            update: Duration::from_millis(crate::server::UPDATE_CHECK_MS as u64),
            messages: Duration::from_secs(10),
            messages_open: Duration::from_secs(2),
            session_poll: Duration::from_millis(crate::server::POLL_MS as u64),
            lease_wait: Duration::from_secs(5),
            lease_wait_max: Duration::from_secs(10 * 60),
        }
    }
}

/// How the service starts.
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    /// The data folder (`platform.ini`, `mesajlar.dat`, optional `sunucu.txt`). Never the installed app's.
    pub data_dir: PathBuf,
    /// Where `surum.txt` / `sunucu.txt` of the package are looked for.
    pub app_dir: Option<PathBuf>,
    /// The server; else `sunucu.txt`; else (with `use_default_server`) the production server.
    pub server: Option<ConnectionCode>,
    pub use_default_server: bool,
    /// The release this app reports as `client: "win:<version>"`; else the stored/`surum.txt` one.
    pub installed_version: Option<String>,
    /// Never writes the data folder and never publishes a messaging key (probe, imported sessions).
    pub read_only: bool,
    pub messaging: bool,
    pub update_checks: bool,
    /// paket: a newer release is downloaded and can be installed (`OVIORA_PLATFORM_UPDATES`, the shipped
    /// program only); off, the check only reports it (`bu derlemede güncelleme kapalı`).
    pub update_install: bool,
    pub discord: bool,
    pub github_api_url: String,
    /// paket: the key the GitHub release's list must be signed with (tests sign with a key of their own).
    pub github_publisher_pub: String,
    pub timing: Timing,
}

impl ServiceConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            app_dir: std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)),
            server: None,
            use_default_server: true,
            installed_version: None,
            read_only: false,
            messaging: true,
            update_checks: true,
            update_install: false,
            discord: true,
            github_api_url: GITHUB_RELEASES_URL.to_string(),
            github_publisher_pub: GITHUB_PUBLISHER_PUB.to_string(),
            timing: Timing::default(),
        }
    }
}

/// Which parts of the account changed (`psnLinksChanged`, `consolesChanged`, ... of the C++).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountChanges {
    pub psn_links: bool,
    pub consoles: bool,
    pub available: bool,
    pub friends: bool,
    pub requests: bool,
}

/// One entry of the notification list (newest first, at most 30).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notification {
    pub id: i64,
    pub event_type: String,
    pub title: String,
    pub text: String,
    pub at_ms: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    #[default]
    Idle,
    Asking,
    Waiting,
    Playing,
}

/// The leased session (`session_state`, `session_remaining`, ...).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionStatus {
    pub state: SessionState,
    pub host: String,
    pub duid: String,
    /// Seconds left, -1 without a limit.
    pub remaining_s: i32,
    pub allowed_games: Vec<String>,
    pub game_warning: Option<Map<String, Value>>,
}

/// What the stream engine needs to connect over PSN after a granted lease (`hooks.connect_psn`).
#[derive(Clone)]
pub struct LeaseGrant {
    /// The PSN token for this PS5's account (a secret: never logged).
    pub psn_token: Zeroizing<String>,
    pub account_id: String,
    pub duid: String,
    pub target: i32,
    pub nickname: String,
    /// The session id when the server relays the PSN requests (S2), else empty.
    pub relay_sid: String,
}

impl std::fmt::Debug for LeaseGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseGrant")
            .field("account_id", &self.account_id)
            .field("duid", &self.duid)
            .field("nickname", &self.nickname)
            .field("relay", &!self.relay_sid.is_empty())
            .finish_non_exhaustive()
    }
}

/// A message of a conversation with its delivery state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub message: Message,
    pub status: Option<DeliveryStatus>,
}

/// The messaging summary for lists and badges.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagesSummary {
    /// The device key is on the server (messages can come and go).
    pub ready: bool,
    pub unread_total: i32,
    pub unread_by_peer: HashMap<String, i32>,
    pub unread_by_group: HashMap<i32, i32>,
    /// Conversation keys (`peer` or `#group`) of everyone typing now.
    pub typing: Vec<String>,
}

/// Whether the server answers (told by the `me` polls while signed in).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ServerLink {
    /// Asked, no answer yet: after the sign-in, or "Şimdi dene".
    #[default]
    Connecting,
    Online,
    Offline,
}

/// Everything the UI shows, readable at any time (`PlatformService::snapshot`).
#[derive(Debug, Clone, Default)]
pub struct PlatformSnapshot {
    /// A server is known (connection code or default).
    pub configured: bool,
    pub server_url: String,
    pub signed_in: bool,
    pub link: ServerLink,
    pub user: String,
    pub installed_version: String,
    /// The last `me` view (consoles incl. PSN ones and shared ones in `available`, friends, requests).
    pub account: Option<AccountView>,
    /// The raw `me` reply, for fields the view does not model.
    pub account_raw: Option<Value>,
    pub groups: Option<GroupsView>,
    pub notifications: Vec<Notification>,
    pub unread_notifications: i32,
    pub pending_asks: Vec<PendingAsk>,
    pub busy: bool,
    pub update: UpdateStatus,
    pub update_required: bool,
    pub session: SessionStatus,
    pub messages: MessagesSummary,
    pub discord: DiscordLink,
}

/// Everything the UI is told (C++ signals).
#[derive(Debug, Clone, PartialEq)]
pub enum PlatformEvent {
    SignedIn { user: String },
    /// Signed out; `reason` is the server's text when it ended the login (`Oturum kapandı`).
    SignedOut { reason: Option<String> },
    AccountChanged(AccountChanges),
    /// The server was reached or lost.
    LinkChanged(ServerLink),
    GroupsChanged,
    /// A group the user just created (`groupCreated`).
    GroupCreated(i32),
    NotificationsChanged,
    /// A new notification; `announce` when it should be shown as a toast (new since the last run and enabled).
    Notification { notification: Notification, announce: bool },
    PendingAsksChanged,
    /// A dialog (`message` signal): failures and important notices.
    Message { title: String, text: String },
    /// A toast (`toast` signal).
    Toast { title: String, text: String },
    BusyChanged(bool),
    UpdateChanged(UpdateStatus),
    UpdateRequiredChanged(bool),
    SessionChanged(SessionStatus),
    /// The server ended the leased session; `rest` asks the PS5 to rest (owner's rule).
    SessionKicked { rest: bool, title: String, text: String },
    /// Messages, read marks or the open conversation changed (`chatChanged`).
    ChatChanged,
    IncomingMessage { from: String, preview: String, group: i32, group_name: String },
    MessageFailed(String),
    TypingChanged,
    MessagingReady(bool),
    DiscordChanged(DiscordLink),
}

/// The messaging part of the state (`MessageCenter`'s members).
#[derive(Default)]
pub(crate) struct MsgCenter {
    pub device_id: String,
    pub priv_key: Option<Zeroizing<oviora_crypto::PrivateKey>>,
    pub pub_key: oviora_crypto::PublicKey,
    pub key_published: bool,
    pub publishing: bool,
    pub fetching: bool,
    pub keys: KeyStore,
    pub state: MessageState,
    pub open_with: String,
    pub open_group: i32,
    pub loaded_for: String,
    pub groups_seen: u64,
    /// `msg_typing` sent to this conversation key at this time (MessageCenter::typing, at most every 3.5 s)
    pub typing_sent_to: String,
    pub typing_sent_at: i64,
}

impl MsgCenter {
    pub fn open_key(&self) -> String {
        if self.open_group != 0 {
            crate::messaging::conv_key(self.open_group, "")
        } else {
            self.open_with.to_lowercase()
        }
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub token: Zeroizing<String>,
    pub user: String,
    pub signed_in: bool,
    pub link: ServerLink,
    /// `me` polls without an answer since the last one that came
    pub link_failures: u32,
    pub account_raw: Option<Value>,
    pub account: Option<AccountView>,
    pub groups_raw: Option<Value>,
    pub groups: Option<GroupsView>,
    pub groups_busy: bool,
    pub groups_unsupported: bool,
    pub events_last: i64,
    pub events_busy: bool,
    pub events_unsupported: bool,
    pub notifications: Vec<Notification>,
    pub unread_notifications: i32,
    pub pending_asks: Vec<PendingAsk>,
    pub busy: bool,
    pub update: UpdateStatus,
    pub update_checking_since: i64,
    pub update_failures: u32,
    pub update_required: bool,
    pub server_behind_at: i64,
    pub gh_limit: GithubLimit,
    /// paket: the staged release waiting to be installed: (version, notes, notes count)
    pub update_staged: Option<(String, String, usize)>,
    /// paket: "Oyun bitince kurulacak." was said for the staged release
    pub update_wait_told: bool,
    pub foreground: bool,
    pub streaming: bool,
    pub account_ticks: u32,
    pub last_refresh_ms: i64,
    pub session: SessionStatus,
    pub session_sid: String,
    pub session_warned: i32,
    pub session_rest_on_end: bool,
    pub waiting_since: i64,
    pub msg: MsgCenter,
}

pub(crate) struct Core {
    /// The runtime the service started on: calls from the UI thread spawn their work here
    pub rt: tokio::runtime::Handle,
    pub cfg: ServiceConfig,
    pub store: DataStore,
    pub api: Option<ApiClient>,
    pub server_url: String,
    pub publisher_pub: String,
    pub version: String,
    pub events: broadcast::Sender<PlatformEvent>,
    pub state: Mutex<State>,
    pub auth_gen: AtomicU64,
    pub login_notify: Notify,
    pub lease_notify: Notify,
    pub update_notify: Notify,
    pub discord: Mutex<Option<DiscordHandle>>,
    /// paket: hashes of the installed and staged files (`hashFile`)
    pub hashes: Arc<HashCache>,
}

impl Core {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn emit(&self, e: PlatformEvent) {
        let _ = self.events.send(e);
    }

    pub fn auth_gen_now(&self) -> u64 {
        self.auth_gen.load(Ordering::SeqCst)
    }

    fn token(&self) -> Zeroizing<String> {
        self.lock().token.clone()
    }

    pub fn signed_in(&self) -> bool {
        self.api.is_some() && self.lock().signed_in
    }

    /// `post` + the C++ `answer` side effects: a server that ended the login signs out, one that asks
    /// for an update starts the check.
    pub async fn post(self: &Arc<Self>, action: &str, body: Map<String, Value>) -> ApiReply {
        let Some(api) = &self.api else {
            return ApiReply {
                error: Some("Sunucu ayarlı değil.".to_string()),
                ..ApiReply::default()
            };
        };
        let token = self.token();
        let reply = api.post(action, body, &self.version, &token).await;
        self.after_reply(&reply);
        reply
    }

    /// Like `post` but without the stored token (login, register, invite_check).
    async fn post_anonymous(self: &Arc<Self>, action: &str, mut body: Map<String, Value>) -> ApiReply {
        body.insert("token".into(), json!(""));
        self.post(action, body).await
    }

    fn after_reply(self: &Arc<Self>, reply: &ApiReply) {
        if reply.relogin && !self.lock().token.is_empty() {
            self.logged_out(reply.error.clone().filter(|e| !e.is_empty()));
        }
        if reply.update_required {
            self.require_update();
        }
    }

    fn set_busy(&self, on: bool) {
        let changed = {
            let mut s = self.lock();
            let c = s.busy != on;
            s.busy = on;
            c
        };
        if changed {
            self.emit(PlatformEvent::BusyChanged(on));
        }
    }

    // ------------------------------------------------------------ account

    fn logged_in(self: &Arc<Self>) {
        self.auth_gen.fetch_add(1, Ordering::SeqCst);
        let user = {
            let mut s = self.lock();
            s.signed_in = true;
            s.link = ServerLink::Connecting;
            s.link_failures = 0;
            s.groups_unsupported = false;
            s.user.clone()
        };
        self.emit(PlatformEvent::SignedIn { user });
        let me = self.clone();
        self.rt.spawn(async move { me.refresh().await });
        self.login_notify.notify_waiters();
        self.update_notify.notify_waiters();
        if self.cfg.messaging && !self.cfg.read_only {
            let me = self.clone();
            self.rt.spawn(async move { me.messages_on_login().await });
        }
    }

    pub fn logged_out(self: &Arc<Self>, reason: Option<String>) {
        self.auth_gen.fetch_add(1, Ordering::SeqCst);
        let user = {
            let mut s = self.lock();
            s.token = Zeroizing::new(String::new());
            s.signed_in = false;
            s.account = None;
            s.account_raw = None;
            s.groups = None;
            s.groups_raw = None;
            s.groups_busy = false;
            s.groups_unsupported = false;
            s.events_busy = false;
            s.notifications.clear();
            s.unread_notifications = 0;
            s.pending_asks.clear();
            s.busy = false;
            s.msg = MsgCenter::default();
            s.user.clone()
        };
        if let Err(e) = self.store.save_session(&self.server_url, "", &user) {
            self.emit(PlatformEvent::Message {
                title: "Ayarlar kaydedilemedi".into(),
                text: e.to_string(),
            });
        }
        self.emit(PlatformEvent::SignedOut { reason: reason.clone() });
        self.emit(PlatformEvent::AccountChanged(AccountChanges {
            psn_links: true,
            consoles: true,
            available: true,
            friends: true,
            requests: true,
        }));
        self.emit(PlatformEvent::GroupsChanged);
        self.emit(PlatformEvent::NotificationsChanged);
        self.emit(PlatformEvent::ChatChanged);
        self.emit(PlatformEvent::MessagingReady(false));
        if let Some(why) = reason {
            self.emit(PlatformEvent::Message {
                title: "Oturum kapandı".into(),
                text: why,
            });
        }
    }

    fn take_login(self: &Arc<Self>, r: &Map<String, Value>) -> Result<(), String> {
        let token = Zeroizing::new(val_str(r.get("token")));
        let user = val_str(r.get("user"));
        if token.is_empty() {
            return Err("Sunucu beklenmedik bir cevap verdi.".to_string());
        }
        self.store
            .save_session(&self.server_url, &token, &user)
            .map_err(|e| format!("Ayarlar kaydedilemedi: {e}"))?;
        {
            let mut s = self.lock();
            s.token = token;
            s.user = user;
        }
        self.logged_in();
        Ok(())
    }

    fn tell_invite_result(&self, r: &Map<String, Value>) {
        let Some(invite) = r.get("invite").and_then(Value::as_object).filter(|o| !o.is_empty()) else {
            return;
        };
        let res = InviteResult {
            from: val_str(invite.get("from")),
            status: val_str(invite.get("status")),
        };
        match format_invite_result(&res) {
            Some(InviteFeedback::Toast { title, text }) => self.emit(PlatformEvent::Toast { title, text }),
            Some(InviteFeedback::Dialog { title, text }) => self.emit(PlatformEvent::Message { title, text }),
            None => {}
        }
    }

    pub async fn auth(self: &Arc<Self>, action: &str, name: &str, password: &str, invite: &str) -> Result<(), String> {
        let mut body = Map::new();
        body.insert("user".into(), json!(name.trim()));
        body.insert("pass".into(), json!(password));
        if let Some(code) = invite_code(invite) {
            body.insert("invite".into(), json!(code));
        }
        let reply = self.post_anonymous(action, body).await;
        if let Some(error) = reply.error {
            self.emit(PlatformEvent::Message {
                title: action_failure_title(action, false).into(),
                text: error.clone(),
            });
            return Err(error);
        }
        if let Err(error) = self.take_login(&reply.json) {
            self.emit(PlatformEvent::Message {
                title: action_failure_title(action, false).into(),
                text: error.clone(),
            });
            return Err(error);
        }
        self.tell_invite_result(&reply.json);
        Ok(())
    }

    /// `takeAccount`: the `me` view (or any reply that carries one).
    pub fn take_account(self: &Arc<Self>, r: &Value) {
        let Some(obj) = r.as_object() else { return };
        if !obj.contains_key("user") {
            return;
        }
        if obj.get("update_required").and_then(Value::as_bool).unwrap_or(false) {
            self.require_update();
        } else {
            let was = {
                let mut s = self.lock();
                std::mem::replace(&mut s.update_required, false)
            };
            if was {
                self.emit(PlatformEvent::UpdateRequiredChanged(false));
            }
        }
        let changes = {
            let mut s = self.lock();
            let prev = s.account_raw.take();
            let was_loaded = prev.as_ref().is_some_and(|p| p.get("user").is_some());
            let diff = |key: &str| !was_loaded || prev.as_ref().and_then(|p| p.get(key)) != obj.get(key);
            let changes = if prev.as_ref() == Some(r) {
                None
            } else {
                Some(AccountChanges {
                    psn_links: diff("psn_links")
                        || diff("psn_links_max")
                        || diff("psn_accounts")
                        || diff("psn")
                        || diff("psn_account")
                        || (!obj.contains_key("psn_links") && diff("consoles")),
                    consoles: diff("consoles"),
                    available: diff("available"),
                    friends: diff("friends"),
                    requests: diff("incoming") || diff("outgoing"),
                })
            };
            s.account = parse_account_view(r);
            s.account_raw = Some(r.clone());
            changes
        };
        if let Some(c) = changes {
            self.emit(PlatformEvent::AccountChanged(c));
        }
        if let Some(w) = obj.get("warning") {
            self.emit(PlatformEvent::Message {
                title: "PSN".into(),
                text: val_str(Some(w)),
            });
        }
    }

    /// `takeGroups`.
    pub fn take_groups(self: &Arc<Self>, r: &Value) {
        if r.get("groups").is_none() {
            return;
        }
        let changed = {
            let mut s = self.lock();
            s.msg.groups_seen += 1;
            if s.groups_raw.as_ref().map(|g| (g.get("groups"), g.get("groups_max"), g.get("group_members_max")))
                == Some((r.get("groups"), r.get("groups_max"), r.get("group_members_max")))
            {
                false
            } else {
                s.groups = parse_groups_view(r);
                s.groups_raw = Some(r.clone());
                true
            }
        };
        if changed {
            self.emit(PlatformEvent::GroupsChanged);
            self.emit(PlatformEvent::ChatChanged);
        }
    }

    pub async fn refresh_account(self: &Arc<Self>) -> Result<(), String> {
        let auth = self.auth_gen_now();
        let reply = self.post("me", Map::new()).await;
        if auth != self.auth_gen_now() {
            return Err("signed out".into());
        }
        let missed = reply.unreachable();
        if missed {
            self.link_missed();
        }
        match reply.error {
            Some(e) => Err(e),
            None => {
                self.take_account(&reply.value());
                Ok(())
            }
        }
        .inspect(|()| self.set_link(ServerLink::Online))
        .inspect_err(|_| {
            // An answer, only not the one asked for: the server is there
            if !missed {
                self.set_link(ServerLink::Online);
            }
        })
    }

    pub fn set_link(&self, link: ServerLink) {
        let changed = {
            let mut s = self.lock();
            if link == ServerLink::Online {
                s.link_failures = 0;
            }
            std::mem::replace(&mut s.link, link) != link
        };
        if changed {
            self.emit(PlatformEvent::LinkChanged(link));
        }
    }

    /// One lost request of a working connection is no news: asked again soon, told when that fails too.
    fn link_missed(self: &Arc<Self>) {
        let first_of_working = {
            let mut s = self.lock();
            s.link_failures = s.link_failures.saturating_add(1);
            s.link_failures == 1 && s.account.is_some()
        };
        if !first_of_working {
            self.set_link(ServerLink::Offline);
            return;
        }
        let me = self.clone();
        let auth = self.auth_gen_now();
        self.rt.spawn(async move {
            tokio::time::sleep(me.cfg.timing.link_recheck).await;
            if auth == me.auth_gen_now() && me.lock().link_failures == 1 {
                me.recheck().await;
            }
        });
    }

    /// Boxed: `refresh_account` leads here and back
    fn recheck(self: Arc<Self>) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            let _ = self.refresh_account().await;
        })
    }

    /// `refresh`: me + groups + events.
    pub async fn refresh(self: &Arc<Self>) {
        if !self.signed_in() {
            return;
        }
        self.lock().last_refresh_ms = now_ms();
        let _ = tokio::join!(self.refresh_account(), self.fetch_groups(), self.fetch_events());
    }

    pub async fn fetch_groups(self: &Arc<Self>) {
        {
            let mut s = self.lock();
            if s.groups_busy || s.groups_unsupported || s.token.is_empty() {
                return;
            }
            s.groups_busy = true;
        }
        let auth = self.auth_gen_now();
        let reply = self.post("groups", Map::new()).await;
        if auth != self.auth_gen_now() {
            return;
        }
        self.lock().groups_busy = false;
        if reply.error.is_some() {
            // A server from before friend groups: not asked again until the next sign-in
            if is_groups_unsupported(reply.http_status, reply.json.get("relogin").and_then(Value::as_bool).unwrap_or(false)) {
                self.lock().groups_unsupported = true;
            }
            return;
        }
        self.take_groups(&reply.value());
    }

    /// `refreshGroups`: always asks (callers wait for a fresh view); true when one came.
    pub async fn refresh_groups(self: &Arc<Self>) -> bool {
        if !self.signed_in() || self.lock().groups_unsupported {
            return false;
        }
        let auth = self.auth_gen_now();
        let reply = self.post("groups", Map::new()).await;
        if auth == self.auth_gen_now() && reply.error.is_none() {
            self.take_groups(&reply.value());
            return true;
        }
        false
    }

    pub async fn fetch_events(self: &Arc<Self>) {
        let (announce_after, since) = {
            let mut s = self.lock();
            if s.events_busy || s.events_unsupported || s.token.is_empty() {
                return;
            }
            s.events_busy = true;
            let first = s.events_last < 0;
            let announce_after = if first { self.store.events_last() } else { s.events_last };
            let since = if first { now_ms() - 7 * 24 * 3600 * 1000 } else { s.events_last };
            (announce_after, since)
        };
        let auth = self.auth_gen_now();
        let mut body = Map::new();
        body.insert("since".into(), json!(since as f64));
        let reply = self.post("events", body).await;
        if auth != self.auth_gen_now() {
            return;
        }
        self.lock().events_busy = false;
        if reply.error.is_some() {
            if is_events_unsupported(&reply.json) {
                self.lock().events_unsupported = true;
            }
            return;
        }
        if let Some(events) = reply.json.get("events").and_then(Value::as_array) {
            for e in events {
                let id = e.get("id").and_then(Value::as_f64).unwrap_or(0.0) as i64;
                self.take_event(e, announce_after >= 0 && id > announce_after);
            }
        }
        if let Some(last) = reply.json.get("last").and_then(Value::as_f64) {
            let last = last as i64;
            let changed = {
                let mut s = self.lock();
                let c = s.events_last != last;
                s.events_last = last;
                c
            };
            if changed {
                let _ = self.store.set_events_last(last);
            }
        }
    }

    /// `takeEvent`.
    fn take_event(self: &Arc<Self>, e: &Value, announce: bool) {
        let Some(parsed) = parse_event(e, now_ms()) else { return };
        let notification = Notification {
            id: e.get("id").and_then(Value::as_f64).unwrap_or(0.0) as i64,
            event_type: parsed.event_type.clone(),
            title: parsed.title.clone(),
            text: parsed.text.clone(),
            at_ms: parsed.at_ms,
        };
        let mut asks_changed = false;
        let retry_lease;
        {
            let mut s = self.lock();
            s.notifications.insert(0, notification.clone());
            s.notifications.truncate(30);
            if announce {
                s.unread_notifications += 1;
            }
            if let Some(ask) = &parsed.pending_ask
                && !s.pending_asks.iter().any(|a| a.key == ask.key)
            {
                s.pending_asks.push(ask.clone());
                asks_changed = true;
            }
            if parsed.reset_session_warned {
                s.session_warned = 0;
            }
            retry_lease = parsed.should_retry_waiting_lease && s.session.state == SessionState::Waiting;
        }
        self.emit(PlatformEvent::NotificationsChanged);
        if asks_changed {
            self.emit(PlatformEvent::PendingAsksChanged);
        }
        if parsed.should_refresh_groups {
            let me = self.clone();
            self.rt.spawn(async move { me.fetch_groups().await });
        }
        if retry_lease {
            self.lease_notify.notify_waiters();
        }
        let announce = announce && self.store.notify_enabled(&parsed.event_type);
        self.emit(PlatformEvent::Notification { notification, announce });
    }

    // ------------------------------------------------------------ updates

    pub fn require_update(self: &Arc<Self>) {
        let start = {
            let mut s = self.lock();
            if s.server_behind_at != 0 && now_ms() - s.server_behind_at < 10 * 60 * 1000 {
                return;
            }
            let newly = !s.update_required;
            s.update_required = true;
            (newly, !matches!(s.update, UpdateStatus::Checking))
        };
        if start.0 {
            self.emit(PlatformEvent::UpdateRequiredChanged(true));
        }
        if start.1 && self.cfg.update_checks {
            let me = self.clone();
            self.rt.spawn(async move { me.check_update().await });
        }
    }

    /// `checkUpdate` (check only); returns the new status.
    pub async fn check_update(self: &Arc<Self>) -> UpdateStatus {
        {
            let mut s = self.lock();
            if !s.signed_in || self.api.is_none() {
                return s.update.clone();
            }
            // paket: one download at a time; a staged release waits for its install
            if matches!(s.update, UpdateStatus::Downloading { .. } | UpdateStatus::Ready { .. }) {
                return s.update.clone();
            }
            if matches!(s.update, UpdateStatus::Checking) && now_ms() - s.update_checking_since < 60_000 {
                return s.update.clone();
            }
            s.update_checking_since = now_ms();
            s.update = UpdateStatus::Checking;
        }
        self.emit(PlatformEvent::UpdateChanged(UpdateStatus::Checking));
        let mut limit = self.lock().gh_limit;
        let token = self.token();
        let status = match github_client() {
            Ok(http) => {
                let (status, release) = check_for_update_release(
                    &http,
                    &self.cfg.github_api_url,
                    self.api.as_ref().map(|a| (a, token.as_str())),
                    &self.publisher_pub,
                    &self.cfg.github_publisher_pub,
                    &self.version,
                    &mut limit,
                    now_ms(),
                )
                .await;
                // paket: a newer signed release is fetched (shipped program) or only named (any other build)
                match (status, release) {
                    (UpdateStatus::Available { version, notes, notes_count, .. }, Some(release)) => {
                        if self.cfg.update_install && !self.cfg.read_only {
                            self.download_release(&http, version, notes, notes_count, release, token.as_str()).await
                        } else {
                            UpdateStatus::None {
                                text: format!("Sunucudaki sürüm: {version} (bu derlemede güncelleme kapalı)."),
                            }
                        }
                    }
                    (status, _) => status,
                }
            }
            Err(e) => UpdateStatus::Error { text: e },
        };
        let mut refresh = false;
        let mut required_off = false;
        {
            let mut s = self.lock();
            s.gh_limit = limit;
            match &status {
                UpdateStatus::Error { .. } => s.update_failures += 1,
                _ => s.update_failures = 0,
            }
            if matches!(status, UpdateStatus::None { .. }) && s.update_required {
                // The server asks for a release GitHub does not have yet: no loop for 10 minutes
                s.update_required = false;
                s.server_behind_at = now_ms();
                refresh = true;
                required_off = true;
            }
            s.update = status.clone();
        }
        self.emit(PlatformEvent::UpdateChanged(status.clone()));
        if required_off {
            self.emit(PlatformEvent::UpdateRequiredChanged(false));
        }
        if refresh {
            let me = self.clone();
            self.rt.spawn(async move { me.refresh().await });
        }
        status
    }

    // ------------------------------------------------------------ sessions

    fn set_session(&self, f: impl FnOnce(&mut State)) {
        let snapshot = {
            let mut s = self.lock();
            f(&mut s);
            s.session.clone()
        };
        self.emit(PlatformEvent::SessionChanged(snapshot));
    }

    /// `connectTo` + `lease`: asks the server for the PS5 (waiting for the owner's yes when needed).
    pub async fn connect_to(self: &Arc<Self>, host: &str, duid: &str) -> Result<LeaseGrant, String> {
        {
            let s = self.lock();
            if s.session.state != SessionState::Idle || !s.signed_in {
                return Err("busy".into());
            }
        }
        self.set_session(|s| {
            s.session.state = SessionState::Asking;
            s.session.host = host.to_string();
            s.session.duid = duid.to_string();
        });
        let mut retried = false;
        loop {
            let sid = random_hex16();
            self.lock().session_sid = sid.clone();
            let mut body = Map::new();
            body.insert("host".into(), json!(host));
            body.insert("duid".into(), json!(duid));
            body.insert("sid".into(), json!(sid));
            body.insert("relay".into(), json!(1));
            let reply = self.post("lease", body).await;
            let ask_wait = reply.json.get("ask_wait").and_then(Value::as_bool).unwrap_or(false);
            if let Some(error) = &reply.error
                && ask_wait
            {
                let state = self.lock().session.state;
                if state == SessionState::Idle {
                    return Err("cancelled".into());
                }
                if state != SessionState::Waiting {
                    self.set_session(|s| {
                        s.waiting_since = now_ms();
                        s.session.state = SessionState::Waiting;
                    });
                    self.emit(PlatformEvent::Message {
                        title: "Onay istendi".into(),
                        text: error.clone(),
                    });
                }
                if now_ms() - self.lock().waiting_since > self.cfg.timing.lease_wait_max.as_millis() as i64 {
                    self.set_session(|s| s.session.state = SessionState::Idle);
                    let text = format!("{host} isteğine cevap vermedi.");
                    self.emit(PlatformEvent::Message {
                        title: "Bağlanılamadı".into(),
                        text: text.clone(),
                    });
                    return Err(text);
                }
                // Again in 5 s, at once on the owner's answer event; Vazgeç (cancel_waiting) stops it
                tokio::select! {
                    _ = tokio::time::sleep(self.cfg.timing.lease_wait) => {}
                    _ = self.lease_notify.notified() => {}
                }
                if self.lock().session.state != SessionState::Waiting {
                    return Err("cancelled".into());
                }
                continue;
            }
            if reply.error.is_some() && self.lock().session.state == SessionState::Waiting {
                self.set_session(|s| s.session.state = SessionState::Asking);
            }
            if reply.error.is_some() && lease_should_retry_on_conflict(reply.http_status, retried) {
                retried = true;
                continue;
            }
            if reply.error.is_some() || val_str(reply.json.get("mode")) != "psn" {
                self.set_session(|s| s.session.state = SessionState::Idle);
                let text = reply.error.clone().unwrap_or_else(|| "Sunucu beklenmedik bir cevap verdi.".into());
                self.emit(PlatformEvent::Message {
                    title: "Bağlanılamadı".into(),
                    text: text.clone(),
                });
                let me = self.clone();
                self.rt.spawn(async move { me.refresh().await });
                return Err(text);
            }
            self.set_session(|s| {
                s.session_warned = 0;
                s.session_rest_on_end = false;
                s.session.remaining_s = -1;
                s.session.allowed_games.clear();
                s.session.game_warning = None;
                s.session.state = SessionState::Playing;
            });
            let me = self.clone();
            self.rt.spawn(async move { me.refresh().await });
            let me = self.clone();
            let poll_sid = sid.clone();
            self.rt.spawn(async move { me.session_poll_loop(poll_sid).await });
            let relay = reply.json.get("relay").and_then(Value::as_bool).unwrap_or(false);
            return Ok(LeaseGrant {
                psn_token: Zeroizing::new(val_str(reply.json.get("token"))),
                account_id: val_str(reply.json.get("account_id")),
                duid: val_str(reply.json.get("duid")),
                target: PS5_TARGET,
                nickname: val_str(reply.json.get("nickname")),
                relay_sid: if relay { sid } else { String::new() },
            });
        }
    }

    async fn session_poll_loop(self: Arc<Self>, sid: String) {
        loop {
            tokio::time::sleep(self.cfg.timing.session_poll).await;
            let (playing, host) = {
                let s = self.lock();
                (s.session.state == SessionState::Playing && s.session_sid == sid, s.session.host.clone())
            };
            if !playing {
                return;
            }
            let mut body = Map::new();
            body.insert("sid".into(), json!(sid));
            let reply = self.post("poll", body).await;
            {
                let s = self.lock();
                if s.session.state != SessionState::Playing || s.session_sid != sid {
                    return;
                }
            }
            if reply.error.is_some() {
                continue;
            }
            let r = reply.value();
            let mut warned = self.lock().session_warned;
            let info: SessionPollInfo = parse_session_poll(&r, &host, &mut warned);
            if !info.kick {
                self.lock().session_warned = warned;
                if let Some(text) = &info.warning_message {
                    self.emit(PlatformEvent::Message {
                        title: "Süre azalıyor".into(),
                        text: text.clone(),
                    });
                }
                let changed = {
                    let mut s = self.lock();
                    s.session_rest_on_end = info.rest_on_end;
                    let c = s.session.remaining_s != info.remaining_s
                        || s.session.allowed_games != info.allowed_games
                        || s.session.game_warning != info.game_warning;
                    s.session.remaining_s = info.remaining_s;
                    s.session.allowed_games = info.allowed_games.clone();
                    s.session.game_warning = info.game_warning.clone();
                    c.then(|| s.session.clone())
                };
                if let Some(snap) = changed {
                    self.emit(PlatformEvent::SessionChanged(snap));
                }
                continue;
            }
            let rest = self.lock().session_rest_on_end && info.kick_reason != "replaced";
            let me_user = self.lock().user.clone();
            self.end_session().await;
            let text = if !info.kick_text.is_empty() {
                info.kick_text.clone()
            } else if host == me_user {
                "Oturum yönetim sitesinden kapatıldı.".to_string()
            } else {
                format!("{host} oturumu sonlandırdı.")
            };
            self.emit(PlatformEvent::SessionKicked {
                rest,
                title: "Oturum sonlandırıldı".into(),
                text,
            });
            return;
        }
    }

    /// `endSession`.
    pub async fn end_session(self: &Arc<Self>) {
        let (playing, sid) = {
            let s = self.lock();
            (s.session.state == SessionState::Playing, s.session_sid.clone())
        };
        self.set_session(|s| {
            s.session_warned = 0;
            s.session_rest_on_end = false;
            s.session.remaining_s = -1;
            s.session.allowed_games.clear();
            s.session.game_warning = None;
            s.session.duid.clear();
            s.session.state = SessionState::Idle;
            s.session_sid.clear();
        });
        if playing {
            let mut body = Map::new();
            body.insert("sid".into(), json!(sid));
            let _ = self.post("ended", body).await;
            self.refresh().await;
        }
    }

    // ------------------------------------------------------------ loops

    async fn account_loop(self: Arc<Self>) {
        let mut tick = tokio::time::interval(self.cfg.timing.account);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tick.tick().await;
            if !self.signed_in() {
                continue;
            }
            let quiet = {
                let mut s = self.lock();
                let away = s.streaming || !s.foreground;
                if away {
                    s.account_ticks = s.account_ticks.wrapping_add(1);
                }
                away && !s.account_ticks.is_multiple_of(3)
            };
            if quiet {
                self.fetch_events().await;
            } else {
                self.refresh().await;
            }
        }
    }

    /// paket: `takeManifest`'s file part and `downloadNext`: the files that differ are fetched into
    /// `_guncelleme`; `Ready` when all are there, `None` when the installed files already are this release.
    async fn download_release(
        self: &Arc<Self>,
        http: &reqwest::Client,
        version: String,
        notes: String,
        notes_count: usize,
        release: SignedRelease,
        token: &str,
    ) -> UpdateStatus {
        let Some(app_dir) = self.cfg.app_dir.clone() else {
            return UpdateStatus::Error {
                text: "Güncelleme denetlenemedi.".to_string(),
            };
        };
        let manifest = crate::update::parse_manifest(&release.manifest);
        let github = !release.pack.url.is_empty();
        let files = crate::update::extract_update_files(&manifest, github.then_some(&release.entries));
        let todo = {
            let (app_dir, cache) = (app_dir.clone(), self.hashes.clone());
            tokio::task::spawn_blocking(move || update_install::plan_downloads(&files, &app_dir, &cache))
                .await
                .unwrap_or_default()
        };
        eprintln!("update {version}: {} files to download", todo.len());
        if todo.is_empty() {
            if update_install::stage_has_files(&app_dir) {
                self.lock().update_staged = Some((version.clone(), notes, notes_count));
                return UpdateStatus::Ready {
                    text: format!("Sürüm {version} hazır, yeniden başlatınca kurulur."),
                    version,
                };
            }
            let _ = self.store.set_installed_version(&version);
            return UpdateStatus::None {
                text: format!("Oviora güncel (sürüm {version})."),
            };
        }
        let total: i64 = todo.iter().map(|f| f.size).sum();
        let mut done = 0i64;
        let progress = |done: i64| UpdateStatus::Downloading {
            version: version.clone(),
            text: format!("Güncelleme indiriliyor: {} / {} MB", done / 1_048_576, total / 1_048_576),
            done,
            total,
        };
        {
            let first = progress(0);
            self.lock().update = first.clone();
            self.emit(PlatformEvent::UpdateChanged(first));
        }
        let source = match (github, self.api.as_ref()) {
            (true, _) => update_install::Source::Github { http, pack: &release.pack },
            (false, Some(api)) => update_install::Source::Server { api, token },
            (false, None) => {
                return UpdateStatus::Error {
                    text: "Güncelleme denetlenemedi.".to_string(),
                };
            }
        };
        for f in &todo {
            if let Err(what) = update_install::download_file(&source, f, &app_dir).await {
                let failures = self.lock().update_failures + 1;
                return UpdateStatus::Error {
                    text: format_update_retry_text(&what, failures),
                };
            }
            done += f.size;
            let now = progress(done);
            self.lock().update = now.clone();
            self.emit(PlatformEvent::UpdateChanged(now));
        }
        {
            let mut s = self.lock();
            s.update_staged = Some((version.clone(), notes, notes_count));
            s.update_wait_told = false;
        }
        UpdateStatus::Ready {
            text: format!("Sürüm {version} indirildi. Yeniden başlatınca kurulur."),
            version,
        }
    }

    async fn update_loop(self: Arc<Self>) {
        loop {
            if !self.signed_in() {
                self.update_notify.notified().await;
                continue;
            }
            tokio::select! {
                _ = tokio::time::sleep(self.cfg.timing.first_update) => {}
                _ = self.update_notify.notified() => continue,
            }
            loop {
                if !self.signed_in() {
                    break;
                }
                let status = self.check_update().await;
                let wait = match status {
                    UpdateStatus::Error { .. } => {
                        Duration::from_secs(u64::from(update_retry_delay_secs(self.lock().update_failures)))
                    }
                    _ => self.cfg.timing.update,
                };
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = self.update_notify.notified() => break,
                }
            }
        }
    }
}

/// Why [`PsnRelayClient::http`] has no answer of Sony's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayHttpError {
    /// The Oviora server was not reached (or its answer made no sense).
    Unreached(String),
    /// The Oviora server answered and says why in its own words.
    Refused(String),
}

/// One PSN relay (`PsnRelayBridge.cpp`): `psn_relay_http` / `_open` / `_poll` / `_close` with the C++ timeouts.
pub struct PsnRelayClient {
    core: Arc<Core>,
    sid: String,
    poll: Mutex<crate::relay::PsnRelayPollState>,
    closed: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for PsnRelayClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PsnRelayClient").finish_non_exhaustive()
    }
}

impl PsnRelayClient {
    async fn call(&self, action: &str, body: Map<String, Value>, timeout_ms: i32) -> (Map<String, Value>, String) {
        match tokio::time::timeout(Duration::from_millis(timeout_ms as u64), self.core.post(action, body)).await {
            Ok(reply) => (reply.json, reply.error.unwrap_or_default()),
            Err(_) => (Map::new(), "timeout".to_string()),
        }
    }

    /// A PSN request made by the server (ops: create, check, view, command, message, leave): Sony's HTTP
    /// status and body, or why there are none.
    pub async fn http(&self, op: &str, session_id: Option<&str>, body: Option<&str>) -> Result<(i32, String), RelayHttpError> {
        let req = crate::relay::PsnRelayHttpRequest::new(&self.sid, op, session_id, body);
        let body = serde_json::to_value(req).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
        let wait = Duration::from_millis(crate::relay::RELAY_HTTP_TIMEOUT_MS as u64);
        let Ok(reply) = tokio::time::timeout(wait, self.core.post("psn_relay_http", body)).await else {
            return Err(RelayHttpError::Unreached("timeout".into()));
        };
        // With a status the server did its part and Sony was not reached: worth another try, unlike a refusal
        let said = reply.json.contains_key("error") && !reply.json.contains_key("status");
        let error = reply.error.unwrap_or_default();
        match crate::relay::parse_http_reply(&Value::Object(reply.json), &error) {
            Some(r) => Ok((r.status, r.body)),
            None if said => Err(RelayHttpError::Refused(error)),
            None => Err(RelayHttpError::Unreached(error)),
        }
    }

    /// Starts the server's push channel for our PSN push context.
    pub async fn open(&self, pushctx: &str) -> bool {
        let mut body = Map::new();
        body.insert("sid".into(), json!(self.sid));
        body.insert("pushctx".into(), json!(pushctx));
        let (reply, error) = self.call("psn_relay_open", body, crate::relay::RELAY_OPEN_TIMEOUT_MS).await;
        crate::relay::parse_open_reply(&Value::Object(reply), &error)
    }

    /// The notifications after `after`: (1 open / 0 not yet / -1 ended, the push payloads, the new `after`).
    pub async fn poll(&self, after: i64) -> (i32, Vec<String>, i64) {
        let mut body = Map::new();
        body.insert("sid".into(), json!(self.sid));
        body.insert("after".into(), json!(after as f64));
        let started = std::time::Instant::now();
        let (reply, error) = self.call("psn_relay_poll", body, crate::relay::RELAY_POLL_TIMEOUT_MS).await;
        let out = self.poll.lock().unwrap().handle_reply(&Value::Object(reply), &error, after, started.elapsed().as_millis() as i64);
        if out.should_sleep_1s {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        (out.code, out.events, out.last)
    }

    /// Ends the server's relay (once).
    pub async fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut body = Map::new();
        body.insert("sid".into(), json!(self.sid));
        let _ = self.call("psn_relay_close", body, crate::relay::RELAY_CLOSE_TIMEOUT_MS).await;
    }
}

/// paket: what [`PlatformService::apply_update`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Nothing staged (or installing is off in this build).
    NotReady,
    /// A game runs: installed when it is over.
    Waiting,
    /// Installed: start `restart` and quit.
    Installed { version: String, moved: usize, restart: PathBuf },
}

/// The running platform client. Cheap to clone; tasks stop when the last clone is shut down or dropped.
#[derive(Clone)]
pub struct PlatformService {
    core: Arc<Core>,
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl std::fmt::Debug for PlatformService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformService").field("server", &self.core.server_url).finish_non_exhaustive()
    }
}

impl PlatformService {
    /// Loads the stored session from `config.data_dir` and starts the loops on the current tokio runtime.
    /// A stored login starts polling at once (`loggedIn`).
    pub fn start(config: ServiceConfig) -> Result<Self, String> {
        let store = DataStore::new(&config.data_dir, config.app_dir.clone(), config.read_only);
        let code = config.server.clone().or_else(|| store.connection_code()).map(current_address).or_else(|| {
            config.use_default_server.then(|| ConnectionCode {
                server_url: DEFAULT_SERVER_URL.to_string(),
                cert_fp: DEFAULT_CERT_SHA256.to_string(),
                publisher_pub: String::new(),
            })
        });
        let api = match &code {
            Some(c) => Some(ApiClient::new(&c.server_url, &c.cert_fp)?),
            None => None,
        };
        let mut stored = store.load_session();
        let server_url = code.as_ref().map(|c| c.server_url.clone()).unwrap_or_default();
        // The same server under its old address: the login stays
        if stored.server_url == OLD_SERVER_URL && server_url == DEFAULT_SERVER_URL {
            let _ = store.save_session(&server_url, &stored.token, &stored.user);
            stored.server_url.clone_from(&server_url);
        }
        let mut token = stored.token.clone();
        // A login for another server is worth nothing here (`readConnectionCode`)
        if !server_url.is_empty() && stored.server_url != server_url {
            token = Zeroizing::new(String::new());
            if !stored.server_url.is_empty() || !stored.token.is_empty() {
                let _ = store.save_session(&server_url, "", "");
            }
        } else if stored.token_needs_upgrade {
            let _ = store.save_session(&stored.server_url, &stored.token, &stored.user);
        }
        let version = config.installed_version.clone().unwrap_or_else(|| store.installed_version());
        let (events, _) = broadcast::channel(512);
        let signed_in = api.is_some() && !token.is_empty();
        let state = State {
            token,
            user: stored.user.clone(),
            events_last: -1,
            foreground: true,
            session: SessionStatus {
                remaining_s: -1,
                ..SessionStatus::default()
            },
            ..State::default()
        };
        let core = Arc::new(Core {
            rt: tokio::runtime::Handle::current(),
            publisher_pub: code.as_ref().map(|c| c.publisher_pub.clone()).unwrap_or_default(),
            cfg: config,
            store,
            api,
            server_url,
            version,
            events,
            state: Mutex::new(state),
            auth_gen: AtomicU64::new(0),
            login_notify: Notify::new(),
            lease_notify: Notify::new(),
            update_notify: Notify::new(),
            discord: Mutex::new(None),
            hashes: Arc::new(HashCache::default()),
        });
        let mut tasks = vec![tokio::spawn(core.clone().account_loop())];
        if core.cfg.update_checks {
            tasks.push(tokio::spawn(core.clone().update_loop()));
        }
        if core.cfg.messaging && !core.cfg.read_only {
            tasks.push(tokio::spawn(core.clone().messages_loop()));
        }
        if core.cfg.discord {
            let handle = DiscordHandle::spawn(true);
            let mut watch = handle.watch_link();
            *core.discord.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
            let me = core.clone();
            tasks.push(tokio::spawn(async move {
                while watch.changed().await.is_ok() {
                    let link = *watch.borrow();
                    me.emit(PlatformEvent::DiscordChanged(link));
                }
            }));
        }
        if signed_in {
            core.logged_in();
        }
        Ok(Self {
            core,
            tasks: Arc::new(Mutex::new(tasks)),
        })
    }

    /// Stops every loop (pending requests are dropped).
    pub fn shutdown(&self) {
        for t in self.tasks.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
            t.abort();
        }
        *self.core.discord.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PlatformEvent> {
        self.core.events.subscribe()
    }

    pub fn snapshot(&self) -> PlatformSnapshot {
        let discord = self
            .core
            .discord
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(DiscordHandle::link)
            .unwrap_or_default();
        let s = self.core.lock();
        PlatformSnapshot {
            configured: self.core.api.is_some(),
            server_url: self.core.server_url.clone(),
            signed_in: s.signed_in && self.core.api.is_some(),
            link: s.link,
            user: s.user.clone(),
            installed_version: self.core.version.clone(),
            account: s.account.clone(),
            account_raw: s.account_raw.clone(),
            groups: s.groups.clone(),
            notifications: s.notifications.clone(),
            unread_notifications: s.unread_notifications,
            pending_asks: s.pending_asks.clone(),
            busy: s.busy,
            update: s.update.clone(),
            update_required: s.update_required,
            session: s.session.clone(),
            messages: MessagesSummary {
                ready: s.msg.key_published,
                unread_total: s.msg.state.unread_total(),
                unread_by_peer: s.msg.state.unread_count.clone(),
                unread_by_group: s.msg.state.group_unread.clone(),
                typing: s.msg.state.typing_until.keys().cloned().collect(),
            },
            discord,
        }
    }

    // ---- account

    pub async fn login(&self, user: &str, password: &str, invite: &str) -> Result<(), String> {
        self.core.auth("login", user, password, invite).await
    }

    pub async fn register(&self, user: &str, password: &str, invite: &str) -> Result<(), String> {
        self.core.auth("register", user, password, invite).await
    }

    pub async fn logout(&self) {
        if !self.core.lock().token.is_empty() {
            let _ = self.core.post("logout", Map::new()).await;
        }
        self.core.logged_out(None);
    }

    /// me + groups + notifications now.
    pub async fn refresh(&self) {
        self.core.refresh().await;
    }

    /// "Şimdi dene": asks the lost server at once.
    pub async fn retry_link(&self) {
        if self.core.signed_in() && self.core.lock().link == ServerLink::Offline {
            self.core.set_link(ServerLink::Connecting);
        }
        self.core.refresh().await;
    }

    /// Only `me` (read-only callers such as the probe).
    pub async fn refresh_account(&self) -> Result<(), String> {
        self.core.refresh_account().await
    }

    /// The window came to the front / went away (`applicationStateChanged`).
    pub fn set_foreground(&self, front: bool) {
        let refresh = {
            let mut s = self.core.lock();
            let was = s.foreground;
            s.foreground = front;
            front && !was && now_ms() - s.last_refresh_ms > 5000
        };
        if refresh {
            let core = self.core.clone();
            self.core.rt.spawn(async move { core.refresh().await });
        }
    }

    /// This PC streams now (`hooks.session_active`): the account is asked less often.
    pub fn set_streaming(&self, on: bool) {
        self.core.lock().streaming = on;
    }

    /// Any server action with the C++ envelope. A reply that carries the account or the groups updates
    /// them; a failure is also shown as `Message` with the action's Turkish title.
    pub async fn call(&self, action: &str, body: Map<String, Value>) -> Result<Value, String> {
        self.call_titled(action, body, action_failure_title(action, false)).await
    }

    /// As `call`, but a failure is only the answer: the window that asked shows it
    pub async fn ask(&self, action: &str, body: Map<String, Value>) -> Result<Value, String> {
        let auth = self.core.auth_gen_now();
        let reply = self.core.post(action, body).await;
        if auth != self.core.auth_gen_now() {
            return Err("signed out".into());
        }
        match reply.error {
            Some(error) => Err(error),
            None => Ok(reply.value()),
        }
    }

    /// The bytes of a profile picture (`AccountView::avatar`, `FriendEntry::avatar`)
    pub async fn avatar(&self, name: &str) -> Result<Vec<u8>, String> {
        let Some(api) = &self.core.api else { return Err("no server".into()) };
        api.get_avatar(name, &self.core.token()).await
    }

    async fn call_titled(&self, action: &str, body: Map<String, Value>, fail_title: &str) -> Result<Value, String> {
        let auth = self.core.auth_gen_now();
        let reply = self.core.post(action, body).await;
        if auth != self.core.auth_gen_now() {
            return Err("signed out".into());
        }
        if let Some(error) = reply.error {
            self.core.emit(PlatformEvent::Message {
                title: fail_title.to_string(),
                text: error.clone(),
            });
            if action.starts_with("group_") {
                let core = self.core.clone();
                self.core.rt.spawn(async move { core.fetch_groups().await });
            }
            return Err(error);
        }
        let v = reply.value();
        self.core.take_account(&v);
        self.core.take_groups(&v);
        if action == "group_create"
            && let Some(id) = v.get("group").and_then(Value::as_i64)
        {
            self.core.emit(PlatformEvent::GroupCreated(id as i32));
        }
        Ok(v)
    }

    async fn busy_call(&self, action: &str, body: Map<String, Value>) -> Result<Value, String> {
        self.core.set_busy(true);
        let r = self.call(action, body).await;
        self.core.set_busy(false);
        r
    }

    pub async fn add_friend(&self, name: &str) -> Result<Value, String> {
        self.call("friend_add", obj(&[("name", json!(name.trim()))])).await
    }

    pub async fn accept_friend(&self, name: &str) -> Result<Value, String> {
        self.call("friend_accept", obj(&[("name", json!(name))])).await
    }

    pub async fn remove_friend(&self, name: &str) -> Result<Value, String> {
        self.call("friend_remove", obj(&[("name", json!(name))])).await
    }

    /// Asks PSN for the consoles again (`link` > 0: that PSN account).
    pub async fn refresh_consoles(&self, link: i32) -> Result<Value, String> {
        let body = if link > 0 { obj(&[("psn_link", json!(link))]) } else { Map::new() };
        self.busy_call("consoles_refresh", body).await
    }

    pub async fn rename_console(&self, duid: &str, name: &str) -> Result<Value, String> {
        let name: String = name.trim().chars().take(40).collect();
        self.busy_call("console_rename", obj(&[("duid", json!(duid)), ("name", json!(name))])).await
    }

    pub async fn set_share(&self, duid: &str, friend: &str, on: bool) -> Result<Value, String> {
        self.call("share", obj(&[("duid", json!(duid)), ("friend", json!(friend)), ("on", json!(on))])).await
    }

    pub async fn set_share_rules(&self, req: &ShareRulesRequest) -> Result<Value, String> {
        let body = serde_json::to_value(req)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        self.busy_call("share_rules", body).await
    }

    pub async fn load_owner_titles(&self) -> Result<Vec<ShareTitle>, String> {
        let auth = self.core.auth_gen_now();
        let reply = self.core.post("owner_titles", Map::new()).await;
        if auth != self.core.auth_gen_now() {
            return Err("signed out".into());
        }
        if let Some(error) = reply.error {
            return Err(error);
        }
        let titles = reply
            .json
            .get("titles")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| {
                        let o = v.as_object()?;
                        let id = val_str(o.get("id"));
                        let name = val_str(o.get("name"));
                        (!id.is_empty()).then_some(ShareTitle { id, name })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(titles)
    }

    pub async fn group_create(&self, name: &str, members: &[String]) -> Result<Value, String> {
        let clean = crate::util::simplified(name);
        if clean.is_empty() {
            return Err("empty".into());
        }
        self.call("group_create", obj(&[("name", json!(clean)), ("members", json!(members))])).await
    }

    pub async fn group_rename(&self, id: i32, name: &str) -> Result<Value, String> {
        let clean = crate::util::simplified(name);
        if clean.is_empty() || id <= 0 {
            return Err("invalid".into());
        }
        self.call("group_rename", obj(&[("id", json!(id)), ("name", json!(clean))])).await
    }

    pub async fn group_add(&self, id: i32, name: &str) -> Result<Value, String> {
        if id <= 0 {
            return Err("invalid".into());
        }
        self.call("group_add", obj(&[("id", json!(id)), ("name", json!(name))])).await
    }

    pub async fn group_remove(&self, id: i32, name: &str) -> Result<Value, String> {
        let me = self.core.lock().user.clone();
        let title = action_failure_title("group_remove", name.eq_ignore_ascii_case(&me));
        self.call_titled("group_remove", obj(&[("id", json!(id)), ("name", json!(name))]), title).await
    }

    pub async fn group_delete(&self, id: i32) -> Result<Value, String> {
        if id <= 0 {
            return Err("invalid".into());
        }
        self.call("group_delete", obj(&[("id", json!(id))])).await
    }

    pub async fn load_invite(&self, regenerate: bool) -> Result<InviteReply, String> {
        let body = if regenerate { obj(&[("regenerate", json!(true))]) } else { Map::new() };
        let v = self.call("invite", body).await?;
        Ok(serde_json::from_value(v).unwrap_or_default())
    }

    pub async fn set_invite_approve(&self, approve: bool) -> Result<InviteReply, String> {
        let v = self
            .call_titled("invite", obj(&[("approve", json!(approve))]), action_failure_title("invite_approve", false))
            .await?;
        Ok(serde_json::from_value(v).unwrap_or_default())
    }

    pub async fn accept_invite(&self, code_or_link: &str) -> Result<Value, String> {
        let Some(code) = invite_code(code_or_link) else {
            let text = "Bu bir davet kodu ya da bağlantısı değil.".to_string();
            self.core.emit(PlatformEvent::Message {
                title: "Davet kodu".into(),
                text: text.clone(),
            });
            return Err(text);
        };
        let v = self.call("invite_accept", obj(&[("code", json!(code))])).await?;
        if let Some(m) = v.as_object() {
            self.core.tell_invite_result(m);
        }
        Ok(v)
    }

    /// `psn_url`: the PSN sign-in page to open.
    pub async fn psn_login_url(&self) -> Result<String, String> {
        self.call("psn_url", Map::new()).await.map(|v| val_str(v.get("url")))
    }

    /// `psn_link`: exchanges Sony's redirect URL on the server; returns `(again, psn_link_id)`.
    pub async fn link_psn(&self, redirect: &str) -> Result<(bool, i32), String> {
        let before: Vec<i32> = self
            .core
            .lock()
            .account
            .as_ref()
            .map(|a| a.psn_links.iter().map(|l| l.id).collect())
            .unwrap_or_default();
        let v = self.busy_call("psn_link", obj(&[("redirect", json!(redirect))])).await?;
        let again = v.get("psn_link_again").and_then(Value::as_bool).unwrap_or(false);
        if again {
            self.core.emit(PlatformEvent::Message {
                title: "PSN hesabı".into(),
                text: "Bu PSN hesabı zaten bağlıydı; girişi yenilendi.".into(),
            });
        }
        let mut link_id = v.get("psn_link_id").and_then(Value::as_i64).unwrap_or(0) as i32;
        if link_id <= 0 && !again {
            let added: Vec<i32> = self
                .core
                .lock()
                .account
                .as_ref()
                .map(|a| a.psn_links.iter().map(|l| l.id).filter(|id| *id > 0 && !before.contains(id)).collect())
                .unwrap_or_default();
            if added.len() == 1 {
                link_id = added[0];
            }
        }
        Ok((again, link_id.max(0)))
    }

    pub async fn save_psn_account(&self, id: &str, name: &str) -> Result<(), String> {
        let trimmed = id.trim();
        if !self.core.signed_in() || trimmed.is_empty() {
            return Ok(());
        }
        let clean_name: String = name.trim().chars().take(64).collect();
        let auth = self.core.auth_gen_now();
        let reply = self
            .core
            .post("psn_account_save", obj(&[("id", json!(trimmed)), ("name", json!(clean_name))]))
            .await;
        if auth != self.core.auth_gen_now() || reply.error.is_some() {
            return Ok(());
        }
        let v = reply.value();
        if v.get("user").is_some() {
            self.core.take_account(&v);
        } else {
            self.core.refresh().await;
        }
        Ok(())
    }

    pub async fn remove_psn_account(&self, id: &str) -> Result<(), String> {
        let trimmed = id.trim();
        if !self.core.signed_in() || trimmed.is_empty() {
            return Ok(());
        }
        let v = self.call("psn_account_remove", obj(&[("id", json!(trimmed))])).await?;
        if v.get("user").is_none() {
            self.core.refresh().await;
        }
        Ok(())
    }

    /// `wideLinkPsn`: the NPSSO is spliced into the request and wiped afterwards.
    pub async fn wide_link_psn(&self, link: i32, npsso: Zeroizing<Vec<u8>>) -> Result<(), String> {
        self.wide_link_psn_inner(link, npsso, false).await
    }

    /// `wideLinkPsn(..., afterLink = true)`: failures emit a soft toast instead of an error dialog.
    pub async fn wide_link_psn_after_link(&self, link: i32, npsso: Zeroizing<Vec<u8>>) -> Result<(), String> {
        self.wide_link_psn_inner(link, npsso, true).await
    }

    /// Soft toast emitted when "Oyun bilgisini de aç" could not read Sony's SSO after `psn_link`.
    pub fn emit_wide_link_soft_failed(&self) {
        self.core.emit(PlatformEvent::Toast {
            title: "PSN hesabı".into(),
            text: "PSN bağlandı; oyun bilgisi açılamadı, Ayarlar > Hesap'tan tekrar deneyebilirsin.".into(),
        });
    }

    async fn wide_link_psn_inner(&self, link: i32, npsso: Zeroizing<Vec<u8>>, after_link: bool) -> Result<(), String> {
        if !validate_npsso(link, self.core.signed_in(), &npsso) {
            let text = "Sony girişi okunamadı. Yeniden dene.".to_string();
            if after_link {
                self.emit_wide_link_soft_failed();
            } else if link > 0 {
                self.core.emit(PlatformEvent::Message {
                    title: "Oyun bilgisi açılamadı".into(),
                    text: text.clone(),
                });
            }
            return Err(text);
        }
        let Some(api) = &self.core.api else { return Err("not configured".into()) };
        self.core.set_busy(true);
        let token = self.core.token();
        let reply = api
            .post_secret("psn_wide_link", obj(&[("psn_link", json!(link))]), &self.core.version, &token, "npsso", &npsso)
            .await;
        drop(npsso);
        self.core.after_reply(&reply);
        self.core.set_busy(false);
        if let Some(error) = reply.error {
            if after_link {
                self.emit_wide_link_soft_failed();
            } else {
                self.core.emit(PlatformEvent::Message {
                    title: "Oyun bilgisi açılamadı".into(),
                    text: error.clone(),
                });
            }
            return Err(error);
        }
        self.core.take_account(&reply.value());
        self.core.emit(PlatformEvent::Toast {
            title: "Oyun bilgisi".into(),
            text: "Oyun bilgisi açıldı".into(),
        });
        Ok(())
    }

    pub fn mark_notifications_read(&self) {
        let changed = {
            let mut s = self.core.lock();
            std::mem::replace(&mut s.unread_notifications, 0) != 0
        };
        if changed {
            self.core.emit(PlatformEvent::NotificationsChanged);
        }
    }

    pub fn notify_enabled(&self, event_type: &str) -> bool {
        self.core.store.notify_enabled(event_type)
    }

    pub fn set_notify_enabled(&self, event_type: &str, on: bool) {
        let _ = self.core.store.set_notify_enabled(event_type, on);
    }

    /// `answerAsk`: the owner's yes/no to a pending lease or extension ask.
    pub async fn answer_ask(&self, index: usize, ok: bool, minutes: i32) -> Result<(), String> {
        let ask = {
            let mut s = self.core.lock();
            if index >= s.pending_asks.len() {
                return Err("no such ask".into());
            }
            s.pending_asks.remove(index)
        };
        self.core.emit(PlatformEvent::PendingAsksChanged);
        let (action, body) = if ask.kind == "lease" {
            ("lease_answer", obj(&[("guest", json!(ask.guest)), ("duid", json!(ask.duid)), ("ok", json!(ok))]))
        } else {
            ("extend_answer", obj(&[("session", json!(ask.sid)), ("ok", json!(ok)), ("minutes", json!(minutes))]))
        };
        self.call(action, body).await.map(|_| ())
    }

    // ---- updates

    /// paket: `applyUpdate`: the staged release moves into place (old files become `.eski`), the installed
    /// version and "Bu sürümde" are written; the caller starts `restart` and quits. While a game runs it waits
    /// (`Oyun bitince kurulacak.`, said once); call again when the game is over.
    pub fn apply_update(&self, session_active: bool) -> ApplyOutcome {
        let core = &self.core;
        let staged = {
            let mut s = core.lock();
            if !matches!(s.update, UpdateStatus::Ready { .. }) || !core.cfg.update_install || core.cfg.read_only {
                return ApplyOutcome::NotReady;
            }
            if session_active {
                let tell = !std::mem::replace(&mut s.update_wait_told, true);
                drop(s);
                if tell {
                    core.emit(PlatformEvent::Message {
                        title: "Güncelleme".to_string(),
                        text: "Oyun bitince kurulacak.".to_string(),
                    });
                }
                return ApplyOutcome::Waiting;
            }
            s.update_staged.clone()
        };
        let (Some(app_dir), Some((version, notes, count))) = (core.cfg.app_dir.clone(), staged) else {
            return ApplyOutcome::NotReady;
        };
        let exe = std::env::current_exe().unwrap_or_else(|_| app_dir.join(crate::update::APP_EXE));
        let applied = update_install::apply_staged(&app_dir, &exe);
        let _ = core.store.set_installed_version(&version);
        if !notes.trim().is_empty() {
            let _ = core.store.set_whats_new(&version, &notes, count);
        }
        eprintln!("Update {version} installed, {} files, restarting", applied.moved);
        {
            let mut s = core.lock();
            s.update_staged = None;
            s.update = UpdateStatus::None {
                text: format!("Sürüm {version} kuruldu, Oviora yeniden açılıyor."),
            };
        }
        ApplyOutcome::Installed {
            version,
            moved: applied.moved,
            restart: applied.restart,
        }
    }

    /// paket: the notes of the release just installed, once (`whats_new` of the C++ constructor).
    pub fn take_whats_new(&self) -> Option<(String, usize)> {
        self.core.store.take_whats_new(&self.core.version)
    }

    pub async fn check_update(&self) -> UpdateStatus {
        self.core.check_update().await
    }

    /// `OvioraServer::installComponent`: an optional NVIDIA runtime ("vfg", "dlssnr") of the newest release that
    /// carries it, from the signed manifest straight into the program's folder. `progress(done, total)` in bytes;
    /// the error is the text to show.
    pub async fn install_component(&self, id: &str, progress: impl Fn(u64, u64) + Send + Sync) -> Result<(), String> {
        const ABSENT: &str = "Bu bileşen sunucudaki sürümde yok; bir sonraki güncellemeyle gelecek.";
        let app_dir = self.core.cfg.app_dir.clone().ok_or("Güncelleme denetlenemedi.")?;
        let api = self.core.api.as_ref().ok_or("Sunucu ayarlı değil.")?;
        // A server without that action answers with an error: then the current release is asked
        let mut reply = self.core.post("component", Map::new()).await;
        if reply.error.is_some() {
            let mut body = Map::new();
            body.insert("version".into(), json!(self.core.version));
            reply = self.core.post("update", body).await;
        }
        if let Some(e) = reply.error {
            return Err(e);
        }
        let v = reply.value();
        if v.get("none").and_then(Value::as_bool).unwrap_or(false) {
            return Err(ABSENT.into());
        }
        let text = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let manifest = text("manifest");
        if !crate::update::verify_signature_b64(&self.core.publisher_pub, manifest.as_bytes(), &text("sig")) {
            return Err("İmza doğrulanamadı, indirilmedi.".into());
        }
        let files = crate::update::filter_component_files(&crate::update::parse_manifest(manifest.as_bytes()), id);
        if files.is_empty() {
            return Err(ABSENT.into());
        }
        let total: u64 = files.iter().map(|f| f.size.max(0) as u64).sum();
        let done = std::sync::atomic::AtomicU64::new(0);
        let token = self.core.token();
        for f in &files {
            let target = app_dir.join(&f.path);
            let unwritten = || format!("Dosya yazılamadı: {}", f.path);
            // Fetched whole before (a retry after a broken line)
            if update_install::hash_file(&target).is_ok_and(|h| h == f.sha256) {
                progress(done.fetch_add(f.size.max(0) as u64, Ordering::Relaxed) + f.size.max(0) as u64, total);
                continue;
            }
            if let Some(dir) = target.parent() {
                std::fs::create_dir_all(dir).map_err(|_| unwritten())?;
            }
            let part = PathBuf::from(format!("{}.part", target.display()));
            let got = api
                .get_file_to(&f.sha256, token.as_str(), &part, &|n| progress(done.fetch_add(n, Ordering::Relaxed) + n, total))
                .await;
            let whole = got.is_ok() && {
                let part = part.clone();
                tokio::task::spawn_blocking(move || update_install::hash_file(&part)).await.ok().and_then(Result::ok).is_some_and(|h| h == f.sha256)
            };
            if !whole {
                let _ = std::fs::remove_file(&part);
                return Err(format!("İndirilemedi ({}), tekrar dene.", f.path));
            }
            let _ = std::fs::remove_file(&target);
            std::fs::rename(&part, &target).map_err(|_| unwritten())?;
        }
        Ok(())
    }

    // ---- sessions

    /// Leases a PS5 (own, shared or PSN-only) for streaming; see [`LeaseGrant`].
    pub async fn connect_to(&self, host: &str, duid: &str) -> Result<LeaseGrant, String> {
        self.core.connect_to(host, duid).await
    }

    /// The PSN relay of a lease whose `relay_sid` is set (`PsnRelayBridge`): the server makes the PSN
    /// requests with the console owner's token and holds Sony's push channel.
    pub fn psn_relay(&self, relay_sid: &str) -> PsnRelayClient {
        PsnRelayClient {
            core: self.core.clone(),
            sid: relay_sid.to_string(),
            poll: Mutex::new(crate::relay::PsnRelayPollState::default()),
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The safety code of a conversation with `friend` (MessageCenter::safetyCode); `None` while their keys are unknown.
    pub fn safety_code(&self, friend: &str) -> Option<String> {
        let s = self.core.lock();
        s.msg.keys.safety_code(&s.user, &s.msg.pub_key, friend)
    }

    /// Whose keys changed in a conversation (MessageCenter::chatKeyChangedNames): the friend, or the group's members.
    pub fn changed_keys(&self, friend: &str, group: i32) -> Vec<String> {
        let names = if group != 0 { self.core.group_members(group) } else { vec![friend.to_string()] };
        let s = self.core.lock();
        names.into_iter().filter(|n| s.msg.keys.key_changed.get(&n.to_lowercase()).copied().unwrap_or(false)).collect()
    }

    /// "Kodlar aynı, güven": the friend's current keys become trusted (MessageCenter::confirmKeys).
    pub fn confirm_keys(&self, friend: &str) {
        self.core.lock().msg.keys.confirm_keys(friend);
        self.core.save_messages();
    }

    /// The user types in the open conversation (MessageCenter::typing): `msg_typing` at most every 3.5 s.
    pub async fn typing(&self) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
        let body = {
            let mut s = self.core.lock();
            let key = s.msg.open_key();
            if key.is_empty() || !s.signed_in || (key == s.msg.typing_sent_to && now - s.msg.typing_sent_at < 3500) {
                return;
            }
            s.msg.typing_sent_to = key;
            s.msg.typing_sent_at = now;
            if s.msg.open_group != 0 { obj(&[("group", json!(s.msg.open_group))]) } else { obj(&[("to", json!(s.msg.open_with))]) }
        };
        let _ = self.call("msg_typing", body).await;
    }

    /// The text was sent or cleared (MessageCenter::stopTyping).
    pub async fn stop_typing(&self) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
        let body = {
            let mut s = self.core.lock();
            let key = std::mem::take(&mut s.msg.typing_sent_to);
            if key.is_empty() || now - s.msg.typing_sent_at > 6000 || !s.signed_in {
                return;
            }
            let mut b = obj(&[("stop", json!(true))]);
            match key.strip_prefix('#') {
                Some(g) => b.insert("group".into(), json!(g.split('|').next().unwrap_or("0").parse::<i64>().unwrap_or(0))),
                None => b.insert("to".into(), json!(key)),
            };
            b
        };
        let _ = self.call("msg_typing", body).await;
    }

    /// Vazgeç while waiting for the owner.
    pub fn cancel_waiting(&self) {
        let waiting = self.core.lock().session.state == SessionState::Waiting;
        if waiting {
            self.core.set_session(|s| {
                s.session.duid.clear();
                s.session.state = SessionState::Idle;
            });
            self.core.lease_notify.notify_waiters();
        }
    }

    /// The stream ended (`endSession`): tells the server and refreshes.
    pub async fn end_session(&self) {
        self.core.end_session().await;
    }

    pub async fn ask_more_time(&self) -> Result<(), String> {
        let (playing, sid, host) = {
            let s = self.core.lock();
            (s.session.state == SessionState::Playing, s.session_sid.clone(), s.session.host.clone())
        };
        if !playing {
            return Err("no session".into());
        }
        let r = self.call("extend_ask", obj(&[("sid", json!(sid))])).await;
        if r.is_ok() {
            self.core.emit(PlatformEvent::Message {
                title: "Ek süre istendi".into(),
                text: format!("{host} kabul ederse süren uzayacak."),
            });
        }
        r.map(|_| ())
    }

    // ---- messages

    pub fn open_chat(&self, peer: &str) {
        self.core.open_chat(peer, 0);
    }

    pub fn open_group_chat(&self, group: i32) {
        self.core.open_chat("", group);
    }

    pub fn close_chat(&self) {
        self.core.open_chat("", 0);
    }

    /// The conversation with `peer` (or `group` when non-zero), oldest first.
    pub fn conversation(&self, peer: &str, group: i32) -> Vec<ChatMessage> {
        self.core.conversation(peer, group)
    }

    pub async fn send_message(&self, to: &str, text: &str) -> Result<(), String> {
        self.core.send_message(to, 0, text).await
    }

    pub async fn send_group_message(&self, group: i32, text: &str) -> Result<(), String> {
        self.core.send_message("", group, text).await
    }

    pub async fn fetch_messages(&self) {
        self.core.fetch_messages().await;
    }

    // ---- Discord

    pub fn discord_set_enabled(&self, on: bool) {
        self.discord(DiscordCommand::SetEnabled(on));
    }

    pub fn discord_set_playing(&self, input: ActivityInput) {
        self.discord(DiscordCommand::SetPlaying(input));
    }

    pub fn discord_set_idle(&self) {
        self.discord(DiscordCommand::SetIdle);
    }

    fn discord(&self, cmd: DiscordCommand) {
        if let Some(h) = self.core.discord.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            h.send(cmd);
        }
    }
}

impl Drop for PlatformService {
    fn drop(&mut self) {
        // The last handle stops the loops (they hold the core themselves)
        if Arc::strong_count(&self.tasks) == 1 {
            self.shutdown();
        }
    }
}

pub(crate) fn obj(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs.iter().map(|(k, v)| ((*k).to_string(), v.clone())).collect()
}
