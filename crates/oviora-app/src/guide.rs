//! The pairing guide's pictures: the PS5's own menus in the interface's language (araclar/kayit_resimleri.py), decoded
//! and brought to their size on the screen once, off the interface's thread.
use crate::{AppWindow, Diyalog};
use image::imageops::FilterType;
use slint::{ComponentHandle, Global, Image, ModelRc, Rgb8Pixel, SharedPixelBuffer, VecModel};
use std::cell::RefCell;

macro_rules! set {
    ($lang:literal) => {
        [
            include_bytes!(concat!("../ui/rehber/", $lang, "-1.jpg")),
            include_bytes!(concat!("../ui/rehber/", $lang, "-2.jpg")),
            include_bytes!(concat!("../ui/rehber/", $lang, "-3.jpg")),
            include_bytes!(concat!("../ui/rehber/", $lang, "-4.jpg")),
            include_bytes!(concat!("../ui/rehber/", $lang, "-5.jpg")),
            include_bytes!(concat!("../ui/rehber/", $lang, "-6.jpg")),
            include_bytes!(concat!("../ui/rehber/", $lang, "-7.jpg")),
            // The automatic login: after the first picture
            include_bytes!(concat!("../ui/rehber/", $lang, "-8.jpg")),
            include_bytes!(concat!("../ui/rehber/", $lang, "-9.jpg")),
            include_bytes!(concat!("../ui/rehber/", $lang, "-10.jpg")),
        ]
    };
}

static TR: [&[u8]; 10] = set!("tr");
static EN: [&[u8]; 10] = set!("en");
static DE: [&[u8]; 10] = set!("de");

/// The card's colour (theme.slint surface) behind the round corners
const GROUND: [u8; 3] = [0x15, 0x14, 0x1B];
const CORNER: f32 = 10.0;

thread_local! {
    static APP: RefCell<Option<slint::Weak<AppWindow>>> = const { RefCell::new(None) };
    /// What is shown now: the language and the width in physical pixels
    static READY: RefCell<Option<(&'static str, u32)>> = const { RefCell::new(None) };
}

pub fn init(app: &AppWindow) {
    APP.with(|a| *a.borrow_mut() = Some(app.as_weak()));
}

fn set_for(lang: &str) -> (&'static str, &'static [&'static [u8]; 10]) {
    match lang {
        "tr" => ("tr", &TR),
        "de" => ("de", &DE),
        _ => ("en", &EN),
    }
}

/// The pictures for the language and window of now; a low window gets smaller ones, so the code stays in sight
pub fn prepare() {
    let Some(app) = APP.with(|a| a.borrow().clone()).and_then(|a| a.upgrade()) else { return };
    let scale = app.window().scale_factor();
    let height = app.window().size().height as f32 / scale;
    let logical = if height >= 720.0 { 480.0 } else { 384.0 };
    let (lang, files) = set_for(crate::i18n::current_language());
    let width = (logical * scale).round() as u32;
    Diyalog::get(&app).set_guide_width(logical);
    if READY.with(|r| *r.borrow() == Some((lang, width))) {
        return;
    }
    READY.with(|r| *r.borrow_mut() = Some((lang, width)));
    let weak = app.as_weak();
    std::thread::spawn(move || {
        let pictures: Vec<_> = files.iter().filter_map(|f| scaled(f, width, CORNER * scale)).collect();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(app) = weak.upgrade() else { return };
            // A window or language that changed meanwhile has its own on the way
            if READY.with(|r| *r.borrow() == Some((lang, width))) {
                let rows: Vec<Image> = pictures.into_iter().map(Image::from_rgb8).collect();
                Diyalog::get(&app).set_guide_pictures(ModelRc::new(VecModel::from(rows)));
            }
        });
    });
}

fn scaled(file: &[u8], width: u32, corner: f32) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
    let height = width * 9 / 16;
    let full = image::load_from_memory(file).ok()?.to_rgb8();
    let mut small = image::imageops::resize(&full, width, height, FilterType::CatmullRom);
    round_corners(&mut small, corner);
    Some(SharedPixelBuffer::clone_from_slice(&small, width, height))
}

fn round_corners(picture: &mut image::RgbImage, corner: f32) {
    let (w, h) = (picture.width() as f32, picture.height() as f32);
    for (x, y, p) in picture.enumerate_pixels_mut() {
        let (cx, cy) = (x as f32 + 0.5, y as f32 + 0.5);
        let dx = (corner - cx).max(cx - (w - corner)).max(0.0);
        let dy = (corner - cy).max(cy - (h - corner)).max(0.0);
        let outside = (dx.hypot(dy) - corner + 0.5).clamp(0.0, 1.0);
        if outside > 0.0 {
            for (c, g) in p.0.iter_mut().zip(GROUND) {
                *c = (*c as f32 + (g as f32 - *c as f32) * outside).round() as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_language_has_its_pictures() {
        for lang in ["tr", "en", "de", "fr"] {
            for file in set_for(lang).1 {
                let p = scaled(file, 480, 10.0).expect("decodes");
                assert_eq!((p.width(), p.height()), (480, 270));
                assert_eq!(p.as_bytes()[..3], GROUND);
            }
        }
    }
}
