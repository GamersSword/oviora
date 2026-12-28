//! Telefonda altyazı: the translated line on a phone beside the screen (crates/oviora-phone serves it on the home
//! network). The stream menu's "Telefonda göster" page shows its code, its QR and who is connected.

use std::path::Path;
use std::sync::OnceLock;

use oviora_phone::{Screen, Snapshot};
use slint::{ComponentHandle, Image};

use crate::{AppWindow, StreamMenuState, i18n};

static SCREEN: OnceLock<Screen> = OnceLock::new();

/// `keep` false: nothing is remembered on the disk (--read-only)
pub fn init(app: &AppWindow, data_dir: &Path, keep: bool, rt: tokio::runtime::Handle) {
    let screen = Screen::new(data_dir, rt.clone());
    screen.set_translator(i18n::tr);
    if !keep {
        screen.set_local_only(true);
    }
    let mut news = screen.subscribe();
    if SCREEN.set(screen).is_err() {
        return;
    }
    let Some(screen) = SCREEN.get() else { return };
    let g = app.global::<StreamMenuState>();
    g.on_phone_start(|on| if on { screen_do(Screen::start) } else { screen_do(Screen::stop) });
    g.on_phone_refresh(|| screen_do(Screen::refresh_code));
    // It was on when Oviora closed: the phone finds it again
    if keep {
        screen.resume();
    }
    show(app, &screen.snapshot());
    let weak = app.as_weak();
    rt.spawn(async move {
        while news.changed().await.is_ok() {
            let s = news.borrow_and_update().clone();
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    show(&app, &s);
                }
            });
        }
    });
}

fn screen_do(f: impl FnOnce(&Screen)) {
    if let Some(s) = SCREEN.get() {
        f(s);
    }
}

fn show(app: &AppWindow, s: &Snapshot) {
    let g = app.global::<StreamMenuState>();
    g.set_phone_running(s.running);
    g.set_phone_code(s.code.as_str().into());
    if g.get_phone_url() != s.url.as_str() {
        g.set_phone_qr(if s.url.is_empty() { Image::default() } else { crate::qr::render_image(&s.url) });
        g.set_phone_url(s.url.as_str().into());
    }
    g.set_phone_clients(s.clients as i32);
    g.set_phone_error(s.error.as_str().into());
}

/// The line on screen changed (empty: it is gone); the same line again costs nothing
pub fn line(translated: &str, source: &str) {
    screen_do(|s| s.set_text(translated, source));
}

/// The program ends: the phones hear it at once
pub fn shutdown() {
    screen_do(|s| s.set_text("", ""));
}
