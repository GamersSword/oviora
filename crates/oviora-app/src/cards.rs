//! The cards over whatever is open (Qt: Main.qml's askCard, gameWarning, messageToast, cantDisplayCard, fgHint and
//! mouseAimHint; ui/cards.slint), and the end of a stream the server closed. The platform's events are drained by
//! stream_page.rs's timer, on the UI thread. `--card-test` shows the cards with samples; nothing is sent then.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use oviora_platform::service::SessionStatus;
use oviora_platform::{PlatformEvent, PlatformService};
use serde_json::{Map, Value};
use slint::ComponentHandle;
use tokio::sync::broadcast::{Receiver, error::TryRecvError};

use crate::applying::Say;
use crate::i18n::{tr, tr_args};
use crate::{AppWindow, EngineStatsLite, Kartlar, StreamMenuState};

const TOAST: Duration = Duration::from_secs(8);
/// "Ekran görüntüsü alındı", and how long a picture may take to reach the disk
const SHOT_FOR: Duration = Duration::from_millis(3500);
const SHOT_WAIT: Duration = Duration::from_secs(5);
const AIM_HINT: Duration = Duration::from_millis(3200);
/// The frame generation hint: this long into the stream, for this long, once ever
const FG_AFTER: Duration = Duration::from_secs(8);
const FG_FOR: Duration = Duration::from_secs(9);

/// A screenshot that is being written; `elsewhere`: not to the chosen folder
struct Shot {
    path: std::path::PathBuf,
    elsewhere: bool,
    since: Instant,
}

/// A message the word about a screenshot stands in front of
struct Held {
    title: slint::SharedString,
    text: slint::SharedString,
    peer: Option<Peer>,
    left: Duration,
}

/// Who a click on the message toast answers
#[derive(Clone)]
enum Peer {
    Friend(String),
    Group(i32),
}

struct Cards {
    service: Option<PlatformService>,
    rt: tokio::runtime::Handle,
    events: Option<Receiver<PlatformEvent>>,
    test: bool,
    asks_dirty: bool,
    session: Option<SessionStatus>,
    toast_since: Option<Instant>,
    toast_for: Duration,
    shot: Option<Shot>,
    held: Option<Held>,
    toast_peer: Option<Peer>,
    aim_captured: bool,
    aim_since: Option<Instant>,
    fg_wanted_since: Option<Instant>,
    fg_since: Option<Instant>,
}

thread_local! {
    static CARDS: RefCell<Option<Cards>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Cards) -> R) -> Option<R> {
    CARDS.with(|c| c.borrow_mut().as_mut().map(f))
}

/// A short notice over the picture, in the message card's place
pub fn note(app: &AppWindow, title: &str, body: &str) {
    with(|c| c.toast(app, &tr(title), &tr(body), None));
}

/// A screenshot was asked for: the card comes when the file is there
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
pub fn shot(path: std::path::PathBuf, elsewhere: bool) {
    with(|c| c.shot = Some(Shot { path, elsewhere, since: Instant::now() }));
}

pub fn init(app: &AppWindow, service: Option<PlatformService>, rt: tokio::runtime::Handle) {
    let events = service.as_ref().map(|s| s.subscribe());
    let test = std::env::args().any(|a| a == "--card-test");
    CARDS.with(|c| {
        *c.borrow_mut() = Some(Cards {
            service,
            rt,
            events,
            test,
            asks_dirty: true,
            session: None,
            toast_since: None,
            toast_for: TOAST,
            shot: None,
            held: None,
            toast_peer: None,
            aim_captured: false,
            aim_since: None,
            fg_wanted_since: None,
            fg_since: None,
        })
    });
    let g = app.global::<Kartlar>();
    let weak = app.as_weak();
    g.on_answer(move |ok, minutes| {
        // The sample goes with the click; a real one with the ask's own event
        if test && let Some(app) = weak.upgrade() {
            app.global::<Kartlar>().set_ask_shown(false);
        }
        answer(ok, minutes);
    });
    let weak = app.as_weak();
    g.on_toast_clicked(move || {
        let Some(app) = weak.upgrade() else { return };
        app.global::<Kartlar>().set_toast_shown(false);
        let peer = with(|c| {
            c.toast_since = None;
            c.toast_peer.take()
        });
        match peer.flatten() {
            Some(Peer::Friend(name)) => crate::chat::open_peer(&name),
            Some(Peer::Group(id)) => crate::chat::open_group(id),
            None => {}
        }
    });
    if test {
        samples(app);
    }
}

fn answer(ok: bool, minutes: i32) {
    with(|c| {
        if c.test {
            return;
        }
        let Some(svc) = c.service.clone() else { return };
        // The card goes with the ask's own event; a failure comes back as the service's message
        c.rt.spawn(async move {
            if let Err(e) = svc.answer_ask(0, ok, minutes).await {
                eprintln!("ask: {e}");
            }
        });
    });
}

/// Changed settings being built, and what became of them
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
pub fn work(app: &AppWindow, say: Say) {
    let g = app.global::<Kartlar>();
    let (title, line, state) = match say {
        // The words stay while the pill fades
        Say::Nothing => {
            if g.get_work_shown() {
                g.set_work_shown(false);
            }
            return;
        }
        Say::FgOn => ("Kare üretimi etkinleştiriliyor…", tr("İlk seferinde yarım dakikayı bulabilir"), 0),
        Say::Changing => ("Ayar uygulanıyor…", String::new(), 0),
        Say::FgReady(n) => ("Kare üretimi açıldı", format!("{n}X"), 1),
        Say::Applied => ("Ayar uygulandı", String::new(), 1),
        Say::Refused => ("Ayar uygulanamadı", tr("Önceki ayar geri yüklendi"), 2),
        Say::FgFailed => ("Kare üretimi açılamadı", tr("Önceki ayar geri yüklendi"), 2),
    };
    let title = tr(title);
    if !g.get_work_shown() || g.get_work_title() != title.as_str() {
        g.set_work_title(title.into());
        g.set_work_line(line.into());
        g.set_work_state(state);
        g.set_work_shown(true);
    }
}

/// Every 100 ms; `shows`: the picture is on screen, `stats`: of that picture.
pub fn tick(app: &AppWindow, shows: bool, stats: Option<&EngineStatsLite>, internet: bool) {
    let on_stream = app.get_page() == "stream";
    let kicked = with(|c| {
        if c.test {
            return None;
        }
        let kicked = c.drain(app, on_stream);
        c.show(app, shows, stats, internet);
        kicked
    });
    // Outside the borrow: leaving the page may come back here
    if let Some(Some(rest)) = kicked {
        end_stream(on_stream, rest);
    }
}

/// The server ended the lease: with the owner's rest rule the PS5 goes to rest, and the stream ends with it.
fn end_stream(on_stream: bool, rest: bool) {
    #[cfg(feature = "engine")]
    if rest && crate::stream::active() {
        crate::stream::goto_bed();
        return;
    }
    let _ = rest;
    if on_stream {
        crate::stream_page::leave();
    }
}

impl Cards {
    /// What the service reported since the last tick; `Some(rest)`: the stream is over.
    fn drain(&mut self, app: &AppWindow, on_stream: bool) -> Option<bool> {
        let mut kicked = None;
        while let Some(rx) = self.events.as_mut() {
            match rx.try_recv() {
                Ok(PlatformEvent::PendingAsksChanged | PlatformEvent::SignedIn { .. } | PlatformEvent::SignedOut { .. }) => {
                    self.asks_dirty = true
                }
                Ok(PlatformEvent::SessionChanged(s)) => self.session = Some(s),
                Ok(PlatformEvent::SessionKicked { rest, .. }) => {
                    self.session = None;
                    kicked = Some(rest);
                }
                Ok(PlatformEvent::IncomingMessage { from, preview, group, group_name }) if on_stream => {
                    let title = if group != 0 { format!("{group_name} · {from}") } else { from.clone() };
                    self.toast(app, &title, &preview, Some(if group != 0 { Peer::Group(group) } else { Peer::Friend(from) }));
                }
                // "Süre azalıyor" and the like: live.rs's dialog shows on the home page only
                // A friend's request, a shared PS5…: the page's own notice is not seen over the game
                Ok(PlatformEvent::Notification { notification: n, announce: true }) if on_stream => {
                    self.toast(app, &tr(&n.title), &tr(&n.text), None)
                }
                Ok(PlatformEvent::Message { title, text: t }) if on_stream => self.toast(app, &tr(&title), &tr(&t), None),
                Ok(_) => {}
                Err(TryRecvError::Lagged(_)) => self.asks_dirty = true,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Closed) => self.events = None,
            }
        }
        kicked
    }

    fn toast(&mut self, app: &AppWindow, title: &str, body: &str, peer: Option<Peer>) {
        let g = app.global::<Kartlar>();
        g.set_toast_title(title.into());
        g.set_toast_text(one_line(body).into());
        g.set_toast_chat(peer.is_some());
        g.set_toast_shown(true);
        g.set_toast_small(false);
        self.toast_peer = peer;
        self.toast_since = Some(Instant::now());
        self.toast_for = TOAST;
        self.held = None;
    }

    fn follow_shot(&mut self, app: &AppWindow, now: Instant) {
        let Some(s) = &self.shot else { return };
        let there = std::fs::metadata(&s.path).is_ok_and(|m| m.len() > 0);
        if !there && now - s.since < SHOT_WAIT {
            return;
        }
        let Some(s) = self.shot.take() else { return };
        let (title, body) = shot_words(&s.path, s.elsewhere, there);
        let g = app.global::<Kartlar>();
        // A message that has not been read yet comes back after it
        let held = match (self.held.take(), self.toast_since) {
            (Some(h), _) => Some(h),
            (None, Some(t)) if g.get_toast_shown() && !g.get_toast_small() => Some(Held {
                title: g.get_toast_title(),
                text: g.get_toast_text(),
                peer: self.toast_peer.take(),
                left: self.toast_for.saturating_sub(now - t).max(Duration::from_secs(3)),
            }),
            _ => None,
        };
        self.toast(app, &title, &body, None);
        self.held = held;
        if there && !s.elsewhere {
            g.set_toast_small(true);
            self.toast_for = SHOT_FOR;
        }
    }

    fn show(&mut self, app: &AppWindow, shows: bool, stats: Option<&EngineStatsLite>, internet: bool) {
        let g = app.global::<Kartlar>();
        let now = Instant::now();
        let on_stream = app.get_page() == "stream";
        let menu = app.get_overlay_open();

        if std::mem::take(&mut self.asks_dirty) {
            let asks = self.service.as_ref().map(|s| s.snapshot().pending_asks).unwrap_or_default();
            if let Some(a) = asks.first() {
                g.set_ask_extend(a.kind != "lease");
                g.set_ask_guest(a.guest.as_str().into());
                g.set_ask_console(a.console.as_str().into());
            }
            g.set_ask_more(asks.len() as i32 - 1);
            g.set_ask_shown(!asks.is_empty());
        }

        let warning = self.session.as_ref().filter(|_| on_stream).and_then(|s| s.game_warning.as_ref()).and_then(warning_line);
        g.set_game_warning(warning.unwrap_or_default().into());
        let m = app.global::<StreamMenuState>();
        m.set_seconds_left(self.session.as_ref().map_or(-1, |s| s.remaining_s));

        // Held while the pointer is on it, so it does not go from under a click
        if g.get_toast_shown() && g.get_toast_hover() {
            self.toast_since = Some(now);
        }
        let chat_open = menu && m.get_section() == "chat";
        self.follow_shot(app, now);
        let over = self.toast_since.is_none_or(|t| now - t >= self.toast_for);
        if !on_stream || chat_open {
            self.held = None;
        }
        if g.get_toast_shown() && over && let Some(h) = self.held.take() {
            self.toast(app, &h.title, &h.text, h.peer);
            self.toast_for = h.left;
        } else if g.get_toast_shown() && (!on_stream || chat_open || over) {
            g.set_toast_shown(false);
            g.set_toast_hover(false);
        }

        #[cfg(feature = "engine")]
        g.set_cant_display(shows && crate::stream::display_restricted());

        self.follow_aim(app, shows && app.get_keys_allowed(), now);
        self.follow_fg(app, stats, internet, now);
    }

    /// Tuşlar → Fareyle nişan alma: a short note when the pointer is captured or let go; `clear`: nothing is
    /// open over the picture (let go for a menu or a dialog: nothing to say)
    fn follow_aim(&mut self, app: &AppWindow, clear: bool, now: Instant) {
        #[cfg(feature = "engine")]
        let (captured, key) = (crate::game_input::pointer_captured(), crate::game_input::aim_key());
        #[cfg(not(feature = "engine"))]
        let (captured, key) = (false, None::<i32>);
        let g = app.global::<Kartlar>();
        if captured != self.aim_captured {
            self.aim_captured = captured;
            if let Some(k) = key.filter(|_| clear) {
                let line = if captured {
                    "Fareyle nişan açık · imleci bırakmak için %1"
                } else {
                    "İmleç serbest · fareyle nişan için %1"
                };
                #[cfg(feature = "engine")]
                let k = crate::shortcuts::name(k);
                #[cfg(not(feature = "engine"))]
                let k = k.to_string();
                g.set_aim_hint(tr_args(line, &[&k]).into());
                self.aim_since = Some(now);
            }
        }
        if !clear || self.aim_since.is_some_and(|t| now - t >= AIM_HINT) {
            self.aim_since = None;
            g.set_aim_hint(Default::default());
        }
    }

    /// A 30 fps stream over the internet with frame generation off: says once where to turn it on
    fn follow_fg(&mut self, app: &AppWindow, stats: Option<&EngineStatsLite>, internet: bool, now: Instant) {
        let g = app.global::<Kartlar>();
        if self.fg_since.is_some_and(|t| stats.is_none() || now - t >= FG_FOR) {
            self.fg_since = None;
            g.set_fg_hint(false);
        }
        if !internet || !stats.is_some_and(|s| s.remote && !s.fg) || crate::prefs::stream_settings(internet).fps != 30 {
            self.fg_wanted_since = None;
            return;
        }
        if now - *self.fg_wanted_since.get_or_insert(now) < FG_AFTER || self.fg_since.is_some() {
            return;
        }
        let prefs = app.global::<crate::Prefs>();
        if prefs.invoke_get_bool(0, "fgHintShown".into(), false) {
            return;
        }
        prefs.invoke_set_bool("fgHintShown".into(), true);
        self.fg_since = Some(now);
        g.set_fg_hint(true);
    }
}

/// The game limit's line; None while the game is an allowed one
fn warning_line(w: &Map<String, Value>) -> Option<String> {
    let current = w.get("current").and_then(Value::as_str).filter(|c| !c.is_empty())?;
    let allowed = w
        .get("allowed")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
        .unwrap_or_default();
    if w.get("checking").and_then(Value::as_bool).unwrap_or(false) {
        return Some(tr_args("Oyun kontrol ediliyor… %1 oyunundaysan bağlantı açık kalır.", &[&allowed]));
    }
    let left = w.get("seconds_left").and_then(Value::as_f64).unwrap_or(0.0).round();
    Some(tr_args(
        "%1 bu paylaşımda izinli değil. %2 oyununa dön — %3 saniye içinde bağlantı kapanacak. Dönüşün görülmesi biraz sürebilir.",
        &[current, &allowed, &left.to_string()],
    ))
}

fn shot_words(path: &std::path::Path, elsewhere: bool, there: bool) -> (String, String) {
    if !there {
        return (tr("Ekran görüntüsü kaydedilemedi"), tr("Resim dosyası yazılamadı; yeniden dene"));
    }
    if elsewhere {
        return (tr("Ekran görüntüsü klasörüne yazılamıyor"), tr("Resim, Resimler klasöründeki Oviora'ya kaydedildi"));
    }
    let folder = path.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    (tr("Ekran görüntüsü alındı"), if folder.is_empty() { String::new() } else { tr_args("%1 klasörüne kaydedildi", &[&folder]) })
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A short note about the sound, for a second and a half
#[cfg(feature = "engine")]
pub fn sound_note(app: &AppWindow, text: &str) {
    thread_local!(static GONE: slint::Timer = slint::Timer::default());
    app.global::<Kartlar>().set_sound_note(crate::i18n::tr(text).into());
    let weak = app.as_weak();
    GONE.with(|t| {
        t.start(slint::TimerMode::SingleShot, Duration::from_millis(1500), move || {
            if let Some(app) = weak.upgrade() {
                app.global::<Kartlar>().set_sound_note(Default::default());
            }
        })
    });
}

/// `--card-test`
fn samples(app: &AppWindow) {
    let g = app.global::<Kartlar>();
    g.set_ask_extend(true);
    g.set_ask_guest("deniz".into());
    g.set_ask_console("Salon PS5".into());
    g.set_ask_more(1);
    g.set_ask_shown(true);
    let w = serde_json::json!({ "current": "Astro Bot", "allowed": ["Gran Turismo 7"], "seconds_left": 45 });
    g.set_game_warning(w.as_object().and_then(warning_line).unwrap_or_default().into());
    g.set_toast_title("deneme".into());
    g.set_toast_text("Selam, bu akşam bir maç atalım mı? Hazır olunca haber ver, ben de o arada oyunu güncellerim.".into());
    g.set_toast_chat(true);
    g.set_toast_shown(true);
    g.set_cant_display(true);
    g.set_fg_hint(true);
    work(app, Say::FgOn);
    app.global::<StreamMenuState>().set_seconds_left(1500);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warnings() {
        let w = |v: Value| v.as_object().and_then(warning_line);
        assert_eq!(w(serde_json::json!({})), None);
        assert_eq!(w(serde_json::json!({ "current": "" })), None);
        let t = w(serde_json::json!({ "current": "A", "allowed": ["B", "C"], "seconds_left": 45 })).unwrap();
        assert!(t.starts_with("A bu") && t.contains("B, C") && t.contains("45 saniye"), "{t}");
        assert!(w(serde_json::json!({ "current": "A", "allowed": ["B"], "checking": true })).unwrap().contains("kontrol"));
    }

    #[test]
    fn a_screenshot_says_where_it_went() {
        let p = std::path::Path::new("C:/Users/x/Pictures/Oviora/oviora-1.png");
        assert_eq!(shot_words(p, false, true), (tr("Ekran görüntüsü alındı"), tr_args("%1 klasörüne kaydedildi", &["Oviora"])));
        assert_eq!(shot_words(p, true, true).0, tr("Ekran görüntüsü klasörüne yazılamıyor"));
        assert_eq!(shot_words(p, false, false).0, tr("Ekran görüntüsü kaydedilemedi"));
    }

    #[test]
    fn small_texts() {
        assert_eq!(one_line(" a\n b\t\tc "), "a b c");
    }
}
