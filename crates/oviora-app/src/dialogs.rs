// diyalog: the generic dialogs of ui/dialogs.slint: VConfirm (a yes/no card with a callback), the PS5 keyboard
// (ConsoleKeyboardDialog.qml) and the PS5 stream source (Ps5SourceDialog.qml: the saved PS5s of the Rust app's
// folder and, read only, the installed app's; pairing; Uyandır; the stream settings the next connection asks for).
use std::cell::RefCell;
use std::rc::Rc;

use oviora_remoteplay::types::{Codec, VideoProfile};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::live::PlayTarget;
use crate::{AppWindow, Diyalog, Ps5SourceItem};

type Answer = Box<dyn FnOnce(bool)>;

/// A row of the source list
#[derive(Clone)]
struct Source {
    label: String,
    host: String,
    /// The file in the Rust app's folder if the pairing is ours (only those can be removed)
    own: Option<std::path::PathBuf>,
    video: VideoProfile,
    view_only: bool,
    /// The WAKEUP credential (from the registration key)
    wake: Option<u64>,
}
type KeyboardAnswer = Box<dyn FnOnce(Option<String>)>;

struct Ctx {
    app: slint::Weak<AppWindow>,
    play: Rc<dyn Fn(PlayTarget)>,
    confirm: RefCell<Option<Answer>>,
    keyboard: RefCell<Option<KeyboardAnswer>>,
    /// The rows of the source list
    sources: RefCell<Vec<Source>>,
}

thread_local! {
    static CTX: RefCell<Option<Rc<Ctx>>> = const { RefCell::new(None) };
}

fn ctx() -> Option<Rc<Ctx>> {
    CTX.with(|c| c.borrow().clone())
}

/// Binds the dialogs (main.rs, once); `play` is the same handler as "Oyna"
pub fn init(app: &AppWindow, play: Rc<dyn Fn(PlayTarget)>) {
    let c = Rc::new(Ctx {
        app: app.as_weak(),
        play,
        confirm: RefCell::new(None),
        keyboard: RefCell::new(None),
        sources: RefCell::new(Vec::new()),
    });
    CTX.with(|x| *x.borrow_mut() = Some(c));
    let d = app.global::<Diyalog>();
    d.on_confirm_done(|yes| {
        let Some(c) = ctx() else { return };
        if let Some(app) = c.app.upgrade() {
            app.global::<Diyalog>().set_confirm_open(false);
        }
        let answer = c.confirm.borrow_mut().take();
        if let Some(f) = answer {
            f(yes);
        }
    });
    d.on_keyboard_done(|ok, text| {
        let Some(c) = ctx() else { return };
        if let Some(app) = c.app.upgrade() {
            let d = app.global::<Diyalog>();
            d.set_keyboard_open(false);
            d.set_keyboard_text(SharedString::new());
        }
        let answer = c.keyboard.borrow_mut().take();
        if let Some(f) = answer {
            f(ok.then(|| text.to_string()));
        }
    });
    d.on_source_picked(picked);
    d.on_source_wake(wake);
    d.on_source_pair(|| {
        let Some(c) = ctx() else { return };
        let host = c.app.upgrade().map(|a| a.global::<Diyalog>().get_source_host().to_string()).unwrap_or_default();
        let target = (!host.trim().is_empty()).then(|| lan_target(String::new(), host.trim().to_string()));
        crate::pair::open(target);
        if let Some(app) = c.app.upgrade() {
            // The pairing card opens over the source; once paired it plays, so the source closes
            app.global::<Diyalog>().set_source_open(false);
        }
    });
    d.on_source_forget(|i| {
        let Some(c) = ctx() else { return };
        let row = c.sources.borrow().get(i as usize).cloned();
        let Some(Source { label, own: Some(path), .. }) = row else { return };
        confirm(
            "Eşleştirmeyi kaldır",
            &format!("{label} bu bilgisayardan kaldırılsın mı? Sonra yeniden eşleştirmen gerekir."),
            "Kaldır",
            true,
            move |yes| {
                if yes {
                    let _ = std::fs::remove_file(&path);
                    let _ = std::fs::remove_file(path.with_extension("name"));
                    refresh_sources();
                }
            },
        );
    });
    d.on_source_done(|apply| {
        let Some(c) = ctx() else { return };
        let Some(app) = c.app.upgrade() else { return };
        let d = app.global::<Diyalog>();
        d.set_source_open(false);
        if !apply {
            return;
        }
        let host = d.get_source_host().trim().to_string();
        if host.is_empty() {
            return;
        }
        let name = c
            .sources
            .borrow()
            .iter()
            .find(|s| s.host.eq_ignore_ascii_case(&host))
            .map(|s| s.label.clone())
            .unwrap_or_else(|| "PS5".into());
        let registered = crate::pair::is_registered(&host);
        let target = PlayTarget::Lan { name, address: host, host_id: String::new(), ready: true, running_app: String::new(), registered };
        if registered {
            (c.play)(target);
        } else {
            crate::pair::open(Some(target));
        }
    });
}

fn lan_target(name: String, address: String) -> PlayTarget {
    PlayTarget::Lan { name, address, host_id: String::new(), ready: true, running_app: String::new(), registered: false }
}

/// A yes/no card (VConfirm); `then(true)` on the accept button
#[allow(dead_code)] // also for the screens still to come
pub fn confirm(title: &str, text: &str, accept: &str, danger: bool, then: impl FnOnce(bool) + 'static) {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    // A card still open answers "no" first
    if let Some(prev) = c.confirm.borrow_mut().take() {
        prev(false);
    }
    *c.confirm.borrow_mut() = Some(Box::new(then));
    let d = app.global::<Diyalog>();
    d.set_confirm_title(title.into());
    d.set_confirm_text(text.into());
    d.set_confirm_accept(accept.into());
    d.set_confirm_reject("Vazgeç".into());
    d.set_confirm_danger(danger);
    d.set_confirm_open(true);
}

/// The PS5 asked for text (its on-screen keyboard): `then(Some(text))` on Tamam, None on Vazgeç
#[allow(dead_code)] // wired when the session reports the PS5 keyboard
pub fn keyboard(initial: &str, then: impl FnOnce(Option<String>) + 'static) {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    if let Some(prev) = c.keyboard.borrow_mut().take() {
        prev(None);
    }
    *c.keyboard.borrow_mut() = Some(Box::new(then));
    let d = app.global::<Diyalog>();
    d.set_keyboard_text(initial.into());
    d.set_keyboard_open(true);
}

/// Opens the PS5 stream source; `streaming` while a stream runs ("Uygula ve yeniden bağlan")
#[allow(dead_code)] // opened from the stream menu and --dialog-shots
pub fn open_source(streaming: bool) {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    let d = app.global::<Diyalog>();
    d.set_source_streaming(streaming);
    d.set_source_status(SharedString::new());
    refresh_sources();
    let first = c.sources.borrow().first().map(|s| s.host.clone());
    d.set_source_selected(if first.is_some() { 0 } else { -1 });
    d.set_source_host(first.clone().unwrap_or_default().into());
    if first.is_some() {
        picked(0);
    }
    d.set_source_open(true);
}

/// Fills the stream settings saved with the source row `i`
fn picked(i: i32) {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    let Some(s) = c.sources.borrow().get(i as usize).cloned() else { return };
    let d = app.global::<Diyalog>();
    let v = &s.video;
    d.set_source_quality(match (v.height >= 1080, v.fps >= 60) {
        (false, false) => 0,
        (false, true) => 1,
        (true, false) => 2,
        (true, true) => 3,
    });
    let mbps = i64::from(v.bitrate_kbps / 1000);
    let steps = [5i64, 10, 15, 20, 30, 50, 80, 100];
    let nearest = steps.iter().enumerate().min_by_key(|(_, m)| (**m - mbps).abs()).map(|(i, _)| i);
    d.set_source_bitrate(nearest.unwrap_or(2) as i32);
    d.set_source_codec(match v.codec {
        Codec::H265 => 1,
        Codec::H265Hdr => 2,
        _ => 0,
    });
    d.set_source_view_only(s.view_only);
}

/// "Uyandır": the PS5 WAKEUP packet (discovery port 9302) with the selected pairing's credential
fn wake() {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    let d = app.global::<Diyalog>();
    let selected = d.get_source_selected();
    let row = if selected >= 0 { c.sources.borrow().get(selected as usize).cloned() } else { None };
    let Some(Source { host, wake: Some(credential), .. }) = row else {
        d.set_source_status("Uyandırmak için kayıtlı bir PS5 seç.".into());
        return;
    };
    let packet = oviora_proto::discovery::DiscoveryPacket::wakeup_ps5(credential).encode_wire();
    let sent = packet.ok().and_then(|bytes| {
        let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        sock.send_to(&bytes, (host.as_str(), oviora_proto::discovery::DISCOVERY_PORT_PS5)).ok()
    });
    d.set_source_status(
        if sent.is_some() {
            "Uyandırma isteği gönderildi; PS5'in açılması birkaç saniye sürebilir."
        } else {
            "Uyandırma isteği gönderilemedi. Adresi kontrol et."
        }
        .into(),
    );
}

/// The stream settings chosen in the source dialog, as the profile the next connection asks for
#[allow(dead_code)] // read by the session hookup (stream.rs) when it takes settings
pub fn chosen_video() -> VideoProfile {
    let Some(app) = ctx().and_then(|c| c.app.upgrade()) else { return VideoProfile::default() };
    let d = app.global::<Diyalog>();
    let (width, height, fps) = match d.get_source_quality() {
        0 => (1280, 720, 30),
        1 => (1280, 720, 60),
        2 => (1920, 1080, 30),
        _ => (1920, 1080, 60),
    };
    let mbps = [5, 10, 15, 20, 30, 50, 80, 100][d.get_source_bitrate().clamp(0, 7) as usize];
    let codec = match d.get_source_codec() {
        1 => Codec::H265,
        2 => Codec::H265Hdr,
        _ => Codec::H264,
    };
    VideoProfile { width, height, fps, bitrate_kbps: mbps * 1000, codec }
}

/// The decoding and colour sampling chosen in the source dialog: (0 Otomatik / 1 Yazılım / 2 Donanım, İnce)
#[allow(dead_code)] // read by the session hookup (stream.rs) when it takes settings
pub fn chosen_decode() -> (i32, bool) {
    let Some(app) = ctx().and_then(|c| c.app.upgrade()) else { return (0, false) };
    let d = app.global::<Diyalog>();
    (d.get_source_decode().clamp(0, 2), d.get_source_sampling() == 1)
}

/// "PS5 · d4e5f6" from the console's MAC (its last six hex digits), "PS5" without one
fn short_label(console_id: &str) -> String {
    match console_id.get(console_id.len().saturating_sub(6)..) {
        Some(tail) if !tail.is_empty() => format!("PS5 · {tail}"),
        _ => "PS5".to_string(),
    }
}

fn refresh_sources() {
    let Some(c) = ctx() else { return };
    let Some(app) = c.app.upgrade() else { return };
    let row = |s: &oviora_rp::profile::SavedConsole, label: String, own: Option<std::path::PathBuf>| Source {
        label,
        host: s.host.clone(),
        own,
        video: s.video,
        view_only: s.view_only,
        wake: oviora_proto::discovery::wakeup_credential_from_regist_key(&s.lan_target().regist_key).ok(),
    };
    let mut rows: Vec<Source> = Vec::new();
    if let Some(dir) = crate::pair::own_dir() {
        for s in oviora_rp::profile::load_all(&dir) {
            let file = dir.join(format!("{}.dat", s.id));
            let label = crate::pair::saved_name(&file).unwrap_or_else(|| short_label(&s.console_id));
            rows.push(row(&s, label, Some(file)));
        }
    }
    // The installed app's pairings: read only
    if let Some(dir) = oviora_rp::profile::default_dir() {
        for s in oviora_rp::profile::load_all(&dir) {
            if rows.iter().any(|r| r.host.eq_ignore_ascii_case(&s.host)) {
                continue;
            }
            rows.push(row(&s, short_label(&s.console_id), None));
        }
    }
    let items: Vec<Ps5SourceItem> = rows
        .iter()
        .map(|r| Ps5SourceItem {
            id: r.host.clone().into(),
            label: r.label.clone().into(),
            note: r.host.clone().into(),
            own: r.own.is_some(),
        })
        .collect();
    *c.sources.borrow_mut() = rows;
    app.global::<Diyalog>().set_sources(ModelRc::new(VecModel::from(items)));
}
