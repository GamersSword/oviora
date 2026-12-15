//! Win32 layered child overlay window for translated subtitles and interactive Ctrl+B region selection,
//! ported 1:1 from `src/platform/subtitle/TranslationOverlay.cpp` and `include/oviora/engine/PreviewView.h`.
//!
//! Because this window is a `WS_CHILD` of the native video window with `WS_EX_LAYERED`, it moves with
//! the video automatically, never touches the D3D12 swapchain, and is clipped by any Slint covers cut
//! out of the video window's region. During region selection (`selecting = true`), `WS_EX_TRANSPARENT`
//! is temporarily removed so the overlay itself handles mouse dragging directly above the video.

use std::cell::RefCell;
use std::ffi::{c_int, c_void};
use std::sync::Once;

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// ---- PreviewView (include/oviora/engine/PreviewView.h) ---------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct PreviewView {
    pub zoom: f32,
    pub center_x: f32,
    pub center_y: f32,
    pub mode: i32,
    pub display_aspect: f64,
}

impl Default for PreviewView {
    fn default() -> Self {
        Self { zoom: 1.0, center_x: 0.5, center_y: 0.5, mode: 0, display_aspect: 0.0 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NormRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl NormRect {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }

    pub fn is_valid(&self) -> bool {
        self.w > 0.0 && self.h > 0.0
    }

    pub fn left(&self) -> f64 { self.x }
    pub fn top(&self) -> f64 { self.y }
    pub fn right(&self) -> f64 { self.x + self.w }
    pub fn bottom(&self) -> f64 { self.y + self.h }
    pub fn center_x(&self) -> f64 { self.x + self.w * 0.5 }

    pub fn normalized_from_points(x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        let l = x0.min(x1);
        let t = y0.min(y1);
        let r = x0.max(x1);
        let b = y0.max(y1);
        Self { x: l, y: t, w: r - l, h: b - t }
    }

    pub fn intersect_unit(&self) -> Self {
        let l = self.x.clamp(0.0, 1.0);
        let t = self.y.clamp(0.0, 1.0);
        let r = self.right().clamp(0.0, 1.0);
        let b = self.bottom().clamp(0.0, 1.0);
        Self { x: l, y: t, w: (r - l).max(0.0), h: (b - t).max(0.0) }
    }
}

impl PreviewView {
    fn aspect(&self, iw: f64, ih: f64) -> f64 {
        match self.mode {
            4 => 16.0 / 9.0,
            5 => 4.0 / 3.0,
            6 => 21.0 / 9.0,
            _ => {
                if self.mode != 1 && self.display_aspect.is_finite() && self.display_aspect > 0.0 {
                    self.display_aspect
                } else if ih > 0.0 {
                    iw / ih
                } else {
                    0.0
                }
            }
        }
    }

    pub fn rendered_size(&self, cw: f64, ch: f64, iw: f64, ih: f64) -> (f64, f64) {
        if cw <= 0.0 || ch <= 0.0 || iw <= 0.0 || ih <= 0.0 {
            return (0.0, 0.0);
        }
        let z = self.zoom as f64;
        if self.mode == 1 {
            return (iw * z, ih * z);
        }
        if self.mode == 3 {
            return (cw * z, ch * z);
        }
        let virtual_w = self.aspect(iw, ih) * ih;
        if virtual_w <= 0.0 {
            return (0.0, 0.0);
        }
        let scale = if self.mode == 2 {
            (cw / virtual_w).max(ch / ih) * z
        } else {
            (cw / virtual_w).min(ch / ih) * z
        };
        (virtual_w * scale, ih * scale)
    }

    pub fn to_view(&self, r: NormRect, cw: f64, ch: f64, iw: f64, ih: f64) -> NormRect {
        let (rw, rh) = self.rendered_size(cw, ch, iw, ih);
        let pt = |u: f64, v: f64| {
            (
                cw * 0.5 + (u - self.center_x as f64) * rw,
                ch * 0.5 + (v - self.center_y as f64) * rh,
            )
        };
        let (x0, y0) = pt(r.left(), r.top());
        let (x1, y1) = pt(r.right(), r.bottom());
        NormRect::normalized_from_points(x0, y0, x1, y1)
    }

    pub fn source_point(&self, x: f64, y: f64, cw: f64, ch: f64, iw: f64, ih: f64) -> (f64, f64) {
        if cw <= 0.0 || ch <= 0.0 || iw <= 0.0 || ih <= 0.0 {
            return (-1.0, -1.0);
        }
        let (rw, rh) = self.rendered_size(cw, ch, iw, ih);
        if rw <= 0.0 || rh <= 0.0 {
            return (-1.0, -1.0);
        }
        (
            self.center_x as f64 + (x - cw * 0.5) / rw,
            self.center_y as f64 + (y - ch * 0.5) / rh,
        )
    }
}

// ---- GDI+ flat C API FFI ---------------------------------------------------------------------------

#[repr(C)]
struct GdiplusStartupInput {
    version: u32,
    debug_event_callback: usize,
    suppress_background_thread: i32,
    suppress_external_codecs: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RectF {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

const PIXEL_FORMAT_32BPP_PARGB: i32 = 0x000E_200B;
const SMOOTHING_MODE_ANTI_ALIAS: i32 = 4;
const PIXEL_OFFSET_MODE_HALF: i32 = 4;
const TEXT_RENDERING_HINT_ANTI_ALIAS: i32 = 4;
const FLUSH_INTENTION_SYNC: i32 = 1;
const UNIT_PIXEL: i32 = 2;
const FONT_STYLE_REGULAR: i32 = 0;
const LINE_JOIN_ROUND: i32 = 2;
const FILL_MODE_ALTERNATE: i32 = 0;
const MATRIX_ORDER_PREPEND: i32 = 0;
const STRING_ALIGNMENT_CENTER: i32 = 1;
const STRING_ALIGNMENT_FAR: i32 = 2;
const STRING_FORMAT_FLAGS_MEASURE_TRAILING_SPACES: i32 = 0x0000_0800;
const STRING_FORMAT_FLAGS_NO_WRAP: i32 = 0x0000_1000;
const STRING_FORMAT_FLAGS_NO_CLIP: i32 = 0x0000_4000;

#[link(name = "gdiplus")]
unsafe extern "system" {
    fn GdiplusStartup(token: *mut usize, input: *const GdiplusStartupInput, output: *mut c_void) -> i32;
    fn GdiplusShutdown(token: usize);
    fn GdipCreateBitmapFromScan0(
        width: c_int,
        height: c_int,
        stride: c_int,
        format: c_int,
        scan0: *mut u8,
        bitmap: *mut *mut c_void,
    ) -> i32;
    fn GdipDisposeImage(image: *mut c_void) -> i32;
    fn GdipGetImageGraphicsContext(image: *mut c_void, graphics: *mut *mut c_void) -> i32;
    fn GdipDeleteGraphics(graphics: *mut c_void) -> i32;
    fn GdipSetSmoothingMode(graphics: *mut c_void, mode: i32) -> i32;
    fn GdipSetPixelOffsetMode(graphics: *mut c_void, mode: i32) -> i32;
    fn GdipSetTextRenderingHint(graphics: *mut c_void, hint: i32) -> i32;
    fn GdipFlush(graphics: *mut c_void, intention: i32) -> i32;
    fn GdipCreateSolidFill(color: u32, brush: *mut *mut c_void) -> i32;
    fn GdipDeleteBrush(brush: *mut c_void) -> i32;
    fn GdipCreatePen1(color: u32, width: f32, unit: i32, pen: *mut *mut c_void) -> i32;
    fn GdipSetPenLineJoin(pen: *mut c_void, join: i32) -> i32;
    fn GdipDeletePen(pen: *mut c_void) -> i32;
    fn GdipFillRectangle(graphics: *mut c_void, brush: *mut c_void, x: f32, y: f32, w: f32, h: f32) -> i32;
    fn GdipDrawRectangle(graphics: *mut c_void, pen: *mut c_void, x: f32, y: f32, w: f32, h: f32) -> i32;
    fn GdipCreatePath(fill_mode: i32, path: *mut *mut c_void) -> i32;
    fn GdipDeletePath(path: *mut c_void) -> i32;
    fn GdipAddPathArc(path: *mut c_void, x: f32, y: f32, w: f32, h: f32, start: f32, sweep: f32) -> i32;
    fn GdipAddPathRectangle(path: *mut c_void, x: f32, y: f32, w: f32, h: f32) -> i32;
    fn GdipClosePathFigure(path: *mut c_void) -> i32;
    fn GdipFillPath(graphics: *mut c_void, brush: *mut c_void, path: *mut c_void) -> i32;
    fn GdipDrawPath(graphics: *mut c_void, pen: *mut c_void, path: *mut c_void) -> i32;
    fn GdipCreateMatrix(matrix: *mut *mut c_void) -> i32;
    fn GdipTranslateMatrix(matrix: *mut c_void, dx: f32, dy: f32, order: i32) -> i32;
    fn GdipTransformPath(path: *mut c_void, matrix: *mut c_void) -> i32;
    fn GdipDeleteMatrix(matrix: *mut c_void) -> i32;
    fn GdipCreateFontFamilyFromName(
        name: *const u16,
        collection: *mut c_void,
        family: *mut *mut c_void,
    ) -> i32;
    fn GdipDeleteFontFamily(family: *mut c_void) -> i32;
    fn GdipGetEmHeight(family: *mut c_void, style: i32, result: *mut u16) -> i32;
    fn GdipGetCellAscent(family: *mut c_void, style: i32, result: *mut u16) -> i32;
    fn GdipGetCellDescent(family: *mut c_void, style: i32, result: *mut u16) -> i32;
    fn GdipCreateFont(
        family: *mut c_void,
        em_size: f32,
        style: i32,
        unit: i32,
        font: *mut *mut c_void,
    ) -> i32;
    fn GdipDeleteFont(font: *mut c_void) -> i32;
    fn GdipStringFormatGetGenericTypographic(format: *mut *mut c_void) -> i32;
    fn GdipCloneStringFormat(src: *mut c_void, dst: *mut *mut c_void) -> i32;
    fn GdipCreateStringFormat(flags: i32, language: u16, format: *mut *mut c_void) -> i32;
    fn GdipDeleteStringFormat(format: *mut c_void) -> i32;
    fn GdipGetStringFormatFlags(format: *mut c_void, flags: *mut i32) -> i32;
    fn GdipSetStringFormatFlags(format: *mut c_void, flags: i32) -> i32;
    fn GdipSetStringFormatAlign(format: *mut c_void, align: i32) -> i32;
    fn GdipSetStringFormatLineAlign(format: *mut c_void, align: i32) -> i32;
    fn GdipMeasureString(
        graphics: *mut c_void,
        string: *const u16,
        length: c_int,
        font: *mut c_void,
        layout_rect: *const RectF,
        string_format: *mut c_void,
        bounding_box: *mut RectF,
        codepoints_fitted: *mut c_int,
        lines_filled: *mut c_int,
    ) -> i32;
    fn GdipDrawString(
        graphics: *mut c_void,
        string: *const u16,
        length: c_int,
        font: *mut c_void,
        layout_rect: *const RectF,
        string_format: *mut c_void,
        brush: *mut c_void,
    ) -> i32;
    fn GdipAddPathString(
        path: *mut c_void,
        string: *const u16,
        length: c_int,
        family: *mut c_void,
        style: i32,
        em_size: f32,
        layout_rect: *const RectF,
        format: *mut c_void,
    ) -> i32;
}

const fn argb(a: u8, r: u8, g: u8, b: u8) -> u32 {
    ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn snapped(r: NormRect) -> NormRect {
    let l = r.left().round();
    let t = r.top().round();
    NormRect::new(l, t, (r.right().round() - l).max(1.0), (r.bottom().round() - t).max(1.0))
}

unsafe fn add_rounded_rect(path: *mut c_void, r: NormRect, radius: f64) {
    let (x, y, w, h) = (r.x as f32, r.y as f32, r.w as f32, r.h as f32);
    let d = (radius * 2.0).min(r.w).min(r.h) as f32;
    if d < 1.0 {
        unsafe { GdipAddPathRectangle(path, x, y, w, h) };
        return;
    }
    unsafe {
        GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
        GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
        GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
        GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
        GdipClosePathFigure(path);
    }
}

unsafe fn measure_gdip(g: *mut c_void, font: *mut c_void, text: &str) -> f64 {
    let w = wide(text);
    if w.is_empty() {
        return 0.0;
    }
    let mut generic = std::ptr::null_mut();
    let mut fmt = std::ptr::null_mut();
    unsafe {
        GdipStringFormatGetGenericTypographic(&mut generic);
        GdipCloneStringFormat(generic, &mut fmt);
        let mut flags = 0i32;
        GdipGetStringFormatFlags(fmt, &mut flags);
        GdipSetStringFormatFlags(fmt, flags | STRING_FORMAT_FLAGS_MEASURE_TRAILING_SPACES);
        let layout = RectF { x: 0.0, y: 0.0, w: 0.0, h: 0.0 };
        let mut out = RectF { x: 0.0, y: 0.0, w: 0.0, h: 0.0 };
        GdipMeasureString(
            g,
            w.as_ptr(),
            w.len() as c_int,
            font,
            &layout,
            fmt,
            &mut out,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        GdipDeleteStringFormat(fmt);
        out.w as f64
    }
}

// ---- Mouse selection events from the overlay WndProc -----------------------------------------------

#[derive(Clone, Copy, Debug)]
pub enum SelectEvent {
    Drag { x0: f64, y0: f64, x1: f64, y1: f64 },
    Commit { x0: f64, y0: f64, x1: f64, y1: f64 },
    Cancel,
}

struct SelectDragState {
    selecting: bool,
    dragging: bool,
    start_x: i32,
    start_y: i32,
    callback: Option<Box<dyn Fn(SelectEvent)>>,
}

thread_local! {
    static SELECT_STATE: RefCell<SelectDragState> = const {
        RefCell::new(SelectDragState {
            selecting: false,
            dragging: false,
            start_x: 0,
            start_y: 0,
            callback: None,
        })
    };
}

fn emit_select(ev: SelectEvent) {
    SELECT_STATE.with(|s| {
        if let Some(cb) = s.borrow().callback.as_ref() {
            cb(ev);
        }
    });
}

fn mouse_xy(lp: LPARAM) -> (i32, i32) {
    let x = (lp as usize & 0xFFFF) as i16 as i32;
    let y = ((lp as usize >> 16) & 0xFFFF) as i16 as i32;
    (x, y)
}

unsafe extern "system" fn overlay_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let selecting = SELECT_STATE.with(|s| s.borrow().selecting);
    match msg {
        WM_NCHITTEST => {
            return if selecting { HTCLIENT as LRESULT } else { HTTRANSPARENT as LRESULT };
        }
        WM_SETCURSOR if selecting => {
            let cross = unsafe { LoadCursorW(std::ptr::null_mut(), IDC_CROSS) };
            unsafe { SetCursor(cross) };
            return 1;
        }
        WM_RBUTTONDOWN if selecting => {
            SELECT_STATE.with(|s| s.borrow_mut().dragging = false);
            unsafe { ReleaseCapture() };
            emit_select(SelectEvent::Cancel);
            return 0;
        }
        WM_KEYDOWN if selecting && wp == VK_ESCAPE as usize => {
            SELECT_STATE.with(|s| s.borrow_mut().dragging = false);
            unsafe { ReleaseCapture() };
            emit_select(SelectEvent::Cancel);
            return 0;
        }
        WM_LBUTTONDOWN if selecting => {
            let (mx, my) = mouse_xy(lp);
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe {
                GetClientRect(h, &mut rc);
                SetCapture(h);
            }
            let (w, h_px) = (rc.right.max(1) as f64, rc.bottom.max(1) as f64);
            SELECT_STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.dragging = true;
                st.start_x = mx;
                st.start_y = my;
            });
            emit_select(SelectEvent::Drag {
                x0: mx as f64 / w,
                y0: my as f64 / h_px,
                x1: mx as f64 / w,
                y1: my as f64 / h_px,
            });
            return 0;
        }
        WM_MOUSEMOVE if selecting => {
            let (dragging, sx, sy) = SELECT_STATE.with(|s| {
                let st = s.borrow();
                (st.dragging, st.start_x, st.start_y)
            });
            if dragging {
                let (mx, my) = mouse_xy(lp);
                let mut rc: RECT = unsafe { std::mem::zeroed() };
                unsafe { GetClientRect(h, &mut rc) };
                let (w, h_px) = (rc.right.max(1) as f64, rc.bottom.max(1) as f64);
                emit_select(SelectEvent::Drag {
                    x0: sx as f64 / w,
                    y0: sy as f64 / h_px,
                    x1: mx as f64 / w,
                    y1: my as f64 / h_px,
                });
            }
            return 0;
        }
        WM_LBUTTONUP if selecting => {
            let (dragging, sx, sy) = SELECT_STATE.with(|s| {
                let mut st = s.borrow_mut();
                let d = st.dragging;
                st.dragging = false;
                (d, st.start_x, st.start_y)
            });
            unsafe { ReleaseCapture() };
            if dragging {
                let (mx, my) = mouse_xy(lp);
                let mut rc: RECT = unsafe { std::mem::zeroed() };
                unsafe { GetClientRect(h, &mut rc) };
                let (w, h_px) = (rc.right.max(1) as f64, rc.bottom.max(1) as f64);
                emit_select(SelectEvent::Commit {
                    x0: sx as f64 / w,
                    y0: sy as f64 / h_px,
                    x1: mx as f64 / w,
                    y1: my as f64 / h_px,
                });
            }
            return 0;
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
            unsafe {
                BeginPaint(h, &mut ps);
                EndPaint(h, &mut ps);
            }
            return 0;
        }
        _ => {}
    }
    unsafe { DefWindowProcW(h, msg, wp, lp) }
}

// ---- Overlay ---------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct OverlayState {
    pub text: String,
    pub source: String,
    pub region: NormRect,
    pub text_box: NormRect,
    pub lines: i32,
    pub font_rel: f64,
    pub box_opacity: i32,
    pub cover_original: bool,
    pub show_source: bool,
    pub show_region: bool,
    pub selecting: bool,
    pub drag: NormRect,
    pub select_hint: String,
}

pub struct Overlay {
    parent: HWND,
    window: HWND,
    gdiplus_token: usize,
    last_signature: String,
    bitmap: HBITMAP,
    bits: *mut u8,
    bitmap_w: i32,
    bitmap_h: i32,
    visible: bool,
}

impl Overlay {
    pub fn new(video_window: HWND, on_select: Box<dyn Fn(SelectEvent)>) -> Self {
        let mut token = 0usize;
        let input = GdiplusStartupInput {
            version: 1,
            debug_event_callback: 0,
            suppress_background_thread: 0,
            suppress_external_codecs: 0,
        };
        unsafe { GdiplusStartup(&mut token, &input, std::ptr::null_mut()) };
        SELECT_STATE.with(|s| s.borrow_mut().callback = Some(on_select));
        Self {
            parent: video_window,
            window: std::ptr::null_mut(),
            gdiplus_token: token,
            last_signature: String::new(),
            bitmap: std::ptr::null_mut(),
            bits: std::ptr::null_mut(),
            bitmap_w: 0,
            bitmap_h: 0,
            visible: false,
        }
    }

    pub fn hide(&mut self) {
        SELECT_STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.selecting = false;
            st.dragging = false;
        });
        if !self.window.is_null() && unsafe { IsWindowVisible(self.window) } != 0 {
            unsafe { ShowWindow(self.window, SW_HIDE) };
        }
        self.visible = false;
        self.last_signature.clear();
    }

    /// Returns the last drawn premultiplied BGRA pixels if the overlay is currently visible.
    pub fn snapshot_bgra(&self) -> Option<(usize, usize, Vec<u8>)> {
        if !self.visible || self.bits.is_null() || self.bitmap_w <= 0 || self.bitmap_h <= 0 {
            return None;
        }
        let len = (self.bitmap_w as usize) * (self.bitmap_h as usize) * 4;
        let pixels = unsafe { std::slice::from_raw_parts(self.bits, len) }.to_vec();
        Some((self.bitmap_w as usize, self.bitmap_h as usize, pixels))
    }

    pub fn video_hwnd(&self) -> HWND {
        self.parent
    }

    pub fn update(&mut self, s: &OverlayState, view: &PreviewView, mut image_w: f64, mut image_h: f64) -> bool {
        if self.parent.is_null() || unsafe { IsWindow(self.parent) } == 0 {
            return false;
        }
        let want = !s.text.is_empty() || s.show_region || s.selecting;
        if !want {
            self.hide();
            return false;
        }
        if self.window.is_null() {
            static REGISTER: Once = Once::new();
            let class = wide_nul("OvioraTranslatedSubtitle");
            let hinst = unsafe { GetModuleHandleW(std::ptr::null()) };
            REGISTER.call_once(|| {
                let mut wc: WNDCLASSW = unsafe { std::mem::zeroed() };
                wc.lpfnWndProc = Some(overlay_proc);
                wc.hInstance = hinst;
                wc.lpszClassName = class.as_ptr();
                unsafe { RegisterClassW(&wc) };
            });
            self.window = unsafe {
                CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
                    class.as_ptr(),
                    wide_nul("").as_ptr(),
                    WS_CHILD,
                    0,
                    0,
                    1,
                    1,
                    self.parent,
                    std::ptr::null_mut(),
                    hinst,
                    std::ptr::null(),
                )
            };
            if self.window.is_null() {
                return false;
            }
        }

        // Toggle click-through off during Ctrl+B region drag so mouse hits this window directly
        let prev_selecting = SELECT_STATE.with(|st| {
            let mut st = st.borrow_mut();
            let prev = st.selecting;
            st.selecting = s.selecting;
            if !s.selecting {
                st.dragging = false;
            }
            prev
        });
        if prev_selecting != s.selecting {
            unsafe {
                let ex = GetWindowLongPtrW(self.window, GWL_EXSTYLE);
                let next = if s.selecting {
                    ex & !(WS_EX_TRANSPARENT as isize)
                } else {
                    ex | (WS_EX_TRANSPARENT as isize)
                };
                if next != ex {
                    SetWindowLongPtrW(self.window, GWL_EXSTYLE, next);
                }
                if s.selecting {
                    SetFocus(self.window);
                }
            }
        }

        let mut client: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(self.parent, &mut client) };
        let (w, h) = (client.right, client.bottom);
        if w < 8 || h < 8 {
            self.hide();
            return false;
        }
        if image_w <= 0.0 || image_h <= 0.0 {
            image_w = 1920.0;
            image_h = 1080.0;
        }

        let signature = format!(
            "{w}x{h}|{image_w}x{image_h}|{},{},{},{}|{}|{}|{:.4},{:.4},{:.4},{:.4}|{:.4},{:.4},{:.4},{:.4}|{:.4},{:.4},{:.4},{:.4}|{}|{:.3}|{}|{}{}{}{}",
            view.zoom, view.center_x, view.center_y, view.mode,
            s.text, s.source,
            s.region.x, s.region.y, s.region.w, s.region.h,
            s.text_box.x, s.text_box.y, s.text_box.w, s.text_box.h,
            s.drag.x, s.drag.y, s.drag.w, s.drag.h,
            s.lines, s.font_rel, s.box_opacity,
            u8::from(s.cover_original), u8::from(s.show_source), u8::from(s.show_region), u8::from(s.selecting),
        );
        if signature == self.last_signature {
            if unsafe { IsWindowVisible(self.window) } == 0 {
                unsafe { ShowWindow(self.window, SW_SHOWNOACTIVATE) };
            }
            self.visible = true;
            return true;
        }

        let mut current: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(self.window, &mut current) };
        if current.right != w || current.bottom != h {
            unsafe { SetWindowPos(self.window, HWND_TOP, 0, 0, w, h, SWP_NOACTIVATE) };
        }

        let (cw, ch) = (w as f64, h as f64);
        let video = view.to_view(NormRect::new(0.0, 0.0, 1.0, 1.0), cw, ch, image_w, image_h);
        let region_rect = view.to_view(s.region, cw, ch, image_w, image_h);
        let has_box = s.text_box.is_valid();
        let anchor = if has_box {
            view.to_view(s.text_box, cw, ch, image_w, image_h)
        } else {
            region_rect
        };

        let mut font_px = if has_box {
            anchor.h / (s.lines.max(1) as f64) * 0.85
        } else {
            video.h * 0.024
        };
        let min_f = video.h * 0.015;
        let max_f = min_f.max(video.h * 0.032);
        font_px = font_px.clamp(min_f, max_f);
        font_px = (font_px * s.font_rel).max(10.0).round();
        let pad = font_px * 0.35;

        if self.bitmap.is_null() || self.bitmap_w != w || self.bitmap_h != h {
            if !self.bitmap.is_null() {
                unsafe { DeleteObject(self.bitmap as _) };
                self.bitmap = std::ptr::null_mut();
                self.bits = std::ptr::null_mut();
            }
            let mut info: BITMAPINFO = unsafe { std::mem::zeroed() };
            info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = w;
            info.bmiHeader.biHeight = -h;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            info.bmiHeader.biCompression = BI_RGB;
            let mut bits = std::ptr::null_mut();
            let screen = unsafe { GetDC(std::ptr::null_mut()) };
            let bmp = unsafe { CreateDIBSection(screen, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0) };
            unsafe { ReleaseDC(std::ptr::null_mut(), screen) };
            if bmp.is_null() || bits.is_null() {
                if !bmp.is_null() {
                    unsafe { DeleteObject(bmp as _) };
                }
                return false;
            }
            self.bitmap = bmp;
            self.bits = bits as *mut u8;
            self.bitmap_w = w;
            self.bitmap_h = h;
        }
        unsafe { std::ptr::write_bytes(self.bits, 0, (w as usize) * (h as usize) * 4) };

        unsafe {
            self.paint_canvas(s, view, w, h, image_w, image_h, video, region_rect, anchor, font_px, pad);
        }

        let ok = unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let memory = CreateCompatibleDC(screen);
            let prev = SelectObject(memory, self.bitmap as _);
            let sz = SIZE { cx: w, cy: h };
            let origin = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let ok = UpdateLayeredWindow(
                self.window,
                screen,
                std::ptr::null(),
                &sz,
                memory,
                &origin,
                0 as COLORREF,
                &blend,
                ULW_ALPHA,
            ) != 0;
            SelectObject(memory, prev);
            DeleteDC(memory);
            ReleaseDC(std::ptr::null_mut(), screen);
            ok
        };
        if !ok {
            self.last_signature.clear();
            return false;
        }
        unsafe {
            SetWindowPos(self.window, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            ShowWindow(self.window, SW_SHOWNOACTIVATE);
        }
        self.visible = true;
        self.last_signature = signature;
        true
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn paint_canvas(
        &self,
        s: &OverlayState,
        view: &PreviewView,
        w: i32,
        h: i32,
        image_w: f64,
        image_h: f64,
        video: NormRect,
        region_rect: NormRect,
        anchor: NormRect,
        font_px: f64,
        pad: f64,
    ) {
        let mut canvas = std::ptr::null_mut();
        let mut g = std::ptr::null_mut();
        unsafe {
            GdipCreateBitmapFromScan0(w, h, w * 4, PIXEL_FORMAT_32BPP_PARGB, self.bits, &mut canvas);
            if canvas.is_null() {
                return;
            }
            GdipGetImageGraphicsContext(canvas, &mut g);
            if g.is_null() {
                GdipDisposeImage(canvas);
                return;
            }
            GdipSetSmoothingMode(g, SMOOTHING_MODE_ANTI_ALIAS);
            GdipSetPixelOffsetMode(g, PIXEL_OFFSET_MODE_HALF);
            GdipSetTextRenderingHint(g, TEXT_RENDERING_HINT_ANTI_ALIAS);

            let mut family = std::ptr::null_mut();
            let fam_name = wide_nul("Segoe UI");
            GdipCreateFontFamilyFromName(fam_name.as_ptr(), std::ptr::null_mut(), &mut family);
            if family.is_null() {
                GdipDeleteGraphics(g);
                GdipDisposeImage(canvas);
                return;
            }

            let box_alpha = ((s.box_opacity as f64 * 2.55).round() as i32).clamp(0, 255) as u8;
            let mut box_brush = std::ptr::null_mut();
            GdipCreateSolidFill(argb(box_alpha, 0, 0, 0), &mut box_brush);

            if s.selecting {
                let mut dim = std::ptr::null_mut();
                GdipCreateSolidFill(argb(0x6e, 0, 0, 0), &mut dim);
                GdipFillRectangle(g, dim, 0.0, 0.0, w as f32, h as f32);
                GdipDeleteBrush(dim);

                if s.drag.is_valid() {
                    let d = view.to_view(s.drag, w as f64, h as f64, image_w, image_h);
                    let mut light = std::ptr::null_mut();
                    GdipCreateSolidFill(argb(0x20, 255, 255, 255), &mut light);
                    GdipFillRectangle(g, light, d.x as f32, d.y as f32, d.w as f32, d.h as f32);
                    GdipDeleteBrush(light);

                    let mut yellow = std::ptr::null_mut();
                    GdipCreatePen1(argb(255, 255, 210, 0), 2.0, UNIT_PIXEL, &mut yellow);
                    GdipDrawRectangle(g, yellow, d.x as f32, d.y as f32, d.w as f32, d.h as f32);
                    GdipDeletePen(yellow);
                } else {
                    let mut yellow = std::ptr::null_mut();
                    GdipCreatePen1(argb(0xa0, 255, 210, 0), 1.0, UNIT_PIXEL, &mut yellow);
                    GdipDrawRectangle(
                        g,
                        yellow,
                        region_rect.x as f32,
                        region_rect.y as f32,
                        region_rect.w as f32,
                        region_rect.h as f32,
                    );
                    GdipDeletePen(yellow);
                }

                let hint_px = (video.h * 0.028).max(14.0) as f32;
                let mut hint_font = std::ptr::null_mut();
                GdipCreateFont(family, hint_px, FONT_STYLE_REGULAR, UNIT_PIXEL, &mut hint_font);
                let mut center = std::ptr::null_mut();
                GdipCreateStringFormat(0, 0, &mut center);
                GdipSetStringFormatAlign(center, STRING_ALIGNMENT_CENTER);
                let hint_w = wide(&s.select_hint);
                let mut white = std::ptr::null_mut();
                let mut shade = std::ptr::null_mut();
                GdipCreateSolidFill(argb(255, 255, 255, 255), &mut white);
                GdipCreateSolidFill(argb(200, 0, 0, 0), &mut shade);
                let hr = RectF {
                    x: 0.0,
                    y: (video.y + video.h * 0.08) as f32,
                    w: w as f32,
                    h: hint_px * 3.2,
                };
                let sr = RectF { x: hr.x + 1.5, y: hr.y + 1.5, w: hr.w, h: hr.h };
                GdipDrawString(g, hint_w.as_ptr(), hint_w.len() as c_int, hint_font, &sr, center, shade);
                GdipDrawString(g, hint_w.as_ptr(), hint_w.len() as c_int, hint_font, &hr, center, white);
                GdipDeleteBrush(white);
                GdipDeleteBrush(shade);
                GdipDeleteStringFormat(center);
                GdipDeleteFont(hint_font);
            } else if s.show_region {
                let mut yellow = std::ptr::null_mut();
                GdipCreatePen1(argb(255, 255, 210, 0), 2.0, UNIT_PIXEL, &mut yellow);
                GdipDrawRectangle(
                    g,
                    yellow,
                    region_rect.x as f32,
                    region_rect.y as f32,
                    region_rect.w as f32,
                    region_rect.h as f32,
                );
                GdipDeletePen(yellow);
            }

            if !s.text.is_empty() && !s.selecting {
                let mut font = std::ptr::null_mut();
                GdipCreateFont(family, font_px as f32, FONT_STYLE_REGULAR, UNIT_PIXEL, &mut font);

                let clear_type = box_alpha >= 200;
                let mut text_dc: HDC = std::ptr::null_mut();
                let mut gdi_font: HFONT = std::ptr::null_mut();
                let mut old_font: HGDIOBJ = std::ptr::null_mut();
                if clear_type {
                    text_dc = CreateCompatibleDC(std::ptr::null_mut());
                    gdi_font = CreateFontW(
                        -(font_px as i32),
                        0,
                        0,
                        0,
                        FW_NORMAL as i32,
                        0,
                        0,
                        0,
                        DEFAULT_CHARSET as u32,
                        OUT_TT_PRECIS as u32,
                        CLIP_DEFAULT_PRECIS as u32,
                        CLEARTYPE_QUALITY as u32,
                        (DEFAULT_PITCH | FF_SWISS) as u32,
                        fam_name.as_ptr(),
                    );
                    old_font = SelectObject(text_dc, gdi_font as _);
                }

                let text_width = |t: &str| -> f64 {
                    if !clear_type {
                        measure_gdip(g, font, t)
                    } else {
                        let tw = wide(t);
                        let mut sz = SIZE { cx: 0, cy: 0 };
                        GetTextExtentPoint32W(text_dc, tw.as_ptr(), tw.len() as i32, &mut sz);
                        sz.cx as f64
                    }
                };

                let wrap_width = anchor.w.max(video.w * 0.35);
                let mut lines: Vec<String> = Vec::new();
                let mut cur = String::new();
                for word in s.text.split_whitespace() {
                    let candidate = if cur.is_empty() {
                        word.to_string()
                    } else {
                        format!("{cur} {word}")
                    };
                    if cur.is_empty() || text_width(&candidate) <= wrap_width {
                        cur = candidate;
                    } else {
                        lines.push(cur);
                        cur = word.to_string();
                    }
                }
                if !cur.is_empty() {
                    lines.push(cur);
                }

                let line_h = (font_px * 1.3).round();
                let block_h = lines.len() as f64 * line_h;
                let block_top = if block_h <= anchor.h + 2.0 * pad {
                    (anchor.y + anchor.h * 0.5 - block_h * 0.5).round()
                } else {
                    (anchor.y + anchor.h + pad - block_h).round()
                };

                let mut generic = std::ptr::null_mut();
                let mut plain = std::ptr::null_mut();
                GdipStringFormatGetGenericTypographic(&mut generic);
                GdipCloneStringFormat(generic, &mut plain);
                let mut flags = 0i32;
                GdipGetStringFormatFlags(plain, &mut flags);
                GdipSetStringFormatFlags(
                    plain,
                    flags | STRING_FORMAT_FLAGS_NO_WRAP | STRING_FORMAT_FLAGS_NO_CLIP,
                );

                let (mut em_u16, mut asc_u16, mut desc_u16) = (1u16, 1u16, 0u16);
                GdipGetEmHeight(family, FONT_STYLE_REGULAR, &mut em_u16);
                GdipGetCellAscent(family, FONT_STYLE_REGULAR, &mut asc_u16);
                GdipGetCellDescent(family, FONT_STYLE_REGULAR, &mut desc_u16);
                let em = em_u16.max(1) as f64;
                let ascent_px = font_px * asc_u16 as f64 / em;
                let cell_px = ascent_px + font_px * desc_u16 as f64 / em;

                let mut white = std::ptr::null_mut();
                let mut raised = std::ptr::null_mut();
                GdipCreateSolidFill(argb(255, 255, 255, 255), &mut white);
                GdipCreateSolidFill(argb(0xc8, 0, 0, 0), &mut raised);
                let shadow = (font_px / 24.0).round().max(1.0) as f32;

                struct Placed {
                    box_r: NormRect,
                    x: f64,
                    baseline: f64,
                }
                let mut placed = Vec::with_capacity(lines.len());

                for (i, line) in lines.iter().enumerate() {
                    let tw = text_width(line).ceil();
                    let box_w = (tw + 2.0 * pad).ceil();
                    let box_r = snapped(NormRect::new(
                        anchor.center_x() - box_w * 0.5,
                        block_top + i as f64 * line_h,
                        box_w,
                        line_h,
                    ));
                    if box_alpha > 0 {
                        let mut path = std::ptr::null_mut();
                        GdipCreatePath(FILL_MODE_ALTERNATE, &mut path);
                        add_rounded_rect(path, box_r, pad * 0.5);
                        GdipFillPath(g, box_brush, path);
                        GdipDeletePath(path);
                    }
                    let baseline = (box_r.y + (box_r.h - cell_px) * 0.5 + ascent_px).round();
                    let x = box_r.x + ((box_r.w - tw) * 0.5).round();
                    placed.push(Placed { box_r, x, baseline });
                    if clear_type {
                        continue;
                    }
                    let lw = wide(line);
                    let at = RectF {
                        x: x as f32,
                        y: (baseline - ascent_px) as f32,
                        w: 0.0,
                        h: 0.0,
                    };
                    if box_alpha >= 100 {
                        let sh_at = RectF { x: at.x, y: at.y + shadow, w: 0.0, h: 0.0 };
                        GdipDrawString(g, lw.as_ptr(), lw.len() as c_int, font, &sh_at, plain, raised);
                        GdipDrawString(g, lw.as_ptr(), lw.len() as c_int, font, &at, plain, white);
                        continue;
                    }
                    // On the picture itself: white with dark outline and soft drop shadow
                    let mut text_path = std::ptr::null_mut();
                    let mut shadow_path = std::ptr::null_mut();
                    GdipCreatePath(FILL_MODE_ALTERNATE, &mut text_path);
                    GdipAddPathString(
                        text_path,
                        lw.as_ptr(),
                        lw.len() as c_int,
                        family,
                        FONT_STYLE_REGULAR,
                        font_px as f32,
                        &at,
                        plain,
                    );
                    GdipCreatePath(FILL_MODE_ALTERNATE, &mut shadow_path);
                    GdipAddPathString(
                        shadow_path,
                        lw.as_ptr(),
                        lw.len() as c_int,
                        family,
                        FONT_STYLE_REGULAR,
                        font_px as f32,
                        &at,
                        plain,
                    );
                    let mut down = std::ptr::null_mut();
                    GdipCreateMatrix(&mut down);
                    GdipTranslateMatrix(down, 0.0, shadow, MATRIX_ORDER_PREPEND);
                    GdipTransformPath(shadow_path, down);
                    GdipDeleteMatrix(down);

                    let mut soft = std::ptr::null_mut();
                    GdipCreatePen1(argb(0x70, 0, 0, 0), (font_px / 5.0).max(3.0) as f32, UNIT_PIXEL, &mut soft);
                    GdipSetPenLineJoin(soft, LINE_JOIN_ROUND);
                    GdipDrawPath(g, soft, shadow_path);
                    GdipDeletePen(soft);

                    let mut outline = std::ptr::null_mut();
                    GdipCreatePen1(argb(0xf0, 0, 0, 0), (font_px / 9.0).max(2.0) as f32, UNIT_PIXEL, &mut outline);
                    GdipSetPenLineJoin(outline, LINE_JOIN_ROUND);
                    GdipDrawPath(g, outline, text_path);
                    GdipDeletePen(outline);

                    GdipFillPath(g, white, text_path);
                    GdipDeletePath(shadow_path);
                    GdipDeletePath(text_path);
                }

                if clear_type {
                    GdipFlush(g, FLUSH_INTENTION_SYNC);
                    SetTextColor(text_dc, 0x00FF_FFFF);
                    SetBkMode(text_dc, TRANSPARENT as i32);
                    SetTextAlign(text_dc, TA_BASELINE | TA_LEFT | TA_NOUPDATECP);
                    for (i, p) in placed.iter().enumerate() {
                        let bx0 = (p.box_r.x as i32).clamp(0, w);
                        let by0 = (p.box_r.y as i32).clamp(0, h);
                        let bx1 = (p.box_r.right().ceil() as i32).clamp(0, w);
                        let by1 = (p.box_r.bottom().ceil() as i32).clamp(0, h);
                        let (bw, bh) = (bx1 - bx0, by1 - by0);
                        if bw <= 0 || bh <= 0 {
                            continue;
                        }
                        let mut li: BITMAPINFO = std::mem::zeroed();
                        li.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                        li.bmiHeader.biWidth = bw;
                        li.bmiHeader.biHeight = -bh;
                        li.bmiHeader.biPlanes = 1;
                        li.bmiHeader.biBitCount = 32;
                        li.bmiHeader.biCompression = BI_RGB;
                        let mut line_bits = std::ptr::null_mut();
                        let line_bmp = CreateDIBSection(text_dc, &li, DIB_RGB_COLORS, &mut line_bits, std::ptr::null_mut(), 0);
                        if line_bmp.is_null() || line_bits.is_null() {
                            if !line_bmp.is_null() {
                                DeleteObject(line_bmp as _);
                            }
                            continue;
                        }
                        std::ptr::write_bytes(line_bits as *mut u8, 0, (bw as usize) * (bh as usize) * 4);
                        let old_bmp = SelectObject(text_dc, line_bmp as _);
                        let lw = wide(&lines[i]);
                        TextOutW(text_dc, p.x as i32 - bx0, p.baseline as i32 - by0, lw.as_ptr(), lw.len() as i32);
                        GdiFlush();
                        for y in 0..bh as usize {
                            let src = (line_bits as *const u8).add(y * bw as usize * 4);
                            let dst = self.bits.add(((by0 as usize + y) * w as usize + bx0 as usize) * 4);
                            for x in 0..bw as usize {
                                let cb = *src.add(4 * x);
                                let cg = *src.add(4 * x + 1);
                                let cr = *src.add(4 * x + 2);
                                let cover = cb.max(cg).max(cr);
                                if cover == 0 {
                                    continue;
                                }
                                let d = dst.add(4 * x);
                                *d = (*d).max(cb);
                                *d.add(1) = (*d.add(1)).max(cg);
                                *d.add(2) = (*d.add(2)).max(cr);
                                let old_a = *d.add(3) as u32;
                                *d.add(3) = (old_a + (255 - old_a) * cover as u32 / 255) as u8;
                            }
                        }
                        SelectObject(text_dc, old_bmp);
                        DeleteObject(line_bmp as _);
                    }
                }
                if !text_dc.is_null() {
                    SelectObject(text_dc, old_font);
                    DeleteObject(gdi_font as _);
                    DeleteDC(text_dc);
                }

                // Original English line above it when showSource is enabled
                if s.show_source && !s.source.is_empty() {
                    let src_px = font_px * 0.55;
                    let mut src_font = std::ptr::null_mut();
                    GdipCreateFont(family, src_px as f32, FONT_STYLE_REGULAR, UNIT_PIXEL, &mut src_font);
                    let mut wrap = std::ptr::null_mut();
                    GdipCreateStringFormat(0, 0, &mut wrap);
                    GdipSetStringFormatAlign(wrap, STRING_ALIGNMENT_CENTER);
                    GdipSetStringFormatLineAlign(wrap, STRING_ALIGNMENT_FAR);
                    let sw = wide(&s.source);
                    let layout = RectF { x: 0.0, y: 0.0, w: anchor.w as f32, h: 10000.0 };
                    let mut measured = RectF { x: 0.0, y: 0.0, w: 0.0, h: 0.0 };
                    GdipMeasureString(
                        g,
                        sw.as_ptr(),
                        sw.len() as c_int,
                        src_font,
                        &layout,
                        wrap,
                        &mut measured,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    );
                    let where_r = RectF {
                        x: anchor.x as f32,
                        y: (block_top - 4.0 - measured.h as f64) as f32,
                        w: anchor.w as f32,
                        h: measured.h,
                    };
                    let mut path = std::ptr::null_mut();
                    GdipCreatePath(FILL_MODE_ALTERNATE, &mut path);
                    GdipAddPathString(
                        path,
                        sw.as_ptr(),
                        sw.len() as c_int,
                        family,
                        FONT_STYLE_REGULAR,
                        src_px as f32,
                        &where_r,
                        wrap,
                    );
                    let mut outline = std::ptr::null_mut();
                    GdipCreatePen1(argb(255, 0, 0, 0), (src_px / 7.0).max(1.5) as f32, UNIT_PIXEL, &mut outline);
                    GdipSetPenLineJoin(outline, LINE_JOIN_ROUND);
                    GdipDrawPath(g, outline, path);
                    let mut grey = std::ptr::null_mut();
                    GdipCreateSolidFill(argb(255, 0xdc, 0xdc, 0xdc), &mut grey);
                    GdipFillPath(g, grey, path);
                    GdipDeleteBrush(grey);
                    GdipDeletePen(outline);
                    GdipDeletePath(path);
                    GdipDeleteStringFormat(wrap);
                    GdipDeleteFont(src_font);
                }

                GdipDeleteBrush(white);
                GdipDeleteBrush(raised);
                GdipDeleteStringFormat(plain);
                GdipDeleteFont(font);
            }

            GdipFlush(g, FLUSH_INTENTION_SYNC);
            GdipDeleteBrush(box_brush);
            GdipDeleteFontFamily(family);
            GdipDeleteGraphics(g);
            GdipDisposeImage(canvas);
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        SELECT_STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.selecting = false;
            st.dragging = false;
            st.callback = None;
        });
        if !self.window.is_null() {
            unsafe { DestroyWindow(self.window) };
            self.window = std::ptr::null_mut();
        }
        if !self.bitmap.is_null() {
            unsafe { DeleteObject(self.bitmap as _) };
            self.bitmap = std::ptr::null_mut();
        }
        if self.gdiplus_token != 0 {
            unsafe { GdiplusShutdown(self.gdiplus_token) };
            self.gdiplus_token = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_view_fit_roundtrip() {
        let v = PreviewView::default();
        let r = NormRect::new(0.10, 0.78, 0.80, 0.17);
        let mapped = v.to_view(r, 1280.0, 720.0, 1920.0, 1080.0);
        assert!((mapped.x - 128.0).abs() < 0.5);
        assert!((mapped.y - 561.6).abs() < 0.5);
        let (sx, sy) = v.source_point(mapped.x, mapped.y, 1280.0, 720.0, 1920.0, 1080.0);
        assert!((sx - 0.10).abs() < 1e-4);
        assert!((sy - 0.78).abs() < 1e-4);
    }
}
