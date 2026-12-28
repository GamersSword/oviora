//! What the stream says about its own line (Qt: Main.qml's weakLink, lossNote and summaryCard): "Bağlantı zayıf"
//! while the packet loss stays above Ses ve ağ → Zayıf bağlantı uyarısı, a hint when it lasts, and the summary on
//! the home page after a stream of at least a minute. Fed by stream_page.rs's timer, on the UI thread.

use std::time::{Duration, Instant};

use slint::ComponentHandle;

use crate::i18n::{tr, tr_args};
use crate::{AppWindow, EngineStatsLite, Prefs, YayinNotu};

const SAMPLE: Duration = Duration::from_secs(2);
/// A summary needs a minute of stream
const MIN_SAMPLES: u32 = 30;

#[derive(Default)]
struct Session {
    since: Option<Instant>,
    last_sample: Option<Instant>,
    samples: u32,
    fps_sum: f64,
    loss_sum: f64,
    weak: u32,
    rtt_sum: f64,
    rtt_count: u32,
}

#[derive(Default)]
pub struct Notices {
    internet: bool,
    wanted_fps: f64,
    session: Session,
    over_since: Option<Instant>,
    weak_last: Option<Instant>,
    lossy_since: Option<Instant>,
    note_last: Option<Instant>,
    summary_since: Option<Instant>,
}

/// The summary's numbers, verdict and advice
#[derive(Debug, PartialEq)]
struct Summary {
    line: String,
    verdict: String,
    advice: String,
}

impl Notices {
    /// A new stream is being set up.
    pub fn begin(&mut self, app: &AppWindow, internet: bool) {
        self.internet = internet;
        self.wanted_fps = crate::prefs::stream_settings(internet).fps as f64;
        self.session = Session::default();
        self.over_since = None;
        self.weak_last = None;
        self.lossy_since = None;
        self.summary_since = None;
        app.global::<YayinNotu>().set_summary_shown(false);
    }

    /// Every 100 ms; `stats`: of the picture on screen, None without one.
    pub fn tick(&mut self, app: &AppWindow, stats: Option<&EngineStatsLite>) {
        let g = app.global::<YayinNotu>();
        if self.summary_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(30)) {
            self.summary_since = None;
            g.set_summary_shown(false);
        }
        // Only a PS5 stream has a line (a test video file has none)
        let Some(s) = stats.filter(|s| s.remote) else {
            self.over_since = None;
            self.weak_last = None;
            self.lossy_since = None;
            if g.get_weak_shown() || g.get_note_shown() {
                g.set_weak_shown(false);
                g.set_note_shown(false);
            }
            return;
        };
        self.sample(s);
        let now = Instant::now();
        let loss = s.loss;

        // Two seconds above the limit in a row: a single spike is mostly repaired and unseen on the picture
        let limit = app.global::<Prefs>().invoke_get_int(0, "weakLinkWarning".into(), 5) as f64 * 0.01;
        if loss > limit {
            let since = *self.over_since.get_or_insert(now);
            if now - since >= Duration::from_secs(2) {
                self.weak_last = Some(now);
                g.set_weak_text(tr_args("%1 paket kaybı", &[&crate::i18n::pct(format!("{:.1}", loss * 100.0))]).into());
                g.set_weak_severe(loss > limit * 3.0);
            }
        } else {
            self.over_since = None;
        }
        // It stays 3 s after the loss drops, so a flickering line does not blink it on and off
        g.set_weak_shown(self.weak_last.is_some_and(|t| now - t < Duration::from_secs(3)));

        if loss > 0.03 {
            let since = *self.lossy_since.get_or_insert(now);
            if now - since >= Duration::from_secs(10) && self.note_last.is_none_or(|t| now - t >= Duration::from_secs(300)) {
                self.note_last = Some(now);
                let share = crate::i18n::pct((loss * 100.0).round().max(1.0));
                g.set_note_text(tr_args("Bağlantıda kayıp var (%1). PS5'i kabloyla bağlamak yardımcı olur.", &[&share]).into());
                g.set_note_shown(true);
            }
        } else {
            self.lossy_since = None;
        }
        if g.get_note_shown() && self.note_last.is_none_or(|t| now - t >= Duration::from_secs(6)) {
            g.set_note_shown(false);
        }
    }

    fn sample(&mut self, s: &EngineStatsLite) {
        let x = &mut self.session;
        let now = Instant::now();
        x.since.get_or_insert(now);
        if now - *x.last_sample.get_or_insert(now) < SAMPLE {
            return;
        }
        x.last_sample = Some(now);
        x.samples += 1;
        x.fps_sum += s.received_fps;
        x.loss_sum += s.loss;
        if s.loss > 0.03 {
            x.weak += 1;
        }
        if s.rtt_ms > 0.0 {
            x.rtt_sum += s.rtt_ms;
            x.rtt_count += 1;
        }
    }

    /// The stream page closed: its summary, when it lasted long enough.
    pub fn end(&mut self, app: &AppWindow) {
        let x = std::mem::take(&mut self.session);
        let g = app.global::<YayinNotu>();
        g.set_weak_shown(false);
        g.set_note_shown(false);
        let Some(since) = x.since.filter(|_| x.samples >= MIN_SAMPLES) else { return };
        let s = summary(&x, since.elapsed(), self.internet, self.wanted_fps);
        g.set_summary_line(s.line.into());
        g.set_summary_verdict(s.verdict.into());
        g.set_summary_advice(if crate::prefs::suggest_lower_quality() { s.advice.into() } else { Default::default() });
        g.set_summary_shown(true);
        self.summary_since = Some(Instant::now());
    }
}

fn summary(x: &Session, lasted: Duration, internet: bool, wanted_fps: f64) -> Summary {
    let n = x.samples.max(1) as f64;
    let (fps, loss, weak) = (x.fps_sum / n, x.loss_sum / n, x.weak as f64 / n);
    let rtt = if x.rtt_count > 0 { x.rtt_sum / x.rtt_count as f64 } else { 0.0 };
    let minutes = (lasted.as_secs_f64() / 60.0).round().max(1.0);
    let whole = |v: f64| format!("{:.0}", v.round());
    let (verdict, advice) = if weak > 0.1 || loss > 0.03 {
        (
            tr_args("Takılmaların çoğu ağdan geldi: oyunun %1'inde paket kaybı vardı.", &[&crate::i18n::pct(whole(weak * 100.0))]),
            tr(if internet {
                "Öneri: Yayın ayarlarında bit hızını düşür ya da 720p'ye geç; mümkünse Wi-Fi yerine kablo kullan."
            } else {
                "Öneri: PS5'i kabloyla bağla ya da 5 GHz Wi-Fi kullan; modemle arasındaki mesafeyi kısalt."
            }),
        )
    } else if rtt > 80.0 {
        (
            tr_args("Gecikme yüksekti (ortalama %1 ms).", &[&whole(rtt)]),
            tr("Öneri: İnternet üzerinden oynarken bu normaldir; aynı ağda olduğunda gecikme düşer. Arka planda indirme varsa durdur."),
        )
    } else if wanted_fps > 0.0 && fps < wanted_fps * 0.85 {
        (
            tr_args("Ağ iyiydi ama görüntü bu bilgisayarda yavaş işlendi (ortalama %1 fps).", &[&whole(fps)]),
            tr("Öneri: Görüntü ayarlarında iyileştirmeyi ya da ara kare üretimini bir kademe düşür."),
        )
    } else {
        (tr("Bağlantın sorunsuzdu."), String::new())
    };
    let rtt_text = if rtt > 0.0 { format!("{} ms", whole(rtt)) } else { "—".to_owned() };
    let line = tr_args(
        "%1 dk · ortalama %2 fps · paket kaybı %3 · gecikme %4",
        &[&whole(minutes), &whole(fps), &crate::i18n::pct(format!("{:.1}", loss * 100.0)), &rtt_text],
    );
    Summary { line, verdict, advice }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(fps: f64, loss: f64, weak: u32, rtt: f64) -> Session {
        Session {
            samples: 100,
            fps_sum: fps * 100.0,
            loss_sum: loss * 100.0,
            weak,
            rtt_sum: rtt * 10.0,
            rtt_count: 10,
            ..Default::default()
        }
    }

    #[test]
    fn verdicts() {
        let min = Duration::from_secs(47 * 60);
        let good = summary(&session(59.6, 0.001, 0, 12.0), min, false, 60.0);
        assert_eq!(good.line, "47 dk · ortalama 60 fps · paket kaybı %0.1 · gecikme 12 ms");
        assert_eq!((good.verdict.as_str(), good.advice.as_str()), ("Bağlantın sorunsuzdu.", ""));
        assert!(summary(&session(58.0, 0.05, 18, 64.0), min, true, 60.0).verdict.contains("%18"));
        assert!(summary(&session(59.0, 0.0, 0, 95.0), min, true, 60.0).verdict.contains("95 ms"));
        assert!(summary(&session(40.0, 0.0, 0, 5.0), min, false, 60.0).verdict.contains("40 fps"));
    }
}
