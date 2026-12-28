//! İstatistikler: the numbers of the panel over the picture (ui/stats.slint), as the C++ app grouped them
//! (StreamSession.cpp tickStatsOverlay), from the engine's stats and `oviora_engine_frame_stats_json`.
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};

use serde_json::Value;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::engine::{EngineHandle, Stats};
use crate::i18n::{self, tr, tr_args};
use crate::{AppWindow, Istatistik, StatGroup, StatRow};

const PLAIN: i32 = 0;
const GOOD: i32 = 1;
const WATCH: i32 = 2;
const BAD: i32 = 3;
const OFF: i32 = 4;

/// Stages measured lately -> readings without them since: they keep their row that long, so the panel does not jump
type Seen = HashMap<String, u32>;
const KEPT: u32 = 5;

thread_local! {
    static SEEN: RefCell<Seen> = RefCell::new(Seen::new());
    static RATES: RefCell<VecDeque<f64>> = const { RefCell::new(VecDeque::new()) };
}

/// The decimal comma of Turkish and German
fn num(v: f64, decimals: usize) -> String {
    let t = format!("{v:.decimals$}");
    if i18n::current_language() == "en" { t } else { t.replace('.', ",") }
}
fn ms(v: f64) -> String {
    format!("{} ms", num(v, if v < 10.0 { 2 } else { 1 }))
}
/// A rate that needs some seconds to form
fn rate(v: f64, unit: &str) -> String {
    if v > 0.0 { format!("{}{unit}", num(v, 0)) } else { "–".into() }
}
fn row(label: String, value: String, tone: i32) -> StatRow {
    StatRow { label: label.into(), value: value.into(), tone }
}
fn group(title: &str, rows: Vec<StatRow>) -> StatGroup {
    let rows = if rows.is_empty() { vec![row(tr("Ölçülüyor"), "…".into(), OFF)] } else { rows };
    StatGroup { title: tr(title).into(), rows: ModelRc::new(VecModel::from(rows)) }
}

pub fn clear(app: &AppWindow) {
    crate::glass::with(app, |glass| glass.global::<Istatistik>().set_strip(ModelRc::default()));
    SEEN.with(|s| s.borrow_mut().clear());
    RATES.with(|r| r.borrow_mut().clear());
}

/// Once a second while the panel is on
pub fn show(app: &AppWindow, e: &EngineHandle, s: &Stats, internet: bool) {
    let f = e.frame_stats_json().ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(Value::Null);
    let v = Numbers { s, f: &f, internet, missed: crate::stream_menu::missed_lately() };
    let Some(glass) = crate::glass::layer(app) else { return };
    let g = glass.global::<Istatistik>();
    let (left, right) = SEEN.with(|seen| v.groups(&mut seen.borrow_mut()));
    g.set_left(ModelRc::new(VecModel::from(left)));
    g.set_right(ModelRc::new(VecModel::from(right)));
    g.set_strip(ModelRc::new(VecModel::from(v.strip())));
    RATES.with(|r| {
        let mut r = r.borrow_mut();
        r.push_back(s.present_fps);
        while r.len() > 60 {
            r.pop_front();
        }
        g.set_graph(rate_path(&r).into());
        let (low, high) = r.iter().fold((f64::MAX, 0f64), |(l, h), &v| (l.min(v), h.max(v)));
        g.set_graph_text(tr_args("Ekrandaki kare hızı · son 60 saniye · en az %1, en çok %2", &[&num(low, 0), &num(high, 0)]).into());
    });
}

/// The rates on a 512 x 40 grid (ui/stats.slint draws it 1:1), the newest at the right edge
fn rate_path(r: &VecDeque<f64>) -> String {
    if r.len() < 2 {
        return String::new();
    }
    let top = r.iter().fold(1f64, |m, &v| m.max(v)) * 1.15;
    let mut path = String::new();
    for (i, v) in r.iter().enumerate() {
        let x = 512.0 - (r.len() - 1 - i) as f64 * (512.0 / 59.0);
        path += &format!("{}{x:.1},{:.1}", if i == 0 { "M" } else { "L" }, 37.0 - v / top * 34.0);
    }
    path
}

struct Numbers<'a> {
    s: &'a Stats,
    f: &'a Value,
    internet: bool,
    /// Frames missed in the last minute
    missed: u64,
}

impl Numbers<'_> {
    fn get(&self, key: &str) -> Option<f64> {
        self.f.get(key).and_then(Value::as_f64)
    }
    fn remote(&self) -> bool {
        self.s.remote_play != 0
    }
    fn rate(&self) -> f64 {
        if self.remote() { self.s.remote_received_fps } else { self.s.source_fps }
    }
    fn rate_tone(&self) -> i32 {
        match self.get("requested_fps") {
            Some(want) if self.remote() && self.rate() > 0.0 && self.rate() < want * 0.9 => WATCH,
            _ => PLAIN,
        }
    }
    fn loss_tone(&self) -> i32 {
        if self.s.remote_packet_loss > 0.01 { BAD } else { PLAIN }
    }
    fn load_tone(load: f64) -> i32 {
        if load > 90.0 { BAD } else if load > 75.0 { WATCH } else { PLAIN }
    }

    fn strip(&self) -> Vec<StatRow> {
        let s = self.s;
        let mut out = vec![
            row("FPS".into(), num(s.present_fps, 0), PLAIN),
            row(tr("1% en düşük"), rate(s.present_low1_fps, ""), PLAIN),
        ];
        if self.remote() {
            out.push(row("Mbps".into(), num(s.remote_mbps, 1), PLAIN));
            if s.remote_rtt_ms >= 0.0 {
                out.push(row(tr("Gecikme"), ms(s.remote_rtt_ms), if s.remote_rtt_ms > 80.0 { BAD } else { PLAIN }));
            }
            out.push(row(tr("Kayıp"), percent(s.remote_packet_loss * 100.0, 1), self.loss_tone()));
        }
        if let Some(load) = self.get("gpu_load") {
            out.push(row("GPU".into(), percent(load, 0), Self::load_tone(load)));
        }
        out
    }

    fn groups(&self, seen: &mut Seen) -> (Vec<StatGroup>, Vec<StatGroup>) {
        // Two columns of about the same height
        let left = vec![
            group(if self.remote() { "Yayın" } else { "Video" }, self.stream()),
            group("Gecikme", self.delay()),
            group("İşleme", self.picture()),
        ];
        let mut right = Vec::new();
        if self.remote() {
            right.push(group("Kayıplar", self.losses()));
        }
        right.push(group("Donanım", self.hardware()));
        right.push(group("GPU maliyeti", self.stages(seen)));
        (left, right)
    }

    fn stream(&self) -> Vec<StatRow> {
        let s = self.s;
        let mut out = Vec::new();
        if s.source_width > 0 {
            let hdr = if s.source_hdr != 0 { " HDR" } else { "" };
            out.push(row(tr("Çözünürlük"), format!("{} × {}{hdr}", s.source_width, s.source_height), PLAIN));
        }
        if !self.remote() {
            out.push(row(tr("Kare hızı"), format!("{} fps", num(s.source_fps, 0)), PLAIN));
            return out;
        }
        let codec = match self.get("codec").map(|c| c as i64) {
            Some(0) => "H.264",
            Some(2) => "H.265 HDR",
            _ => "H.265",
        };
        out.push(row(tr("Kodek"), codec.into(), PLAIN));
        let of = |got: String, want: Option<f64>| match want {
            Some(w) => format!("{got} / {}", num(w, 0)),
            None => got,
        };
        out.push(row(tr("Bit hızı (gelen / istenen)"), format!("{} Mbps", of(num(s.remote_mbps, 1), self.get("requested_mbps"))), PLAIN));
        out.push(row(tr("Kare hızı (gelen / PS5)"), format!("{} fps", of(num(self.rate(), 0), self.get("requested_fps"))), self.rate_tone()));
        out.push(row(tr("Bağlantı"), tr(if self.internet { "İnternet" } else { "Ev ağı" }), PLAIN));
        out
    }

    fn delay(&self) -> Vec<StatRow> {
        let s = self.s;
        let mut out = Vec::new();
        if self.remote() && s.remote_rtt_ms >= 0.0 {
            out.push(row(tr("Ağ (PS5 gidiş-dönüş)"), ms(s.remote_rtt_ms), if s.remote_rtt_ms > 80.0 { BAD } else { PLAIN }));
        }
        if let Some(q) = self.get("queue_ms") {
            out.push(row(tr("Kod çözücü sırası"), ms(q), PLAIN));
        }
        if s.decode_mean_ms >= 0.0 {
            let p95 = if s.decode_p95_ms >= 0.0 { ms(s.decode_p95_ms) } else { "—".into() };
            out.push(row(tr("Kod çözme (ort. / P95)"), format!("{} / {p95}", ms(s.decode_mean_ms)), PLAIN));
        }
        if let Some(t) = self.get("to_screen_p95_ms") {
            out.push(row(tr("Gelişten ekrana (P95)"), ms(t), if t > 50.0 { WATCH } else { PLAIN }));
        }
        out.push(row(tr("Sunum gecikmesi"), ms(s.late_ms.max(0.0)), PLAIN));
        out
    }

    fn losses(&self) -> Vec<StatRow> {
        let count = |label: &str, n: f64, tone: i32| row(tr(label), format!("{n:.0}"), tone);
        let mut out = vec![
            row(tr("Paket kaybı"), percent(self.s.remote_packet_loss * 100.0, 1), self.loss_tone()),
            count("Atlanan kare (son 1 dk)", self.missed as f64, if self.missed > 0 { WATCH } else { PLAIN }),
        ];
        if let Some(n) = self.get("frames_lost") {
            out.push(count("Kayıp kare", n, if n > 0.0 { BAD } else { PLAIN }));
        }
        if let Some(n) = self.get("idr_requests") {
            out.push(count("Tam kare (IDR) isteği", n, if n > 1.0 { WATCH } else { PLAIN }));
        }
        out
    }

    fn hardware(&self) -> Vec<StatRow> {
        let s = self.s;
        let mut out = Vec::new();
        if let Some(load) = self.get("gpu_load") {
            out.push(row(tr("GPU kullanımı"), percent(load, 0), Self::load_tone(load)));
        }
        if s.vram_budget_mib > 0 {
            let gb = |mib: u64| num(mib as f64 / 1024.0, 1);
            let tone = if s.vram_usage_mib > s.vram_budget_mib * 9 / 10 { BAD } else { PLAIN };
            out.push(row(tr("Video belleği"), format!("{} / {} GB", gb(s.vram_usage_mib), gb(s.vram_budget_mib)), tone));
        }
        if self.remote() {
            let hw = s.remote_hardware_decode != 0;
            out.push(row(tr("Kod çözücü"), tr(if hw { "Donanım" } else { "Yazılım" }), if hw { PLAIN } else { WATCH }));
        }
        if s.display_refresh_hz > 0.0 {
            // 4: variable refresh runs right now
            let vrr = if s.display_vrr == 4 { " · VRR" } else { "" };
            out.push(row(tr("Ekran"), format!("{} Hz{vrr}", num(s.display_refresh_hz, 0)), PLAIN));
        }
        out
    }

    fn picture(&self) -> Vec<StatRow> {
        let s = self.s;
        let state = |on: bool| (tr(if on { "Açık" } else { "Kapalı" }), if on { GOOD } else { OFF });
        let mut out = Vec::new();
        if s.output_width > 0 {
            out.push(row(tr("Çıkış çözünürlüğü"), format!("{} × {}", s.output_width, s.output_height), PLAIN));
        }
        out.push(row(tr("Ekrandaki kare hızı"), format!("{} fps", num(s.present_fps, 0)), PLAIN));
        out.push(row(tr("1% en düşük"), rate(s.present_low1_fps, " fps"), PLAIN));
        let mult = self.get("multiplier").unwrap_or(1.0) as i64;
        if mult > 1 {
            if let (Some(real), Some(made)) = (self.get("real_fps"), self.get("generated_fps")) {
                out.push(row(tr("Gerçek / üretilen kare"), format!("{} / {}", num(real, 0), num(made, 0)), PLAIN));
            }
            let method = match self.get("fg_backend").map(|b| b as i64) {
                Some(0) => "DLSS",
                Some(1) => "XeSS",
                Some(2) => "FSR 3",
                Some(3) => "FSR 4",
                Some(4) => "NVIDIA VFG",
                _ => "ANR",
            };
            out.push(row(tr("Ara kare"), format!("{method} · {mult}×"), if s.fg_active != 0 { GOOD } else { WATCH }));
        } else {
            out.push(row(tr("Ara kare"), tr("Kapalı"), OFF));
        }
        for (label, on) in [("Süper çözünürlük", s.sr_active), ("Neural Rendering (NR)", s.nr_active)] {
            let (text, tone) = state(on != 0);
            out.push(row(tr(label), text, tone));
        }
        if s.video_hdr_active != 0 {
            out.push(row("RTX Video HDR".into(), tr("Açık"), GOOD));
        }
        out
    }

    /// The engine's GPU timestamps, mean of the last second
    fn stages(&self, seen: &mut Seen) -> Vec<StatRow> {
        let gpu = |key: &str| self.f.get("gpu").and_then(|g| g.get(key)).and_then(Value::as_f64);
        let numbered = |label: &str, k: usize| if k == 0 { tr(label) } else { tr_args(&format!("{label} %1"), &[&(k + 1).to_string()]) };
        let mut list = vec![(tr("Giriş"), gpu("input"))];
        list.extend((0..6).map(|k| (numbered("Renk", k), gpu(&format!("color{k}")))));
        list.extend((0..2).map(|k| (numbered("Kenar yumuşatma", k), gpu(&format!("aa{k}")))));
        list.push((tr("Süper çözünürlük"), gpu("sr")));
        list.push((tr("Optik akış"), gpu("flow")));
        // Every layer marks the shared slot; with two or more each has its own time
        let layers: Vec<Option<f64>> = (0..4).map(|k| gpu(&format!("nr{k}"))).collect();
        let measured = layers.iter().flatten().count();
        let name = |k: usize| tr_args("NR katman %1", &[&(k + 1).to_string()]);
        if measured >= 2 || (measured == 0 && seen.contains_key(&name(0))) {
            list.extend(layers.into_iter().enumerate().map(|(k, t)| (name(k), t)));
        } else {
            list.push(("NR".into(), gpu("nr")));
        }
        list.push((tr("Artık düzeltme"), gpu("residual")));
        list.push((tr("Ara kare"), gpu("fg")));
        list.push(("HDR".into(), gpu("hdr")));
        list.push((tr("Sunum"), gpu("present")));
        let mut out = Vec::new();
        for (label, t) in list {
            if let Some(tone) = keeps(seen, &label, t.is_some()) {
                out.push(row(label, t.map_or("—".into(), ms), tone));
            }
        }
        let label = tr("Toplam / kare bütçesi");
        let total = self.get("total_ms").filter(|t| *t > 0.005);
        if let Some(tone) = keeps(seen, &label, total.is_some()) {
            let (text, tone) = match (total, self.get("budget_ms")) {
                (Some(t), Some(b)) => (format!("{} / {}", ms(t), ms(b)), if t > b * 0.9 { BAD } else if t > b * 0.7 { WATCH } else { tone }),
                (Some(t), None) => (ms(t), tone),
                _ => ("—".into(), tone),
            };
            out.push(row(label, text, tone));
        }
        out
    }
}

/// Whether a stage has a row now, and that row's tone
fn keeps(seen: &mut Seen, label: &str, measured: bool) -> Option<i32> {
    if measured {
        seen.insert(label.to_string(), 0);
        return Some(PLAIN);
    }
    let missed = seen.get_mut(label)?;
    *missed += 1;
    if *missed > KEPT {
        seen.remove(label);
        return None;
    }
    Some(OFF)
}

/// "%12" in Turkish, "12%" elsewhere
fn percent(v: f64, decimals: usize) -> String {
    i18n::pct(num(v, decimals))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_second_is_at_the_right_edge() {
        let r: VecDeque<f64> = [60.0, 120.0, 0.0].into();
        let p = rate_path(&r);
        assert!(p.starts_with("M494.6,") && p.contains("L512.0,37.0"), "{p}");
        assert!(rate_path(&[1.0].into()).is_empty());
    }

    #[test]
    fn a_measured_stage_keeps_its_row() {
        let s = Stats::default();
        let mut seen = Seen::new();
        let first: Value = serde_json::from_str(r#"{"gpu":{"input":0.5,"nr0":2.0,"nr1":3.0},"total_ms":6.0,"budget_ms":16.7}"#).unwrap();
        let n = Numbers { s: &s, f: &first, internet: false, missed: 0 }.stages(&mut seen).len();
        assert_eq!(n, 4);
        let quiet = |seen: &mut Seen| Numbers { s: &s, f: &Value::Null, internet: false, missed: 0 }.stages(seen);
        let rows = quiet(&mut seen);
        assert!(rows.len() == 4 && rows.iter().all(|r| r.value == "—"));
        for _ in 0..KEPT {
            quiet(&mut seen);
        }
        assert!(quiet(&mut seen).is_empty(), "a stage that no longer runs leaves the panel");
    }
}
