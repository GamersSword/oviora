//! The ground of the connecting scene: one frame of the game, averaged small, blurred, and mixed under the scene's
//! coat. Slint's software renderer would show the small picture in blocks and mix two layers on every repaint, so the
//! finished ground is made here, on the engine's notifier thread.
//!
//! And the stream menu's frosted glass: the strip of the game under the drawer, copied as often as the engine can,
//! averaged small and blurred here; src/menu_glass.rs moves from one copy to the next and puts the menu over it.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use slint::ComponentHandle;

use crate::engine::{EngineHandle, RegionSample};
use crate::menu_glass::{Ground, Strip};
use crate::subtitle::ocr::sample_to_rgb;
use crate::{AppWindow, Baglanti, Prefs};

/// How much of the coat (Tema.bg) lies over the picture; the scene's words stand on it
const SCENE_COAT: f32 = 0.55;
const BG: [f32; 3] = [0x0E as f32, 0x0D as f32, 0x12 as f32];
const INTERVAL_MS: u32 = 125;
/// The menu's: the engine copies one frame, hands it over with the next, and so on
const MENU_INTERVAL_MS: u32 = 16;

/// The scene in physical pixels, width << 16 | height; 0 once its still is taken
static STILL: AtomicU32 = AtomicU32::new(0);
/// The menu wants its strip
static MENU: AtomicBool = AtomicBool::new(false);
static GROUND: Mutex<Option<Ground>> = Mutex::new(None);
static APP: Mutex<Option<slint::Weak<AppWindow>>> = Mutex::new(None);

thread_local! {
    /// The menu's tap as it was set: on the left, share of the width in thousandths
    static TAP: std::cell::Cell<Option<(bool, u32)>> = const { std::cell::Cell::new(None) };
    /// The scene's still: asked for, and its tap still open
    static SCENE: std::cell::Cell<(bool, bool)> = const { std::cell::Cell::new((false, false)) };
}

/// The game behind the connecting scene once its first frames are there: one copy of it, blurred (UI thread)
pub fn still(app: &AppWindow, engine: Option<EngineHandle>, holds: bool) {
    let (asked, open) = SCENE.get();
    let close = |e: Option<EngineHandle>| {
        STILL.store(0, Ordering::Relaxed);
        if let Some(e) = e {
            let _ = e.backdrop_tap(false, 0.0, 0.0, 0.0, 0.0, INTERVAL_MS);
        }
    };
    if !holds {
        if asked {
            SCENE.set((false, false));
            if open {
                close(engine);
            }
            let b = app.global::<Baglanti>();
            b.set_still_shown(false);
            b.set_still(Default::default());
        }
        return;
    }
    if asked {
        if open && STILL.load(Ordering::Relaxed) == 0 {
            SCENE.set((true, false));
            close(engine);
        }
        return;
    }
    let Some(e) = engine else { return };
    let scale = app.window().scale_factor();
    let (w, h) = (app.get_video_w() * scale, app.get_video_h() * scale);
    if w < 8.0 || h < 8.0 {
        return;
    }
    // A blur needs no more than this; Slint stretches the rest
    let f = (w / 1600.0).ceil().max(1.0);
    STILL.store(((w / f) as u32).min(4096) << 16 | ((h / f) as u32).clamp(1, 8192), Ordering::Relaxed);
    SCENE.set((true, true));
    *APP.lock().unwrap() = Some(app.as_weak());
    let _ = e.backdrop_tap(true, 0.0, 0.0, 1.0, 1.0, INTERVAL_MS);
}

/// Starts, moves and ends the copying with the menu (UI thread)
pub fn follow(app: &AppWindow, engine: Option<EngineHandle>) {
    if !(app.get_glass_live() && app.get_overlay_open()) {
        // The last copy stays under the menu while it slides out (src/glass.rs)
        if TAP.take().is_some() {
            MENU.store(false, Ordering::Relaxed);
            if let Some(e) = engine {
                let _ = e.backdrop_tap(false, 0.0, 0.0, 0.0, 0.0, INTERVAL_MS);
            }
        }
        return;
    }
    let Some(e) = engine else { return };
    let (w, all) = (app.get_smenu_w(), app.get_video_w());
    if w < 8.0 || all < 8.0 {
        return;
    }
    let left = app.global::<Prefs>().invoke_get_str(0, "streamMenuSide".into(), "right".into()) == "left";
    let share = ((w / all).clamp(0.1, 1.0) * 1000.0).round() as u32;
    if TAP.get() != Some((left, share)) {
        TAP.set(Some((left, share)));
        *APP.lock().unwrap() = Some(app.as_weak());
        MENU.store(true, Ordering::Relaxed);
        let s = share as f32 / 1000.0;
        let _ = e.backdrop_tap(true, if left { 0.0 } else { 1.0 - s }, 0.0, s, 1.0, MENU_INTERVAL_MS);
    }
}

/// A copied strip (notifier thread)
pub fn push(s: RegionSample) {
    let scene = STILL.swap(0, Ordering::Relaxed);
    if scene != 0 {
        let Some(ground) = ground(&s, (scene >> 16) as usize, (scene & 0xffff) as usize, BG, SCENE_COAT) else { return };
        let Some(app) = APP.lock().unwrap().clone() else { return };
        let _ = app.upgrade_in_event_loop(move |app| {
            let b = app.global::<Baglanti>();
            if b.get_shown() {
                b.set_still(slint::Image::from_rgb8(ground));
                b.set_still_shown(true);
            }
        });
        return;
    }
    if !MENU.load(Ordering::Relaxed) {
        return;
    }
    let Some(strip) = strip(&s) else { return };
    if let Some(to) = &*GROUND.lock().unwrap() {
        to.push(strip);
    }
}

/// Where the menu's copies go: its own thread, without a way over the UI thread
pub fn flows_to(ground: Option<Ground>) {
    *GROUND.lock().unwrap() = ground;
}

fn strip(s: &RegionSample) -> Option<Strip> {
    let (small, width, height) = small(s)?;
    let all = s.frame_width.max(1) as f32;
    Some(Strip {
        colours: blur(small, width, height),
        width,
        height,
        from: s.x as f32 / all,
        to: (s.x + s.width) as f32 / all,
    })
}

fn ground(s: &RegionSample, w: usize, h: usize, over: [f32; 3], coat: f32) -> Option<slint::SharedPixelBuffer<slint::Rgb8Pixel>> {
    let (small, sw, sh) = small(s)?;
    let small = blur(small, sw, sh);
    let mut out = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(w as u32, h as u32);
    // Stretched smoothly, under the coat; half a step of ordered noise keeps the dark gradients from banding
    const NOISE: [f32; 16] = [0., 8., 2., 10., 12., 4., 14., 6., 3., 11., 1., 9., 15., 7., 13., 5.];
    let place = |i: usize, n: usize, m: usize| {
        let p = ((i as f32 + 0.5) * m as f32 / n as f32 - 0.5).clamp(0.0, (m - 1) as f32);
        let a = p as usize;
        (a, (a + 1).min(m - 1), p - a as f32)
    };
    let columns: Vec<_> = (0..w).map(|x| place(x, w, sw)).collect();
    for (y, line) in out.make_mut_slice().chunks_exact_mut(w).enumerate() {
        let (y0, y1, fy) = place(y, h, sh);
        for (x, px) in line.iter_mut().enumerate() {
            let (x0, x1, fx) = columns[x];
            let n = NOISE[(y & 3) * 4 + (x & 3)] / 16.0;
            let mut c = [0u8; 3];
            for (k, c) in c.iter_mut().enumerate() {
                let at = |x: usize, y: usize| small[(y * sw + x) * 3 + k];
                let top = at(x0, y0) + (at(x1, y0) - at(x0, y0)) * fx;
                let low = at(x0, y1) + (at(x1, y1) - at(x0, y1)) * fx;
                *c = (over[k] * coat + (top + (low - top) * fy) * (1.0 - coat) + n) as u8;
            }
            *px = slint::Rgb8Pixel { r: c[0], g: c[1], b: c[2] };
        }
    }
    Some(out)
}

/// About 120 px wide, each pixel the average of at most 3 x 3 of its block
fn small(s: &RegionSample) -> Option<(Vec<f32>, usize, usize)> {
    let (w, h, bpp) = (s.width as usize, s.height as usize, s.bytes_per_pixel as usize);
    if w == 0 || h == 0 || bpp == 0 || s.pixels.len() < w * h * bpp {
        return None;
    }
    let step = (w / 120).max(1);
    let (sw, sh) = (w / step, h / step);
    if sw < 2 || sh < 2 {
        return None;
    }
    let q = step.div_ceil(3).max(1);
    let taps: Vec<usize> = (q / 2..step).step_by(q).collect();
    // The taken pixels alone, converted (HDR to SDR) by the subtitle reader's code
    let mut taken = Vec::with_capacity(sw * sh * taps.len() * taps.len() * bpp);
    for y in 0..sh {
        for dy in &taps {
            let row = (y * step + dy) * w;
            for x in 0..sw {
                for dx in &taps {
                    let at = (row + x * step + dx) * bpp;
                    taken.extend_from_slice(&s.pixels[at..at + bpp]);
                }
            }
        }
    }
    let n = taps.len();
    let rgb = sample_to_rgb((sw * n) as u32, (sh * n) as u32, s.dxgi_format, s.bytes_per_pixel, &taken)?;
    let mut out = vec![0f32; sw * sh * 3];
    for y in 0..sh * n {
        for x in 0..sw * n {
            for k in 0..3 {
                out[((y / n) * sw + x / n) * 3 + k] += rgb.data[(y * sw * n + x) * 3 + k] as f32;
            }
        }
    }
    let part = 1.0 / (n * n) as f32;
    out.iter_mut().for_each(|v| *v *= part);
    Some((out, sw, sh))
}

/// Three box passes each way: close to a Gaussian, some 60 px wide on a 1080p picture
fn blur(mut a: Vec<f32>, w: usize, h: usize) -> Vec<f32> {
    const R: isize = 4;
    let mut b = vec![0f32; a.len()];
    let pass = |from: &[f32], to: &mut [f32], across: bool| {
        let (len, lines) = if across { (w, h) } else { (h, w) };
        let index = |line: usize, i: isize| {
            let i = i.clamp(0, len as isize - 1) as usize;
            if across { line * w + i } else { i * w + line }
        };
        for line in 0..lines {
            for k in 0..3 {
                let mut sum: f32 = (-R..=R).map(|i| from[index(line, i) * 3 + k]).sum();
                for i in 0..len as isize {
                    to[index(line, i) * 3 + k] = sum / (2 * R + 1) as f32;
                    sum += from[index(line, i + R + 1) * 3 + k] - from[index(line, i - R) * 3 + k];
                }
            }
        }
    };
    for _ in 0..3 {
        pass(&a, &mut b, true);
        pass(&b, &mut a, false);
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    const SURFACE: [f32; 3] = [21.0, 20.0, 27.0];

    fn flat(color: [u8; 4]) -> RegionSample {
        RegionSample {
            serial: 1, frame_width: 1920, frame_height: 1080, x: 0, y: 0, width: 480, height: 270,
            dxgi_format: 28, bytes_per_pixel: 4, captured_ms: 0,
            pixels: color.repeat(480 * 270),
        }
    }

    #[test]
    fn a_flat_picture_gives_its_color_under_the_coat() {
        let g = ground(&flat([200, 100, 0, 255]), 40, 30, SURFACE, 0.8).unwrap();
        for p in g.as_slice() {
            // surface * 0.8 + colour * 0.2, within the noise's one step
            assert!((p.r as f32 - (21.0 * 0.8 + 40.0)).abs() <= 1.5, "{p:?}");
            assert!((p.g as f32 - (20.0 * 0.8 + 20.0)).abs() <= 1.5, "{p:?}");
            assert!((p.b as f32 - 27.0 * 0.8).abs() <= 1.5, "{p:?}");
        }
    }

    #[test]
    fn the_strip_knows_its_place_in_the_picture() {
        let mut s = flat([200, 100, 0, 255]);
        s.x = 1440;
        let t = strip(&s).unwrap();
        assert_eq!((t.from, t.to), (0.75, 1.0));
        assert_eq!(t.colours.len(), t.width * t.height * 3);
        assert!((t.colours[0] - 200.0).abs() < 1.0 && (t.colours[2]).abs() < 1.0);
    }

    #[test]
    fn a_short_copy_is_refused() {
        let mut s = flat([0, 0, 0, 255]);
        s.pixels.truncate(100);
        assert!(ground(&s, 40, 30, SURFACE, 0.8).is_none());
    }
}
