//! Controllers for the home screen modal dialogs (`ui/home-dialogs.slint`, ported from `OvioraHome.qml`):
//! console rename, Sharing 2.0 (console switches + 3 s confirm + rules), friend groups (create + manage),
//! invite link + QR code, and embedded Sony PSN sign-in (`psn-add`, `psn-wide`, and `pair.rs` lookup).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use oviora_platform::server::{InviteReply, ShareRulesRequest, ShareTitle, invite_code};
use oviora_platform::service::PlatformService;
use oviora_platform::util::{val_bool, val_i64, val_str};
use serde_json::Value;
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use crate::i18n::{tr, tr_args};
use crate::live::{duration_text_i18n, initials_of, presence_text_i18n, ps5_groups_pub, ps5_title_pub};
use crate::pair::SavedLan;
use crate::psn_web::{self, Availability, Step, WebEvent};
use crate::{
    AppWindow, GroupCandidateRow, GroupMemberRow, GroupPickRow, HomeDialogs, Live, Prefs, ShareConsoleRow,
    ShareGameRow,
};

/// What the small one-field dialog changes
#[derive(Clone)]
enum FieldEdit {
    /// A PSN console's name (kept on the server)
    PsnName(String),
    /// A paired console's name / address on this computer
    LanName(SavedLan),
    LanAddress(SavedLan),
}

struct State {
    app: slint::Weak<AppWindow>,
    handle: tokio::runtime::Handle,
    service: Option<PlatformService>,

    // Rename
    field_edit: RefCell<Option<FieldEdit>>,

    // Share consoles + slow confirm
    share_friend: RefCell<String>,
    share_search: RefCell<String>,
    slow_confirm_action: RefCell<Option<Box<dyn FnOnce()>>>,
    slow_confirm_cancel: RefCell<Option<Box<dyn FnOnce()>>>,
    slow_timer: slint::Timer,

    // Share rules
    rules_duid: RefCell<String>,
    rules_friend: RefCell<String>,
    rules_owner_titles: RefCell<Vec<ShareTitle>>,
    rules_picked_at_start: RefCell<Vec<ShareTitle>>,
    rules_picked: RefCell<HashMap<String, String>>,

    // Group create / manage
    gcreate_picked: RefCell<Vec<String>>,
    gmanage_id: Cell<i32>,

    // Invite
    invite_info: RefCell<InviteReply>,
    copied_timer: slint::Timer,

    // PSN WebView2 popup ("link" | "wide" | "lookup")
    psn_mode: RefCell<String>,
    psn_url: RefCell<String>,
    psn_sent: Cell<bool>,
    psn_wide_link: Cell<i32>,
    psn_wide_name: RefCell<String>,
    psn_lookup_cb: RefCell<Option<Box<dyn FnOnce(String, String)>>>,
    psn_bounds_timer: slint::Timer,
    /// Waits for the probe, then for the page: a page that never comes ends as an error, not as "Yükleniyor…"
    psn_wait_timer: slint::Timer,
    /// Bumped by every start: a late answer of an older one is dropped
    psn_try: Cell<u64>,
}

thread_local! {
    static STATE: RefCell<Option<Rc<State>>> = const { RefCell::new(None) };
}

fn state() -> Option<Rc<State>> {
    STATE.with(|s| s.borrow().clone())
}

fn on_ui(f: impl FnOnce(&Rc<State>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(st) = state() {
            f(&st);
        }
    });
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn streamer_mode(app: &AppWindow) -> bool {
    app.global::<Prefs>().invoke_get_bool(0, ss("streamerMode"), false)
}

/// Initializes all home dialogs, binds `HomeDialogs` callbacks, wires WebView2 callbacks, and
/// registers `--ana-ekran-shots <prefix>` if requested on the command line.
pub fn init(app: &AppWindow, handle: tokio::runtime::Handle, service: Option<PlatformService>) {
    let st = Rc::new(State {
        app: app.as_weak(),
        handle,
        service,
        field_edit: RefCell::new(None),
        share_friend: RefCell::new(String::new()),
        share_search: RefCell::new(String::new()),
        slow_confirm_action: RefCell::new(None),
        slow_confirm_cancel: RefCell::new(None),
        slow_timer: slint::Timer::default(),
        rules_duid: RefCell::new(String::new()),
        rules_friend: RefCell::new(String::new()),
        rules_owner_titles: RefCell::new(Vec::new()),
        rules_picked_at_start: RefCell::new(Vec::new()),
        rules_picked: RefCell::new(HashMap::new()),
        gcreate_picked: RefCell::new(Vec::new()),
        gmanage_id: Cell::new(0),
        invite_info: RefCell::new(InviteReply::default()),
        copied_timer: slint::Timer::default(),
        psn_mode: RefCell::new("link".into()),
        psn_url: RefCell::new(String::new()),
        psn_sent: Cell::new(false),
        psn_wide_link: Cell::new(0),
        psn_wide_name: RefCell::new(String::new()),
        psn_lookup_cb: RefCell::new(None),
        psn_bounds_timer: slint::Timer::default(),
        psn_wait_timer: slint::Timer::default(),
        psn_try: Cell::new(0),
    });
    STATE.with(|s| *s.borrow_mut() = Some(st.clone()));
    st.wire(app);
    st.wire_psn_web();

    // Read-only screenshot helper for Faz 11 new dialogs: --ana-ekran-shots <prefix>
    let args: Vec<String> = std::env::args().collect();
    if let Some(prefix) = args.iter().position(|a| a == "--ana-ekran-shots").and_then(|i| args.get(i + 1).cloned()) {
        start_ana_ekran_shots(app, prefix);
    }
}

impl State {
    fn wire(self: &Rc<Self>, app: &AppWindow) {
        let g = app.global::<HomeDialogs>();

        // Esc closes topmost open modal
        {
            let me = Rc::downgrade(self);
            g.on_escape_pressed(move || {
                if let Some(st) = me.upgrade() {
                    st.handle_escape();
                }
            });
        }

        // ── Console rename
        {
            let me = Rc::downgrade(self);
            g.on_rename_save(move |name| {
                let Some(st) = me.upgrade() else { return };
                let Some(app) = st.app.upgrade() else { return };
                let g = app.global::<HomeDialogs>();
                let edit = st.field_edit.borrow().clone();
                let duid = match edit {
                    Some(FieldEdit::PsnName(duid)) => duid,
                    Some(FieldEdit::LanName(c)) => {
                        match crate::pair::rename_saved(&c, &name) {
                            Ok(()) => g.set_rename_open(false),
                            Err(e) => g.set_rename_error(ss(tr(&e))),
                        }
                        return;
                    }
                    Some(FieldEdit::LanAddress(c)) => {
                        match crate::pair::move_saved(&c, &name) {
                            Ok(()) => g.set_rename_open(false),
                            Err(e) => g.set_rename_error(ss(tr(&e))),
                        }
                        return;
                    }
                    None => String::new(),
                };
                g.set_rename_open(false);
                if duid.is_empty() || duid.starts_with("test-") {
                    return;
                }
                if let Some(svc) = st.service.clone() {
                    let name = name.trim().to_string();
                    st.handle.spawn(async move {
                        let _ = svc.rename_console(&duid, &name).await;
                    });
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_rename_close(move || {
                if let Some(app) = me.upgrade().and_then(|s| s.app.upgrade()) {
                    app.global::<HomeDialogs>().set_rename_open(false);
                }
            });
        }

        // ── Share consoles
        {
            let me = Rc::downgrade(self);
            g.on_share_search_changed(move |q| {
                if let Some(st) = me.upgrade() {
                    *st.share_search.borrow_mut() = q.to_string();
                    st.rebuild_share_rows();
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_share_toggle(move |duid, name, on| {
                if let Some(st) = me.upgrade() {
                    st.toggle_share(duid.to_string(), name.to_string(), on);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_share_open_rules(move |duid| {
                if let Some(st) = me.upgrade() {
                    st.open_rules_for_duid(duid.as_str());
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_share_close(move || {
                if let Some(st) = me.upgrade() {
                    st.share_friend.borrow_mut().clear();
                    if let Some(app) = st.app.upgrade() {
                        app.global::<HomeDialogs>().set_share_open(false);
                    }
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_slow_confirm_done(move |ok| {
                if let Some(st) = me.upgrade() {
                    st.finish_slow_confirm(ok);
                }
            });
        }

        // ── Share rules
        {
            let me = Rc::downgrade(self);
            g.on_rules_custom_edited(move |text, hours| {
                if let Some(st) = me.upgrade() {
                    st.update_custom_preview(text.as_str(), hours);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_rules_toggle_day(move |idx| {
                if let Some(app) = me.upgrade().and_then(|s| s.app.upgrade()) {
                    let g = app.global::<HomeDialogs>();
                    let d = g.get_rules_days() ^ (1 << idx.clamp(0, 6));
                    g.set_rules_days(d);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_rules_toggle_game(move |id| {
                if let Some(st) = me.upgrade() {
                    st.toggle_rule_game(id.as_str());
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_rules_save(move || {
                if let Some(st) = me.upgrade() {
                    st.save_rules();
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_rules_close(move || {
                if let Some(app) = me.upgrade().and_then(|s| s.app.upgrade()) {
                    app.global::<HomeDialogs>().set_rules_open(false);
                }
            });
        }

        // ── Group create
        {
            let me = Rc::downgrade(self);
            g.on_gcreate_toggle(move |name| {
                if let Some(st) = me.upgrade() {
                    let mut picked = st.gcreate_picked.borrow_mut();
                    let name_s = name.to_string();
                    if let Some(pos) = picked.iter().position(|x| x == &name_s) {
                        picked.remove(pos);
                    } else {
                        picked.push(name_s);
                    }
                    drop(picked);
                    st.rebuild_gcreate();
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_gcreate_submit(move || {
                let Some(st) = me.upgrade() else { return };
                let Some(app) = st.app.upgrade() else { return };
                let g = app.global::<HomeDialogs>();
                let name = g.get_gcreate_name().trim().to_string();
                let members = st.gcreate_picked.borrow().clone();
                if name.is_empty() {
                    return;
                }
                g.set_gcreate_open(false);
                if let Some(svc) = st.service.clone() {
                    st.handle.spawn(async move {
                        let _ = svc.group_create(&name, &members).await;
                    });
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_gcreate_close(move || {
                if let Some(app) = me.upgrade().and_then(|s| s.app.upgrade()) {
                    app.global::<HomeDialogs>().set_gcreate_open(false);
                }
            });
        }

        // ── Group manage
        {
            let me = Rc::downgrade(self);
            g.on_gmanage_rename(move |name| {
                let Some(st) = me.upgrade() else { return };
                let id = st.gmanage_id.get();
                let clean = name.trim().to_string();
                if let Some(app) = st.app.upgrade() {
                    app.global::<HomeDialogs>().set_gmanage_mode(SharedString::new());
                }
                if clean.is_empty() || id <= 0 {
                    return;
                }
                if let Some(svc) = st.service.clone() {
                    st.handle.spawn(async move {
                        let _ = svc.group_rename(id, &clean).await;
                    });
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_gmanage_add(move |name| {
                let Some(st) = me.upgrade() else { return };
                let id = st.gmanage_id.get();
                if id <= 0 {
                    return;
                }
                if let Some(svc) = st.service.clone() {
                    let name = name.to_string();
                    st.handle.spawn(async move {
                        let _ = svc.group_add(id, &name).await;
                    });
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_gmanage_remove(move |member| {
                let Some(st) = me.upgrade() else { return };
                let id = st.gmanage_id.get();
                let gname = st.app.upgrade().map(|a| a.global::<HomeDialogs>().get_gmanage_name().to_string()).unwrap_or_default();
                let member_s = member.to_string();
                let svc = st.service.clone();
                let handle = st.handle.clone();
                crate::dialogs::confirm(
                    &tr("Gruptan çıkar"),
                    &tr_args("%1, %2 grubundan çıkarılsın mı?", &[&member_s, &gname]),
                    &tr("Çıkar"),
                    true,
                    move |yes| {
                        if yes && id > 0 && let Some(svc) = svc {
                            handle.spawn(async move {
                                let _ = svc.group_remove(id, &member_s).await;
                            });
                        }
                    },
                );
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_gmanage_chat(move || {
                let Some(st) = me.upgrade() else { return };
                let id = st.gmanage_id.get();
                if let Some(app) = st.app.upgrade() {
                    app.global::<HomeDialogs>().set_gmanage_open(false);
                }
                if id != 0 {
                    crate::chat::open_group(id);
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_gmanage_delete(move || {
                let Some(st) = me.upgrade() else { return };
                let id = st.gmanage_id.get();
                let gname = st.app.upgrade().map(|a| a.global::<HomeDialogs>().get_gmanage_name().to_string()).unwrap_or_default();
                let svc = st.service.clone();
                let handle = st.handle.clone();
                crate::dialogs::confirm(
                    &tr("Grubu sil"),
                    &tr_args("%1 grubu herkes için silinsin mi? Gruba gönderilen ve henüz alınmamış mesajlar da silinir.", &[&gname]),
                    &tr("Grubu sil"),
                    true,
                    move |yes| {
                        if yes && id > 0 && let Some(svc) = svc {
                            handle.spawn(async move {
                                let _ = svc.group_delete(id).await;
                            });
                        }
                    },
                );
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_gmanage_leave(move || {
                let Some(st) = me.upgrade() else { return };
                let id = st.gmanage_id.get();
                let (gname, mine, members_len) = st
                    .app
                    .upgrade()
                    .map(|a| {
                        let g = a.global::<HomeDialogs>();
                        (g.get_gmanage_name().to_string(), g.get_gmanage_mine(), g.get_gmanage_members().row_count())
                    })
                    .unwrap_or_default();
                let me_user = st.service.as_ref().map(|s| s.snapshot().user).unwrap_or_default();
                let text = if mine && members_len > 1 {
                    tr_args("%1 grubundan ayrılmak istiyor musun? Yönetim, gruba en önce katılmış üyeye geçer.", &[&gname])
                } else {
                    tr_args("%1 grubundan ayrılmak istiyor musun? Grubun mesajları artık sana gelmez.", &[&gname])
                };
                let svc = st.service.clone();
                let handle = st.handle.clone();
                crate::dialogs::confirm(&tr("Gruptan ayrıl"), &text, &tr("Gruptan ayrıl"), true, move |yes| {
                    if yes && id > 0 && !me_user.is_empty() && let Some(svc) = svc {
                        handle.spawn(async move {
                            let _ = svc.group_remove(id, &me_user).await;
                        });
                    }
                });
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_gmanage_close(move || {
                if let Some(st) = me.upgrade() {
                    st.gmanage_id.set(0);
                    if let Some(app) = st.app.upgrade() {
                        let g = app.global::<HomeDialogs>();
                        g.set_gmanage_open(false);
                    }
                }
            });
        }

        // ── Invite
        {
            let me = Rc::downgrade(self);
            g.on_invite_copy(move || {
                let Some(st) = me.upgrade() else { return };
                let Some(app) = st.app.upgrade() else { return };
                let link = app.global::<HomeDialogs>().get_invite_link().to_string();
                if link.is_empty() {
                    return;
                }
                copy_to_clipboard(&link);
                app.global::<HomeDialogs>().set_invite_copied(true);
                let weak = st.app.clone();
                st.copied_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(2), move || {
                    if let Some(app) = weak.upgrade() {
                        app.global::<HomeDialogs>().set_invite_copied(false);
                    }
                });
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_invite_regenerate(move || {
                let Some(st) = me.upgrade() else { return };
                let svc = st.service.clone();
                let handle = st.handle.clone();
                crate::dialogs::confirm(
                    &tr("Yeni davet kodu"),
                    &tr("Eski kod ve bağlantı hemen geçersiz olur. Yeni kod alınsın mı?"),
                    &tr("Evet"),
                    false,
                    move |yes| {
                        if yes && let Some(svc) = svc {
                            handle.spawn(async move {
                                if let Ok(info) = svc.load_invite(true).await {
                                    on_ui(move |st| st.apply_invite(info));
                                }
                            });
                        }
                    },
                );
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_invite_set_approve(move |on| {
                let Some(st) = me.upgrade() else { return };
                if let Some(svc) = st.service.clone() {
                    st.handle.spawn(async move {
                        match svc.set_invite_approve(on).await {
                            Ok(info) => on_ui(move |st| st.apply_invite(info)),
                            Err(_) => on_ui(|st| st.push_invite()),
                        }
                    });
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_invite_accept_edited(move |text| {
                if let Some(app) = me.upgrade().and_then(|s| s.app.upgrade()) {
                    app.global::<HomeDialogs>().set_invite_accept_valid(invite_code(text.as_str()).is_some());
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_invite_accept(move || {
                let Some(st) = me.upgrade() else { return };
                let Some(app) = st.app.upgrade() else { return };
                let g = app.global::<HomeDialogs>();
                let raw = g.get_invite_accept_text().to_string();
                g.set_invite_accept_text(SharedString::new());
                g.set_invite_accept_valid(false);
                if let Some(svc) = st.service.clone() {
                    st.handle.spawn(async move {
                        let _ = svc.accept_invite(&raw).await;
                    });
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_invite_close(move || {
                if let Some(app) = me.upgrade().and_then(|s| s.app.upgrade()) {
                    app.global::<HomeDialogs>().set_invite_open(false);
                }
            });
        }

        // ── PSN WebView2 popup
        // Pairing: its page is always the same, so it comes before the click
        g.on_psn_warm(|| psn_web::warm(&psn_web::account_lookup_login_url()));
        {
            let me = Rc::downgrade(self);
            g.on_psn_retry(move || {
                if let Some(st) = me.upgrade() {
                    psn_web::close();
                    if psn_web::availability() == Availability::Failed {
                        psn_web::probe();
                    }
                    st.start_psn();
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_psn_bounds_changed(move || {
                if let Some(st) = me.upgrade() {
                    st.place_psn_web();
                }
            });
        }
        {
            let me = Rc::downgrade(self);
            g.on_psn_close(move || {
                if let Some(st) = me.upgrade() {
                    st.close_psn_dialog();
                }
            });
        }
    }

    fn wire_psn_web(self: &Rc<Self>) {
        let weak_ev = Rc::downgrade(self);
        let weak_sink = Rc::downgrade(self);
        psn_web::set_callbacks(
            Box::new(move |ev| {
                let Some(st) = weak_ev.upgrade() else { return };
                st.on_web_event(ev);
            }),
            Box::new(move |link, npsso, after_link| {
                let Some(st) = weak_sink.upgrade() else { return };
                if let Some(svc) = st.service.clone() {
                    st.handle.spawn(async move {
                        let _ = if after_link {
                            svc.wide_link_psn_after_link(link, npsso).await
                        } else {
                            svc.wide_link_psn(link, npsso).await
                        };
                    });
                }
            }),
        );
    }

    fn handle_escape(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<HomeDialogs>();
        if g.get_slow_confirm_open() {
            self.finish_slow_confirm(false);
        } else if g.get_psn_open() {
            self.close_psn_dialog();
        } else if g.get_rules_open() {
            g.set_rules_open(false);
        } else if g.get_share_open() {
            self.share_friend.borrow_mut().clear();
            g.set_share_open(false);
        } else if g.get_gmanage_open() {
            self.gmanage_id.set(0);
            g.set_gmanage_open(false);
        } else if g.get_gcreate_open() {
            g.set_gcreate_open(false);
        } else if g.get_invite_open() {
            g.set_invite_open(false);
        } else if g.get_rename_open() {
            g.set_rename_open(false);
        }
    }

    // ------------------------------------------------------------ Share consoles & rules

    fn rebuild_share_rows(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let friend = self.share_friend.borrow().clone();
        if friend.is_empty() {
            return;
        }
        let snap = self.service.as_ref().map(PlatformService::snapshot).unwrap_or_default();
        let consoles = snap.account.as_ref().map(|a| a.consoles.as_slice()).unwrap_or(&[]);
        let many = consoles.len() > 6;
        let query = if many { self.share_search.borrow().trim().to_lowercase() } else { String::new() };
        let hide_psn = streamer_mode(&app);
        let psn_of = |c: &Value| -> String {
            if hide_psn { String::new() } else { val_str(c.get("psn_name")).trim().to_string() }
        };

        let mut keep = HashSet::new();
        for (i, c) in consoles.iter().enumerate() {
            if c.is_null() {
                continue;
            }
            if !query.is_empty()
                && !val_str(c.get("name")).to_lowercase().contains(&query)
                && !psn_of(c).to_lowercase().contains(&query)
            {
                continue;
            }
            keep.insert(i);
        }

        let mut out = Vec::new();
        for group in ps5_groups_pub(consoles) {
            let group_indices: Vec<usize> = group
                .iter()
                .filter_map(|&row| consoles.iter().position(|c| std::ptr::eq(c, row)))
                .filter(|i| keep.contains(i))
                .collect();
            for (k, &idx) in group_indices.iter().enumerate() {
                let c = &consoles[idx];
                let duid = val_str(c.get("duid"));
                let name = val_str(c.get("name"));
                let shared = c
                    .get("shared")
                    .and_then(Value::as_array)
                    .is_some_and(|s| s.iter().any(|x| x.as_str() == Some(friend.as_str())));
                let rule = c
                    .get("share_rules")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get(&friend));
                let head = if k == 0 && group.len() > 1 {
                    format!("{} · {}", ps5_title_pub(&group), tr_args("%1 PSN hesabı", &[&group.len().to_string()]))
                } else {
                    String::new()
                };
                out.push(ShareConsoleRow {
                    duid: ss(&duid),
                    name: ss(&name),
                    psn: ss(psn_of(c)),
                    head: ss(head),
                    sub: group.len() > 1,
                    shared,
                    rule_summary: ss(if shared { rule_summary_from_json(rule) } else { String::new() }),
                });
            }
        }
        let g = app.global::<HomeDialogs>();
        g.set_share_many(many);
        g.set_share_rows(model(out));
    }

    fn toggle_share(&self, duid: String, ps5_name: String, on: bool) {
        let friend = self.share_friend.borrow().clone();
        if friend.is_empty() || duid.is_empty() || duid.starts_with("test-") {
            return;
        }
        if !on {
            if let Some(svc) = self.service.clone() {
                self.handle.spawn(async move {
                    let _ = svc.set_share(&duid, &friend, false).await;
                });
            }
            return;
        }
        // Sharing ON asks slow confirmation with a 3-second countdown (OvioraHome.qml:3958)
        let svc = self.service.clone();
        let handle = self.handle.clone();
        let text = tr_args(
            "%1, %2 konsoluna internet üzerinden bağlanıp oynayabilecek; o oynarken sen bağlanamazsın. Paylaşmak istediğine emin misin?",
            &[&friend, &ps5_name],
        );
        self.show_slow_confirm(
            &tr("PS5'ini paylaş"),
            &text,
            3,
            move || {
                if let Some(svc) = svc {
                    handle.spawn(async move {
                        let _ = svc.set_share(&duid, &friend, true).await;
                    });
                }
            },
            || {
                if let Some(st) = state() {
                    st.rebuild_share_rows();
                }
            },
        );
    }

    fn show_slow_confirm(
        &self,
        title: &str,
        text: &str,
        wait_secs: i32,
        on_ok: impl FnOnce() + 'static,
        on_cancel: impl FnOnce() + 'static,
    ) {
        *self.slow_confirm_action.borrow_mut() = Some(Box::new(on_ok));
        *self.slow_confirm_cancel.borrow_mut() = Some(Box::new(on_cancel));
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<HomeDialogs>();
        g.set_slow_confirm_title(ss(tr(title)));
        g.set_slow_confirm_text(ss(tr(text)));
        g.set_slow_confirm_wait(wait_secs.max(0));
        g.set_slow_confirm_open(true);
        if wait_secs > 0 {
            let weak = self.app.clone();
            self.slow_timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
                let Some(app) = weak.upgrade() else { return };
                let g = app.global::<HomeDialogs>();
                if !g.get_slow_confirm_open() {
                    return;
                }
                let next = (g.get_slow_confirm_wait() - 1).max(0);
                g.set_slow_confirm_wait(next);
            });
        }
    }

    fn finish_slow_confirm(&self, ok: bool) {
        self.slow_timer.stop();
        if let Some(app) = self.app.upgrade() {
            app.global::<HomeDialogs>().set_slow_confirm_open(false);
        }
        let action = self.slow_confirm_action.borrow_mut().take();
        let cancel = self.slow_confirm_cancel.borrow_mut().take();
        if ok {
            if let Some(f) = action {
                f();
            }
        } else if let Some(f) = cancel {
            f();
        }
    }

    fn open_rules_for_duid(&self, duid: &str) {
        let friend = self.share_friend.borrow().clone();
        let snap = self.service.as_ref().map(PlatformService::snapshot).unwrap_or_default();
        let con = snap
            .account
            .as_ref()
            .and_then(|a| a.consoles.iter().find(|c| val_str(c.get("duid")) == duid));
        let Some(con) = con else { return };
        let name = val_str(con.get("name"));
        let rule = con
            .get("share_rules")
            .and_then(Value::as_object)
            .and_then(|m| m.get(&friend));
        self.open_rules(duid.to_string(), name, friend, rule);
    }

    fn open_rules(&self, duid: String, console_name: String, friend: String, rule: Option<&Value>) {
        let Some(app) = self.app.upgrade() else { return };
        *self.rules_duid.borrow_mut() = duid;
        *self.rules_friend.borrow_mut() = friend.clone();

        let limit = rule.map(|r| val_i64(r.get("limit_min")) as i32).unwrap_or(0);
        let presets = [0, 30, 60, 120, 180];
        let custom = !presets.contains(&limit);
        let custom_hours = custom && limit % 60 == 0;
        let custom_text = if custom {
            if custom_hours { (limit / 60).to_string() } else { limit.to_string() }
        } else {
            String::new()
        };
        let ask_first = rule.is_some_and(|r| val_bool(r.get("ask_first"), false));
        let rest_on_end = rule.is_some_and(|r| val_bool(r.get("rest_on_end"), false));
        let hours_str = rule.map(|r| val_str(r.get("hours"))).unwrap_or_default();
        let parsed_hours = parse_hours_range(&hours_str);
        let (hour_start, hour_end) = parsed_hours.unwrap_or((19, 23));
        let days_raw = rule.map(|r| val_i64(r.get("days")) as i32).unwrap_or(0);
        let days = if days_raw > 0 { days_raw } else { 127 };
        let use_hours = parsed_hours.is_some() || days != 127;
        let limit_hours = parsed_hours.is_some();

        let mut picked = HashMap::new();
        let mut at_start = Vec::new();
        if let Some(arr) = rule.and_then(|r| r.get("titles")).and_then(Value::as_array) {
            for t in arr {
                let id = val_str(t.get("id"));
                let name = val_str(t.get("name"));
                if !id.is_empty() {
                    picked.insert(id.clone(), name.clone());
                    at_start.push(ShareTitle { id, name });
                }
            }
        }
        let only_some = !picked.is_empty();
        *self.rules_picked.borrow_mut() = picked;
        *self.rules_picked_at_start.borrow_mut() = at_start;

        let g = app.global::<HomeDialogs>();
        g.set_rules_friend(ss(&friend));
        g.set_rules_console(ss(&console_name));
        g.set_rules_limit(limit);
        g.set_rules_custom(custom);
        g.set_rules_custom_hours(custom_hours);
        g.set_rules_custom_text(ss(&custom_text));
        g.set_rules_ask_first(ask_first);
        g.set_rules_rest_on_end(rest_on_end);
        g.set_rules_use_hours(use_hours);
        g.set_rules_limit_hours(limit_hours);
        g.set_rules_hour_start(hour_start);
        g.set_rules_hour_end(hour_end);
        g.set_rules_days(days);
        g.set_rules_only_some(only_some);
        self.update_custom_preview(&custom_text, custom_hours);
        self.rebuild_rules_games();
        g.set_rules_open(true);

        if let Some(svc) = self.service.clone() {
            self.handle.spawn(async move {
                if let Ok(titles) = svc.load_owner_titles().await {
                    on_ui(move |st| {
                        *st.rules_owner_titles.borrow_mut() = titles;
                        st.rebuild_rules_games();
                    });
                }
            });
        }
    }

    fn update_custom_preview(&self, text: &str, hours: bool) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<HomeDialogs>();
        match parse_custom_minutes(text, hours) {
            Some(mins) => {
                g.set_rules_custom_valid(true);
                g.set_rules_custom_preview(ss(format!("= {}", duration_text_i18n(mins as i64))));
            }
            None => {
                g.set_rules_custom_valid(false);
                g.set_rules_custom_preview(SharedString::new());
            }
        }
    }

    fn merged_rule_games(&self) -> Vec<ShareTitle> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for t in self.rules_owner_titles.borrow().iter() {
            if seen.insert(t.id.clone()) {
                out.push(t.clone());
            }
        }
        for t in self.rules_picked_at_start.borrow().iter() {
            if seen.insert(t.id.clone()) {
                out.push(t.clone());
            }
        }
        out
    }

    fn rebuild_rules_games(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let picked = self.rules_picked.borrow();
        let games: Vec<ShareGameRow> = self
            .merged_rule_games()
            .into_iter()
            .map(|t| ShareGameRow {
                picked: picked.contains_key(&t.id),
                id: ss(&t.id),
                name: ss(&t.name),
            })
            .collect();
        let g = app.global::<HomeDialogs>();
        g.set_rules_picked_count(picked.len() as i32);
        g.set_rules_games(model(games));
    }

    fn toggle_rule_game(&self, id: &str) {
        let games = self.merged_rule_games();
        let Some(found) = games.into_iter().find(|t| t.id == id) else { return };
        {
            let mut picked = self.rules_picked.borrow_mut();
            if picked.remove(&found.id).is_none() {
                picked.insert(found.id, found.name);
            }
        }
        self.rebuild_rules_games();
    }

    fn save_rules(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<HomeDialogs>();
        let duid = self.rules_duid.borrow().clone();
        let friend = self.rules_friend.borrow().clone();
        let limit_min = if g.get_rules_custom() {
            match parse_custom_minutes(g.get_rules_custom_text().as_str(), g.get_rules_custom_hours()) {
                Some(m) => m,
                None => return,
            }
        } else {
            g.get_rules_limit()
        };
        let ask_first = g.get_rules_ask_first();
        let rest_on_end = g.get_rules_rest_on_end();
        let use_hours = g.get_rules_use_hours();
        let limit_hours = g.get_rules_limit_hours();
        let h_start = g.get_rules_hour_start();
        let h_end = g.get_rules_hour_end();
        let hours = if use_hours && limit_hours && h_start != (h_end % 24) {
            format!("{h_start}-{h_end}")
        } else {
            String::new()
        };
        let days = if use_hours { g.get_rules_days() } else { 127 };
        let titles: Vec<ShareTitle> = if g.get_rules_only_some() {
            self.rules_picked
                .borrow()
                .iter()
                .map(|(id, name)| ShareTitle { id: id.clone(), name: name.clone() })
                .collect()
        } else {
            Vec::new()
        };
        g.set_rules_open(false);
        if duid.is_empty() || duid.starts_with("test-") {
            return;
        }
        let req = ShareRulesRequest { duid, friend, limit_min, ask_first, titles, hours, days, rest_on_end };
        if let Some(svc) = self.service.clone() {
            self.handle.spawn(async move {
                let _ = svc.set_share_rules(&req).await;
            });
        }
    }

    // ------------------------------------------------------------ Groups

    fn rebuild_gcreate(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let snap = self.service.as_ref().map(PlatformService::snapshot).unwrap_or_default();
        let picked = self.gcreate_picked.borrow();
        let hide_names = streamer_mode(&app);
        let now = now_secs();
        let rows: Vec<GroupPickRow> = snap
            .account
            .as_ref()
            .map(|a| {
                a.friends
                    .iter()
                    .map(|f| GroupPickRow {
                        name: ss(&f.name),
                        presence: ss(presence_text_i18n(&f.presence, hide_names, now)),
                        picked: picked.iter().any(|p| p == &f.name),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let max_members = snap.groups.as_ref().map(|g| g.group_members_max).unwrap_or(20).max(2);
        let g = app.global::<HomeDialogs>();
        g.set_gcreate_friends(model(rows));
        g.set_gcreate_picked_count(picked.len() as i32);
        g.set_gcreate_max(max_members);
    }

    fn rebuild_gmanage(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<HomeDialogs>();
        if !g.get_gmanage_open() {
            return;
        }
        let id = self.gmanage_id.get();
        let snap = self.service.as_ref().map(PlatformService::snapshot).unwrap_or_default();
        let max_members = snap.groups.as_ref().map(|gr| gr.group_members_max).unwrap_or(20).max(2);
        let group = snap.groups.as_ref().and_then(|gr| gr.groups.iter().find(|e| e.id == id));
        let Some(group) = group else {
            // Left, deleted or removed: auto-close (OvioraHome.qml:1463)
            self.gmanage_id.set(0);
            g.set_gmanage_open(false);
            return;
        };
        let hide_names = streamer_mode(&app);
        let now = now_secs();
        let full = (group.members.len() as i32) >= max_members;
        let owner_part = if group.mine {
            tr("Grubu sen yönetiyorsun")
        } else {
            tr_args("Yönetici: %1", &[&group.owner])
        };
        let count_part = tr_args("%1/%2 kişi", &[&group.members.len().to_string(), &max_members.to_string()]);
        let members: Vec<GroupMemberRow> = group
            .members
            .iter()
            .map(|m| {
                let online = m.presence.state == "playing" || m.presence.state == "online";
                let playing = m.presence.state == "playing";
                GroupMemberRow {
                    name: ss(&m.name),
                    display_name: ss(if m.me { tr_args("%1 (sen)", &[&m.name]) } else { m.name.clone() }),
                    initials: ss(initials_of(&m.name)),
                    online,
                    playing,
                    presence: ss(presence_text_i18n(&m.presence, hide_names, now)),
                    owner: m.role == "owner",
                    me: m.me,
                    can_remove: group.mine && !m.me,
                }
            })
            .collect();
        let in_group: HashSet<String> = group.members.iter().map(|m| m.name.to_lowercase()).collect();
        let candidates: Vec<GroupCandidateRow> = snap
            .account
            .as_ref()
            .map(|a| {
                a.friends
                    .iter()
                    .filter(|f| !f.name.is_empty() && !in_group.contains(&f.name.to_lowercase()))
                    .map(|f| GroupCandidateRow { name: ss(&f.name) })
                    .collect()
            })
            .unwrap_or_default();
        let unread = snap.messages.unread_by_group.get(&group.id).copied().unwrap_or(0);
        g.set_gmanage_id(group.id);
        g.set_gmanage_name(ss(&group.name));
        g.set_gmanage_subtitle(ss(format!("{owner_part} · {count_part}")));
        g.set_gmanage_mine(group.mine);
        g.set_gmanage_full(full);
        g.set_gmanage_members(model(members));
        g.set_gmanage_candidates(model(candidates));
        g.set_gmanage_unread(unread);
    }

    // ------------------------------------------------------------ Invite

    fn apply_invite(&self, info: InviteReply) {
        *self.invite_info.borrow_mut() = info;
        self.push_invite();
    }

    fn push_invite(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let info = self.invite_info.borrow();
        let link = info.share_url().to_string();
        let g = app.global::<HomeDialogs>();
        g.set_invite_streamer(streamer_mode(&app));
        g.set_invite_approve(info.approve);
        g.set_invite_code(ss(&info.code));
        g.set_invite_link(ss(&link));
        g.set_invite_uses(info.uses as i32);
        g.set_invite_qr(if link.is_empty() { Image::default() } else { crate::qr::render_image(&link) });
    }

    // ------------------------------------------------------------ PSN WebView2 popup

    fn open_psn_dialog(&self, mode: &str, wide_link: i32, wide_name: String) {
        let Some(app) = self.app.upgrade() else { return };
        let snap = self.service.as_ref().map(PlatformService::snapshot).unwrap_or_default();
        let psn_linked = snap.account.as_ref().is_some_and(|a| a.psn_linked || !a.psn_links.is_empty());

        *self.psn_mode.borrow_mut() = mode.to_string();
        *self.psn_url.borrow_mut() = String::new();
        self.psn_sent.set(false);
        self.psn_wide_link.set(wide_link.max(0));
        *self.psn_wide_name.borrow_mut() = wide_name.clone();

        let (title, subtitle) = match mode {
            "wide" => (
                tr("Oyun bilgisi"),
                tr_args(
                    "%1 hesabıyla Sony'ye giriş yap; giriş bitince oyun bilgisi kendiliğinden açılır. Başka bir hesapla girersen açılmaz.",
                    &[&wide_name],
                ),
            ),
            "lookup" => (
                tr("PSN ile giriş yap"),
                tr("Konsolda kayıt için kullanacağın PSN hesabıyla giriş yap. Yalnız hesap kimliği alınır; Oviora'ya bağlı hesabın değişmez."),
            ),
            _ => (
                if psn_linked { tr("PSN hesabı ekle") } else { tr("PSN hesabını bağla") },
                if psn_linked {
                    tr("Eklemek istediğin PSN hesabıyla giriş yap; bağlı hesapların yerinde kalır. Zaten bağlı bir hesapla girersen yalnız girişi yenilenir.")
                } else {
                    tr("Sony'nin giriş sayfası; giriş bitince hesabın kendiliğinden bağlanır")
                },
            ),
        };

        let g = app.global::<HomeDialogs>();
        g.set_psn_mode(ss(mode));
        g.set_psn_title(ss(title));
        g.set_psn_subtitle(ss(subtitle));
        g.set_psn_open(true);

        // Keep WebView2 bounds synced with the Slint card (like OvioraHome.qml's 150ms timer)
        self.psn_bounds_timer.start(slint::TimerMode::Repeated, Duration::from_millis(150), || {
            if let Some(st) = state() {
                st.place_psn_web();
            }
        });

        self.start_psn();
    }

    /// From the top: the web component, Sony's address, the page ("Yeniden dene" too)
    fn start_psn(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<HomeDialogs>();
        self.psn_url.borrow_mut().clear();
        self.psn_sent.set(false);
        let turn = self.psn_try.get() + 1;
        self.psn_try.set(turn);
        g.set_psn_web_state(ss("idle"));
        g.set_psn_failed(false);
        g.set_psn_error(SharedString::new());
        g.set_psn_preparing(false);
        g.set_psn_slow(0);
        g.set_psn_lookup_busy(false);
        // The first look may still be running, or the page's component on its way (it goes on when the card closes)
        let since = Instant::now();
        self.psn_wait_timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
            let Some(st) = state() else { return };
            let step = psn_web::next_step(psn_web::availability(), since.elapsed());
            if let Some(app) = st.app.upgrade() {
                app.global::<HomeDialogs>().set_psn_preparing(matches!(step, Step::Prepare | Step::WaitPreparing));
            }
            match step {
                Step::Wait | Step::WaitPreparing => {}
                Step::Prepare => psn_web::prepare(&st.handle),
                Step::Open => st.load_psn_page(turn),
                Step::Fail => st.psn_problem(&tr("Giriş sayfası hazırlanamadı. İnternet bağlantını kontrol edip yeniden dene.")),
            }
        });
    }

    fn load_psn_page(&self, turn: u64) {
        // A slow page is not a failed one: the text says that it takes longer, and only after 75 s it is given up. What
        // really fails (no network, Sony's address) says so itself at once
        let since = Instant::now();
        self.psn_wait_timer.start(slint::TimerMode::Repeated, Duration::from_millis(500), move || {
            let Some(st) = state() else { return };
            let Some(app) = st.app.upgrade() else { return };
            let g = app.global::<HomeDialogs>();
            if st.psn_try.get() != turn || !g.get_psn_open() || st.psn_sent.get() || g.get_psn_web_state() == "ready" {
                st.psn_wait_timer.stop();
                return;
            }
            let waited = since.elapsed().as_secs();
            g.set_psn_slow(if waited < 7 { 0 } else if waited < 20 { 1 } else { 2 });
            if waited >= 75 {
                psn_web::close();
                st.psn_problem(&tr("Giriş sayfası zamanında açılmadı. İnternet bağlantını kontrol edip yeniden dene."));
            }
        });
        if *self.psn_mode.borrow() == "lookup" {
            *self.psn_url.borrow_mut() = psn_web::account_lookup_login_url();
            self.show_psn_web();
            return;
        }
        let Some(svc) = self.service.clone() else {
            self.psn_problem(&tr("Sunucu ayarlı değil."));
            return;
        };
        self.handle.spawn(async move {
            let url = svc.psn_login_url().await.unwrap_or_default();
            on_ui(move |st| {
                let open = st.app.upgrade().is_some_and(|a| a.global::<HomeDialogs>().get_psn_open());
                if !open || st.psn_try.get() != turn {
                    return;
                }
                if url.is_empty() {
                    st.psn_problem(&tr("Giriş adresi sunucudan alınamadı. İnternet bağlantını kontrol edip yeniden dene."));
                    return;
                }
                *st.psn_url.borrow_mut() = url;
                st.show_psn_web();
            });
        });
    }

    /// The error in place of the page, with "Yeniden dene"
    fn psn_problem(&self, text: &str) {
        self.psn_wait_timer.stop();
        if let Some(app) = self.app.upgrade() {
            let g = app.global::<HomeDialogs>();
            g.set_psn_error(ss(tr(text)));
            g.set_psn_failed(true);
        }
    }

    fn show_psn_web(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<HomeDialogs>();
        if !g.get_psn_open() {
            return;
        }
        let url = self.psn_url.borrow().clone();
        if url.is_empty() {
            return;
        }
        let (x, y, w, h) = (g.get_psn_web_x(), g.get_psn_web_y(), g.get_psn_web_w(), g.get_psn_web_h());
        let wide_link = self.psn_wide_link.get();
        let mode = self.psn_mode.borrow().clone();
        psn_web::open(&url, x, y, w, h);
        psn_web::set_wide_link(if mode == "wide" { wide_link } else { 0 });
        // Oyun bilgisi comes with the account; Ayarlar › Hesap switches it off
        psn_web::set_link_wide(mode == "link");
    }

    fn place_psn_web(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<HomeDialogs>();
        if !g.get_psn_open() || self.psn_url.borrow().is_empty() || self.psn_sent.get() {
            return;
        }
        psn_web::set_rect(g.get_psn_web_x(), g.get_psn_web_y(), g.get_psn_web_w(), g.get_psn_web_h());
    }

    fn close_psn_dialog(&self) {
        self.psn_bounds_timer.stop();
        self.psn_wait_timer.stop();
        self.psn_try.set(self.psn_try.get() + 1);
        *self.psn_lookup_cb.borrow_mut() = None;
        if let Some(app) = self.app.upgrade() {
            app.global::<HomeDialogs>().set_psn_open(false);
        }
        if !psn_web::holding_for_wide() {
            psn_web::close();
        }
    }

    fn on_web_event(&self, ev: WebEvent) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<HomeDialogs>();
        match ev {
            WebEvent::StateChanged { state, error } => {
                g.set_psn_web_state(ss(&state));
                if state == "error" {
                    let text = if error.is_empty() { tr("Giriş sayfası açılamadı. Yeniden dene.") } else { error };
                    self.psn_problem(&text);
                } else if state == "ready" {
                    self.psn_wait_timer.stop();
                    g.set_psn_failed(false);
                    g.set_psn_error(SharedString::new());
                }
            }
            WebEvent::Redirected(uri) => {
                if !g.get_psn_open() || self.psn_sent.get() {
                    return;
                }
                let mode = self.psn_mode.borrow().clone();
                if mode == "wide" {
                    return;
                }
                self.psn_sent.set(true);
                if mode == "lookup" {
                    psn_web::close();
                    g.set_psn_lookup_busy(true);
                    self.handle.spawn(async move {
                        let res = psn_web::exchange_account_lookup_code(&uri).await;
                        on_ui(move |st| {
                            let Some(app) = st.app.upgrade() else { return };
                            let g = app.global::<HomeDialogs>();
                            g.set_psn_lookup_busy(false);
                            match res {
                                Ok((id, online_id)) => {
                                    if let Some(svc) = st.service.clone() {
                                        let (id2, name2) = (id.clone(), online_id.clone());
                                        st.handle.spawn(async move {
                                            let _ = svc.save_psn_account(&id2, &name2).await;
                                        });
                                    }
                                    if let Some(cb) = st.psn_lookup_cb.borrow_mut().take() {
                                        cb(id, online_id);
                                    }
                                    st.close_psn_dialog();
                                }
                                Err(err) => {
                                    st.psn_sent.set(false);
                                    st.psn_problem(&err);
                                }
                            }
                        });
                    });
                    return;
                }
                // Normal PSN link ("link")
                if !psn_web::holding_for_wide() {
                    psn_web::close();
                }
                self.psn_bounds_timer.stop();
                g.set_psn_open(false);
                crate::live::say(&tr("PSN hesabı"), &tr("Bağlanıyor…"));
                if let Some(svc) = self.service.clone() {
                    self.handle.spawn(async move {
                        match svc.link_psn(&uri).await {
                            Ok((again, link_id)) => {
                                on_ui(move |_| {
                                    // Linked before: the service says so itself
                                    if !again {
                                        crate::live::say(&tr("PSN hesabı eklendi"), &tr("PS5'lerin birazdan listede görünür."));
                                    }
                                    if psn_web::holding_for_wide() {
                                        psn_web::read_wide_for(link_id);
                                    }
                                });
                            }
                            Err(_) => {
                                on_ui(|_st| {
                                    if psn_web::holding_for_wide() {
                                        psn_web::close();
                                    }
                                });
                            }
                        }
                    });
                }
            }
            WebEvent::WideFinished { sent_ok, error, after_link } => {
                if after_link {
                    if !sent_ok && let Some(svc) = &self.service {
                        svc.emit_wide_link_soft_failed();
                    }
                    return;
                }
                if !g.get_psn_open() || self.psn_sent.get() {
                    return;
                }
                self.psn_sent.set(true);
                self.psn_bounds_timer.stop();
                g.set_psn_open(false);
                if sent_ok {
                    crate::live::say(&tr("Oyun bilgisi"), &tr("Açılıyor…"));
                } else {
                    show_dialog(&app, &tr("Oyun bilgisi açılamadı"), &error);
                }
            }
        }
    }
}

// ------------------------------------------------------------ Public entry points

pub fn open_rename(duid: String, name: String) {
    open_field(FieldEdit::PsnName(duid), &name, "Konsolun adı", "PS5'in adı", "Boş bırakırsan PSN'deki adı geri gelir");
}

pub fn open_lan_name(c: SavedLan) {
    let name = crate::pair::saved_name(&c.file).unwrap_or_else(|| c.name.clone());
    open_field(FieldEdit::LanName(c), &name, "Konsolun adı", "PS5'in adı", "Boş bırakırsan konsolun kendi adı kullanılır");
}

pub fn open_lan_address(c: SavedLan) {
    let host = c.host.clone();
    open_field(
        FieldEdit::LanAddress(c),
        &host,
        "Konsolun IP adresi",
        "192.168.1.20",
        "Konsolda Ayarlar › Ağ › Bağlantı Durumu'nda yazar. Yeniden kaydetmen gerekmez.",
    );
}

fn open_field(edit: FieldEdit, text: &str, title: &str, placeholder: &str, hint: &str) {
    let Some(st) = state() else { return };
    let Some(app) = st.app.upgrade() else { return };
    let g = app.global::<HomeDialogs>();
    g.set_rename_hidden(matches!(edit, FieldEdit::LanAddress(_)) && streamer_mode(&app));
    *st.field_edit.borrow_mut() = Some(edit);
    g.set_rename_title(ss(tr(title)));
    g.set_rename_placeholder(ss(tr(placeholder)));
    g.set_rename_hint(ss(tr(hint)));
    g.set_rename_error(SharedString::new());
    g.set_rename_text(ss(text));
    g.set_rename_open(true);
}

pub fn open_share(friend: String) {
    let Some(st) = state() else { return };
    let Some(app) = st.app.upgrade() else { return };
    *st.share_friend.borrow_mut() = friend.clone();
    st.share_search.borrow_mut().clear();
    let g = app.global::<HomeDialogs>();
    g.set_share_friend(ss(&friend));
    g.set_share_search(SharedString::new());
    st.rebuild_share_rows();
    g.set_share_open(true);
}

pub fn open_group_create() {
    let Some(st) = state() else { return };
    let Some(app) = st.app.upgrade() else { return };
    st.gcreate_picked.borrow_mut().clear();
    let g = app.global::<HomeDialogs>();
    g.set_gcreate_name(SharedString::new());
    st.rebuild_gcreate();
    g.set_gcreate_open(true);
}

pub fn open_group(id: i32) {
    let Some(st) = state() else { return };
    let Some(app) = st.app.upgrade() else { return };
    st.gmanage_id.set(id);
    let g = app.global::<HomeDialogs>();
    g.set_gmanage_mode(SharedString::new());
    g.set_gmanage_open(true);
    st.rebuild_gmanage();
}

pub fn open_invite() {
    let Some(st) = state() else { return };
    let Some(app) = st.app.upgrade() else { return };
    let g = app.global::<HomeDialogs>();
    g.set_invite_accept_text(SharedString::new());
    g.set_invite_accept_valid(false);
    g.set_invite_copied(false);
    st.push_invite();
    g.set_invite_open(true);
    if let Some(svc) = st.service.clone() {
        st.handle.spawn(async move {
            if let Ok(info) = svc.load_invite(false).await {
                on_ui(move |st| st.apply_invite(info));
            }
        });
    }
}

pub fn open_psn_link() {
    let Some(st) = state() else { return };
    st.open_psn_dialog("link", 0, String::new());
}

pub fn open_psn_wide(link_id: i32, display_name: String) {
    let Some(st) = state() else { return };
    st.open_psn_dialog("wide", link_id, display_name);
}

pub fn open_psn_lookup(on_found: impl FnOnce(String, String) + 'static) {
    let Some(st) = state() else { return };
    *st.psn_lookup_cb.borrow_mut() = Some(Box::new(on_found));
    st.open_psn_dialog("lookup", 0, String::new());
}

/// Refreshes any currently open home dialog when `PlatformService` updates account/groups/messages.
pub fn refresh_live() {
    let Some(st) = state() else { return };
    let Some(app) = st.app.upgrade() else { return };
    let g = app.global::<HomeDialogs>();
    if g.get_share_open() {
        st.rebuild_share_rows();
    }
    if g.get_gmanage_open() {
        st.rebuild_gmanage();
    }
    if g.get_gcreate_open() {
        st.rebuild_gcreate();
    }
    if g.get_invite_open() {
        st.push_invite();
    }
}

// ------------------------------------------------------------ Pure logic helpers

pub fn parse_custom_minutes(text: &str, hours: bool) -> Option<i32> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace(',', ".");
    let n: f64 = normalized.parse().ok()?;
    if !n.is_finite() {
        return None;
    }
    let mins = (if hours { n * 60.0 } else { n }).round() as i32;
    (5..=1440).contains(&mins).then_some(mins)
}

pub fn parse_hours_range(s: &str) -> Option<(i32, i32)> {
    let (a, b) = s.trim().split_once('-')?;
    let start: i32 = a.parse().ok()?;
    let end: i32 = b.parse().ok()?;
    if (0..=23).contains(&start) && (1..=24).contains(&end) {
        Some((start, end))
    } else {
        None
    }
}

/// Sharing 2.0 rule summary line (`OvioraHome.qml::ruleSummary`), translated via `i18n`.
pub fn rule_summary_from_json(rule: Option<&Value>) -> String {
    let mut parts = Vec::new();
    let limit = rule.map(|r| val_i64(r.get("limit_min"))).unwrap_or(0);
    if limit > 0 {
        parts.push(tr_args("Süre: %1", &[&duration_text_i18n(limit)]));
    } else {
        parts.push(tr("Süre: sınırsız"));
    }
    let ask_first = rule.is_some_and(|r| val_bool(r.get("ask_first"), false));
    parts.push(tr(if ask_first { "önce sana sorulur" } else { "sorulmadan bağlanır" }));

    let title_names: Vec<String> = rule
        .and_then(|r| r.get("titles"))
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|t| val_str(t.get("name"))).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    if !title_names.is_empty() {
        parts.push(tr_args("yalnız %1", &[&title_names.join(", ")]));
    } else {
        parts.push(tr("tüm oyunlar"));
    }

    let hours_raw = rule.map(|r| val_str(r.get("hours"))).unwrap_or_default();
    let hm = parse_hours_range(&hours_raw);
    let d_raw = rule.map(|r| val_i64(r.get("days")) as i32).unwrap_or(0);
    let d = if d_raw > 0 { d_raw } else { 127 };
    if hm.is_some() || d != 127 {
        let names = [tr("Pzt"), tr("Sal"), tr("Çar"), tr("Per"), tr("Cum"), tr("Cmt"), tr("Paz")];
        let day_text = if d == 127 {
            String::new()
        } else if d == 31 {
            tr("hafta içi")
        } else if d == 96 {
            tr("hafta sonu")
        } else {
            names
                .iter()
                .enumerate()
                .filter(|(i, _)| (d & (1 << i)) != 0)
                .map(|(_, n)| n.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let hour_text = match hm {
            Some((s, e)) => format!("{s:02}:00–{:02}:00", e % 24),
            None => String::new(),
        };
        let combined = format!("{day_text} {hour_text}").trim().to_string();
        if !combined.is_empty() {
            parts.push(combined);
        }
    }
    if rule.is_some_and(|r| val_bool(r.get("rest_on_end"), false)) {
        parts.push(tr("çıkınca dinlenmeye alınır"));
    }
    parts.join(" · ")
}

fn show_dialog(app: &AppWindow, title: &str, text: &str) {
    let live = app.global::<Live>();
    live.set_dialog_title(ss(tr(title)));
    live.set_dialog_text(ss(tr(text)));
    live.set_dialog_confirm(SharedString::new());
    live.set_dialog_open(true);
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(windows)]
fn copy_to_clipboard(text: &str) {
    use std::ffi::c_void;
    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd: *mut c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(fmt: u32, hmem: *mut c_void) -> *mut c_void;
        fn CloseClipboard() -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(hmem: *mut c_void) -> i32;
        fn GlobalFree(hmem: *mut c_void) -> *mut c_void;
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * 2;
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return;
        }
        let _ = EmptyClipboard();
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if !hmem.is_null() {
            let dst = GlobalLock(hmem) as *mut u16;
            if !dst.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
                let _ = GlobalUnlock(hmem);
                if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                    let _ = GlobalFree(hmem);
                }
            } else {
                let _ = GlobalFree(hmem);
            }
        }
        let _ = CloseClipboard();
    }
}

#[cfg(not(windows))]
fn copy_to_clipboard(_text: &str) {}

// ------------------------------------------------------------ --ana-ekran-shots (read-only UI verification)

fn start_ana_ekran_shots(app: &AppWindow, prefix: String) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::HWND;

    let capture = move |app: &AppWindow, name: &str| {
        let hwnd = match app.window().window_handle().window_handle() {
            Ok(h) => match h.as_raw() {
                RawWindowHandle::Win32(w) => w.hwnd.get() as HWND,
                _ => return,
            },
            Err(_) => return,
        };
        let path = PathBuf::from(format!("{prefix}{name}.png"));
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Some(img) = crate::shot::capture(hwnd) {
            let _ = crate::shot::save_png(&img, &path);
        }
    };

    let steps: Vec<(&'static str, Box<dyn Fn(&AppWindow)>)> = vec![
        ("home", Box::new(|_| {})),
        ("menu", Box::new(|app| app.global::<Live>().invoke_open_menu("0".into(), 700.0, 300.0))),
        ("pair-console", Box::new(|app| {
            app.global::<Live>().set_menu_open(false);
            crate::pair::open(None);
        })),
        ("pair-account", Box::new(|app| app.global::<crate::Diyalog>().set_pair_step(crate::pair::STEP_ACCOUNT))),
        ("pair-code", Box::new(|app| {
            let d = app.global::<crate::Diyalog>();
            d.set_pair_console(ss("Salon PS5"));
            d.set_pair_step(crate::pair::STEP_CODE);
            d.invoke_pair_code_edited("12 34 5".into());
        })),
        ("pair-code-error", Box::new(|app| {
            let d = app.global::<crate::Diyalog>();
            d.invoke_pair_go(crate::pair::STEP_CODE);
            d.set_pair_status(ss(tr("Konsol kaydı tamamlayamadı. Konsolda \"Cihazı Eşleştir\"i yeniden aç ve çıkan yeni kodu gir.")));
            d.set_pair_error(true);
        })),
        ("pair-login", Box::new(|app| app.global::<crate::Diyalog>().invoke_pair_go(crate::pair::STEP_LOGIN))),
        ("pair-done", Box::new(|app| {
            let d = app.global::<crate::Diyalog>();
            d.set_pair_error(false);
            d.set_pair_step(crate::pair::STEP_DONE);
        })),
        ("pair-by-hand", Box::new(|app| {
            let d = app.global::<crate::Diyalog>();
            d.set_pair_step(crate::pair::STEP_CONSOLE);
            d.set_pair_manual(true);
        })),
        ("psn-preparing", Box::new(|app| {
            app.global::<crate::Diyalog>().invoke_pair_close();
            let g = app.global::<HomeDialogs>();
            g.set_psn_mode(ss("link"));
            g.set_psn_title(ss(tr("PSN hesabı ekle")));
            g.set_psn_subtitle(ss(tr("Sony'nin giriş sayfası; giriş bitince hesabın kendiliğinden bağlanır")));
            g.set_psn_failed(false);
            g.set_psn_preparing(true);
            g.set_psn_open(true);
        })),
        ("psn-failed", Box::new(|app| {
            let g = app.global::<HomeDialogs>();
            g.set_psn_preparing(false);
            g.set_psn_error(ss(tr("Giriş sayfası hazırlanamadı. İnternet bağlantını kontrol edip yeniden dene.")));
            g.set_psn_failed(true);
        })),
        ("rename", Box::new(|app| {
            let g = app.global::<HomeDialogs>();
            g.set_psn_open(false);
            g.set_rename_title(ss(tr("Konsolun adı")));
            g.set_rename_hint(ss(tr("Boş bırakırsan PSN'deki adı geri gelir")));
            g.set_rename_text(ss("Salon PS5"));
            g.set_rename_open(true);
        })),
        ("share-consoles", Box::new(|app| {
            let g = app.global::<HomeDialogs>();
            g.set_rename_open(false);
            g.set_share_friend(ss("ayse"));
            g.set_share_many(false);
            let sample_rule = serde_json::json!({
                "limit_min": 90,
                "ask_first": true,
                "hours": "19-23",
                "days": 31,
                "rest_on_end": true,
                "titles": [{"id": "PPSA01342", "name": "Spider-Man 2"}]
            });
            g.set_share_rows(model(vec![
                ShareConsoleRow {
                    duid: ss("test-1"),
                    name: ss("Salon PS5"),
                    psn: ss("PSN 1"),
                    head: ss(format!("Salon PS5 · {}", tr_args("%1 PSN hesabı", &["2"]))),
                    sub: true,
                    shared: true,
                    rule_summary: ss(rule_summary_from_json(Some(&sample_rule))),
                },
                ShareConsoleRow {
                    duid: ss("test-1b"),
                    name: ss("Salon PS5"),
                    psn: ss("kardesim_ps"),
                    head: SharedString::new(),
                    sub: true,
                    shared: false,
                    rule_summary: SharedString::new(),
                },
                ShareConsoleRow {
                    duid: ss("test-2"),
                    name: ss("Oda PS5"),
                    psn: ss("PSN 1"),
                    head: SharedString::new(),
                    sub: false,
                    shared: false,
                    rule_summary: SharedString::new(),
                },
            ]));
            g.set_share_open(true);
        })),
        ("share-rules", Box::new(|app| {
            let g = app.global::<HomeDialogs>();
            g.set_share_open(false);
            if let Some(st) = state() {
                let sample = serde_json::json!({
                    "limit_min": 90,
                    "ask_first": true,
                    "hours": "19-23",
                    "days": 31,
                    "rest_on_end": true,
                    "titles": [
                        {"id": "PPSA01342", "name": "Marvel's Spider-Man 2"},
                        {"id": "PPSA03420", "name": "GTA V"}
                    ]
                });
                st.open_rules("test-ps5".into(), "Salon PS5".into(), "ayse".into(), Some(&sample));
            }
        })),
        ("group-create", Box::new(|app| {
            let g = app.global::<HomeDialogs>();
            g.set_rules_open(false);
            g.set_gcreate_name(ss("Hafta sonu"));
            g.set_gcreate_max(20);
            g.set_gcreate_picked_count(2);
            g.set_gcreate_friends(model(vec![
                GroupPickRow { name: ss("ayse"), presence: ss(tr("Çevrimiçi")), picked: true },
                GroupPickRow { name: ss("mehmet"), presence: ss(tr("Kendi PS5'inde oynuyor")), picked: true },
                GroupPickRow { name: ss("can"), presence: ss(tr("Çevrimdışı")), picked: false },
            ]));
            g.set_gcreate_open(true);
        })),
        ("group-manage", Box::new(|app| {
            let g = app.global::<HomeDialogs>();
            g.set_gcreate_open(false);
            g.set_gmanage_id(-1);
            g.set_gmanage_name(ss("Hafta sonu"));
            g.set_gmanage_subtitle(ss(format!("{} · {}", tr("Grubu sen yönetiyorsun"), tr_args("%1/%2 kişi", &["3", "20"]))));
            g.set_gmanage_mine(true);
            g.set_gmanage_full(false);
            g.set_gmanage_mode(SharedString::new());
            g.set_gmanage_unread(2);
            g.set_gmanage_members(model(vec![
                GroupMemberRow {
                    name: ss("tuna"),
                    display_name: ss(tr_args("%1 (sen)", &["tuna"])),
                    initials: ss("TU"),
                    online: true,
                    playing: false,
                    presence: ss(tr("Çevrimiçi")),
                    owner: true,
                    me: true,
                    can_remove: false,
                },
                GroupMemberRow {
                    name: ss("ayse"),
                    display_name: ss("ayse"),
                    initials: ss("AY"),
                    online: true,
                    playing: true,
                    presence: ss(tr_args("Kendi PS5'inde oynuyor: %1", &["Astro Bot"])),
                    owner: false,
                    me: false,
                    can_remove: true,
                },
                GroupMemberRow {
                    name: ss("can"),
                    display_name: ss("can"),
                    initials: ss("CA"),
                    online: false,
                    playing: false,
                    presence: ss(tr("Çevrimdışı")),
                    owner: false,
                    me: false,
                    can_remove: true,
                },
            ]));
            g.set_gmanage_open(true);
        })),
        ("invite", Box::new(|app| {
            let g = app.global::<HomeDialogs>();
            g.set_gmanage_open(false);
            let url = "https://oviora.tr/davet/OVRA2026";
            g.set_invite_streamer(false);
            g.set_invite_approve(false);
            g.set_invite_code(ss("OVRA2026"));
            g.set_invite_link(ss(url));
            g.set_invite_uses(3);
            g.set_invite_qr(crate::qr::render_image(url));
            g.set_invite_copied(false);
            g.set_invite_accept_text(SharedString::new());
            g.set_invite_accept_valid(false);
            g.set_invite_open(true);
        })),
        ("psn-link", Box::new(|app| {
            let g = app.global::<HomeDialogs>();
            g.set_invite_open(false);
            g.set_psn_mode(ss("link"));
            g.set_psn_title(ss(tr("PSN hesabını bağla")));
            g.set_psn_subtitle(ss(tr("Sony'nin giriş sayfası; giriş bitince hesabın kendiliğinden bağlanır")));
            g.set_psn_web_state(ss("idle"));
            g.set_psn_failed(false);
            g.set_psn_error(SharedString::new());
            g.set_psn_open(true);
        })),
        ("pair-edit", Box::new(|app| {
            app.global::<HomeDialogs>().set_psn_open(false);
            crate::pair::open_edit_preview("Salon PS5", "192.168.1.20", "AQIDBAUGBwg=");
        })),
        ("code", Box::new(|_| crate::pair::open_code_preview(false))),
        ("code-refused", Box::new(|_| crate::pair::open_code_preview(true))),
        ("settings-stream", Box::new(|app| {
            app.global::<crate::Diyalog>().set_pair_open(false);
            app.invoke_open_settings(ss("stream"));
        })),
        ("home-streamer", Box::new(|app| {
            app.set_page("home".into());
            app.global::<Prefs>().invoke_set_bool("streamerMode".into(), true);
        })),
        ("account-menu", Box::new(|app| {
            app.global::<Prefs>().invoke_set_bool("streamerMode".into(), false);
            app.global::<Live>().invoke_open_menu("account".into(), 900.0, 60.0);
        })),
        ("account", Box::new(|app| {
            app.global::<Live>().set_menu_open(false);
            app.invoke_open_settings(ss("account"));
        })),
        ("crop", Box::new(crate::profile::preview)),
        ("password", Box::new(|app| {
            let p = app.global::<crate::Profil>();
            p.set_crop_open(false);
            p.invoke_open_password();
        })),
        ("password-refused", Box::new(|app| {
            let p = app.global::<crate::Profil>();
            p.set_password_field(1);
            p.set_password_problem(ss(tr("Şu anki şifren yanlış.")));
        })),
        ("psn-live", Box::new(|app| {
            app.global::<crate::Profil>().set_password_open(false);
            app.set_page("home".into());
            open_psn_lookup(|_, _| {})
        })),
    ];
    let mut t = 1800u64;
    for (name, step) in steps {
        let w = app.as_weak();
        slint::Timer::single_shot(Duration::from_millis(t), move || {
            if let Some(app) = w.upgrade() {
                step(&app);
            }
        });
        let w = app.as_weak();
        let cap = capture.clone();
        slint::Timer::single_shot(Duration::from_millis(t + 550), move || {
            if let Some(app) = w.upgrade() {
                cap(&app, name);
            }
        });
        t += 1100;
    }
    // Sony's page has a few seconds to come up
    let w = app.as_weak();
    slint::Timer::single_shot(Duration::from_millis(t + 9000), move || {
        if let Some(app) = w.upgrade() {
            let g = app.global::<HomeDialogs>();
            eprintln!("psn-live: state {} failed {}", g.get_psn_web_state(), g.get_psn_failed());
            g.invoke_psn_close();
        }
        slint::Timer::single_shot(Duration::from_millis(500), || {
            let _ = slint::quit_event_loop();
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn custom_minutes_parsing() {
        assert_eq!(parse_custom_minutes("45", false), Some(45));
        assert_eq!(parse_custom_minutes("1,5", true), Some(90));
        assert_eq!(parse_custom_minutes("24", true), Some(1440));
        assert_eq!(parse_custom_minutes("4", false), None);
        assert_eq!(parse_custom_minutes("25", true), None);
        assert_eq!(parse_custom_minutes("", false), None);
    }

    #[test]
    fn rule_summary_formats_all_fields() {
        assert_eq!(
            rule_summary_from_json(None),
            "Süre: sınırsız · sorulmadan bağlanır · tüm oyunlar"
        );
        let r = json!({
            "limit_min": 90,
            "ask_first": true,
            "titles": [{"id": "PPSA1", "name": "Spider-Man 2"}],
            "hours": "19-23",
            "days": 31,
            "rest_on_end": true
        });
        assert_eq!(
            rule_summary_from_json(Some(&r)),
            "Süre: 1 sa 30 dk · önce sana sorulur · yalnız Spider-Man 2 · hafta içi 19:00–23:00 · çıkınca dinlenmeye alınır"
        );
    }
}
