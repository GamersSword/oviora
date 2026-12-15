//! PaddleOCR PP-OCRv5 (detection + recognition) on ONNX Runtime and image preprocessing,
//! ported 1:1 from `src/platform/subtitle/PaddleOcr.cpp` and `SubtitleTranslator.cpp`.

use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use super::ort_ffi::{self, Env, Session};

const DET_THRESH: f32 = 0.3;
const DET_BOX_THRESH: f32 = 0.6;
const DET_UNCLIP_RATIO: f64 = 1.5;
const REC_HEIGHT: usize = 48;
const REC_MIN_WIDTH: usize = 320;
const REC_MAX_WIDTH: usize = 3200;
const OUTLINE_DARK_MAX: u8 = 90;

const DXGI_FORMAT_R16G16B16A16_FLOAT: u32 = 10;
const DXGI_FORMAT_R10G10B10A2_UNORM: u32 = 24;
const DXGI_FORMAT_B8G8R8A8_UNORM: u32 = 87;
const DXGI_FORMAT_B8G8R8A8_UNORM_SRGB: u32 = 91;

/// Axis-aligned rectangle in image pixels (inclusive/exclusive via x, y, w, h).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl PixelRect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn from_ltrb(left: i32, top: i32, right_incl: i32, bottom_incl: i32) -> Self {
        Self {
            x: left,
            y: top,
            w: right_incl - left + 1,
            h: bottom_incl - top + 1,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.w > 0 && self.h > 0
    }

    pub fn right_incl(&self) -> i32 {
        self.x + self.w - 1
    }

    pub fn bottom_incl(&self) -> i32 {
        self.y + self.h - 1
    }

    pub fn center_x(&self) -> f64 {
        self.x as f64 + (self.w - 1) as f64 * 0.5
    }

    pub fn center_y(&self) -> f64 {
        self.y as f64 + (self.h - 1) as f64 * 0.5
    }

    pub fn union(&self, other: PixelRect) -> PixelRect {
        if !self.is_valid() {
            return other;
        }
        if !other.is_valid() {
            return *self;
        }
        let l = self.x.min(other.x);
        let t = self.y.min(other.y);
        let r = self.right_incl().max(other.right_incl());
        let b = self.bottom_incl().max(other.bottom_incl());
        Self::from_ltrb(l, t, r, b)
    }

    pub fn intersect(&self, other: PixelRect) -> PixelRect {
        let l = self.x.max(other.x);
        let t = self.y.max(other.y);
        let r = self.right_incl().min(other.right_incl());
        let b = self.bottom_incl().min(other.bottom_incl());
        if r < l || b < t {
            Self::default()
        } else {
            Self::from_ltrb(l, t, r, b)
        }
    }

    pub fn adjusted(&self, dx1: i32, dy1: i32, dx2: i32, dy2: i32) -> PixelRect {
        Self::from_ltrb(
            self.x + dx1,
            self.y + dy1,
            self.right_incl() + dx2,
            self.bottom_incl() + dy2,
        )
    }
}

#[derive(Clone)]
pub struct RgbImage {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>, // tight RGB888, w * h * 3
}

#[derive(Clone)]
pub struct GrayImage {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>, // tight Y8, w * h
}

impl RgbImage {
    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0 || self.data.len() < self.w * self.h * 3
    }

    pub fn crop(&self, r: PixelRect) -> RgbImage {
        let bounds = PixelRect::new(0, 0, self.w as i32, self.h as i32);
        let r = r.intersect(bounds);
        if !r.is_valid() {
            return RgbImage { w: 0, h: 0, data: Vec::new() };
        }
        let (x0, y0, cw, ch) = (r.x as usize, r.y as usize, r.w as usize, r.h as usize);
        let mut out = Vec::with_capacity(cw * ch * 3);
        for y in 0..ch {
            let row = ((y0 + y) * self.w + x0) * 3;
            out.extend_from_slice(&self.data[row..row + cw * 3]);
        }
        RgbImage { w: cw, h: ch, data: out }
    }

    /// Bilinear/area-averaged smooth scaling (matches Qt::SmoothTransformation for OCR inputs).
    pub fn resize_smooth(&self, dst_w: usize, dst_h: usize) -> RgbImage {
        let dst_w = dst_w.max(1);
        let dst_h = dst_h.max(1);
        if self.w == dst_w && self.h == dst_h {
            return self.clone();
        }
        let mut out = vec![0u8; dst_w * dst_h * 3];
        let sx = self.w as f64 / dst_w as f64;
        let sy = self.h as f64 / dst_h as f64;
        let area_x = sx > 1.5;
        let area_y = sy > 1.5;

        for y in 0..dst_h {
            if area_x || area_y {
                let y0 = (y as f64 * sy).floor() as usize;
                let y1 = (((y + 1) as f64 * sy).ceil() as usize).clamp(y0 + 1, self.h);
                for x in 0..dst_w {
                    let x0 = (x as f64 * sx).floor() as usize;
                    let x1 = (((x + 1) as f64 * sx).ceil() as usize).clamp(x0 + 1, self.w);
                    let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
                    for yy in y0..y1 {
                        let base = yy * self.w * 3;
                        for xx in x0..x1 {
                            let idx = base + xx * 3;
                            r += self.data[idx] as u64;
                            g += self.data[idx + 1] as u64;
                            b += self.data[idx + 2] as u64;
                            n += 1;
                        }
                    }
                    let d = (y * dst_w + x) * 3;
                    out[d] = ((r + n / 2) / n) as u8;
                    out[d + 1] = ((g + n / 2) / n) as u8;
                    out[d + 2] = ((b + n / 2) / n) as u8;
                }
            } else {
                let fy = ((y as f64 + 0.5) * sy - 0.5).clamp(0.0, (self.h - 1) as f64);
                let y0 = fy.floor() as usize;
                let y1 = (y0 + 1).min(self.h - 1);
                let wy = fy - y0 as f64;
                for x in 0..dst_w {
                    let fx = ((x as f64 + 0.5) * sx - 0.5).clamp(0.0, (self.w - 1) as f64);
                    let x0 = fx.floor() as usize;
                    let x1 = (x0 + 1).min(self.w - 1);
                    let wx = fx - x0 as f64;
                    let i00 = (y0 * self.w + x0) * 3;
                    let i10 = (y0 * self.w + x1) * 3;
                    let i01 = (y1 * self.w + x0) * 3;
                    let i11 = (y1 * self.w + x1) * 3;
                    let d = (y * dst_w + x) * 3;
                    for c in 0..3 {
                        let top = self.data[i00 + c] as f64 * (1.0 - wx) + self.data[i10 + c] as f64 * wx;
                        let bot = self.data[i01 + c] as f64 * (1.0 - wx) + self.data[i11 + c] as f64 * wx;
                        out[d + c] = (top * (1.0 - wy) + bot * wy).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
        RgbImage { w: dst_w, h: dst_h, data: out }
    }

    /// Grayscale matching Qt's `qGray` (`(11*R + 16*G + 5*B) / 32`).
    pub fn to_gray(&self) -> GrayImage {
        let mut data = Vec::with_capacity(self.w * self.h);
        for p in self.data.chunks_exact(3) {
            let g = (p[0] as u32 * 11 + p[1] as u32 * 16 + p[2] as u32 * 5) / 32;
            data.push(g as u8);
        }
        GrayImage { w: self.w, h: self.h, data }
    }
}

impl GrayImage {
    pub fn crop(&self, r: PixelRect) -> GrayImage {
        let bounds = PixelRect::new(0, 0, self.w as i32, self.h as i32);
        let r = r.intersect(bounds);
        if !r.is_valid() {
            return GrayImage { w: 0, h: 0, data: Vec::new() };
        }
        let (x0, y0, cw, ch) = (r.x as usize, r.y as usize, r.w as usize, r.h as usize);
        let mut data = Vec::with_capacity(cw * ch);
        for y in 0..ch {
            let row = (y0 + y) * self.w + x0;
            data.extend_from_slice(&self.data[row..row + cw]);
        }
        GrayImage { w: cw, h: ch, data }
    }
}

fn srgb_lut() -> &'static [u8; 4096] {
    static LUT: OnceLock<[u8; 4096]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0u8; 4096];
        for (i, slot) in t.iter_mut().enumerate() {
            let x = i as f64 / 4095.0;
            let v = if x <= 0.0031308 {
                12.92 * x
            } else {
                1.055 * x.powf(1.0 / 2.4) - 0.055
            };
            *slot = (v * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        t
    })
}

fn pq_lut() -> &'static [u8; 1024] {
    static LUT: OnceLock<[u8; 1024]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0u8; 1024];
        let (m1, m2, c1, c2, c3) = (0.1593017578125, 78.84375, 0.8359375, 18.8515625, 18.6875);
        for (i, slot) in t.iter_mut().enumerate() {
            let p = (i as f64 / 1023.0).powf(1.0 / m2);
            let nits = 10000.0 * ((p - c1).max(0.0) / (c2 - c3 * p)).powf(1.0 / m1);
            let x = (nits / 203.0).clamp(0.0, 1.0);
            let v = if x <= 0.0031308 {
                12.92 * x
            } else {
                1.055 * x.powf(1.0 / 2.4) - 0.055
            };
            *slot = (v * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        t
    })
}

/// IEEE 754 binary16 (half-float) to f32, for `DXGI_FORMAT_R16G16B16A16_FLOAT` (scRGB).
fn half_to_f32(h: u16) -> f32 {
    let sign = ((h >> 15) as u32) << 31;
    let exp = ((h >> 10) & 0x1f) as u32;
    let mant = (h & 0x3ff) as u32;
    let bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut m = mant;
            let mut e = 127i32 - 14;
            while (m & 0x400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x3ff;
            sign | ((e as u32) << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | (0xff << 23) | (mant << 13)
    } else {
        sign | ((exp + 112) << 23) | (mant << 13)
    };
    f32::from_bits(bits)
}

/// Converts a raw DXGI region sample into tight RGB888 (Worker::toRgb: SDR as-is, HDR PQ/scRGB mapped to 203 nits).
pub fn sample_to_rgb(
    width: u32,
    height: u32,
    dxgi_format: u32,
    bytes_per_pixel: u32,
    pixels: &[u8],
) -> Option<RgbImage> {
    let (w, h, bpp) = (width as usize, height as usize, bytes_per_pixel as usize);
    if w == 0 || h == 0 || bpp == 0 || pixels.len() < w.checked_mul(h)?.checked_mul(bpp)? {
        return None;
    }
    let srgb = srgb_lut();
    let pq = pq_lut();
    let encode = |linear: f64| srgb[(linear.clamp(0.0, 1.0) * 4095.0 + 0.5) as usize];
    let mut out = vec![0u8; w * h * 3];
    for y in 0..h {
        let in_row = &pixels[y * w * bpp..(y + 1) * w * bpp];
        let out_row = &mut out[y * w * 3..(y + 1) * w * 3];
        for x in 0..w {
            let (r, g, b) = match dxgi_format {
                DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB if bpp >= 4 => {
                    (in_row[4 * x + 2], in_row[4 * x + 1], in_row[4 * x])
                }
                DXGI_FORMAT_R10G10B10A2_UNORM if bpp >= 4 => {
                    let v = u32::from_le_bytes(in_row[4 * x..4 * x + 4].try_into().unwrap());
                    (
                        pq[(v & 0x3ff) as usize],
                        pq[((v >> 10) & 0x3ff) as usize],
                        pq[((v >> 20) & 0x3ff) as usize],
                    )
                }
                DXGI_FORMAT_R16G16B16A16_FLOAT if bpp >= 8 => {
                    let h0 = u16::from_le_bytes([in_row[8 * x], in_row[8 * x + 1]]);
                    let h1 = u16::from_le_bytes([in_row[8 * x + 2], in_row[8 * x + 3]]);
                    let h2 = u16::from_le_bytes([in_row[8 * x + 4], in_row[8 * x + 5]]);
                    let k = 80.0 / 203.0;
                    (
                        encode(half_to_f32(h0) as f64 * k),
                        encode(half_to_f32(h1) as f64 * k),
                        encode(half_to_f32(h2) as f64 * k),
                    )
                }
                _ if bpp >= 3 => (in_row[bpp * x], in_row[bpp * x + 1], in_row[bpp * x + 2]),
                _ => (0, 0, 0),
            };
            out_row[3 * x] = r;
            out_row[3 * x + 1] = g;
            out_row[3 * x + 2] = b;
        }
    }
    Some(RgbImage { w, h, data: out })
}

/// Separable min filter (erosion) with window `(2*radius + 1)^2` (Worker::minFilter).
pub fn min_filter(src: &GrayImage, radius: usize) -> GrayImage {
    let (w, h) = (src.w, src.h);
    let mut tmp = vec![255u8; w * h];
    for y in 0..h {
        let in_row = &src.data[y * w..(y + 1) * w];
        let out_row = &mut tmp[y * w..(y + 1) * w];
        for x in 0..w {
            let x0 = x.saturating_sub(radius);
            let x1 = (x + radius).min(w - 1);
            let mut m = 255u8;
            for &v in &in_row[x0..=x1] {
                m = m.min(v);
            }
            out_row[x] = m;
        }
    }
    let mut dst = vec![255u8; w * h];
    for y in 0..h {
        let y0 = y.saturating_sub(radius);
        let y1 = (y + radius).min(h - 1);
        let out_row = &mut dst[y * w..(y + 1) * w];
        for k in y0..=y1 {
            let in_row = &tmp[k * w..(k + 1) * w];
            for x in 0..w {
                out_row[x] = out_row[x].min(in_row[x]);
            }
        }
    }
    GrayImage { w, h, data: dst }
}

/// Counts bright text pixels; with `require_outline`, keeps only 4-connected bright islands
/// where at least 90% of pixels have a dark pixel (`<= 90`) within 4 px (Worker::binarize gate).
pub fn count_text_pixels(gray: &GrayImage, threshold: u8, require_outline: bool) -> usize {
    let (w, h) = (gray.w, gray.h);
    if w == 0 || h == 0 {
        return 0;
    }
    if !require_outline {
        return gray.data.iter().filter(|&&v| v >= threshold).count();
    }
    let local_min = min_filter(gray, 4);
    let mut visited = vec![0u8; w * h];
    let mut stack = Vec::new();
    let mut members = Vec::new();
    let mut count = 0usize;
    for y0 in 0..h {
        for x0 in 0..w {
            let start = y0 * w + x0;
            if visited[start] != 0 || gray.data[start] < threshold {
                continue;
            }
            stack.clear();
            members.clear();
            stack.push(start);
            visited[start] = 1;
            let mut near_dark = 0usize;
            while let Some(c) = stack.pop() {
                members.push(c);
                if local_min.data[c] <= OUTLINE_DARK_MAX {
                    near_dark += 1;
                }
                let cx = c % w;
                let cy = c / w;
                let mut push = |nx: usize, ny: usize| {
                    let q = ny * w + nx;
                    if visited[q] == 0 && gray.data[q] >= threshold {
                        visited[q] = 1;
                        stack.push(q);
                    }
                };
                if cx > 0 { push(cx - 1, cy); }
                if cx + 1 < w { push(cx + 1, cy); }
                if cy > 0 { push(cx, cy - 1); }
                if cy + 1 < h { push(cx, cy + 1); }
            }
            if near_dark * 10 >= members.len() * 9 {
                count += members.len();
            }
        }
    }
    count
}

#[derive(Clone, Debug, Default)]
pub struct OcrLine {
    pub text: String,
    pub score: f32,
    pub box_px: PixelRect,
}

struct Recent {
    box_px: PixelRect,
    mask: Vec<u8>,
    line: OcrLine,
    at_ms: i64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub struct PaddleOcr {
    // Drop sessions before env (field declaration order in Rust drops top-to-bottom)
    det: Session,
    rec: Session,
    _env: Env,
    chars: Vec<String>,
    space_checked: bool,
    recent: Vec<Recent>,
}

impl PaddleOcr {
    pub fn load(dir: &Path) -> Result<Self, String> {
        ort_ffi::init_api(dir)?;

        let dict_bytes = std::fs::read(dir.join("dict.txt"))
            .map_err(|_| "dict.txt bulunamadı".to_string())?;
        let mut chars = vec!["blank".to_string()];
        for raw in dict_bytes.split(|&b| b == b'\n') {
            let line = raw.strip_suffix(b"\r").unwrap_or(raw);
            if !line.is_empty() {
                chars.push(String::from_utf8_lossy(line).into_owned());
            }
        }

        let threads = std::env::var("OVIORA_OCR_THREADS")
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(4);

        let env = Env::new("oviora-ocr")?;
        let det = Session::load(&env, &dir.join("det.onnx"), threads)
            .map_err(|e| format!("OCR modeli yüklenemedi (det): {e}"))?;
        let rec = Session::load(&env, &dir.join("rec.onnx"), threads)
            .map_err(|e| format!("OCR modeli yüklenemedi (rec): {e}"))?;

        Ok(Self { det, rec, _env: env, chars, space_checked: false, recent: Vec::new() })
    }

    pub fn detect(&self, rgb: &RgbImage, scale: f64) -> Vec<PixelRect> {
        if rgb.is_empty() {
            return Vec::new();
        }
        let (w, h) = (rgb.w, rgb.h);
        let mut ratio = scale.clamp(0.3, 1.0);
        let min_side = w.min(h) as f64;
        if min_side * ratio < 64.0 {
            ratio = 64.0 / min_side;
        }
        let mut rw = (w as f64 * ratio) as usize;
        let mut rh = (h as f64 * ratio) as usize;
        if rw.max(rh) > 4000 {
            let s = 4000.0 / rw.max(rh) as f64;
            rw = (rw as f64 * s) as usize;
            rh = (rh as f64 * s) as usize;
        }
        rw = (((rw as f64 / 32.0).round() as usize) * 32).max(32);
        rh = (((rh as f64 / 32.0).round() as usize) * 32).max(32);

        let img = rgb.resize_smooth(rw, rh);
        let plane = rw * rh;
        let mut input = vec![0.0f32; 3 * plane];
        const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
        const STDV: [f32; 3] = [0.229, 0.224, 0.225];
        for y in 0..rh {
            let row = &img.data[y * rw * 3..(y + 1) * rw * 3];
            for x in 0..rw {
                let bgr = [
                    row[3 * x + 2] as f32 / 255.0,
                    row[3 * x + 1] as f32 / 255.0,
                    row[3 * x] as f32 / 255.0,
                ];
                let idx = y * rw + x;
                for c in 0..3 {
                    input[c * plane + idx] = (bgr[c] - MEAN[c]) / STDV[c];
                }
            }
        }

        let shape = [1i64, 3, rh as i64, rw as i64];
        let (oshape, prob) = match self.det.run_f32(&mut input, &shape) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("altyazi: OCR detection failed: {e}");
                return Vec::new();
            }
        };
        if oshape.len() != 4 {
            return Vec::new();
        }
        let (ph, pw) = (oshape[2] as usize, oshape[3] as usize);
        if ph == 0 || pw == 0 || prob.len() < pw * ph {
            return Vec::new();
        }

        // Connected components on the DB probability map (8-connected, matching PaddleOcr.cpp)
        let mut boxes = Vec::new();
        let mut seen = vec![0u8; pw * ph];
        let mut stack = Vec::new();
        for start in 0..pw * ph {
            if seen[start] != 0 || prob[start] <= DET_THRESH {
                continue;
            }
            let (mut minx, mut miny, mut maxx, mut maxy) = (pw as i32, ph as i32, -1i32, -1i32);
            let (mut count, mut sum) = (0usize, 0.0f64);
            stack.clear();
            stack.push(start);
            seen[start] = 1;
            while let Some(c) = stack.pop() {
                let cx = (c % pw) as i32;
                let cy = (c / pw) as i32;
                minx = minx.min(cx);
                maxx = maxx.max(cx);
                miny = miny.min(cy);
                maxy = maxy.max(cy);
                sum += prob[c] as f64;
                count += 1;
                for dy in -1i32..=1 {
                    let ny = cy + dy;
                    if ny < 0 || ny >= ph as i32 {
                        continue;
                    }
                    for dx in -1i32..=1 {
                        let nx = cx + dx;
                        if nx < 0 || nx >= pw as i32 {
                            continue;
                        }
                        let q = ny as usize * pw + nx as usize;
                        if seen[q] == 0 && prob[q] > DET_THRESH {
                            seen[q] = 1;
                            stack.push(q);
                        }
                    }
                }
            }
            let bw = maxx - minx + 1;
            let bh = maxy - miny + 1;
            if bw.min(bh) < 3 || (sum / count as f64) < DET_BOX_THRESH as f64 {
                continue;
            }
            let dist = (bw as f64 * bh as f64 * DET_UNCLIP_RATIO) / (2.0 * (bw + bh) as f64);
            let ex0 = minx as f64 - dist;
            let ey0 = miny as f64 - dist;
            let ex1 = maxx as f64 + 1.0 + dist;
            let ey1 = maxy as f64 + 1.0 + dist;
            if (ex1 - ex0).min(ey1 - ey0) < 5.0 {
                continue;
            }
            let sx = w as f64 / pw as f64;
            let sy = h as f64 / ph as f64;
            let l = ((ex0 * sx) as i32).clamp(0, w as i32 - 1);
            let t = ((ey0 * sy) as i32).clamp(0, h as i32 - 1);
            let r = ((ex1 * sx).ceil() as i32 - 1).clamp(0, w as i32 - 1);
            let b = ((ey1 * sy).ceil() as i32 - 1).clamp(0, h as i32 - 1);
            let rect = PixelRect::from_ltrb(l, t, r, b);
            if rect.w >= 4 && rect.h >= 4 {
                boxes.push(rect);
            }
        }
        boxes
    }

    fn bright_mask(rgb: &RgbImage, box_px: PixelRect) -> Vec<u8> {
        let crop = rgb.crop(box_px);
        let mut mask = Vec::with_capacity(crop.w * crop.h);
        for p in crop.data.chunks_exact(3) {
            let luma = p[0] as u32 * 77 + p[1] as u32 * 150 + p[2] as u32 * 29;
            mask.push(u8::from(luma >= 170 * 256));
        }
        mask
    }

    fn find_recent(&self, box_px: PixelRect, mask: &[u8], now: i64) -> Option<OcrLine> {
        for r in &self.recent {
            if now - r.at_ms > 5000
                || (r.box_px.x - box_px.x).abs() > 2
                || (r.box_px.y - box_px.y).abs() > 2
                || (r.box_px.right_incl() - box_px.right_incl()).abs() > 2
                || (r.box_px.bottom_incl() - box_px.bottom_incl()).abs() > 2
            {
                continue;
            }
            let common = r.box_px.intersect(box_px);
            if !common.is_valid() {
                continue;
            }
            let (mut differ, mut bright) = (0i64, 0i64);
            for y in common.y..=common.bottom_incl() {
                let a_row = (y - box_px.y) as usize * box_px.w as usize + (common.x - box_px.x) as usize;
                let b_row = (y - r.box_px.y) as usize * r.box_px.w as usize + (common.x - r.box_px.x) as usize;
                for x in 0..common.w as usize {
                    let av = mask[a_row + x];
                    let bv = r.mask[b_row + x];
                    differ += i64::from(av != bv);
                    bright += i64::from(av);
                }
            }
            if bright > 0 && differ * 1000 <= common.w as i64 * common.h as i64 * 15 {
                let mut line = r.line.clone();
                line.box_px = box_px;
                return Some(line);
            }
        }
        None
    }

    pub fn recognize(&mut self, rgb: &RgbImage, box_px: PixelRect) -> (OcrLine, bool) {
        let mut line = OcrLine { box_px, ..Default::default() };
        let bounds = PixelRect::new(0, 0, rgb.w as i32, rgb.h as i32);
        if rgb.is_empty() || box_px.intersect(bounds) != box_px || !box_px.is_valid() {
            return (line, false);
        }
        let now = now_ms();
        let mask = Self::bright_mask(rgb, box_px);
        if let Some(hit) = self.find_recent(box_px, &mask, now) {
            return (hit, true);
        }

        let crop = rgb.crop(box_px);
        let cw = ((REC_HEIGHT as f64 * crop.w as f64 / crop.h as f64).ceil() as usize)
            .clamp(1, REC_MAX_WIDTH);
        let w = cw.max(REC_MIN_WIDTH);
        let img = crop.resize_smooth(cw, REC_HEIGHT);

        let plane = w * REC_HEIGHT;
        let mut input = vec![0.0f32; 3 * plane];
        for y in 0..REC_HEIGHT {
            let row = &img.data[y * cw * 3..(y + 1) * cw * 3];
            for x in 0..cw {
                let idx = y * w + x;
                input[idx] = (row[3 * x + 2] as f32 / 255.0 - 0.5) / 0.5;
                input[plane + idx] = (row[3 * x + 1] as f32 / 255.0 - 0.5) / 0.5;
                input[2 * plane + idx] = (row[3 * x] as f32 / 255.0 - 0.5) / 0.5;
            }
        }

        let shape = [1i64, 3, REC_HEIGHT as i64, w as i64];
        let (oshape, out) = match self.rec.run_f32(&mut input, &shape) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("altyazi: OCR recognition failed: {e}");
                return (line, false);
            }
        };
        if oshape.len() != 3 {
            return (line, false);
        }
        let (t_steps, classes) = (oshape[1] as usize, oshape[2] as usize);
        if !self.space_checked {
            if classes == self.chars.len() + 1 {
                self.chars.push(" ".to_string());
            }
            self.space_checked = true;
        }

        let mut prev: Option<usize> = None;
        let (mut conf_sum, mut conf_n) = (0.0f64, 0usize);
        for t in 0..t_steps {
            let row = &out[t * classes..(t + 1) * classes];
            let mut best = 0usize;
            let mut best_val = f32::NEG_INFINITY;
            for (i, &v) in row.iter().enumerate() {
                if v > best_val {
                    best_val = v;
                    best = i;
                }
            }
            if best != 0 && prev != Some(best) && best < self.chars.len() {
                line.text.push_str(&self.chars[best]);
                conf_sum += best_val as f64;
                conf_n += 1;
            }
            prev = Some(best);
        }
        line.text = line.text.trim().to_string();
        line.score = if conf_n > 0 { (conf_sum / conf_n as f64) as f32 } else { 0.0 };

        self.recent.retain(|r| now - r.at_ms <= 5000);
        if self.recent.len() >= 16 {
            self.recent.remove(0);
        }
        self.recent.push(Recent { box_px, mask, line: line.clone(), at_ms: now });
        (line, false)
    }

    #[allow(dead_code)]
    pub fn run(&mut self, rgb: &RgbImage) -> Vec<OcrLine> {
        let mut lines = Vec::new();
        for b in self.detect(rgb, 1.0) {
            let (l, _) = self.recognize(rgb, b);
            if !l.text.is_empty() {
                lines.push(l);
            }
        }
        lines.sort_by(|a, b| a.box_px.center_y().total_cmp(&b.box_px.center_y()));
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outline_gate_separates_outlined_letters_from_flat_bright() {
        // 80x40 dark background with a bright 12x16 bar (has dark within 4px -> kept)
        let mut img = GrayImage { w: 80, h: 40, data: vec![20; 80 * 40] };
        for y in 12..28 {
            for x in 34..40 {
                img.data[y * 80 + x] = 240;
            }
        }
        assert_eq!(count_text_pixels(&img, 180, true), 6 * 16);

        // Flat bright 80x40 image (no dark pixels -> rejected by outline gate)
        let flat = GrayImage { w: 80, h: 40, data: vec![240; 80 * 40] };
        assert_eq!(count_text_pixels(&flat, 180, true), 0);
        assert_eq!(count_text_pixels(&flat, 180, false), 80 * 40);
    }

    #[test]
    fn sample_to_rgb_handles_bgra_and_scrgb() {
        let bgra = [10u8, 20, 30, 255];
        let rgb = sample_to_rgb(1, 1, DXGI_FORMAT_B8G8R8A8_UNORM, 4, &bgra).unwrap();
        assert_eq!(rgb.data, vec![30, 20, 10]);

        // scRGB 1.0 (0x3c00) = 80 nits -> 80/203 linear -> ~168 sRGB
        let half_one = 0x3c00u16.to_le_bytes();
        let scrgb = [half_one[0], half_one[1], 0, 0, 0, 0, 0, 0];
        let rgb = sample_to_rgb(1, 1, DXGI_FORMAT_R16G16B16A16_FLOAT, 8, &scrgb).unwrap();
        assert!(rgb.data[0] > 150 && rgb.data[0] < 185);
        assert_eq!(rgb.data[1], 0);
    }

    #[test]
    fn paddle_ocr_loads_runtime_models_when_present() {
        let dir = Path::new(r"E:\claude\Project-Oviora\02-derleme\uygulama3\runtime\altyazi\ocr");
        if !dir.join("onnxruntime.dll").is_file() {
            return;
        }
        let mut ocr = PaddleOcr::load(dir).expect("PaddleOcr::load");
        // Verify detection runs cleanly on a dark synthetic strip
        let blank = RgbImage { w: 320, h: 96, data: vec![12; 320 * 96 * 3] };
        let boxes = ocr.detect(&blank, 1.0);
        assert!(boxes.is_empty(), "expected no boxes on blank image, got {boxes:?}");
        // Verify recognition runs cleanly on a crop
        let (line, reused) = ocr.recognize(&blank, PixelRect::new(10, 10, 100, 32));
        assert!(!reused);
        assert!(line.text.is_empty());
    }
}
