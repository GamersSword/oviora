// diyalog: the connecting screen (ui/connecting.slint, ConnectingView.qml) bound to the engine report main.rs
// keeps: src/stream.rs writes its stage line into EngineReport.status (and `failed`), the first presented frame
// ends the screen (the native picture shows from then on). The bar follows stream.rs's stage texts (LAN stages and
// PSN's start_psn steps) and the time each stage takes; tips change under it; İptal / Esc arm then cancel (stream::stop, which also ends a PSN start).
use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, SharedString};

use crate::i18n;
use crate::{AppWindow, Baglanti, EngineReport};

/// ConnectingView.qml's timings: cancel is live 1.5 s after the screen shows, an armed cancel lapses after 3 s
const CANCEL_AFTER: Duration = Duration::from_millis(1500);
const ARM_FOR: Duration = Duration::from_secs(3);

/// The game runs behind the scene this long before it is shown (ConnectingView.qml pictureMs): its first seconds are
/// the coarse ones, over the internet for longer. Then the words fade and the picture is there.
const HOLD_HOME: Duration = Duration::from_secs(3);
const HOLD_INTERNET: Duration = Duration::from_secs(5);
const LEAVING: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Reveal {
    /// No picture yet
    Waiting,
    /// The picture runs behind the scene
    Holding,
    /// The scene's words fade
    Leaving,
    Shown,
}

fn step(since: &mut Option<Instant>, picture: bool, hold: Duration, now: Instant) -> Reveal {
    if !picture {
        *since = None;
        return Reveal::Waiting;
    }
    let held = now - *since.get_or_insert(now);
    if hold.is_zero() || held >= hold + LEAVING {
        Reveal::Shown
    } else if held >= hold {
        Reveal::Leaving
    } else {
        Reveal::Holding
    }
}

thread_local! {
    static SINCE: Cell<Option<Instant>> = const { Cell::new(None) };
    /// A test video starts at once, so that the test scripts' times hold; `--hold` gives it the scene
    static NONE: bool = {
        let has = |name: &str| std::env::args().any(|a| a == name);
        has("--test-video") && !has("--hold")
    };
}

/// Where the scene stands; `picture`: the engine shows frames of this stream (UI thread)
pub fn reveal(app: &AppWindow, picture: bool, internet: bool) -> Reveal {
    let hold = if NONE.with(|n| *n) || app.global::<crate::Tema>().get_reduced() {
        Duration::ZERO
    } else if internet {
        HOLD_INTERNET
    } else {
        HOLD_HOME
    };
    let mut since = SINCE.get();
    let r = step(&mut since, picture, hold, Instant::now());
    SINCE.set(since);
    r
}

/// The stage lines of stream.rs in their order with the seconds each one takes (measured on 27 December: at home the
/// picture is there after about 6 s, over PSN after about 28 s), then PREPARING while the first picture is decoded and HELD
/// while the game runs behind the scene
const HELD: &str = "held";
const HOME: [(&str, f32); 6] = [
    ("PS5'e bağlanılıyor…", 0.5),
    ("Oturum açılıyor…", 0.8),
    ("Bağlantı ölçülüyor…", 2.0),
    ("Yayın başlatılıyor…", 2.0),
    (crate::PREPARING, 0.8),
    (HELD, 3.0),
];
const INTERNET: [(&str, f32); 11] = [
    ("Konsol ayrılıyor…", 1.0),
    ("PSN'e bağlanılıyor…", 2.0),
    ("Adres bulunuyor…", 2.0),
    ("PS5 çağrılıyor…", 5.0),
    ("Bağlantı açılıyor…", 4.0),
    ("PS5'e bağlanılıyor…", 1.0),
    ("Oturum açılıyor…", 7.0),
    ("Bağlantı ölçülüyor…", 2.0),
    ("Yayın başlatılıyor…", 2.0),
    (crate::PREPARING, 1.0),
    (HELD, 5.0),
];

/// The loading bar: from 0 forwards only, through a stage as fast as the stage usually takes (slower and slower
/// when it takes longer), full when the game is shown
struct Bar {
    stage: usize,
    since: Instant,
    fill: f32,
}

impl Bar {
    fn new(now: Instant) -> Bar {
        Bar { stage: 0, since: now, fill: 0.0 }
    }

    fn step(&mut self, line: &str, internet: bool, now: Instant) -> f32 {
        let stages: &[(&str, f32)] = if internet { &INTERNET } else { &HOME };
        // Later stages only: a second try starts them over, the bar waits. Other lines (the PIN, a PS5 that is still
        // busy) and the empty line before the first stage don't move it
        let at = stages.iter().position(|(s, _)| *s == line).filter(|&i| i > self.stage && (!line.is_empty() || i == self.stage + 1));
        if let Some(i) = at {
            self.stage = i;
            self.since = now;
        } else if stages[self.stage].0 != line {
            return self.fill;
        }
        let total: f32 = stages.iter().map(|(_, s)| s).sum();
        let before: f32 = stages[..self.stage].iter().map(|(_, s)| s).sum();
        let takes = stages[self.stage].1;
        let t = (now - self.since).as_secs_f32() / takes;
        let part = if line == HELD {
            t.min(1.0)
        } else if t < 1.0 {
            0.85 * t
        } else {
            0.85 + 0.15 * (1.0 - (1.0 - t).exp())
        };
        self.fill = self.fill.max((before + takes * part) / total);
        self.fill
    }
}

/// A tip while it connects: the keys (drawn as keys), and what they do
type Tip = (Vec<String>, &'static str);

/// Every tip that fits this computer and these settings
fn all_tips(app: &AppWindow) -> Vec<Tip> {
    let p = app.global::<crate::Prefs>();
    #[cfg(feature = "engine")]
    let key = |id: &str| vec![crate::shortcuts::key_name(app, id)];
    #[cfg(not(feature = "engine"))]
    let key = |id: &str| vec![id.to_owned()];
    let mut tips = vec![
        (key("menu"), "Yayın menüsünü açar: ses, görüntü, altyazı ve mesajlar orada"),
        (key("region"), "Altyazının ekrandaki yerini fareyle seçersin"),
        (key("sub"), "Altyazı çevirisini açar ve kapatır"),
        (key("chat"), "Oyundan çıkmadan mesajlarına bakarsın"),
        (key("fullscreen"), "Tam ekrana geçer, bir daha basınca pencereye döner"),
        (key("shot"), "Oyunun ekran görüntüsünü alır"),
        (Vec::new(), "İstatistik panelini fareyle istediğin yere sürükleyebilirsin"),
        (Vec::new(), "Her oyunun ayarı ayrı saklanabilir: Ctrl+O › Bu oyun için kaydet"),
        (Vec::new(), "Çevrilen altyazıyı telefonundan da okuyabilirsin: Ctrl+O › Ayarlar › Altyazı"),
    ];
    #[cfg(feature = "engine")]
    {
        // A shortcut that was taken away has no tip
        tips.retain(|(keys, _)| keys.iter().all(|k| !k.is_empty()));
        let mute = crate::shortcuts::key_name(app, "mute");
        tips.push(if mute.is_empty() {
            (Vec::new(), "Sesi tek tuşla kapatmak için bir kısayol seçebilirsin: Ctrl+O › Ayarlar › Kısayollar")
        } else {
            (vec![mute], "Oyunun sesini kapatır, bir daha basınca açar")
        });
    }
    if p.invoke_get_bool(0, "padMenuCombo".into(), true) {
        const NAMES: [&str; 16] = [
            "Çarpı", "Daire", "Kare", "Üçgen", "Sol", "Sağ", "Yukarı", "Aşağı", "L1", "R1", "L3", "R3", "Options", "Create",
            "Dokunmatik yüzey", "PS",
        ];
        let pad: Vec<String> = (0..4)
            .filter_map(|n| NAMES.get(usize::try_from(p.invoke_get_int(0, format!("padMenuButtons.{n}").into(), 0) - 1).ok()?))
            .map(|n| i18n::tr(n))
            .collect();
        if !pad.is_empty() {
            tips.push((pad, "Kumandadan da yayın menüsünü açar"));
        }
    }
    // SAFETY: plain queries
    let (w, h) = unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
        (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
    };
    if w * 9 > h * 16 * 11 / 10 {
        tips.push((Vec::new(), "Kenar ambiyansı, geniş ekranda siyah boşlukları oyunun renkleriyle aydınlatır"));
    }
    tips
}

/// Mixed, so that no two connections show the same ones; `last` is not the first again
fn mix<T>(list: &mut [T], mut seed: u64, last: impl Fn(&T) -> bool) {
    for i in (1..list.len()).rev() {
        // Knuth's 64-bit multiplier; the high bits are the good ones
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        list.swap(i, (seed >> 33) as usize % (i + 1));
    }
    // Taken from the end
    let n = list.len();
    if n > 1 && last(&list[n - 1]) {
        list.swap(0, n - 1);
    }
}

const TIP_FOR: Duration = Duration::from_millis(5000);
const TIP_GONE: Duration = Duration::from_millis(300);

/// The tips not shown yet, and when the one on screen came and went
#[derive(Default)]
struct Tips {
    left: Vec<Tip>,
    now: &'static str,
    came: Option<Instant>,
    gone: Option<Instant>,
}

impl Tips {
    fn step(&mut self, app: &AppWindow, wanted: bool, now: Instant) {
        let b = app.global::<Baglanti>();
        if !wanted {
            if self.came.take().is_some() || self.gone.take().is_some() {
                b.set_tip_shown(false);
            }
            return;
        }
        if self.came.is_some_and(|t| now - t >= TIP_FOR) {
            self.came = None;
            self.gone = Some(now);
            b.set_tip_shown(false);
        }
        if self.came.is_none() && self.gone.is_none_or(|t| now - t >= TIP_GONE) {
            if self.left.is_empty() {
                self.left = all_tips(app);
                let seed = std::time::UNIX_EPOCH.elapsed().map_or(1, |d| d.as_nanos() as u64);
                mix(&mut self.left, seed, |t| t.1 == self.now);
            }
            let Some((keys, text)) = self.left.pop() else { return };
            self.now = text;
            let keys: Vec<SharedString> = keys.into_iter().map(SharedString::from).collect();
            b.set_tip_keys(slint::ModelRc::new(slint::VecModel::from(keys)));
            #[cfg(feature = "engine")]
            let shown = crate::shortcuts::named(app, &i18n::tr(text));
            #[cfg(not(feature = "engine"))]
            let shown = i18n::tr(text);
            b.set_tip_text(shown.into());
            b.set_tip_shown(true);
            self.gone = None;
            self.came = Some(now);
        }
    }
}

/// A line under the stage, as ConnectingView's detail
fn stage_detail(status: &str) -> &'static str {
    match status {
        s if s.contains("PIN") => "Konsoldaki giriş PIN'ini Ayarlar › Kullanıcılar ve Hesaplar bölümünden kapatabilirsin.",
        "PS5'te hesabını seçmen bekleniyor…" => "PS5 açık ama kimse oturum açmamış. Hesabını seçince kendisi bağlanır.",
        "Bağlantı ölçülüyor…" => "Ağın hızı ölçülüyor; birkaç saniye sürebilir.",
        s if s.starts_with("PS5 önceki") => "Yeniden basmana gerek yok, hazır olunca kendisi bağlanır.",
        "Konsol ayrılıyor…" | "PSN'e bağlanılıyor…" | "Adres bulunuyor…" | "PS5 çağrılıyor…" | "Bağlantı açılıyor…" => {
            "İnternet üzerinden bağlantı birkaç dakika sürebilir, beklemen yeterli."
        }
        _ => "",
    }
}

thread_local! {
    static FOLLOW: std::cell::RefCell<Option<Rc<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

/// "Oyna" was pressed: the scene is there with the page, not with the timer's next turn (black until then)
pub fn now() {
    let f = FOLLOW.with(|f| f.borrow().clone());
    if let Some(f) = f {
        f();
    }
}

/// Starts following the report; keep the timer for the window's life
pub fn start(app: &AppWindow, report: Arc<Mutex<EngineReport>>, again: impl Fn() + 'static) -> slint::Timer {
    let b = app.global::<Baglanti>();
    // When the screen came up and when cancel was armed
    let shown_at: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
    let armed_at: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
    {
        let (weak, shown_at, armed_at) = (app.as_weak(), shown_at.clone(), armed_at.clone());
        b.on_press_cancel(move || {
            let Some(app) = weak.upgrade() else { return };
            let b = app.global::<Baglanti>();
            if !b.get_shown() || b.get_failed() || b.get_holding() || shown_at.get().is_none_or(|t| t.elapsed() < CANCEL_AFTER) {
                return;
            }
            if armed_at.get().is_none_or(|t| t.elapsed() >= ARM_FOR) {
                armed_at.set(Some(Instant::now()));
                b.set_cancel_armed(true);
                return;
            }
            armed_at.set(None);
            crate::stream_page::leave();
        });
    }
    b.on_back(crate::stream_page::leave);
    b.on_again(again);
    b.on_discord(|| crate::live::open_url("https://discord.gg/XRPXMCqCqe"));
    let weak = app.as_weak();
    b.on_report(move || {
        crate::stream_page::leave();
        if let Some(app) = weak.upgrade() {
            app.invoke_open_settings("account".into());
            app.global::<crate::Prefs>().invoke_action("report".into());
        }
    });
    let bar = std::cell::RefCell::new(Bar::new(Instant::now()));
    let tips = std::cell::RefCell::new(Tips::default());
    let last_raw = Rc::new(std::cell::RefCell::new(String::new()));
    let timer = slint::Timer::default();
    let weak = app.as_weak();
    let follow: Rc<dyn Fn()> = Rc::new(move || {
        let Some(app) = weak.upgrade() else { return };
        let b = app.global::<Baglanti>();
        let on = app.get_page() == "stream";
        let ((status, failed), picture) = {
            let r = report.lock().unwrap();
            (r.line(), r.shows_picture())
        };
        let now = Instant::now();
        let internet = crate::stream_page::internet();
        let at = reveal(&app, on && picture, internet);
        let shown = on && at != Reveal::Shown;
        let tip = shown && !failed && at != Reveal::Leaving && app.global::<crate::Prefs>().invoke_get_bool(0, "connectTips".into(), true);
        tips.borrow_mut().step(&app, tip, now);
        // A new connection, or another try after a failure
        if shown && (!b.get_shown() || (b.get_failed() && !failed)) {
            *bar.borrow_mut() = Bar::new(now);
            b.set_progress(0.0);
        }
        if b.get_shown() != shown {
            b.set_shown(shown);
            shown_at.set(shown.then(Instant::now));
            armed_at.set(None);
            last_raw.borrow_mut().clear();
            b.set_cancel_armed(false);
            b.set_cancel_allowed(false);
        }
        let holding = shown && at != Reveal::Waiting;
        if b.get_holding() != holding {
            b.set_holding(holding);
            last_raw.borrow_mut().clear();
        }
        if b.get_leaving() != (shown && at == Reveal::Leaving) {
            b.set_leaving(shown && at == Reveal::Leaving);
        }
        if !shown {
            return;
        }
        if holding {
            armed_at.set(None);
            b.set_cancel_armed(false);
            b.set_cancel_allowed(false);
            b.set_failed(false);
            b.set_progress(bar.borrow_mut().step(HELD, internet, now));
            b.set_detail(SharedString::new());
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
        if *last_raw.borrow() != status {
            *last_raw.borrow_mut() = status.clone();
            b.set_status(SharedString::from(i18n::tr(&status)));
            let detail = stage_detail(&status);
            b.set_detail(if detail.is_empty() { SharedString::new() } else { SharedString::from(i18n::tr(detail)) });
        }
        if !failed {
            b.set_progress(bar.borrow_mut().step(&status, internet, now));
        }
        if b.get_failed() != failed {
            b.set_failed(failed);
        }
        let title = app.get_stream_title();
        if b.get_console() != title {
            b.set_console(title);
        }
    });
    FOLLOW.set(Some(follow.clone()));
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(200), move || follow());
    timer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_waits_behind_the_scene() {
        let (t, mut since) = (Instant::now(), None);
        let ms = Duration::from_millis;
        assert_eq!(step(&mut since, false, HOLD_HOME, t), Reveal::Waiting);
        assert_eq!(step(&mut since, true, HOLD_HOME, t + ms(500)), Reveal::Holding);
        assert_eq!(step(&mut since, true, HOLD_HOME, t + ms(3400)), Reveal::Holding);
        assert_eq!(step(&mut since, true, HOLD_HOME, t + ms(3600)), Reveal::Leaving);
        assert_eq!(step(&mut since, true, HOLD_HOME, t + ms(3900)), Reveal::Shown);
        // The next stream waits again
        assert_eq!(step(&mut since, false, HOLD_HOME, t + ms(9000)), Reveal::Waiting);
        assert_eq!(step(&mut since, true, HOLD_HOME, t + ms(9100)), Reveal::Holding);
        // Reduced motion: at once
        assert_eq!(step(&mut since, true, Duration::ZERO, t + ms(9200)), Reveal::Shown);
    }

    /// The fills at each 100 ms of a connection whose stages take `secs`
    fn drive(internet: bool, secs: &[(&str, f32)]) -> Vec<f32> {
        let mut now = Instant::now();
        let mut bar = Bar::new(now);
        let mut out = Vec::new();
        for (line, s) in secs {
            for _ in 0..(s * 10.0).round() as i32 {
                now += Duration::from_millis(100);
                out.push(bar.step(line, internet, now));
            }
        }
        out
    }

    #[test]
    fn the_bar_only_goes_forwards() {
        for (internet, stages) in [(false, &HOME[..]), (true, &INTERNET[..])] {
            for speed in [0.3, 1.0, 4.0] {
                let mut run: Vec<(&str, f32)> = stages.iter().map(|(s, t)| (*s, t * speed)).collect();
                // The game runs behind the scene as long as it always does
                run.last_mut().unwrap().1 = stages.last().unwrap().1;
                let p = drive(internet, &run);
                assert!(p[0] < 0.1, "starts at the beginning: {}", p[0]);
                assert!(p.windows(2).all(|w| w[0] <= w[1]));
                let ready = p.len() - (stages.last().unwrap().1 * 10.0) as usize;
                assert!(p[ready - 1] < 0.9, "not full before the picture: {}", p[ready - 1]);
                assert!(p.last().unwrap() > &0.98);
                if speed == 1.0 {
                    let jump = p.windows(2).map(|w| w[1] - w[0]).fold(0.0, f32::max);
                    assert!(jump < 0.06, "no jumps at the usual speed: {jump}");
                }
            }
        }
    }

    #[test]
    fn the_bar_waits_for_a_busy_ps5() {
        // The empty line before the first stage, two refusals, then the session
        let p = drive(
            false,
            &[("", 0.4), ("PS5'e bağlanılıyor…", 0.5), ("PS5 önceki oturumu kapatıyor, birazdan bağlanacak…", 6.0), ("Oturum açılıyor…", 0.8)],
        );
        assert!(p[..4].iter().all(|f| *f == 0.0));
        assert!(p.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(p[10], p[60]);
        assert!(p.last().unwrap() > &p[60]);
    }

    #[test]
    fn tips_are_mixed() {
        let mut a: Vec<u32> = (0..10).collect();
        for seed in 0..200 {
            let last = a[0];
            mix(&mut a, seed, |t| *t == last);
            assert_ne!(*a.last().unwrap(), last);
            let mut sorted = a.clone();
            sorted.sort();
            assert_eq!(sorted, (0..10).collect::<Vec<_>>());
        }
    }
}
