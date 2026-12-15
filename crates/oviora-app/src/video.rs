// The stand-in for the C++ video engine: a native child HWND inside the Slint window, drawn from its own
// thread at 60 fps with plain GDI (a moving test pattern). The real engine presents a D3D12 swapchain into
// the same kind of window (apps/oviora-qml/main.cpp createVideoWindow); Slint never composites it.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn video_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // The render thread owns the pixels: the window manager must not erase or paint them
    if m == WM_ERASEBKGND {
        return 1;
    }
    if m == WM_PAINT {
        unsafe { ValidateRect(h, std::ptr::null()) };
        return 0;
    }
    // The pointer belongs to the Slint layer under the picture
    if m == WM_NCHITTEST {
        return HTTRANSPARENT as LRESULT;
    }
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// Creates the hidden child window inside `parent` (a WS_CHILD with a live parent creates cleanly here; the
/// Qt app needed the popup-then-SetParent detour only because its window did not exist yet).
pub fn create_child(parent: HWND) -> HWND {
    unsafe {
        let cls = wide("OvioraRsVideoHost");
        let mut wc: WNDCLASSEXW = std::mem::zeroed();
        wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
        wc.lpfnWndProc = Some(video_proc);
        wc.hInstance = GetModuleHandleW(std::ptr::null());
        wc.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
        wc.lpszClassName = cls.as_ptr();
        RegisterClassExW(&wc);
        CreateWindowExW(
            WS_EX_NOPARENTNOTIFY,
            cls.as_ptr(),
            std::ptr::null(),
            WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
            0,
            0,
            16,
            16,
            parent,
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        )
    }
}

#[derive(Default, Clone)]
pub struct FrameStats {
    pub frames: u64,
    pub fps: f64,
    pub worst_ms: f64,
    pub late_frames: u64, // intervals over 25 ms (a missed 60 Hz slot)
    pub draw_ms: f64,     // pattern + BitBlt, last second's average
}

pub struct Renderer {
    pub stats: Arc<Mutex<FrameStats>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Renderer {
    pub fn start(hwnd: HWND) -> Self {
        let stats = Arc::new(Mutex::new(FrameStats::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (s2, st2, h) = (stats.clone(), stop.clone(), hwnd as isize);
        let thread = std::thread::Builder::new()
            .name("video-gdi".into())
            .spawn(move || render_loop(h as HWND, st2, s2))
            .expect("video thread");
        Self { stats, stop, thread: Some(thread) }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Dib {
    dc: HDC,
    bmp: HBITMAP,
    bits: *mut u32,
    w: i32,
    h: i32,
}

impl Dib {
    unsafe fn new(w: i32, h: i32) -> Self {
        unsafe {
            let mut bi: BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = w;
            bi.bmiHeader.biHeight = -h; // top-down
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            let mut bits = std::ptr::null_mut();
            let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            SelectObject(dc, bmp as _);
            Self { dc, bmp, bits: bits as *mut u32, w, h }
        }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            DeleteDC(self.dc);
            DeleteObject(self.bmp as _);
        }
    }
}

fn render_loop(hwnd: HWND, stop: Arc<AtomicBool>, stats: Arc<Mutex<FrameStats>>) {
    unsafe {
        let timer = CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, 0x1F0003);
        let font = CreateFontW(34, 0, 0, 0, 600, 0, 0, 0, 0, 0, 0, 5, 0, wide("Consolas").as_ptr());
        let period = Duration::from_nanos(16_666_667);
        let start = Instant::now();
        let mut n: u64 = 0;
        let mut dib: Option<Dib> = None;
        let mut last = Instant::now();
        let mut window_start = Instant::now();
        let (mut win_frames, mut win_worst, mut win_draw) = (0u64, 0f64, 0f64);
        let (mut total, mut late) = (0u64, 0u64);
        while !stop.load(Ordering::Relaxed) {
            n += 1;
            let target = start + period * n as u32;
            let now = Instant::now();
            if target > now {
                let due: i64 = -((target - now).as_nanos() as i64 / 100);
                SetWaitableTimer(timer, &due, 0, None, std::ptr::null(), 0);
                WaitForSingleObject(timer, INFINITE);
            } else if now - target > period * 4 {
                n = ((now - start).as_nanos() / period.as_nanos()) as u64; // fell far behind: resync
            }
            // No picture on screen (the home page): stay asleep, as the engine has no source there
            if IsWindowVisible(hwnd) == 0 {
                std::thread::sleep(Duration::from_millis(100));
                n = ((Instant::now() - start).as_nanos() / period.as_nanos()) as u64;
                last = Instant::now();
                continue;
            }
            let t0 = Instant::now();
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let (w, h) = (rc.right.max(1), rc.bottom.max(1));
            if dib.as_ref().map_or(true, |d| d.w != w || d.h != h) {
                dib = Some(Dib::new(w, h));
            }
            let d = dib.as_ref().unwrap();
            draw_pattern(d, total);
            SelectObject(d.dc, font as _);
            SetBkMode(d.dc, TRANSPARENT as _);
            SetTextColor(d.dc, 0x00FFFFFF);
            let label = wide(&format!("native child HWND · GDI · frame {total}"));
            TextOutW(d.dc, 32, 28, label.as_ptr(), (label.len() - 1) as i32);
            let dc = GetDC(hwnd);
            BitBlt(dc, 0, 0, w, h, d.dc, 0, 0, SRCCOPY);
            ReleaseDC(hwnd, dc);
            GdiFlush();

            let end = Instant::now();
            let interval = (end - last).as_secs_f64() * 1000.0;
            last = end;
            total += 1;
            win_frames += 1;
            win_draw += (end - t0).as_secs_f64() * 1000.0;
            if total > 1 {
                win_worst = win_worst.max(interval);
                if interval > 25.0 {
                    late += 1;
                }
            }
            let span = (end - window_start).as_secs_f64();
            if span >= 1.0 {
                let mut s = stats.lock().unwrap();
                s.frames = total;
                s.fps = win_frames as f64 / span;
                s.worst_ms = win_worst;
                s.late_frames = late;
                s.draw_ms = win_draw / win_frames.max(1) as f64;
                window_start = end;
                win_frames = 0;
                win_worst = 0.0;
                win_draw = 0.0;
            }
        }
        DeleteObject(font as _);
    }
}

// Scrolling colour bars, a moving white column and a bouncing accent square: motion shows tearing or stalls
fn draw_pattern(d: &Dib, frame: u64) {
    const BARS: [u32; 8] = [0xC0C0C0, 0xC0C000, 0x00C0C0, 0x00C000, 0xC000C0, 0xC00000, 0x0000C0, 0x15141B];
    let (w, h) = (d.w as usize, d.h as usize);
    let px = unsafe { std::slice::from_raw_parts_mut(d.bits, w * h) };
    let shift = (frame as usize * 4) % w.max(1);
    let bar_w = (w / 8).max(1);
    let mut row = vec![0u32; w];
    for (x, p) in row.iter_mut().enumerate() {
        *p = BARS[(((x + shift) % w) / bar_w).min(7)];
    }
    let band = h * 2 / 3;
    for y in 0..h {
        let line = &mut px[y * w..(y + 1) * w];
        if y < band {
            line.copy_from_slice(&row);
        } else {
            let g = ((y - band) * 255 / (h - band).max(1)) as u32;
            for (x, p) in line.iter_mut().enumerate() {
                let v = (x * 255 / w) as u32;
                *p = (v << 16) | (g << 8) | (255 - v);
            }
        }
    }
    // the moving column
    let cx = (frame as usize * 9) % w;
    for y in 0..h {
        for x in cx..(cx + 6).min(w) {
            px[y * w + x] = 0xFFFFFF;
        }
    }
    // the bouncing square
    let s = 80usize.min(w).min(h);
    let period_x = 2 * (w - s).max(1);
    let period_y = 2 * (h - s).max(1);
    let fx = (frame as usize * 7) % period_x;
    let fy = (frame as usize * 5) % period_y;
    let x0 = if fx > w - s { period_x - fx } else { fx };
    let y0 = if fy > h - s { period_y - fy } else { fy };
    for y in y0..(y0 + s).min(h) {
        for x in x0..(x0 + s).min(w) {
            px[y * w + x] = 0x7B5CFF;
        }
    }
}
