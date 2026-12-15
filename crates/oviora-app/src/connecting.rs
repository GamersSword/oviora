// diyalog: the connecting screen (ui/connecting.slint, ConnectingView.qml) bound to the engine report main.rs
// keeps: src/stream.rs writes its stage line into EngineReport.status (and `failed`), the first presented frame
// ends the screen (the native picture shows from then on). The stage bar follows stream.rs's stage texts (LAN
// stages and PSN's start_psn steps); İptal / Esc arm then cancel (stream::stop, which also ends a PSN start).
use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, SharedString};

use crate::{AppWindow, Baglanti, EngineReport};

/// ConnectingView.qml's timings: cancel is live 1.5 s after the screen shows, an armed cancel lapses after 3 s
const CANCEL_AFTER: Duration = Duration::from_millis(1500);
const ARM_FOR: Duration = Duration::from_secs(3);

/// The bar's fill for a stage line of stream.rs (stage_text and start_psn's steps); -1 unknown. Over PSN the
/// internet steps come first, then the same session stages as on the home network.
fn stage_progress(status: &str) -> f32 {
    match status {
        "Konsol ayrılıyor…" => 0.05,
        "PSN'e bağlanılıyor…" => 0.12,
        "Adres bulunuyor…" => 0.2,
        "PS5 çağrılıyor…" => 0.28,
        "Bağlantı açılıyor…" => 0.36,
        "PS5'e bağlanılıyor…" => 0.45,
        "Oturum açılıyor…" => 0.6,
        "Bağlantı ölçülüyor…" => 0.75,
        "Yayın başlatılıyor…" => 0.9,
        _ => -1.0,
    }
}

/// A line under the stage, as ConnectingView's detail
fn stage_detail(status: &str) -> &'static str {
    match status {
        s if s.contains("PIN") => "Konsoldaki giriş PIN'ini Ayarlar › Kullanıcılar ve Hesaplar bölümünden kapatabilirsin.",
        "Bağlantı ölçülüyor…" => "Ağın hızı ölçülüyor; birkaç saniye sürebilir.",
        "Konsol ayrılıyor…" | "PSN'e bağlanılıyor…" | "Adres bulunuyor…" | "PS5 çağrılıyor…" | "Bağlantı açılıyor…" => {
            "İnternet üzerinden bağlantı birkaç dakika sürebilir, beklemen yeterli."
        }
        _ => "",
    }
}

fn go_home(app: &AppWindow) {
    let b = app.global::<Baglanti>();
    b.set_shown(false);
    b.set_cancel_armed(false);
    b.set_cancel_allowed(false);
    app.set_page("home".into());
}

/// Starts following the report; keep the timer for the window's life
pub fn start(app: &AppWindow, report: Arc<Mutex<EngineReport>>) -> slint::Timer {
    let b = app.global::<Baglanti>();
    // When the screen came up and when cancel was armed
    let shown_at: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
    let armed_at: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
    {
        let (weak, shown_at, armed_at) = (app.as_weak(), shown_at.clone(), armed_at.clone());
        b.on_press_cancel(move || {
            let Some(app) = weak.upgrade() else { return };
            let b = app.global::<Baglanti>();
            if !b.get_shown() || b.get_failed() || shown_at.get().is_none_or(|t| t.elapsed() < CANCEL_AFTER) {
                return;
            }
            if armed_at.get().is_none_or(|t| t.elapsed() >= ARM_FOR) {
                armed_at.set(Some(Instant::now()));
                b.set_cancel_armed(true);
                return;
            }
            armed_at.set(None);
            #[cfg(feature = "engine")]
            crate::stream::stop();
            go_home(&app);
        });
    }
    {
        let weak = app.as_weak();
        b.on_back(move || {
            if let Some(app) = weak.upgrade() {
                go_home(&app);
            }
        });
    }
    let timer = slint::Timer::default();
    let weak = app.as_weak();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(200), move || {
        let Some(app) = weak.upgrade() else { return };
        let b = app.global::<Baglanti>();
        let (status, failed, frames) = if app.get_page() == "stream" {
            let r = report.lock().unwrap();
            (r.status.clone(), r.failed, r.stats.is_some_and(|s| s.frames > 0))
        } else {
            (String::new(), false, false)
        };
        let shown = app.get_page() == "stream" && !frames && (failed || !status.is_empty());
        if b.get_shown() != shown {
            b.set_shown(shown);
            shown_at.set(shown.then(Instant::now));
            armed_at.set(None);
            b.set_cancel_armed(false);
            b.set_cancel_allowed(false);
        }
        if !shown {
            return;
        }
        // The cancel's timing (ConnectingView's cancelEnableTimer / cancelArmTimer)
        let allowed = !failed && shown_at.get().is_some_and(|t| t.elapsed() >= CANCEL_AFTER);
        if b.get_cancel_allowed() != allowed {
            b.set_cancel_allowed(allowed);
        }
        if armed_at.get().is_some_and(|t| t.elapsed() >= ARM_FOR) || (failed && armed_at.get().is_some()) {
            armed_at.set(None);
            b.set_cancel_armed(false);
        }
        if b.get_status() != status.as_str() {
            b.set_status(SharedString::from(status.as_str()));
            b.set_progress(stage_progress(&status));
            b.set_detail(stage_detail(&status).into());
        }
        if b.get_failed() != failed {
            b.set_failed(failed);
        }
        let title = app.get_stream_title();
        if b.get_console() != title {
            b.set_console(title);
        }
    });
    timer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_rise() {
        let order = [
            "Konsol ayrılıyor…",
            "PSN'e bağlanılıyor…",
            "Adres bulunuyor…",
            "PS5 çağrılıyor…",
            "Bağlantı açılıyor…",
            "PS5'e bağlanılıyor…",
            "Oturum açılıyor…",
            "Bağlantı ölçülüyor…",
            "Yayın başlatılıyor…",
        ];
        let p: Vec<f32> = order.iter().map(|s| stage_progress(s)).collect();
        assert!(p.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(stage_progress("Yayın bitti"), -1.0);
    }
}
