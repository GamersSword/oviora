// diyalog: the conversation page (ui/chat.slint, ChatView.qml) over the platform service live.rs runs:
// open_chat / open_group_chat make it the open conversation (the service marks it read and tells the
// server), conversation() is the list, send_message / send_group_message send. The view follows the service by
// a light poll while open (no hook in live.rs's event handler needed).
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use oviora_platform::messaging::{DeliveryStatus, typing_key};
use oviora_platform::service::{ChatMessage, PlatformService};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::{AppWindow, ChatRow, Sohbet};

struct Ctx {
    app: slint::Weak<AppWindow>,
    handle: tokio::runtime::Handle,
    service: Option<PlatformService>,
    peer: RefCell<String>,
    group: Cell<i32>,
    /// The page the chat was opened from ("home", "settings"), restored on close
    back: RefCell<String>,
    last: RefCell<String>,
    timer: slint::Timer,
}

thread_local! {
    static CTX: RefCell<Option<Rc<Ctx>>> = const { RefCell::new(None) };
}

fn ctx() -> Option<Rc<Ctx>> {
    CTX.with(|c| c.borrow().clone())
}

/// Binds the page (main.rs, once)
pub fn init(app: &AppWindow, handle: tokio::runtime::Handle, service: Option<PlatformService>) {
    let c = Rc::new(Ctx {
        app: app.as_weak(),
        handle,
        service,
        peer: RefCell::new(String::new()),
        group: Cell::new(0),
        back: RefCell::new("home".into()),
        last: RefCell::new(String::new()),
        timer: slint::Timer::default(),
    });
    CTX.with(|x| *x.borrow_mut() = Some(c));
    let s = app.global::<Sohbet>();
    s.on_send(|text| send(text.to_string()));
    s.on_resend(|id| {
        let Some(c) = ctx() else { return };
        let Some(svc) = &c.service else { return };
        let text = svc
            .conversation(&c.peer.borrow(), c.group.get())
            .into_iter()
            .find(|m| m.message.id == i64::from(id))
            .map(|m| m.message.text);
        if let Some(text) = text {
            send_text(&c, text);
        }
    });
    s.on_close(close);
    // The user types: msg_typing (rate-limited in the service); trust: "Kodlar aynı, güven"
    s.on_typed(|| {
        let Some(c) = ctx() else { return };
        if let Some(svc) = c.service.clone() {
            c.handle.spawn(async move { svc.typing().await });
        }
    });
    s.on_trust(|| {
        let Some(c) = ctx() else { return };
        if let Some(svc) = &c.service {
            svc.confirm_keys(&c.peer.borrow());
        }
    });
}

/// Opens the conversation with a friend
pub fn open_peer(name: &str) {
    open(name.to_string(), 0);
}

/// Opens a group's conversation
pub fn open_group(id: i32) {
    open(String::new(), id);
}

fn open(peer: String, group: i32) {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    let Some(svc) = c.service.clone() else { return };
    if group != 0 {
        svc.open_group_chat(group);
    } else {
        svc.open_chat(&peer);
    }
    let snap = svc.snapshot();
    let (title, subtitle) = if group != 0 {
        let g = snap.groups.as_ref().and_then(|g| g.groups.iter().find(|e| e.id == group));
        let name = g.map(|g| g.name.clone()).unwrap_or_else(|| "Grup".into());
        let members = g.map(|g| g.members.len()).unwrap_or(0);
        (name, if members > 0 { format!("{members} üye") } else { String::new() })
    } else {
        (peer.clone(), String::new())
    };
    *c.peer.borrow_mut() = peer;
    c.group.set(group);
    c.last.borrow_mut().clear();
    let page = app.get_page().to_string();
    if page != "chat" {
        *c.back.borrow_mut() = page;
    }
    let s = app.global::<Sohbet>();
    s.set_initials(initials(&title).into());
    s.set_title(title.into());
    s.set_subtitle(subtitle.into());
    s.set_group(group != 0);
    s.set_show_code(false);
    let code = if group == 0 { svc.safety_code(&c.peer.borrow()) } else { None };
    s.set_safety_code(code.unwrap_or_default().into());
    s.set_draft(SharedString::new());
    s.set_open(true);
    app.set_page("chat".into());
    refresh(&c);
    let svc2 = svc.clone();
    c.handle.spawn(async move { svc2.fetch_messages().await });
    c.timer.start(slint::TimerMode::Repeated, Duration::from_millis(400), || {
        if let Some(c) = ctx() {
            refresh(&c);
        }
    });
}

fn close() {
    let Some(c) = ctx() else { return };
    c.timer.stop();
    if let Some(svc) = &c.service {
        svc.close_chat();
    }
    if let Some(app) = c.app.upgrade() {
        app.global::<Sohbet>().set_open(false);
        if app.get_page() == "chat" {
            app.set_page(c.back.borrow().as_str().into());
        }
    }
}

/// ChatView.qml's limit for one message
const MAX_CHARS: usize = 2000;

fn send(text: String) {
    let Some(c) = ctx() else { return };
    if text.trim().is_empty() {
        return;
    }
    let text: String = text.trim_end().chars().take(MAX_CHARS).collect();
    if let Some(app) = c.app.upgrade() {
        app.global::<Sohbet>().set_draft(SharedString::new());
    }
    if let Some(svc) = c.service.clone() {
        c.handle.spawn(async move { svc.stop_typing().await });
    }
    send_text(&c, text);
}

fn send_text(c: &Ctx, text: String) {
    let Some(svc) = c.service.clone() else { return };
    let (peer, group) = (c.peer.borrow().clone(), c.group.get());
    // Failures arrive as the message's failed state (and PlatformEvent::MessageFailed)
    c.handle.spawn(async move {
        let _ = if group != 0 { svc.send_group_message(group, &text).await } else { svc.send_message(&peer, &text).await };
    });
}

/// Rebuilds the rows when the conversation (or who is typing) changed
fn refresh(c: &Ctx) {
    let Some(app) = c.app.upgrade() else { return };
    let Some(svc) = &c.service else { return };
    if app.get_page() != "chat" {
        // Left by another way (Esc, the menu): the conversation is no longer open
        close();
        return;
    }
    let (peer, group) = (c.peer.borrow().clone(), c.group.get());
    let list = svc.conversation(&peer, group);
    let snap = svc.snapshot();
    let typing: Vec<String> = if group != 0 {
        let prefix = format!("#{group}|");
        snap.messages.typing.iter().filter_map(|k| k.strip_prefix(&prefix).map(str::to_string)).collect()
    } else if snap.messages.typing.contains(&typing_key(0, &peer)) {
        vec![peer.clone()]
    } else {
        Vec::new()
    };
    let sig = format!(
        "{}|{}|{:?}|{}",
        snap.messages.ready,
        typing.join(","),
        list.iter().map(|m| (m.message.id, m.message.failed, status_word(m))).collect::<Vec<_>>(),
        list.len()
    );
    if *c.last.borrow() == sig {
        return;
    }
    *c.last.borrow_mut() = sig;
    let s = app.global::<Sohbet>();
    s.set_ready(snap.messages.ready);
    s.set_typing(
        match typing.len() {
            0 => String::new(),
            1 => format!("{} yazıyor…", typing[0]),
            n => format!("{n} kişi yazıyor…"),
        }
        .into(),
    );
    s.set_rows(ModelRc::new(VecModel::from(rows(&list, group != 0))));
    s.set_tail(s.get_tail() + 1);
}

fn status_word(m: &ChatMessage) -> (&'static str, String) {
    if m.message.failed {
        return ("failed", String::new());
    }
    match m.status {
        Some(DeliveryStatus::Failed) => ("failed", String::new()),
        Some(DeliveryStatus::Sending) => ("sending", String::new()),
        Some(DeliveryStatus::Sent) => ("sent", String::new()),
        Some(DeliveryStatus::Read) => ("read", String::new()),
        Some(DeliveryStatus::SeenBy { seen, total }) => {
            if total > 0 && seen >= total {
                ("read", String::new())
            } else {
                ("sent", if seen > 0 { format!("{seen}/{total}") } else { String::new() })
            }
        }
        None => ("", String::new()),
    }
}

fn rows(list: &[ChatMessage], group: bool) -> Vec<ChatRow> {
    let today = day_of(now_ms());
    let mut out = Vec::with_capacity(list.len() + 4);
    let mut last_day = i64::MIN;
    let mut last_sender = String::new();
    for m in list {
        let at = ms(m.message.at);
        let day = day_of(at);
        if day != last_day {
            last_day = day;
            last_sender.clear();
            let text = if day == today {
                "Bugün".to_string()
            } else if day == today - 1 {
                "Dün".to_string()
            } else {
                let (y, mo, d, _, _) = local_time(at);
                let (ty, ..) = local_time(now_ms());
                let month = MONTHS[(mo as usize).clamp(1, 12) - 1];
                if y == ty { format!("{d} {month}") } else { format!("{d} {month} {y}") }
            };
            out.push(ChatRow { kind: "day".into(), text: text.into(), ..Default::default() });
        }
        let (_, _, _, h, mi) = local_time(at);
        let (status, seen) = if m.message.mine { status_word(m) } else { ("", String::new()) };
        let sender = if group && !m.message.mine && m.message.peer != last_sender { m.message.peer.clone() } else { String::new() };
        last_sender = if m.message.mine { String::new() } else { m.message.peer.clone() };
        out.push(ChatRow {
            kind: "msg".into(),
            id: m.message.id as i32,
            mine: m.message.mine,
            sender: sender.into(),
            text: m.message.text.clone().into(),
            time: format!("{h:02}:{mi:02}").into(),
            status: status.into(),
            seen: seen.into(),
        });
    }
    out
}

const MONTHS: [&str; 12] = ["Ocak", "Şubat", "Mart", "Nisan", "Mayıs", "Haziran", "Temmuz", "Ağustos", "Eylül", "Ekim", "Kasım", "Aralık"];

/// Times may come in seconds or milliseconds
fn ms(t: i64) -> i64 {
    if t > 0 && t < 100_000_000_000 { t * 1000 } else { t }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// A local calendar day number (for "Bugün" / "Dün")
fn day_of(at: i64) -> i64 {
    let (y, m, d, _, _) = local_time(at);
    // Days since 1970 of the local date (Howard Hinnant's days_from_civil)
    let y = if m <= 2 { i64::from(y) - 1 } else { i64::from(y) };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { i64::from(m) - 3 } else { i64::from(m) + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// Local time of a Unix time in milliseconds: (year, month, day, hour, minute)
fn local_time(ms: i64) -> (i32, u32, u32, u32, u32) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
        let t = (ms.max(0) as u64) * 10_000 + 116_444_736_000_000_000;
        let ft = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
        // SAFETY: plain out-structs for two Win32 conversions
        let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
        let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe {
            if FileTimeToSystemTime(&ft, &mut utc) != 0 && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0 {
                return (local.wYear as i32, local.wMonth as u32, local.wDay as u32, local.wHour as u32, local.wMinute as u32);
            }
        }
    }
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Days to civil date (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = (yoe + era * 400 + i64::from(m <= 2)) as i32;
    (y, m, d, (rem / 3600) as u32, ((rem % 3600) / 60) as u32)
}

/// Two letters for the circle, upper-cased the Turkish way (i -> İ)
fn initials(name: &str) -> String {
    let up = |c: char| if c == 'i' { "İ".to_string() } else { c.to_uppercase().collect() };
    let words: Vec<&str> = name.split_whitespace().collect();
    let mut out = String::new();
    match words.as_slice() {
        [] => {}
        [one] => one.chars().take(2).for_each(|c| out.push_str(&up(c))),
        [a, .., b] => {
            a.chars().take(1).for_each(|c| out.push_str(&up(c)));
            b.chars().take(1).for_each(|c| out.push_str(&up(c)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_turkish() {
        assert_eq!(initials("irem"), "İR");
        assert_eq!(initials("Salon Grubu"), "SG");
    }

    #[test]
    fn seconds_or_ms() {
        assert_eq!(ms(1_700_000_000), 1_700_000_000_000);
        assert_eq!(ms(1_700_000_000_000), 1_700_000_000_000);
    }
}
