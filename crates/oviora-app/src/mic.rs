//! The computer's microphone to the PS5 (voice chat): WASAPI shared-mode capture on a thread of
//! its own, turned into 48 kHz stereo int16, cut into 10 ms blocks, Opus-encoded
//! (`oviora_rp::mic::MicEncoder`, 40-byte frames) and handed to the running session
//! (`crate::stream::push_mic_opus`). No noise or echo suppression (the installed app has none
//! either).
//!
//! The device is the one chosen in Ayarlar → Ses ("micDevice", its friendly name; empty = the
//! Windows default). Windows converts to 48 kHz stereo int16 itself when it can
//! (`AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`); otherwise the device's own format is converted here.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use oviora_rp::mic::{MIC_FRAME_SAMPLES, MIC_SAMPLE_RATE, MicEncoder};

struct Running {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
/// The session the capture is for (0 = none).
static SESSION: AtomicU64 = AtomicU64::new(0);

/// Whether the capture runs for session `id`.
pub fn running_for(id: u64) -> bool {
    let r = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    r.as_ref().is_some_and(|r| !r.thread.is_finished()) && SESSION.load(Ordering::SeqCst) == id
}

/// Starts capturing `device` ("" = Windows' default) for session `session_id`; returns once the
/// device is open, or why it could not be opened.
pub fn start(session_id: u64, device: String) -> Result<(), String> {
    stop();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let flag = stop_flag.clone();
    let thread = std::thread::Builder::new()
        .name("oviora-mic".into())
        .spawn(move || capture_thread(session_id, &device, &flag, ready_tx))
        .map_err(|e| format!("Mikrofon başlatılamadı: {e}"))?;
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => {
            SESSION.store(session_id, Ordering::SeqCst);
            *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) = Some(Running {
                stop: stop_flag,
                thread,
            });
            Ok(())
        }
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            stop_flag.store(true, Ordering::SeqCst);
            Err("Mikrofon açılamadı (zaman aşımı)".into())
        }
    }
}

/// Stops the capture (no-op when it is not running).
pub fn stop() {
    let r = RUNNING.lock().unwrap_or_else(|e| e.into_inner()).take();
    SESSION.store(0, Ordering::SeqCst);
    if let Some(r) = r {
        r.stop.store(true, Ordering::SeqCst);
        let _ = r.thread.join();
    }
}

/// Device samples to 48 kHz stereo: picks the first two channels (mono is doubled) and resamples
/// linearly when the device runs at another rate.
struct Converter {
    rate_in: u32,
    /// Position after `prev`, in input frames.
    t: f64,
    prev: [f32; 2],
}

impl Converter {
    const fn new(rate_in: u32) -> Self {
        Self {
            rate_in,
            t: 0.0,
            prev: [0.0; 2],
        }
    }

    fn push(&mut self, frame: [f32; 2], out: &mut Vec<i16>) {
        let to_i16 = |v: f32| (v.clamp(-1.0, 1.0) * 32767.0) as i16;
        if self.rate_in == MIC_SAMPLE_RATE {
            out.push(to_i16(frame[0]));
            out.push(to_i16(frame[1]));
            return;
        }
        let step = f64::from(self.rate_in) / f64::from(MIC_SAMPLE_RATE);
        while self.t <= 1.0 {
            let t = self.t as f32;
            out.push(to_i16(self.prev[0] + (frame[0] - self.prev[0]) * t));
            out.push(to_i16(self.prev[1] + (frame[1] - self.prev[1]) * t));
            self.t += step;
        }
        self.t -= 1.0;
        self.prev = frame;
    }
}

/// How the device's samples are laid out (the mix format when Windows does not convert).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleFormat {
    /// Already 48 kHz stereo int16 (Windows converts).
    Native,
    I16,
    I24,
    I32,
    F32,
}

#[derive(Clone, Copy, Debug)]
struct DeviceFormat {
    sample: SampleFormat,
    channels: usize,
    rate: u32,
    block_align: usize,
}

impl DeviceFormat {
    /// Appends `frames` frames of `data` as 48 kHz stereo int16.
    fn convert(&self, data: &[u8], frames: usize, conv: &mut Converter, out: &mut Vec<i16>) {
        if self.sample == SampleFormat::Native {
            out.extend(
                data[..frames * 4]
                    .chunks_exact(2)
                    .map(|b| i16::from_le_bytes([b[0], b[1]])),
            );
            return;
        }
        let read = |b: &[u8]| -> f32 {
            match self.sample {
                SampleFormat::I16 => f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0,
                SampleFormat::I24 => {
                    (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0
                }
                SampleFormat::I32 => {
                    i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0
                }
                SampleFormat::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                SampleFormat::Native => 0.0,
            }
        };
        let bytes = match self.sample {
            SampleFormat::I16 => 2,
            SampleFormat::I24 => 3,
            _ => 4,
        };
        for f in 0..frames {
            let base = f * self.block_align;
            let Some(frame) = data.get(base..base + self.block_align) else {
                break;
            };
            let l = read(&frame[..bytes]);
            let r = if self.channels > 1 {
                read(&frame[bytes..2 * bytes])
            } else {
                l
            };
            conv.push([l, r], out);
        }
    }
}

fn capture_thread(
    session_id: u64,
    device: &str,
    stop: &AtomicBool,
    ready: mpsc::Sender<Result<(), String>>,
) {
    let Some(mut encoder) = MicEncoder::new() else {
        let _ = ready.send(Err("Mikrofon kodlayıcısı kurulamadı".into()));
        return;
    };
    #[cfg(windows)]
    {
        let mut pcm: Vec<i16> = Vec::with_capacity(MIC_FRAME_SAMPLES * 8);
        let mut ready = Some(ready);
        let r = wasapi::capture(device, stop, &mut ready, &mut |format, data, frames, conv| {
            pcm.clear();
            match data {
                Some(d) => format.convert(d, frames, conv, &mut pcm),
                // Silent packet: zeros at 48 kHz for the same span
                None => pcm.resize(frames * MIC_SAMPLE_RATE as usize / format.rate.max(1) as usize * 2, 0),
            }
            let mut alive = true;
            encoder.push(&pcm, |frame| {
                if !crate::stream::push_mic_opus(session_id, frame.to_vec()) {
                    alive = false;
                }
            });
            alive
        });
        if let Err(e) = r {
            if let Some(tx) = ready.take() {
                let _ = tx.send(Err(e));
            } else {
                eprintln!("mikrofon: {e}");
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (session_id, device, stop, &mut encoder);
        let _ = ready.send(Err("Mikrofon bu sistemde desteklenmiyor".into()));
    }
}

#[cfg(windows)]
mod wasapi {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    use super::{Converter, DeviceFormat, SampleFormat};
    use oviora_rp::mic::MIC_SAMPLE_RATE;

    #[repr(C)]
    struct Guid {
        d1: u32,
        d2: u16,
        d3: u16,
        d4: [u8; 8],
    }

    #[repr(C)]
    struct PropertyKey {
        fmtid: Guid,
        pid: u32,
    }

    #[repr(C)]
    struct PropVariant {
        vt: u16,
        r1: u16,
        r2: u16,
        r3: u16,
        ptr: *mut u16,
        pad: usize,
    }

    /// `WAVEFORMATEX` (18 bytes in Windows; the trailing padding here is never read).
    #[repr(C)]
    struct WaveFormatEx {
        format_tag: u16,
        channels: u16,
        samples_per_sec: u32,
        avg_bytes_per_sec: u32,
        block_align: u16,
        bits_per_sample: u16,
        cb_size: u16,
    }

    const CLSID_MM_DEVICE_ENUMERATOR: Guid = Guid {
        d1: 0xBCDE0395, d2: 0xE52F, d3: 0x467C, d4: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
    };
    const IID_IMM_DEVICE_ENUMERATOR: Guid = Guid {
        d1: 0xA95664D2, d2: 0x9614, d3: 0x4F35, d4: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
    };
    const IID_IAUDIO_CLIENT: Guid = Guid {
        d1: 0x1CB9AD4C, d2: 0xDBFA, d3: 0x4C32, d4: [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2],
    };
    const IID_IAUDIO_CAPTURE_CLIENT: Guid = Guid {
        d1: 0xC8ADBD64, d2: 0xE71E, d3: 0x48A0, d4: [0xA4, 0xDE, 0x18, 0x5C, 0x39, 0x5C, 0xD3, 0x17],
    };
    const PKEY_DEVICE_FRIENDLY_NAME: PropertyKey = PropertyKey {
        fmtid: Guid { d1: 0xA45C254E, d2: 0xDF1C, d3: 0x4EFD, d4: [0x80, 0x20, 0x67, 0xD1, 0x46, 0xA8, 0x50, 0xE0] },
        pid: 14,
    };

    const COINIT_MULTITHREADED: u32 = 0x0;
    const CLSCTX_ALL: u32 = 0x17;
    const DEVICE_STATE_ACTIVE: u32 = 0x1;
    const VT_LPWSTR: u16 = 31;
    const E_CAPTURE: u32 = 1;
    const E_CONSOLE: u32 = 0;
    const AUDCLNT_SHAREMODE_SHARED: u32 = 0;
    const AUDCLNT_STREAMFLAGS_EVENTCALLBACK: u32 = 0x0004_0000;
    const AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM: u32 = 0x8000_0000;
    const AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY: u32 = 0x0800_0000;
    const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;
    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    /// 200 ms in 100 ns units.
    const BUFFER_HNS: i64 = 2_000_000;

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            outer: *mut c_void,
            clsctx: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> i32;
        fn CoTaskMemFree(pv: *mut c_void);
        fn PropVariantClear(pvar: *mut PropVariant) -> i32;
    }

    /// Method `index` of a COM object's vtable.
    unsafe fn method(obj: *mut c_void, index: usize) -> usize {
        let vtbl = unsafe { *(obj as *const *const usize) };
        unsafe { *vtbl.add(index) }
    }

    /// Releases a COM pointer when dropped.
    struct Com(*mut c_void);

    impl Drop for Com {
        fn drop(&mut self) {
            if !self.0.is_null() {
                let f: unsafe extern "system" fn(*mut c_void) -> u32 =
                    unsafe { std::mem::transmute(method(self.0, 2)) };
                unsafe { f(self.0) };
            }
        }
    }

    unsafe fn wstr_to_string(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while unsafe { *p.add(len) } != 0 {
            len += 1;
        }
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
    }

    /// `IMMDevice` friendly name (the name settings.rs lists and "micDevice" stores).
    unsafe fn device_name(dev: *mut c_void) -> String {
        let open_props: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 =
            unsafe { std::mem::transmute(method(dev, 4)) };
        let mut props: *mut c_void = std::ptr::null_mut();
        if unsafe { open_props(dev, 0, &mut props) } < 0 || props.is_null() {
            return String::new();
        }
        let props = Com(props);
        let get_value: unsafe extern "system" fn(*mut c_void, *const PropertyKey, *mut PropVariant) -> i32 =
            unsafe { std::mem::transmute(method(props.0, 5)) };
        let mut pv: PropVariant = unsafe { std::mem::zeroed() };
        let name = if unsafe { get_value(props.0, &PKEY_DEVICE_FRIENDLY_NAME, &mut pv) } >= 0
            && pv.vt == VT_LPWSTR
            && !pv.ptr.is_null()
        {
            unsafe { wstr_to_string(pv.ptr) }
        } else {
            String::new()
        };
        unsafe { PropVariantClear(&mut pv) };
        name
    }

    /// The capture endpoint named `name`, or the default one ("" or not found).
    unsafe fn open_device(enumerator: *mut c_void, name: &str) -> Option<Com> {
        if !name.is_empty() {
            let enum_eps: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 =
                unsafe { std::mem::transmute(method(enumerator, 3)) };
            let mut coll: *mut c_void = std::ptr::null_mut();
            if unsafe { enum_eps(enumerator, E_CAPTURE, DEVICE_STATE_ACTIVE, &mut coll) } >= 0 && !coll.is_null() {
                let coll = Com(coll);
                let get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
                    unsafe { std::mem::transmute(method(coll.0, 3)) };
                let item: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 =
                    unsafe { std::mem::transmute(method(coll.0, 4)) };
                let mut count = 0u32;
                if unsafe { get_count(coll.0, &mut count) } >= 0 {
                    for i in 0..count {
                        let mut dev: *mut c_void = std::ptr::null_mut();
                        if unsafe { item(coll.0, i, &mut dev) } >= 0 && !dev.is_null() {
                            let dev = Com(dev);
                            if unsafe { device_name(dev.0) } == name {
                                return Some(dev);
                            }
                        }
                    }
                }
            }
        }
        let get_def: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 =
            unsafe { std::mem::transmute(method(enumerator, 4)) };
        let mut dev: *mut c_void = std::ptr::null_mut();
        if unsafe { get_def(enumerator, E_CAPTURE, E_CONSOLE, &mut dev) } >= 0 && !dev.is_null() {
            Some(Com(dev))
        } else {
            None
        }
    }

    /// Reads a `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` the audio client returned.
    unsafe fn parse_format(p: *const u8) -> Option<DeviceFormat> {
        let rd16 = |o: usize| u16::from_le_bytes(unsafe { [*p.add(o), *p.add(o + 1)] });
        let rd32 = |o: usize| {
            u32::from_le_bytes(unsafe { [*p.add(o), *p.add(o + 1), *p.add(o + 2), *p.add(o + 3)] })
        };
        let mut tag = rd16(0);
        let channels = usize::from(rd16(2));
        let rate = rd32(4);
        let block_align = usize::from(rd16(12));
        let bits = rd16(14);
        if tag == WAVE_FORMAT_EXTENSIBLE && rd16(16) >= 22 {
            // SubFormat's first field is the plain format tag (KSDATAFORMAT_SUBTYPE_PCM / IEEE_FLOAT)
            tag = rd32(24) as u16;
        }
        let sample = match (tag, bits) {
            (WAVE_FORMAT_PCM, 16) => SampleFormat::I16,
            (WAVE_FORMAT_PCM, 24) => SampleFormat::I24,
            (WAVE_FORMAT_PCM, 32) => SampleFormat::I32,
            (WAVE_FORMAT_IEEE_FLOAT, 32) => SampleFormat::F32,
            _ => return None,
        };
        let bytes = match sample {
            SampleFormat::I16 => 2,
            SampleFormat::I24 => 3,
            _ => 4,
        };
        if channels == 0 || rate == 0 || block_align < channels * bytes {
            return None;
        }
        Some(DeviceFormat { sample, channels, rate, block_align })
    }

    /// Opens the device and runs until `stop` or until `sink` returns false (the session is
    /// gone). `ready` gets `Ok` once the capture runs; errors before that are returned.
    pub(super) fn capture(
        device: &str,
        stop: &AtomicBool,
        ready: &mut Option<mpsc::Sender<Result<(), String>>>,
        sink: &mut dyn FnMut(&DeviceFormat, Option<&[u8]>, usize, &mut Converter) -> bool,
    ) -> Result<(), String> {
        let com_hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED) };
        let r = unsafe { capture_inner(device, stop, ready, sink) };
        if com_hr >= 0 {
            unsafe { CoUninitialize() };
        }
        r
    }

    unsafe fn capture_inner(
        device: &str,
        stop: &AtomicBool,
        ready: &mut Option<mpsc::Sender<Result<(), String>>>,
        sink: &mut dyn FnMut(&DeviceFormat, Option<&[u8]>, usize, &mut Converter) -> bool,
    ) -> Result<(), String> {
        let mut enumerator: *mut c_void = std::ptr::null_mut();
        let hr = unsafe {
            CoCreateInstance(
                &CLSID_MM_DEVICE_ENUMERATOR,
                std::ptr::null_mut(),
                CLSCTX_ALL,
                &IID_IMM_DEVICE_ENUMERATOR,
                &mut enumerator,
            )
        };
        if hr < 0 || enumerator.is_null() {
            return Err(format!("Ses aygıtları okunamadı (0x{hr:08x})"));
        }
        let enumerator = Com(enumerator);
        let dev = unsafe { open_device(enumerator.0, device) }.ok_or("Mikrofon bulunamadı")?;

        let activate: unsafe extern "system" fn(*mut c_void, *const Guid, u32, *mut c_void, *mut *mut c_void) -> i32 =
            unsafe { std::mem::transmute(method(dev.0, 3)) };
        let mut client: *mut c_void = std::ptr::null_mut();
        let hr = unsafe { activate(dev.0, &IID_IAUDIO_CLIENT, CLSCTX_ALL, std::ptr::null_mut(), &mut client) };
        if hr < 0 || client.is_null() {
            return Err(format!("Mikrofon açılamadı (0x{hr:08x})"));
        }
        let client = Com(client);
        let initialize: unsafe extern "system" fn(*mut c_void, u32, u32, i64, i64, *const c_void, *const Guid) -> i32 =
            unsafe { std::mem::transmute(method(client.0, 3)) };
        let get_mix_format: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 =
            unsafe { std::mem::transmute(method(client.0, 8)) };
        let start: unsafe extern "system" fn(*mut c_void) -> i32 = unsafe { std::mem::transmute(method(client.0, 10)) };
        let stop_client: unsafe extern "system" fn(*mut c_void) -> i32 =
            unsafe { std::mem::transmute(method(client.0, 11)) };
        let set_event: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32 =
            unsafe { std::mem::transmute(method(client.0, 13)) };
        let get_service: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32 =
            unsafe { std::mem::transmute(method(client.0, 14)) };

        // 48 kHz stereo int16, converted by Windows; the device's own format when that is refused
        let wanted = WaveFormatEx {
            format_tag: WAVE_FORMAT_PCM,
            channels: 2,
            samples_per_sec: MIC_SAMPLE_RATE,
            avg_bytes_per_sec: MIC_SAMPLE_RATE * 4,
            block_align: 4,
            bits_per_sample: 16,
            cb_size: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let hr = unsafe {
            initialize(
                client.0,
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                BUFFER_HNS,
                0,
                (&raw const wanted).cast(),
                std::ptr::null(),
            )
        };
        let format = if hr >= 0 {
            DeviceFormat { sample: SampleFormat::Native, channels: 2, rate: MIC_SAMPLE_RATE, block_align: 4 }
        } else {
            let mut mix: *mut c_void = std::ptr::null_mut();
            let hr = unsafe { get_mix_format(client.0, &mut mix) };
            if hr < 0 || mix.is_null() {
                return Err(format!("Mikrofon biçimi okunamadı (0x{hr:08x})"));
            }
            let parsed = unsafe { parse_format(mix as *const u8) };
            let hr = unsafe {
                initialize(
                    client.0,
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    BUFFER_HNS,
                    0,
                    mix,
                    std::ptr::null(),
                )
            };
            unsafe { CoTaskMemFree(mix) };
            if hr < 0 {
                return Err(format!("Mikrofon başlatılamadı (0x{hr:08x})"));
            }
            parsed.ok_or("Mikrofonun ses biçimi desteklenmiyor")?
        };

        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            return Err("Mikrofon olayı kurulamadı".into());
        }
        struct Event(*mut c_void);
        impl Drop for Event {
            fn drop(&mut self) {
                unsafe { CloseHandle(self.0) };
            }
        }
        let event = Event(event);
        let hr = unsafe { set_event(client.0, event.0) };
        if hr < 0 {
            return Err(format!("Mikrofon olayı bağlanamadı (0x{hr:08x})"));
        }
        let mut capture: *mut c_void = std::ptr::null_mut();
        let hr = unsafe { get_service(client.0, &IID_IAUDIO_CAPTURE_CLIENT, &mut capture) };
        if hr < 0 || capture.is_null() {
            return Err(format!("Mikrofon okunamadı (0x{hr:08x})"));
        }
        let capture = Com(capture);
        let get_buffer: unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32, *mut u64, *mut u64) -> i32 =
            unsafe { std::mem::transmute(method(capture.0, 3)) };
        let release_buffer: unsafe extern "system" fn(*mut c_void, u32) -> i32 =
            unsafe { std::mem::transmute(method(capture.0, 4)) };
        let next_packet: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
            unsafe { std::mem::transmute(method(capture.0, 5)) };

        let hr = unsafe { start(client.0) };
        if hr < 0 {
            return Err(format!("Mikrofon başlatılamadı (0x{hr:08x})"));
        }
        if let Some(tx) = ready.take() {
            let _ = tx.send(Ok(()));
        }

        let mut conv = Converter::new(format.rate);
        let mut result = Ok(());
        'run: while !stop.load(Ordering::SeqCst) {
            let w = unsafe { WaitForSingleObject(event.0, 100) };
            if w != WAIT_OBJECT_0 {
                continue;
            }
            loop {
                let mut packet = 0u32;
                let hr = unsafe { next_packet(capture.0, &mut packet) };
                if hr < 0 {
                    result = Err(format!("mikrofon kesildi (0x{hr:08x})"));
                    break 'run;
                }
                if packet == 0 {
                    break;
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut buf_flags = 0u32;
                let hr = unsafe {
                    get_buffer(capture.0, &mut data, &mut frames, &mut buf_flags, std::ptr::null_mut(), std::ptr::null_mut())
                };
                if hr < 0 {
                    result = Err(format!("mikrofon okunamadı (0x{hr:08x})"));
                    break 'run;
                }
                let n = frames as usize;
                let slice = if buf_flags & AUDCLNT_BUFFERFLAGS_SILENT != 0 || data.is_null() {
                    None
                } else {
                    Some(unsafe { std::slice::from_raw_parts(data, n * format.block_align) })
                };
                let alive = sink(&format, slice, n, &mut conv);
                unsafe { release_buffer(capture.0, frames) };
                if !alive {
                    break 'run;
                }
            }
        }
        unsafe { stop_client(client.0) };
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_rates() {
        // 44.1 kHz → 48 kHz: one second in, about one second out
        let mut c = Converter::new(44_100);
        let mut out = Vec::new();
        for i in 0..44_100 {
            let v = (i as f32 * 0.01).sin() * 0.5;
            c.push([v, -v], &mut out);
        }
        let frames = out.len() / 2;
        assert!((47_990..=48_010).contains(&frames), "{frames}");
        // 48 kHz passes through
        let mut c = Converter::new(48_000);
        let mut out = Vec::new();
        c.push([0.5, -0.5], &mut out);
        assert_eq!(out, vec![16383, -16383]);
    }

    #[test]
    fn device_formats() {
        let f = DeviceFormat { sample: SampleFormat::F32, channels: 1, rate: 48_000, block_align: 4 };
        let mut out = Vec::new();
        let mut c = Converter::new(48_000);
        f.convert(&1.0f32.to_le_bytes(), 1, &mut c, &mut out);
        assert_eq!(out, vec![32767, 32767]);
        let f = DeviceFormat { sample: SampleFormat::I24, channels: 2, rate: 48_000, block_align: 6 };
        out.clear();
        f.convert(&[0, 0, 0x40, 0, 0, 0xC0], 1, &mut c, &mut out);
        assert_eq!(out, vec![16383, -16383]);
    }
}
