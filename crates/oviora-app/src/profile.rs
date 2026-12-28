//! The profile picture and the password (ui/profile.slint, ui/profile-bridge.slint).
//!
//! A picture is one small square JPEG on the server. The app makes it: it cuts the square out of the chosen file, draws
//! it anew at 256 x 256 and sends only that, so neither the file nor what a camera wrote beside it (the place, the
//! date) leaves the computer. Whoever never chose one gets their PSN picture, when a PSN account with "Oyun bilgisi" is
//! linked. Pictures of others are kept in memory only, round and in the size they are shown.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::time::{Duration, Instant};

use base64::Engine as _;
use image::imageops::{self, FilterType};
use image::{DynamicImage, ImageDecoder as _, ImageReader, RgbImage, RgbaImage};
use oviora_platform::PlatformService;
use serde_json::{Map, Value, json};
use slint::{ComponentHandle, Image, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer, SharedString};

use crate::i18n::tr;
use crate::{AppWindow, Profil};

/// The server takes exactly this square, and no more bytes than this (lib.php AVATAR_*)
const SIDE: u32 = 256;
const MOST_BYTES: usize = 45_000;
/// Of a chosen file
const MOST_FILE: u64 = 40 * 1024 * 1024;
const MOST_PIXELS: u32 = 16_000;
/// The picture that is cut from is no larger: zoomed in five times it still has 256 px
const WORK: u32 = 1600;
/// The cutting window's square (ui/profile.slint), and what stands beside the circle: that window's ground
const PREVIEW: f32 = 300.0;
const GROUND: [f32; 3] = [24.0, 22.0, 32.0];
/// Behind a see-through picture
const BACK: [f32; 3] = [58.0, 55.0, 72.0];

struct Crop {
    picture: RgbImage,
    /// The middle of the square, in the picture's pixels
    at: (f32, f32),
    zoom: f32,
}

struct State {
    app: slint::Weak<AppWindow>,
    service: Option<PlatformService>,
    handle: tokio::runtime::Handle,
    /// Lower case name -> the picture's name on the server
    who: RefCell<HashMap<String, String>>,
    /// Picture names -> the picture; None while it is on its way or when it did not come (since when)
    pictures: RefCell<HashMap<String, Result<RgbImage, Instant>>>,
    /// Round and ready: (picture name, width in px)
    round: RefCell<HashMap<(String, u32), Image>>,
    hidden: Cell<bool>,
    crop: RefCell<Option<Crop>>,
    /// The PSN picture was asked for in this run
    asked_psn: Cell<bool>,
    /// --read-only: nothing is sent by itself
    read_only: bool,
}

thread_local! {
    static STATE: RefCell<Option<std::rc::Rc<State>>> = const { RefCell::new(None) };
}

fn state() -> Option<std::rc::Rc<State>> {
    STATE.with(|s| s.borrow().clone())
}

fn on_ui(f: impl FnOnce(&State) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(s) = state() {
            f(&s);
        }
    });
}

pub fn init(app: &AppWindow, handle: tokio::runtime::Handle, service: Option<PlatformService>) {
    let st = std::rc::Rc::new(State {
        app: app.as_weak(),
        service,
        handle,
        who: RefCell::default(),
        pictures: RefCell::default(),
        round: RefCell::default(),
        hidden: Cell::new(false),
        crop: RefCell::default(),
        asked_psn: Cell::new(false),
        read_only: std::env::args().any(|a| a == "--read-only"),
    });
    STATE.with(|s| *s.borrow_mut() = Some(st));
    let g = app.global::<Profil>();
    g.on_picture_of(|_, who, size| state().and_then(|s| s.picture(&who, size)).unwrap_or_default());
    g.on_choose(|| {
        crate::folders::pick(crate::folders::Kind::Picture, crate::folders::pictures(), |path| {
            if let Some(s) = state() {
                s.load(&path);
            }
        });
    });
    g.on_use_psn(|| {
        if let Some(s) = state() {
            s.take_psn(true);
        }
    });
    g.on_remove(|| {
        if let Some(s) = state() {
            s.send("avatar_clear", Map::new(), false);
        }
    });
    g.on_crop_moved(|dx, dy| {
        if let Some(s) = state() {
            s.crop_change(|c| {
                let side = c.side();
                c.at.0 -= dx * side;
                c.at.1 -= dy * side;
            });
        }
    });
    g.on_crop_zoomed(|z| {
        if let Some(s) = state() {
            s.crop_change(|c| c.zoom = z.clamp(1.0, 5.0));
        }
    });
    g.on_crop_save(|| {
        if let Some(s) = state() {
            s.crop_save();
        }
    });
    g.on_open_password(|| {
        if let Some(s) = state() {
            s.open_password();
        }
    });
    g.on_password_save(|| {
        if let Some(s) = state() {
            s.save_password();
        }
    });
}

impl Crop {
    fn side(&self) -> f32 {
        self.picture.width().min(self.picture.height()) as f32 / self.zoom
    }

    /// The square never leaves the picture
    fn keep_in(&mut self) {
        let half = self.side() / 2.0;
        let (w, h) = (self.picture.width() as f32, self.picture.height() as f32);
        self.at.0 = self.at.0.clamp(half, (w - half).max(half));
        self.at.1 = self.at.1.clamp(half, (h - half).max(half));
    }

    fn cut(&self, size: u32, filter: FilterType) -> RgbImage {
        let side = self.side().max(1.0);
        let (x, y) = ((self.at.0 - side / 2.0).max(0.0) as u32, (self.at.1 - side / 2.0).max(0.0) as u32);
        let side = (side as u32).max(1);
        imageops::resize(&*imageops::crop_imm(&self.picture, x, y, side, side), size, size, filter)
    }
}

impl State {
    fn global(&self, f: impl FnOnce(&Profil)) {
        if let Some(app) = self.app.upgrade() {
            f(&app.global::<Profil>());
        }
    }

    fn renew(&self) {
        self.global(|g| g.set_rev(g.get_rev().wrapping_add(1)));
    }

    /// The person's round picture, `size` logical px wide
    fn picture(&self, who: &str, size: f32) -> Option<Image> {
        if self.hidden.get() || who.is_empty() || size < 1.0 {
            return None;
        }
        let name = self.who.borrow().get(&who.to_lowercase()).cloned()?;
        let px = (size * self.app.upgrade()?.window().scale_factor()).round().max(1.0) as u32;
        if let Some(i) = self.round.borrow().get(&(name.clone(), px)) {
            return Some(i.clone());
        }
        let made = match self.pictures.borrow().get(&name)? {
            Ok(p) => Image::from_rgba8(rounded(p, px)),
            Err(_) => return None,
        };
        self.round.borrow_mut().insert((name, px), made.clone());
        Some(made)
    }

    /// Brings the pictures nobody has yet
    fn fetch(&self) {
        let Some(svc) = self.service.clone() else { return };
        let wanted: Vec<String> = {
            let mut have = self.pictures.borrow_mut();
            let who = self.who.borrow();
            have.retain(|name, _| who.values().any(|n| n == name));
            self.round.borrow_mut().retain(|(name, _), _| who.values().any(|n| n == name));
            who.values()
                .filter(|n| match have.get(*n) {
                    None => true,
                    // It did not come: again after some minutes
                    Some(Err(since)) => since.elapsed() > Duration::from_secs(300),
                    Some(Ok(_)) => false,
                })
                .cloned()
                .collect()
        };
        if wanted.is_empty() || self.hidden.get() {
            return;
        }
        for n in &wanted {
            self.pictures.borrow_mut().insert(n.clone(), Err(Instant::now()));
        }
        self.handle.spawn(async move {
            // One after the other: a full list is not worth a crowd of connections
            for name in wanted {
                let Ok(bytes) = svc.avatar(&name).await else { continue };
                let Ok(p) = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg) else { continue };
                let p = p.to_rgb8();
                on_ui(move |s| {
                    if s.who.borrow().values().any(|n| *n == name) {
                        s.pictures.borrow_mut().insert(name, Ok(p));
                        s.renew();
                    }
                });
            }
        });
    }

    fn problem(&self, text: &str) {
        let text = SharedString::from(tr(text));
        self.global(|g| {
            g.set_busy(false);
            g.set_problem(text);
        });
    }

    /// A chosen file into the cutting window
    fn load(&self, path: &Path) {
        self.global(|g| {
            g.set_busy(true);
            g.set_problem(SharedString::new());
        });
        let path = path.to_path_buf();
        std::thread::spawn(move || {
            let read = open_picture(&path);
            on_ui(move |s| match read {
                Ok(p) => s.crop_open(p),
                Err(text) => s.problem(&tr(text)),
            });
        });
    }

    fn crop_open(&self, picture: RgbImage) {
        let at = (picture.width() as f32 / 2.0, picture.height() as f32 / 2.0);
        *self.crop.borrow_mut() = Some(Crop { picture, at, zoom: 1.0 });
        self.global(|g| {
            g.set_busy(false);
            g.set_crop_busy(false);
            g.set_crop_problem(SharedString::new());
            g.set_crop_open(true);
        });
        self.crop_change(|_| {});
    }

    fn crop_change(&self, f: impl FnOnce(&mut Crop)) {
        let Some(app) = self.app.upgrade() else { return };
        let mut crop = self.crop.borrow_mut();
        let Some(c) = crop.as_mut() else { return };
        f(c);
        c.keep_in();
        let px = (PREVIEW * app.window().scale_factor()).round() as u32;
        let mut p = c.cut(px, FilterType::Triangle);
        darken_corners(&mut p);
        let g = app.global::<Profil>();
        g.set_crop_zoom(c.zoom);
        g.set_crop_picture(Image::from_rgb8(SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(&p, px, px)));
    }

    fn crop_save(&self) {
        let Some(jpeg) = self.crop.borrow().as_ref().and_then(|c| small_jpeg(&c.cut(SIDE, FilterType::Lanczos3))) else {
            return self.global(|g| g.set_crop_problem(tr("Resim okunamadı. Başka bir resim dene.").into()));
        };
        self.global(|g| {
            g.set_crop_busy(true);
            g.set_crop_problem(SharedString::new());
        });
        self.send("avatar_set", picture_body(&jpeg, "own"), true);
    }

    /// `avatar_set` or `avatar_clear`, then the account anew
    fn send(&self, action: &'static str, body: Map<String, Value>, from_crop: bool) {
        let Some(svc) = self.service.clone() else { return };
        self.global(|g| {
            g.set_busy(true);
            g.set_problem(SharedString::new());
        });
        self.handle.spawn(async move {
            let res = svc.ask(action, body).await;
            if res.is_ok() {
                let _ = svc.refresh_account().await;
            }
            on_ui(move |s| {
                let app = s.app.upgrade();
                let Some(g) = app.as_ref().map(|a| a.global::<Profil>()) else { return };
                g.set_busy(false);
                g.set_crop_busy(false);
                match res {
                    Ok(_) => {
                        if from_crop {
                            g.set_crop_open(false);
                        }
                    }
                    Err(e) if from_crop => g.set_crop_problem(tr(&e).into()),
                    Err(e) => g.set_problem(tr(&e).into()),
                }
            });
        });
    }

    /// The picture PSN has: the server names its address, the app fetches it and makes it small. `asked`: the user
    /// pressed for it, so what goes wrong is said
    fn take_psn(&self, asked: bool) {
        let Some(svc) = self.service.clone() else { return };
        if asked {
            self.global(|g| {
                g.set_busy(true);
                g.set_problem(SharedString::new());
            });
        }
        self.handle.spawn(async move {
            let done = async {
                let url = svc.ask("avatar_psn", Map::new()).await?;
                let url = url.get("url").and_then(Value::as_str).unwrap_or_default().to_owned();
                if url.is_empty() {
                    return Err(tr("PSN şu an fotoğraf vermedi."));
                }
                let jpeg = psn_picture(&url).await.map_err(|e| {
                    note(&format!("profile picture from PSN: {e}"));
                    tr("PSN'deki fotoğraf alınamadı.")
                })?;
                svc.ask("avatar_set", picture_body(&jpeg, "psn")).await?;
                let _ = svc.refresh_account().await;
                Ok(())
            }
            .await;
            if asked {
                on_ui(move |s| s.problem(&done.err().unwrap_or_default()));
            }
        });
    }

    fn open_password(&self) {
        // An older server has no such request: the site's own page then
        let supported = self.app.upgrade().is_some_and(|a| a.global::<Profil>().get_supported());
        if !supported {
            crate::live::open_url("https://oviora.tr/hesap");
            return;
        }
        self.clear_password();
        self.global(|g| g.set_password_open(true));
    }

    fn clear_password(&self) {
        self.global(|g| {
            g.set_password_old(SharedString::new());
            g.set_password_new(SharedString::new());
            g.set_password_again(SharedString::new());
            g.set_password_problem(SharedString::new());
            g.set_password_field(0);
            g.set_password_busy(false);
        });
    }

    fn save_password(&self) {
        let Some(app) = self.app.upgrade() else { return };
        let g = app.global::<Profil>();
        if g.get_password_busy() {
            return;
        }
        let (old, new, again) = (g.get_password_old(), g.get_password_new(), g.get_password_again());
        if let Some((field, text)) = password_fault(&old, &new, &again) {
            g.set_password_field(field);
            g.set_password_problem(tr(text).into());
            return;
        }
        let Some(svc) = self.service.clone() else { return };
        g.set_password_field(0);
        g.set_password_problem(SharedString::new());
        g.set_password_busy(true);
        let mut body = Map::new();
        body.insert("pass".into(), json!(old.as_str()));
        body.insert("new".into(), json!(new.as_str()));
        self.handle.spawn(async move {
            let res = svc.ask("password_change", body).await;
            on_ui(move |s| match res {
                Ok(_) => {
                    s.clear_password();
                    s.global(|g| g.set_password_open(false));
                    crate::live::say(&tr("Şifren değişti"), &tr("Diğer cihazlarındaki girişler kapandı."));
                }
                Err(e) => s.global(|g| {
                    g.set_password_busy(false);
                    g.set_password_field(if e.contains("yanlış") { 1 } else { 0 });
                    g.set_password_problem(tr(&e).into());
                }),
            });
        });
    }
}

/// What is wrong with the three fields: which one, and the text
fn password_fault(old: &str, new: &str, again: &str) -> Option<(i32, &'static str)> {
    if old.is_empty() {
        Some((1, "Şu anki şifreni yaz."))
    } else if new.len() < 6 {
        Some((2, "Şifre en az 6 karakter olmalı."))
    } else if new != again {
        Some((3, "İki yeni şifre aynı değil."))
    } else {
        None
    }
}

/// The account as the server has it now (src/live.rs, with every change)
pub fn follow(snap: &oviora_platform::PlatformSnapshot, streamer: bool) {
    let Some(s) = state() else { return };
    let Some(app) = s.app.upgrade() else { return };
    let g = app.global::<Profil>();
    let account = snap.account.as_ref().filter(|_| snap.signed_in);
    if account.is_none() && !snap.signed_in {
        s.asked_psn.set(false);
        s.crop.borrow_mut().take();
    }
    let source = account.and_then(|a| a.avatar_source.clone());
    g.set_supported(source.is_some());
    g.set_has_picture(account.is_some_and(|a| !a.avatar.is_empty()));
    g.set_from_psn(source.as_deref() == Some("psn"));
    let possible = account.is_some_and(|a| a.psn_links.iter().any(|l| l.wide == "ok"));
    g.set_psn_possible(possible);
    let mut who = HashMap::new();
    if let Some(a) = account {
        let mut add = |name: &str, picture: &str| {
            if !picture.is_empty() {
                who.insert(name.to_lowercase(), picture.to_owned());
            }
        };
        for m in snap.groups.iter().flat_map(|g| &g.groups).flat_map(|g| &g.members) {
            add(&m.name, &m.avatar);
        }
        for f in &a.friends {
            add(&f.name, &f.avatar);
        }
        // My own account is the newest word on my picture: the groups' list still has a removed one
        who.remove(&a.user.to_lowercase());
        if !a.avatar.is_empty() {
            who.insert(a.user.to_lowercase(), a.avatar.clone());
        }
    }
    let changed = *s.who.borrow() != who || s.hidden.replace(streamer) != streamer;
    *s.who.borrow_mut() = who;
    s.fetch();
    if changed {
        s.renew();
    }
    // Never had a picture: the PSN account's, once in a run
    if source.as_deref() == Some("") && possible && !s.read_only && !s.asked_psn.replace(true) {
        s.take_psn(false);
    }
}

fn picture_body(jpeg: &[u8], source: &str) -> Map<String, Value> {
    let mut body = Map::new();
    body.insert("image".into(), json!(base64::engine::general_purpose::STANDARD.encode(jpeg)));
    body.insert("source".into(), json!(source));
    body
}

/// A file of the user's, upright, not larger than needed
fn open_picture(path: &Path) -> Result<RgbImage, &'static str> {
    const UNREADABLE: &str = "Resim okunamadı. Başka bir resim dene.";
    if std::fs::metadata(path).map_err(|_| UNREADABLE)?.len() > MOST_FILE {
        return Err("Resim çok büyük.");
    }
    read_picture(&std::fs::read(path).map_err(|_| UNREADABLE)?).ok_or(UNREADABLE)
}

fn read_picture(bytes: &[u8]) -> Option<RgbImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MOST_PIXELS);
    limits.max_image_height = Some(MOST_PIXELS);
    limits.max_alloc = Some(1024 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    // A phone writes "turned by 90 degrees" beside the picture
    let turned = decoder.orientation().ok()?;
    let mut p = DynamicImage::from_decoder(decoder).ok()?;
    let short = p.width().min(p.height());
    if short < 16 {
        return None;
    }
    if short > WORK {
        let f = WORK as f32 / short as f32;
        p = p.resize_exact((p.width() as f32 * f) as u32, (p.height() as f32 * f) as u32, FilterType::Triangle);
    }
    p.apply_orientation(turned);
    Some(if p.color().has_alpha() { on_ground(&p.to_rgba8()) } else { p.to_rgb8() })
}

fn on_ground(p: &RgbaImage) -> RgbImage {
    RgbImage::from_fn(p.width(), p.height(), |x, y| {
        let [r, g, b, a] = p.get_pixel(x, y).0;
        let a = f32::from(a) / 255.0;
        let mix = |c: u8, k: usize| (f32::from(c) * a + BACK[k] * (1.0 - a)).round() as u8;
        image::Rgb([mix(r, 0), mix(g, 1), mix(b, 2)])
    })
}

/// As the server takes it: fine detail costs quality, not the picture
fn small_jpeg(p: &RgbImage) -> Option<Vec<u8>> {
    [90, 82, 72, 60, 45].into_iter().find_map(|quality| {
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode_image(p).ok()?;
        (out.len() <= MOST_BYTES).then_some(out)
    })
}

const PICTURE_TRIES: u32 = 4;

fn note(line: &str) {
    #[cfg(feature = "engine")]
    crate::stream::psn_log(line);
    #[cfg(not(feature = "engine"))]
    eprintln!("{line}");
}

/// The file, or why not and whether another try may help
async fn fetch_picture(u: &url::Url) -> Result<Vec<u8>, (bool, String)> {
    // The whole chain: "error sending request" alone says nothing
    let line = |e: reqwest::Error| {
        let e = e.without_url();
        let mut text = e.to_string();
        let mut why = std::error::Error::source(&e);
        while let Some(w) = why {
            text += &format!(": {w}");
            why = w.source();
        }
        (true, text)
    };
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(line)?;
    let answer = client.get(u.clone()).send().await.map_err(line)?;
    let status = answer.status();
    if !status.is_success() {
        return Err((status.is_server_error() || status.as_u16() == 429, format!("answer {}", status.as_u16())));
    }
    if answer.content_length().is_some_and(|n| n > 8 * 1024 * 1024) {
        return Err((false, "too large".into()));
    }
    answer.bytes().await.map(|b| b.to_vec()).map_err(line)
}

/// Sony's picture, from Sony's own servers alone, as the square in its middle
async fn psn_picture(url: &str) -> Result<Vec<u8>, String> {
    let u = url::Url::parse(url).map_err(|e| e.to_string())?;
    let host = u.host_str().unwrap_or_default().to_lowercase();
    if u.scheme() != "https" || !["playstation.com", "playstation.net"].iter().any(|d| host == *d || host.ends_with(&format!(".{d}"))) {
        return Err("not Sony's address".into());
    }
    // The name lookup or the line fails now and then: a new connection each time, and only then the message
    let mut tries = 0;
    let bytes = loop {
        match fetch_picture(&u).await {
            Ok(b) => break b,
            Err((again, e)) => {
                tries += 1;
                if !again || tries == PICTURE_TRIES {
                    return Err(format!("{e} (try {tries})"));
                }
                tokio::time::sleep(Duration::from_millis(500 * tries as u64)).await;
            }
        }
    };
    tokio::task::spawn_blocking(move || {
        let picture = read_picture(&bytes)?;
        let at = (picture.width() as f32 / 2.0, picture.height() as f32 / 2.0);
        small_jpeg(&Crop { picture, at, zoom: 1.0 }.cut(SIDE, FilterType::Lanczos3))
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| "not a picture".into())
}

/// How much of the pixel lies in the circle that fills the square
fn inside(x: u32, y: u32, size: u32) -> f32 {
    let r = size as f32 / 2.0;
    (r - (x as f32 + 0.5 - r).hypot(y as f32 + 0.5 - r) + 0.5).clamp(0.0, 1.0)
}

fn rounded(p: &RgbImage, px: u32) -> SharedPixelBuffer<Rgba8Pixel> {
    let small = imageops::resize(p, px, px, FilterType::Lanczos3);
    let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(px, px);
    for (o, (x, y, c)) in out.make_mut_slice().iter_mut().zip(small.enumerate_pixels()) {
        *o = Rgba8Pixel { r: c[0], g: c[1], b: c[2], a: (inside(x, y, px) * 255.0).round() as u8 };
    }
    out
}

fn darken_corners(p: &mut RgbImage) {
    let size = p.width();
    for (x, y, c) in p.enumerate_pixels_mut() {
        let keep = 0.22 + 0.78 * inside(x, y, size);
        for (v, g) in c.0.iter_mut().zip(GROUND) {
            *v = (f32::from(*v) * keep + g * (1.0 - keep)).round() as u8;
        }
    }
}

/// --settings-shots: the cutting window with a drawn picture, without a server
pub fn preview(app: &AppWindow) {
    let p = RgbImage::from_fn(900, 600, |x, y| {
        let sun = ((x as f32 - 520.0).hypot(y as f32 - 260.0) < 130.0) as u8;
        image::Rgb([(40 + x / 6) as u8 | sun * 200, (60 + y / 8) as u8 | sun * 120, 150])
    });
    app.global::<Profil>().set_supported(true);
    if let Some(s) = state() {
        s.crop_open(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(w: u32, h: u32) -> RgbImage {
        let mut v = 7u32;
        RgbImage::from_fn(w, h, |_, _| {
            v = v.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgb([(v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8])
        })
    }

    #[test]
    fn what_is_sent_is_a_small_square_jpeg_without_extras() {
        // Noise is the hardest picture there is
        for p in [noise(700, 500), RgbImage::from_pixel(30, 40, image::Rgb([200, 30, 30]))] {
            let at = (p.width() as f32 / 2.0, p.height() as f32 / 2.0);
            let jpeg = small_jpeg(&Crop { picture: p, at, zoom: 1.0 }.cut(SIDE, FilterType::Lanczos3)).unwrap();
            assert!(jpeg.len() <= MOST_BYTES && jpeg.starts_with(&[0xFF, 0xD8, 0xFF]));
            let back = image::load_from_memory(&jpeg).unwrap();
            assert_eq!((back.width(), back.height()), (SIDE, SIDE));
            assert!(!jpeg.windows(4).any(|w| w == b"Exif"));
        }
    }

    #[test]
    fn the_square_stays_in_the_picture() {
        let mut c = Crop { picture: noise(400, 200), at: (200.0, 100.0), zoom: 1.0 };
        c.at = (-500.0, 900.0);
        c.keep_in();
        assert_eq!(c.at, (100.0, 100.0));
        c.zoom = 5.0;
        c.at = (9999.0, -5.0);
        c.keep_in();
        assert_eq!(c.at, (380.0, 20.0));
        assert_eq!(c.cut(64, FilterType::Triangle).dimensions(), (64, 64));
    }

    #[test]
    fn a_chosen_file_is_read_whatever_it_is_called() {
        let mut png = Vec::new();
        RgbaImage::from_pixel(40, 30, image::Rgba([255, 0, 0, 0])).write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let p = read_picture(&png).unwrap();
        // See-through: the ground shows
        assert_eq!(p.get_pixel(3, 3).0, BACK.map(|c| c as u8));
        assert!(read_picture(b"<svg></svg>").is_none());
        assert!(read_picture(&png[..40]).is_none());
        // Larger than needed: made smaller at once
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg).encode_image(&RgbImage::new(4000, 2000)).unwrap();
        assert_eq!(read_picture(&jpeg).unwrap().dimensions(), (3200, 1600));
    }

    #[tokio::test]
    async fn a_picture_that_fails_at_first_is_asked_for_again() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let u = url::Url::parse(&format!("http://{}/a.png", l.local_addr().unwrap())).unwrap();
        tokio::spawn(async move {
            for answer in ["", "HTTP/1.1 503 X\r\ncontent-length: 0\r\n\r\n", "HTTP/1.1 404 X\r\ncontent-length: 0\r\n\r\n", "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok"] {
                let (mut c, _) = l.accept().await.unwrap();
                let _ = c.read(&mut [0; 1024]).await;
                let _ = c.write_all(answer.as_bytes()).await;
            }
        });
        // A cut line and a busy server: again. Not there: no use
        assert!(fetch_picture(&u).await.unwrap_err().0);
        assert!(fetch_picture(&u).await.unwrap_err().0);
        assert_eq!(fetch_picture(&u).await.unwrap_err(), (false, "answer 404".into()));
        assert_eq!(fetch_picture(&u).await.unwrap(), b"ok");
    }

    #[test]
    fn a_badge_is_round() {
        let b = rounded(&RgbImage::from_pixel(256, 256, image::Rgb([9, 9, 9])), 32);
        let a = |x: usize, y: usize| b.as_slice()[y * 32 + x].a;
        assert_eq!((a(0, 0), a(31, 31), a(16, 16), a(16, 1)), (0, 0, 255, 255));
    }

    #[test]
    fn a_new_password_is_checked_here_first() {
        assert_eq!(password_fault("", "abcdef", "abcdef").map(|f| f.0), Some(1));
        assert_eq!(password_fault("x", "abc", "abc").map(|f| f.0), Some(2));
        assert_eq!(password_fault("x", "abcdef", "abcdeg").map(|f| f.0), Some(3));
        assert_eq!(password_fault("x", "abcdef", "abcdef"), None);
    }
}
