// Pictures of this app's own windows only (PrintWindow on our HWNDs), never of the desktop.
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;

pub struct Image {
    pub w: usize,
    pub h: usize,
    pub bgra: Vec<u8>,
}

/// The client area of `hwnd` with everything DWM shows in it (child windows included)
pub fn capture(hwnd: HWND) -> Option<Image> {
    unsafe {
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right, rc.bottom);
        if w <= 0 || h <= 0 {
            return None;
        }
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = w;
        bi.bmiHeader.biHeight = -h;
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        let old = SelectObject(dc, bmp as _);
        // PW_CLIENTONLY | PW_RENDERFULLCONTENT
        let ok = PrintWindow(hwnd, dc, 1 | 2) != 0;
        let len = (w * h * 4) as usize;
        let bgra = std::slice::from_raw_parts(bits as *const u8, len).to_vec();
        SelectObject(dc, old);
        DeleteObject(bmp as _);
        DeleteDC(dc);
        ok.then_some(Image { w: w as usize, h: h as usize, bgra })
    }
}

pub fn client_origin(hwnd: HWND) -> (i32, i32) {
    let mut p = POINT { x: 0, y: 0 };
    unsafe { ClientToScreen(hwnd, &mut p) };
    (p.x, p.y)
}

/// Blends `top` (a layered window of constant `alpha`) onto `base` at (dx, dy)
pub fn blend(base: &mut Image, top: &Image, dx: i32, dy: i32, alpha: u8) {
    let a = alpha as u32;
    for y in 0..top.h as i32 {
        let by = y + dy;
        if by < 0 || by >= base.h as i32 {
            continue;
        }
        for x in 0..top.w as i32 {
            let bx = x + dx;
            if bx < 0 || bx >= base.w as i32 {
                continue;
            }
            let s = ((y as usize) * top.w + x as usize) * 4;
            let d = ((by as usize) * base.w + bx as usize) * 4;
            for c in 0..3 {
                let v = (top.bgra[s + c] as u32 * a + base.bgra[d + c] as u32 * (255 - a)) / 255;
                base.bgra[d + c] = v as u8;
            }
        }
    }
}

pub fn save_png(img: &Image, path: &std::path::Path) -> std::io::Result<()> {
    let file = std::fs::File::create(path)?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), img.w as u32, img.h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(std::io::Error::other)?;
    let mut rgb = Vec::with_capacity(img.w * img.h * 3);
    for p in img.bgra.chunks_exact(4) {
        rgb.extend_from_slice(&[p[2], p[1], p[0]]);
    }
    writer.write_image_data(&rgb).map_err(std::io::Error::other)
}
