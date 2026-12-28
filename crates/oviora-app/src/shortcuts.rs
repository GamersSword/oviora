//! The stream's shortcuts (Ctrl+O › Ayarlar › Kısayollar): which key does what, picked by pressing it. The keys are
//! caught before anything else sees them (game_input.rs `window_message`); what they do is app.slint's `shortcut`.
//! A key is a Qt key with its modifiers, as the other key preferences store it.

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::cell::RefCell;

use crate::game_input::{ALT, CTRL, Clash, SHIFT};
use crate::i18n::{tr, tr_args};
use crate::prefs::Prefs as Store;
use crate::{AppWindow, Kisayol, Prefs, ShortcutRow};

pub struct Shortcut {
    pub id: &'static str,
    pref: &'static str,
    default: i32,
    title: &'static str,
    detail: &'static str,
}

const fn one(id: &'static str, pref: &'static str, default: i32, title: &'static str, detail: &'static str) -> Shortcut {
    Shortcut { id, pref, default, title, detail }
}

/// `mute` and `aim` had their own preferences before
pub const ALL: [Shortcut; 10] = [
    one("menu", "shortcutMenu", CTRL | 0x4f, "Yayın menüsü", ""),
    one("chat", "shortcutChat", CTRL | 0x0100_0004, "Mesajlar", ""),
    one("fullscreen", "shortcutFullscreen", 0x0100_003A, "Tam ekran", ""),
    one("shot", "shortcutShot", 0x0100_0036, "Ekran görüntüsü", ""),
    one("mute", "muteKey", 0, "Sesi aç/kapat", ""),
    one("sub", "shortcutSub", CTRL | 0x54, "Altyazı çevirisi", ""),
    one("region", "shortcutRegion", CTRL | 0x42, "Altyazının yerini seç", ""),
    one("area", "shortcutArea", CTRL | 0x52, "Okunan altyazı bölgesini göster", ""),
    one("log", "shortcutLog", CTRL | 0x44, "Altyazı hata kaydı", ""),
    one("aim", "mouseAim.toggle_key", 0x0100_0037, "Nişanda imleci bırak", "Fareyle nişan açıkken imleci bırakır ya da geri yakalar"),
];

/// Keys that a text field or the subtitle's frame needs with Ctrl: C, V, X, A, Z, +, =, -, the arrows, the page keys
const WITH_CTRL: [i32; 14] =
    [0x43, 0x56, 0x58, 0x41, 0x5a, 0x2b, 0x3d, 0x2d, 0x0100_0012, 0x0100_0013, 0x0100_0014, 0x0100_0015, 0x0100_0016, 0x0100_0017];
const ENTER: i32 = 0x0100_0004;
const F4: i32 = 0x0100_0033;
const ESC: i32 = 0x0100_0000;

/// Every shortcut with a key, as the preferences have them
pub fn keys(p: &Store) -> Vec<(i32, &'static str)> {
    ALL.iter()
        .map(|s| (p.get(s.pref).and_then(|v| v.as_i64()).map_or(s.default, |k| k as i32), s.id))
        .filter(|(k, _)| *k != 0)
        .collect()
}

/// Always Oviora's or Windows', whatever is picked
fn fixed(key: i32) -> bool {
    let (bare, mods) = (key & !(ALT | CTRL | SHIFT), key & (ALT | CTRL | SHIFT));
    bare == ESC || (mods == ALT && matches!(bare, ENTER | F4)) || (mods & CTRL != 0 && mods & ALT == 0 && WITH_CTRL.contains(&bare))
}

/// "Ctrl+M", "F8"; empty for a key without a name
pub fn name(key: i32) -> String {
    let bare = key & !(ALT | CTRL | SHIFT);
    let name = crate::settings::qt_key_pretty(bare);
    if bare == 0 || name == "Yok" {
        return String::new();
    }
    let mut out = String::new();
    for (bit, text) in [(CTRL, "Ctrl+"), (ALT, "Alt+"), (SHIFT, "Shift+")] {
        if key & bit != 0 {
            out += text;
        }
    }
    out + &tr(&name)
}

thread_local! {
    static STATE: RefCell<(slint::Weak<AppWindow>, String)> = RefCell::new((slint::Weak::default(), String::new()));
}

fn app() -> Option<AppWindow> {
    STATE.with(|s| s.borrow().0.upgrade())
}

fn key_of(app: &AppWindow, s: &Shortcut) -> i32 {
    app.global::<Prefs>().invoke_get_int(0, s.pref.into(), s.default)
}

fn find(id: &str) -> Option<&'static Shortcut> {
    ALL.iter().find(|s| s.id == id)
}

/// The name of a shortcut's key now ("" none)
pub fn key_name(app: &AppWindow, id: &str) -> String {
    find(id).map(|s| name(key_of(app, s))).unwrap_or_default()
}

/// A text that names the usual keys, with the ones in use now ("Ctrl+O › Ayarlar"); a removed one stays as it was
pub fn named(app: &AppWindow, text: &str) -> String {
    // The longer ones first: "Ctrl+Enter" before a changed key could look like one of them
    let mut out = text.to_owned();
    let mut changed = Vec::new();
    for s in &ALL {
        let (was, now) = (name(s.default), key_name(app, s.id));
        if !was.is_empty() && !now.is_empty() && was != now {
            let mark = format!("\u{1}{}\u{1}", changed.len());
            out = out.replace(&was, &mark);
            changed.push(now);
        }
    }
    for (i, now) in changed.iter().enumerate() {
        out = out.replace(&format!("\u{1}{i}\u{1}"), now);
    }
    out
}

pub fn bind(app: &AppWindow) {
    STATE.with(|s| s.borrow_mut().0 = app.as_weak());
    let g = app.global::<Kisayol>();
    g.on_pick(|id| {
        let Some(app) = self::app() else { return };
        let on = app.global::<Kisayol>().get_catching() != id;
        catch(&app, if on { id.as_str() } else { "" });
    });
    g.on_reset(|id| {
        let (Some(app), Some(s)) = (self::app(), find(&id)) else { return };
        catch(&app, "");
        // Somebody else may have this key by now
        if s.default != 0
            && let Some(other) = ALL.iter().find(|o| o.id != s.id && key_of(&app, o) == s.default)
        {
            note(&app, s.id, true, tr_args("%1 şu an \"%2\" için; önce onu değiştir", &[&name(s.default), &tr(other.title)]));
            return;
        }
        put(&app, s, s.default);
        note(&app, "", false, String::new());
    });
    g.on_reset_all(|| {
        let Some(app) = self::app() else { return };
        catch(&app, "");
        for s in &ALL {
            put(&app, s, s.default);
        }
        note(&app, "", false, String::new());
    });
    g.on_named(|_, text| self::app().map(|a| named(&a, &text).into()).unwrap_or(text));
    refresh();
}

fn put(app: &AppWindow, s: &Shortcut, key: i32) {
    if key_of(app, s) != key {
        app.global::<Prefs>().invoke_set_int(s.pref.into(), key);
    }
}

fn note(app: &AppWindow, id: &str, bad: bool, text: String) {
    let g = app.global::<Kisayol>();
    g.set_note_id(id.into());
    g.set_note_bad(bad);
    g.set_note(text.into());
    refresh();
}

/// Waits for the next key as `id`'s; "" stops waiting
fn catch(app: &AppWindow, id: &str) {
    crate::game_input::catch_key(!id.is_empty());
    let g = app.global::<Kisayol>();
    g.set_catching(id.into());
    g.set_note(SharedString::new());
    g.set_note_id(SharedString::new());
}

/// Its page went while a key was waited for
pub fn stop_catching() {
    if let Some(app) = app()
        && !app.global::<Kisayol>().get_catching().is_empty()
    {
        catch(&app, "");
    }
}

/// The key that was pressed for the one waiting (game_input.rs); 0: none any more, `None`: left as it was
pub fn caught(key: Option<i32>) {
    let Some(app) = app() else { return };
    let id = app.global::<Kisayol>().get_catching();
    catch(&app, "");
    let (Some(s), Some(key)) = (find(&id), key) else { return };
    if key == 0 {
        if s.id == "menu" {
            return note(&app, s.id, true, tr("Yayın menüsünün bir kısayolu olmalı"));
        }
        // Mouse aim always needs its way out
        if s.id == "aim" {
            return note(&app, s.id, true, tr("İmleci bırakmanın bir kısayolu olmalı"));
        }
        put(&app, s, 0);
        return refresh();
    }
    let text = name(key);
    if text.is_empty() || (s.id == "aim" && key & (ALT | CTRL | SHIFT) != 0) {
        return note(&app, s.id, true, tr("Bu tuş kısayol olamıyor, başka bir tuş seç"));
    }
    if let Some(other) = ALL.iter().find(|o| o.id != s.id && key_of(&app, o) == key) {
        return note(&app, s.id, true, tr_args("%1 zaten \"%2\" için; başka bir tuş seç", &[&text, &tr(other.title)]));
    }
    if fixed(key) {
        return note(&app, s.id, true, tr_args("%1 Oviora'da başka bir iş yapıyor, başka bir tuş seç", &[&text]));
    }
    let game = crate::game_input::clash(key) == Clash::Game;
    put(&app, s, key);
    note(&app, if game { s.id } else { "" }, false, if game { tr_args("%1 oyunda da bir düğmeydi; artık yalnız bu işi yapar", &[&text]) } else { String::new() });
}

/// The rows and the names in the menus (settings.rs: with every change of the preferences)
pub fn refresh() {
    let Some(app) = app() else { return };
    let g = app.global::<Kisayol>();
    let rows: Vec<ShortcutRow> = ALL
        .iter()
        .map(|s| {
            let key = key_of(&app, s);
            // The same key twice (from before the shortcuts had their page): the first one gets it
            let taken = ALL.iter().take_while(|o| o.id != s.id).find(|o| key != 0 && key_of(&app, o) == key);
            let detail = match taken {
                Some(o) => tr_args("%1 zaten \"%2\" için; başka bir tuş seç", &[&name(key), &tr(o.title)]),
                None => tr(s.detail),
            };
            ShortcutRow { id: s.id.into(), title: tr(s.title).into(), detail: detail.into(), key: name(key).into(), changed: key != s.default }
        })
        .collect();
    g.set_any_changed(rows.iter().any(|r| r.changed));
    let of = |id: &str| rows.iter().find(|r| r.id == id).map(|r| r.key.clone()).unwrap_or_default();
    g.set_menu(of("menu"));
    g.set_fullscreen(of("fullscreen"));
    g.set_shot(of("shot"));
    g.set_sub(of("sub"));
    g.set_region(of("region"));
    g.set_area(of("area"));
    g.set_log(of("log"));
    g.set_aim(of("aim"));
    g.set_rev(g.get_rev() + 1);
    use slint::Model;
    let old = g.get_rows();
    if old.row_count() == rows.len() {
        for (i, r) in rows.into_iter().enumerate() {
            if old.row_data(i).as_ref() != Some(&r) {
                old.set_row_data(i, r);
            }
        }
    } else {
        g.set_rows(ModelRc::new(VecModel::from(rows)));
    }
}

/// One was pressed (game_input.rs, on the interface's thread)
pub fn run(id: &'static str) {
    let Some(app) = app() else { return };
    if id == "mute" { crate::stream_menu::mute_key() } else { app.invoke_shortcut(id.into()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_two_shortcuts_start_with_one_key() {
        for (i, a) in ALL.iter().enumerate() {
            assert!(a.default == 0 || !name(a.default).is_empty(), "{}", a.id);
            assert!(!fixed(a.default), "{}", a.id);
            assert!(ALL.iter().skip(i + 1).all(|b| b.default == 0 || b.default != a.default), "{}", a.id);
        }
    }

    #[test]
    fn windows_and_text_keys_stay() {
        assert!(fixed(ALT | F4) && fixed(ALT | ENTER) && fixed(ESC) && fixed(CTRL | 0x43) && fixed(CTRL | 0x0100_0012));
        assert!(!fixed(CTRL | 0x4d) && !fixed(0x0100_0037) && !fixed(CTRL | SHIFT | 0x4d));
    }
}
