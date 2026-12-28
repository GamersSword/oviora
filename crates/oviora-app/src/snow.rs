//! Kış modu: snow behind the home page and the settings. Thousands of soft grains in depth: dust far away that hardly
//! falls and drifts to both sides, larger ones nearer and faster, drawn out along their way, a few blurred ones right
//! before the eye. The grains are drawn into one picture as large as the window (ui/snow.slint shows it), 30 times a
//! second, and only while the page can be seen.
//!
//! Behind words the snow grows dim (`Quiet`), so that they stay easy to read. Nobody has to say where words are: what
//! the window shows is compared with the snow that was put under it, and light marks that stand on the snow are words.
//! So it follows every page, language and scrolling, and its edges are as soft as a shadow's.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, Rgb8Pixel, SharedPixelBuffer};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::*;

use crate::{AppWindow, Tema};

const STEP: Duration = Duration::from_millis(33);
/// The snow comes and goes with the page, not at once
const FADE: f32 = 1.2;

/// Grains per pixel, radius in px, strength, fall in px/s; far to near
struct Kind {
    density: f32,
    radius: (f32, f32),
    light: (f32, f32),
    fall: (f32, f32),
    /// Sideways: its own way to and fro (px/s), and the wind that takes the near ones along (part of the fall)
    drift: f32,
    wind: f32,
    /// Drawn out along the way
    stretch: f32,
}

const KINDS: [Kind; 4] = [
    Kind { density: 1.2e-2, radius: (1.1, 1.75), light: (0.08, 0.40), fall: (9.0, 30.0), drift: 26.0, wind: 0.05, stretch: 1.0 },
    Kind { density: 6.0e-4, radius: (1.8, 3.1), light: (0.22, 0.55), fall: (45.0, 80.0), drift: 22.0, wind: 0.12, stretch: 1.25 },
    Kind { density: 7.0e-5, radius: (3.4, 5.6), light: (0.24, 0.46), fall: (110.0, 170.0), drift: 18.0, wind: 0.4, stretch: 1.6 },
    Kind { density: 8.0e-6, radius: (9.0, 15.0), light: (0.12, 0.22), fall: (210.0, 280.0), drift: 14.0, wind: 0.5, stretch: 1.5 },
];
/// Above this area (px) the grains get no more, only farther apart
const FULL_AREA: f32 = 2560.0 * 1440.0;

struct Grain {
    x: f32,
    y: f32,
    fall: f32,
    wind: f32,
    drift: f32,
    /// The sideways way: phase and speed (radians)
    phase: f32,
    rate: f32,
    radius: f32,
    light: f32,
    stretch: f32,
}

/// xorshift, 0..1
struct Dice(u32);
impl Dice {
    fn roll(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 >> 8) as f32 / (1u32 << 24) as f32
    }
    fn between(&mut self, (a, b): (f32, f32)) -> f32 {
        a + (b - a) * self.roll()
    }
}

struct Field {
    size: (usize, usize),
    grains: Vec<Grain>,
    dice: Dice,
    clock: f32,
}

/// How much of a grain's light stays behind words
const BEHIND: f32 = 0.13;
/// The window is looked at in this many strips, one with every step
const STRIPS: usize = 4;

/// Where words stand on the snow, in cells of about 16 logical px: 1 is the middle of a line of text
struct Quiet {
    cell: usize,
    size: (usize, usize),
    /// Cells with words in them, as seen last
    seen: Vec<bool>,
    /// The same with wide soft edges: where it goes, and where it is on its way
    goal: Vec<f32>,
    now: Vec<f32>,
    strip: usize,
}

impl Quiet {
    fn new((w, h): (usize, usize), scale: f32) -> Quiet {
        let cell = ((16.0 * scale) as usize).max(4);
        let size = (w.div_ceil(cell), h.div_ceil(cell));
        let n = size.0 * size.1;
        Quiet { cell, size, seen: vec![false; n], goal: vec![0.0; n], now: vec![0.0; n], strip: 0 }
    }

    /// The lines of the picture the next look is at: whole cells
    fn next(&mut self, h: usize) -> (usize, usize) {
        let (at, rows) = (self.strip, self.size.1.div_ceil(STRIPS));
        self.strip = (self.strip + 1) % STRIPS;
        ((at * rows * self.cell).min(h), ((at + 1) * rows * self.cell).min(h))
    }

    /// `shown`: the window's pixels (0x00RRGGBB) from line `first` on; `snows`: the pictures that may lie under them
    fn look(&mut self, shown: &[u32], w: usize, first: usize, snows: [&[Rgb8Pixel]; 2]) {
        let lines = shown.len() / w;
        for cy in first / self.cell..(first + lines).div_ceil(self.cell) {
            for cx in 0..self.size.0 {
                let (mut bare, mut words, mut all) = (0, 0, 0);
                // Every second pixel of every third line meets every stroke of a letter
                for y in ((cy * self.cell).max(first)..((cy + 1) * self.cell).min(first + lines)).step_by(3) {
                    for x in (cx * self.cell..((cx + 1) * self.cell).min(w)).step_by(2) {
                        let [b, g, r, _] = shown[(y - first) * w + x].to_le_bytes();
                        let same = |s: &[Rgb8Pixel]| {
                            let p = s[y * w + x];
                            p.r.abs_diff(r).max(p.g.abs_diff(g)).max(p.b.abs_diff(b)) <= 4
                        };
                        all += 1;
                        if same(snows[0]) || same(snows[1]) {
                            bare += 1;
                        } else if (u32::from(r) * 3 + u32::from(g) * 6 + u32::from(b)) / 10 > 70 {
                            words += 1;
                        }
                    }
                }
                // On a card there is no snow to see; at a card's edge there is no light mark
                self.seen[cy * self.size.0 + cx] = words * 40 >= all && bare * 4 >= all;
            }
        }
    }

    /// The soft edges around what was seen
    fn spread(&mut self) {
        let (w, h) = self.size;
        // A lone light point is no word: at least one neighbour has some too
        let word = |x: usize, y: usize| {
            self.seen[y * w + x]
                && ((x > 0 && self.seen[y * w + x - 1]) || (x + 1 < w && self.seen[y * w + x + 1]))
        };
        // One cell of full rest around the words, then the light comes back over three more
        let mut at = vec![0f32; w * h];
        for y in 0..h {
            for x in 0..w {
                if word(x, y) {
                    for l in at[y.saturating_sub(1) * w..(y + 2).min(h) * w].chunks_exact_mut(w) {
                        l[x.saturating_sub(2)..(x + 3).min(w)].fill(1.0);
                    }
                }
            }
        }
        for _ in 0..2 {
            at = blurred(&at, (w, h));
        }
        for (g, a) in self.goal.iter_mut().zip(&at) {
            let t = (a * 1.35).min(1.0);
            *g = t * t * (3.0 - 2.0 * t);
        }
    }

    /// It grows dim quickly and comes back slowly
    fn flow(&mut self, dt: f32) {
        let (down, up) = (1.0 - (-dt / 0.12).exp(), 1.0 - (-dt / 0.45).exp());
        for (n, g) in self.now.iter_mut().zip(&self.goal) {
            *n += (g - *n) * if g > n { down } else { up };
        }
    }

    /// How much light a grain here keeps
    fn light(&self, x: f32, y: f32) -> f32 {
        let (w, h) = self.size;
        let at = |v: f32, n: usize| {
            let p = (v / self.cell as f32 - 0.5).clamp(0.0, (n - 1) as f32);
            (p as usize, (p as usize + 1).min(n - 1), p.fract())
        };
        let ((x0, x1, fx), (y0, y1, fy)) = (at(x, w), at(y, h));
        let v = |x: usize, y: usize| self.now[y * w + x];
        let (top, low) = (v(x0, y0) + (v(x1, y0) - v(x0, y0)) * fx, v(x0, y1) + (v(x1, y1) - v(x0, y1)) * fx);
        1.0 - (1.0 - BEHIND) * (top + (low - top) * fy)
    }
}

/// The mean of 3 x 3 cells
fn blurred(v: &[f32], (w, h): (usize, usize)) -> Vec<f32> {
    let across: Vec<f32> = (0..w * h)
        .map(|i| {
            let (x, row) = (i % w, i - i % w);
            (v[row + x.saturating_sub(1)] + v[i] + v[row + (x + 1).min(w - 1)]) / 3.0
        })
        .collect();
    (0..w * h).map(|i| (across[if i >= w { i - w } else { i }] + across[i] + across[if i + w < w * h { i + w } else { i }]) / 3.0).collect()
}

impl Field {
    fn new(w: usize, h: usize, seed: u32) -> Field {
        let mut dice = Dice(seed | 1);
        let area = ((w * h) as f32).min(FULL_AREA);
        let mut grains = Vec::new();
        for k in &KINDS {
            for _ in 0..(k.density * area) as usize {
                // Nearness inside its kind: the larger, the faster and (but for the blurred) the brighter
                let near = dice.roll();
                let mix = |(a, b): (f32, f32)| a + (b - a) * near;
                let fall = mix(k.fall);
                grains.push(Grain {
                    x: dice.roll() * w as f32,
                    y: dice.roll() * h as f32,
                    fall,
                    wind: fall * k.wind,
                    drift: k.drift * dice.between((-1.0, 1.0)),
                    phase: dice.roll() * std::f32::consts::TAU,
                    rate: dice.between((0.15, 0.6)),
                    radius: mix(k.radius),
                    light: dice.between(k.light),
                    stretch: k.stretch,
                });
            }
        }
        Field { size: (w, h), grains, dice, clock: 0.0 }
    }

    /// The grains `dt` seconds later, drawn over `out`; `strength` 0..1 for the fade
    fn draw(&mut self, dt: f32, strength: f32, quiet: Option<&Quiet>, out: &mut [Rgb8Pixel]) {
        self.clock += dt;
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        for g in &mut self.grains {
            let side = g.wind + g.drift * (g.phase + self.clock * g.rate).sin();
            g.x += side * dt;
            g.y += g.fall * dt;
            let edge = g.radius * g.stretch + 1.0;
            if g.y > h + edge {
                // Again from the top, somewhere else
                g.y = -edge;
                g.x = self.dice.roll() * w;
            }
            if g.x > w + edge {
                g.x = -edge;
            } else if g.x < -edge {
                g.x = w + edge;
            }
            let light = quiet.map_or(1.0, |q| q.light(g.x, g.y));
            dab(out, self.size, g, side, strength * light);
        }
    }
}

/// One soft grain: full in the middle, nothing at its edge
fn dab(out: &mut [Rgb8Pixel], (w, h): (usize, usize), g: &Grain, side: f32, strength: f32) {
    let long = g.radius * g.stretch;
    let x0 = (g.x - long).ceil().max(0.0) as usize;
    let x1 = (g.x + long).floor().min(w as f32 - 1.0);
    let y0 = (g.y - long).ceil().max(0.0) as usize;
    let y1 = (g.y + long).floor().min(h as f32 - 1.0);
    if x1 < x0 as f32 || y1 < y0 as f32 {
        return;
    }
    let (x1, y1) = (x1 as usize, y1 as usize);
    // Squared distance in the grain's own axes: along its way and across it
    let speed = (side * side + g.fall * g.fall).sqrt().max(0.001);
    let (ux, uy) = (side / speed, g.fall / speed);
    let (along, across) = (1.0 / (long * long), 1.0 / (g.radius * g.radius));
    let light = g.light * strength * 256.0;
    for y in y0..=y1 {
        let dy = y as f32 - g.y;
        let row = &mut out[y * w + x0..=y * w + x1];
        for (n, p) in row.iter_mut().enumerate() {
            let dx = (x0 + n) as f32 - g.x;
            let (a, c) = (dx * ux + dy * uy, dy * ux - dx * uy);
            let rest = 1.0 - a * a * along - c * c * across;
            if rest <= 0.0 {
                continue;
            }
            let m = (light * rest * rest) as u32;
            let add = |v: u8| (u32::from(v) + ((u32::from(235u8.saturating_sub(v)) * m) >> 8)) as u8;
            *p = Rgb8Pixel { r: add(p.r), g: add(p.g), b: add(p.b) };
        }
    }
}

struct Snow {
    field: Option<Field>,
    /// The ground without snow; the picture on screen is one of the two, the other is drawn into
    ground: Vec<Rgb8Pixel>,
    colour: Rgb8Pixel,
    pictures: [Option<SharedPixelBuffer<Rgb8Pixel>>; 2],
    last: Option<Instant>,
    strength: f32,
    quiet: Option<Quiet>,
    glance: Glance,
}

/// A strip of what the window shows
struct Glance {
    dc: HDC,
    dib: HBITMAP,
    bits: *mut u32,
    size: (i32, i32),
}

impl Drop for Glance {
    fn drop(&mut self) {
        // SAFETY: made here, used on the UI thread alone
        unsafe {
            DeleteDC(self.dc);
            if !self.dib.is_null() {
                DeleteObject(self.dib as _);
            }
        }
    }
}

impl Glance {
    fn take(&mut self, window: HWND, w: usize, (from, to): (usize, usize)) -> Option<&[u32]> {
        let (w, h) = (w as i32, to as i32 - from as i32);
        if window.is_null() || h <= 0 {
            return None;
        }
        // SAFETY: the DIB is at least w x h, 32 bits; the window is ours
        unsafe {
            if self.size.0 != w || self.size.1 < h {
                let (dib, bits) = crate::glass::bitmap(self.dc, w, h)?;
                SelectObject(self.dc, dib as _);
                if !self.dib.is_null() {
                    DeleteObject(self.dib as _);
                }
                (self.dib, self.bits, self.size) = (dib, bits as *mut u32, (w, h));
            }
            let dc = GetDC(window);
            let ok = BitBlt(self.dc, 0, 0, w, h, dc, 0, from as i32, SRCCOPY) != 0;
            ReleaseDC(window, dc);
            GdiFlush();
            ok.then(|| std::slice::from_raw_parts(self.bits, (w * h) as usize))
        }
    }
}

/// Follows `snow-on` of the window; keep the timer for the window's life
pub fn start(app: &AppWindow) -> slint::Timer {
    let snow = Rc::new(RefCell::new(Snow {
        field: None,
        ground: Vec::new(),
        colour: Rgb8Pixel::default(),
        pictures: [None, None],
        last: None,
        strength: 0.0,
        quiet: None,
        glance: Glance {
            // SAFETY: plain call
            dc: unsafe { CreateCompatibleDC(std::ptr::null_mut()) },
            dib: std::ptr::null_mut(),
            bits: std::ptr::null_mut(),
            size: (0, 0),
        },
    }));
    let timer = slint::Timer::default();
    let weak = app.as_weak();
    timer.start(slint::TimerMode::Repeated, STEP, move || {
        if let Some(app) = weak.upgrade() {
            snow.borrow_mut().step(&app);
        }
    });
    timer
}

fn handle(app: &AppWindow) -> HWND {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match app.window().window_handle().window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(w)) => w.hwnd.get() as HWND,
        _ => std::ptr::null_mut(),
    }
}

impl Snow {
    fn step(&mut self, app: &AppWindow) {
        let on = app.get_snow_on();
        let size = app.window().size();
        let (w, h) = (size.width as usize, size.height as usize);
        if !on && self.strength <= 0.0 || w < 8 || h < 8 || app.window().is_minimized() {
            self.last = None;
            // Off for good: the memory goes too
            if !on && self.field.take().is_some() {
                self.pictures = [None, None];
                self.ground = Vec::new();
                self.quiet = None;
                app.set_snow_picture(Image::default());
            }
            return;
        }
        let now = Instant::now();
        let dt = self.last.replace(now).map_or(0.0, |t| (now - t).as_secs_f32()).min(0.1);
        self.strength = (self.strength + if on { dt } else { -dt * 2.0 } / FADE).clamp(0.0, 1.0);
        let c = app.global::<Tema>().get_bg();
        let colour = Rgb8Pixel { r: c.red(), g: c.green(), b: c.blue() };
        if self.field.as_ref().is_none_or(|f| f.size != (w, h)) || self.colour != colour {
            if self.field.as_ref().is_none_or(|f| f.size != (w, h)) {
                let seed = std::time::UNIX_EPOCH.elapsed().map_or(1, |d| d.subsec_nanos());
                self.field = Some(Field::new(w, h, seed));
            }
            self.colour = colour;
            self.ground = vec![colour; w * h];
            self.pictures = [None, None];
            self.quiet = Some(Quiet::new((w, h), app.window().scale_factor()));
        }
        if let (Some(q), [Some(a), Some(b)]) = (&mut self.quiet, &self.pictures) {
            let lines = q.next(h);
            if let Some(shown) = self.glance.take(handle(app), w, lines) {
                q.look(shown, w, lines.0, [a.as_slice(), b.as_slice()]);
                q.spread();
            }
            q.flow(dt);
        }
        // The older picture: nobody shows it any more, it is written in place
        self.pictures.swap(0, 1);
        let picture = self.pictures[0].get_or_insert_with(|| SharedPixelBuffer::new(w as u32, h as u32));
        let out = picture.make_mut_slice();
        out.copy_from_slice(&self.ground);
        if let Some(f) = &mut self.field {
            f.draw(dt, self.strength, self.quiet.as_ref(), out);
        }
        app.set_snow_picture(Image::from_rgb8(picture.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grains_stay_in_the_picture() {
        let (w, h) = (320, 200);
        let mut f = Field::new(w, h, 7);
        let ground = Rgb8Pixel { r: 17, g: 16, b: 22 };
        let mut out = vec![ground; w * h];
        // Ten minutes in long steps: nobody gets lost, nothing is drawn outside (that would panic)
        for _ in 0..6000 {
            out.fill(ground);
            f.draw(0.1, 1.0, None, &mut out);
        }
        let edge = 30.0;
        assert!(f.grains.iter().all(|g| g.x > -edge && g.x < w as f32 + edge && g.y > -edge && g.y < h as f32 + edge));
        let lit = out.iter().filter(|p| **p != ground).count();
        assert!(lit > w * h / 100 && lit < w * h / 2, "{lit}");
        // Without strength there is only the ground
        out.fill(ground);
        f.draw(0.1, 0.0, None, &mut out);
        assert!(out.iter().all(|p| *p == ground));
    }

    #[test]
    fn it_grows_dim_behind_words_only() {
        let (w, h) = (640, 320);
        let snow = vec![Rgb8Pixel { r: 17, g: 16, b: 22 }; w * h];
        let as_shown = |p: &Rgb8Pixel| u32::from_le_bytes([p.b, p.g, p.r, 0]);
        let mut shown: Vec<u32> = snow.iter().map(as_shown).collect();
        // A line of "text" (strokes of 2 px, 6 px apart) at 100..300 x 100..116, and a dark card with words in it
        for y in 100..116 {
            for x in (100..300).filter(|x| x % 6 < 2) {
                shown[y * w + x] = 0x00A2_9DB0;
            }
        }
        for y in 200..300 {
            for x in 400..600 {
                shown[y * w + x] = if (240..256).contains(&y) && (440..560).contains(&x) && x % 6 < 2 { 0x00FF_FFFF } else { 0x001D_1B27 };
            }
        }
        let mut q = Quiet::new((w, h), 1.0);
        for _ in 0..STRIPS {
            let (from, to) = q.next(h);
            q.look(&shown[from * w..to * w], w, from, [&snow, &snow]);
        }
        q.spread();
        q.flow(10.0);
        assert!(q.light(200.0, 108.0) < 0.2, "{}", q.light(200.0, 108.0));
        // Soft on the way out, and full light away from it
        let out: Vec<f32> = (0..8).map(|i| q.light(200.0, 116.0 + i as f32 * 10.0)).collect();
        assert!(out.windows(2).all(|p| p[1] >= p[0] - 0.001 && p[1] - p[0] < 0.55), "{out:?}");
        assert!(out[7] > 0.99);
        // Around the card the snow falls as ever
        assert!(q.light(380.0, 250.0) > 0.99 && q.light(500.0, 190.0) > 0.99);
        // The words are gone: the light comes back
        shown = snow.iter().map(as_shown).collect();
        q.look(&shown, w, 0, [&snow, &snow]);
        q.spread();
        q.flow(10.0);
        assert!(q.light(200.0, 108.0) > 0.99);
    }

    /// `cargo test snow_picture -- --ignored`: writes kar.ppm to look at, and says what a picture costs
    #[test]
    #[ignore]
    fn snow_picture() {
        let (w, h) = (2560, 1440);
        let mut f = Field::new(w, h, 99);
        let mut out = vec![Rgb8Pixel { r: 17, g: 16, b: 22 }; w * h];
        let ground = out.clone();
        let t = Instant::now();
        for _ in 0..60 {
            out.copy_from_slice(&ground);
            f.draw(0.033, 1.0, None, &mut out);
        }
        println!("{} grains, {:.2} ms a picture", f.grains.len(), t.elapsed().as_secs_f64() * 1000.0 / 60.0);
        let mut file = format!("P6 {w} {h} 255\n").into_bytes();
        file.extend(out.iter().flat_map(|p| [p.r, p.g, p.b]));
        std::fs::write(std::env::temp_dir().join("kar.ppm"), file).unwrap();
    }
}
