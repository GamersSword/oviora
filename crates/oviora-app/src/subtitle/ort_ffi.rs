//! Minimal dynamic FFI to `onnxruntime.dll` (third_party/onnxruntime/include/onnxruntime_c_api.h, API 31).
//!
//! Loaded by full path with `LOAD_WITH_ALTERED_SEARCH_PATH` from `runtime/altyazi/ocr` so Windows'
//! older `System32\onnxruntime.dll` is never picked up by accident (matching `PaddleOcr.cpp`).

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
};

const ORT_API_VERSION: u32 = 31;
const ORT_LOGGING_LEVEL_ERROR: c_int = 3;
const ORT_ENABLE_ALL: c_int = 99;
const ORT_ARENA_ALLOCATOR: c_int = 1;
const ORT_MEM_TYPE_DEFAULT: c_int = 0;
const ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT: c_int = 1;

enum OrtEnv {}
enum OrtStatus {}
enum OrtMemoryInfo {}
enum OrtSession {}
enum OrtValue {}
enum OrtRunOptions {}
enum OrtTensorTypeAndShapeInfo {}
enum OrtSessionOptions {}
enum OrtAllocator {}

#[repr(C)]
struct OrtApiBase {
    get_api: unsafe extern "system" fn(version: u32) -> *const *const c_void,
    get_version_string: unsafe extern "system" fn() -> *const c_char,
}

type OrtGetApiBaseFn = unsafe extern "system" fn() -> *const OrtApiBase;

// Exact 0-based vtable indices verified against third_party/onnxruntime/include/onnxruntime_c_api.h
const IDX_GET_ERROR_MESSAGE: usize = 2;
const IDX_CREATE_ENV: usize = 3;
const IDX_CREATE_SESSION: usize = 7;
const IDX_RUN: usize = 9;
const IDX_CREATE_SESSION_OPTIONS: usize = 10;
const IDX_SET_SESSION_GRAPH_OPT_LEVEL: usize = 23;
const IDX_SET_INTRA_OP_NUM_THREADS: usize = 24;
const IDX_SESSION_GET_INPUT_NAME: usize = 36;
const IDX_SESSION_GET_OUTPUT_NAME: usize = 37;
const IDX_CREATE_TENSOR_WITH_DATA: usize = 49;
const IDX_GET_TENSOR_MUTABLE_DATA: usize = 51;
const IDX_GET_DIMENSIONS_COUNT: usize = 61;
const IDX_GET_DIMENSIONS: usize = 62;
const IDX_GET_TENSOR_TYPE_AND_SHAPE: usize = 65;
const IDX_CREATE_CPU_MEMORY_INFO: usize = 69;
const IDX_ALLOCATOR_FREE: usize = 76;
const IDX_GET_ALLOCATOR_WITH_DEFAULT_OPTIONS: usize = 78;
const IDX_RELEASE_ENV: usize = 92;
const IDX_RELEASE_STATUS: usize = 93;
const IDX_RELEASE_MEMORY_INFO: usize = 94;
const IDX_RELEASE_SESSION: usize = 95;
const IDX_RELEASE_VALUE: usize = 96;
const IDX_RELEASE_TENSOR_TYPE_AND_SHAPE_INFO: usize = 99;
const IDX_RELEASE_SESSION_OPTIONS: usize = 100;
const IDX_ADD_SESSION_CONFIG_ENTRY: usize = 130;

#[derive(Clone, Copy)]
struct OrtApiTable {
    vtable: *const *const c_void,
}

// SAFETY: OrtApi is an immutable process-lifetime dispatch table returned by onnxruntime.dll
unsafe impl Send for OrtApiTable {}
unsafe impl Sync for OrtApiTable {}

impl OrtApiTable {
    #[inline]
    unsafe fn slot<T: Copy>(&self, idx: usize) -> T {
        let ptr = unsafe { *self.vtable.add(idx) };
        debug_assert!(!ptr.is_null(), "OrtApi slot {idx} is null");
        unsafe { std::mem::transmute_copy(&ptr) }
    }

    unsafe fn check(&self, status: *mut OrtStatus) -> Result<(), String> {
        if status.is_null() {
            return Ok(());
        }
        let get_msg: unsafe extern "system" fn(*const OrtStatus) -> *const c_char =
            unsafe { self.slot(IDX_GET_ERROR_MESSAGE) };
        let release: unsafe extern "system" fn(*mut OrtStatus) =
            unsafe { self.slot(IDX_RELEASE_STATUS) };
        let msg = unsafe {
            let p = get_msg(status);
            let s = if p.is_null() {
                "ONNX Runtime hatası".to_string()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            };
            release(status);
            s
        };
        Err(msg)
    }
}

static ORT_API: OnceLock<Result<OrtApiTable, String>> = OnceLock::new();

fn wide_nul(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// Loads `onnxruntime.dll` once from `dir` (the DLL stays loaded for the process lifetime).
pub fn init_api(dir: &Path) -> Result<(), String> {
    ORT_API
        .get_or_init(|| {
            let dll = dir.join("onnxruntime.dll");
            let wpath = wide_nul(&dll);
            // SAFETY: null-terminated UTF-16 path; DLL remains resident for process lifetime
            let lib = unsafe {
                LoadLibraryExW(wpath.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH)
            };
            if lib.is_null() {
                return Err(format!("onnxruntime.dll yüklenemedi: {}", dll.display()));
            }
            let sym = unsafe { GetProcAddress(lib, b"OrtGetApiBase\0".as_ptr()) };
            let Some(sym) = sym else {
                return Err("onnxruntime.dll içinde OrtGetApiBase yok".to_string());
            };
            let get_base: OrtGetApiBaseFn = unsafe { std::mem::transmute(sym) };
            let base = unsafe { get_base() };
            if base.is_null() {
                return Err("OrtGetApiBase boş döndü".to_string());
            }
            let vtable = unsafe { ((*base).get_api)(ORT_API_VERSION) };
            if vtable.is_null() {
                let ver = unsafe {
                    let p = ((*base).get_version_string)();
                    if p.is_null() { "?" } else { CStr::from_ptr(p).to_str().unwrap_or("?") }
                };
                return Err(format!(
                    "onnxruntime.dll sürümü uyumsuz (API {ORT_API_VERSION} gerekli, bulunan: {ver})"
                ));
            }
            Ok(OrtApiTable { vtable })
        })
        .clone()
        .map(|_| ())
}

fn api() -> Result<OrtApiTable, String> {
    ORT_API
        .get()
        .cloned()
        .unwrap_or_else(|| Err("onnxruntime.dll başlatılmadı".to_string()))
}

pub struct Env {
    api: OrtApiTable,
    raw: *mut OrtEnv,
}

// SAFETY: OrtEnv is thread-safe per ONNX Runtime API contract
unsafe impl Send for Env {}
unsafe impl Sync for Env {}

impl Env {
    pub fn new(log_id: &str) -> Result<Self, String> {
        let api = api()?;
        let cid = CString::new(log_id).map_err(|_| "geçersiz log id".to_string())?;
        let create_env: unsafe extern "system" fn(c_int, *const c_char, *mut *mut OrtEnv) -> *mut OrtStatus =
            unsafe { api.slot(IDX_CREATE_ENV) };
        let mut raw = std::ptr::null_mut();
        unsafe { api.check(create_env(ORT_LOGGING_LEVEL_ERROR, cid.as_ptr(), &mut raw))? };
        Ok(Self { api, raw })
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            let release: unsafe extern "system" fn(*mut OrtEnv) =
                unsafe { self.api.slot(IDX_RELEASE_ENV) };
            unsafe { release(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

struct SessionOptions {
    api: OrtApiTable,
    raw: *mut OrtSessionOptions,
}

impl SessionOptions {
    fn new(api: OrtApiTable, intra_threads: i32) -> Result<Self, String> {
        let create: unsafe extern "system" fn(*mut *mut OrtSessionOptions) -> *mut OrtStatus =
            unsafe { api.slot(IDX_CREATE_SESSION_OPTIONS) };
        let mut raw = std::ptr::null_mut();
        unsafe { api.check(create(&mut raw))? };
        let opts = Self { api, raw };

        let set_threads: unsafe extern "system" fn(*mut OrtSessionOptions, c_int) -> *mut OrtStatus =
            unsafe { api.slot(IDX_SET_INTRA_OP_NUM_THREADS) };
        unsafe { api.check(set_threads(opts.raw, intra_threads.max(1)))? };

        let add_cfg: unsafe extern "system" fn(
            *mut OrtSessionOptions,
            *const c_char,
            *const c_char,
        ) -> *mut OrtStatus = unsafe { api.slot(IDX_ADD_SESSION_CONFIG_ENTRY) };
        unsafe {
            api.check(add_cfg(
                opts.raw,
                b"session.intra_op.allow_spinning\0".as_ptr() as *const c_char,
                b"0\0".as_ptr() as *const c_char,
            ))?;
        }

        let set_opt: unsafe extern "system" fn(*mut OrtSessionOptions, c_int) -> *mut OrtStatus =
            unsafe { api.slot(IDX_SET_SESSION_GRAPH_OPT_LEVEL) };
        unsafe { api.check(set_opt(opts.raw, ORT_ENABLE_ALL))? };

        Ok(opts)
    }
}

impl Drop for SessionOptions {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            let release: unsafe extern "system" fn(*mut OrtSessionOptions) =
                unsafe { self.api.slot(IDX_RELEASE_SESSION_OPTIONS) };
            unsafe { release(self.raw) };
        }
    }
}

struct MemoryInfo {
    api: OrtApiTable,
    raw: *mut OrtMemoryInfo,
}

impl MemoryInfo {
    fn cpu(api: OrtApiTable) -> Result<Self, String> {
        let create: unsafe extern "system" fn(c_int, c_int, *mut *mut OrtMemoryInfo) -> *mut OrtStatus =
            unsafe { api.slot(IDX_CREATE_CPU_MEMORY_INFO) };
        let mut raw = std::ptr::null_mut();
        unsafe { api.check(create(ORT_ARENA_ALLOCATOR, ORT_MEM_TYPE_DEFAULT, &mut raw))? };
        Ok(Self { api, raw })
    }
}

impl Drop for MemoryInfo {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            let release: unsafe extern "system" fn(*mut OrtMemoryInfo) =
                unsafe { self.api.slot(IDX_RELEASE_MEMORY_INFO) };
            unsafe { release(self.raw) };
        }
    }
}

struct Value {
    api: OrtApiTable,
    raw: *mut OrtValue,
}

impl Drop for Value {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            let release: unsafe extern "system" fn(*mut OrtValue) =
                unsafe { self.api.slot(IDX_RELEASE_VALUE) };
            unsafe { release(self.raw) };
        }
    }
}

struct ShapeInfo {
    api: OrtApiTable,
    raw: *mut OrtTensorTypeAndShapeInfo,
}

impl Drop for ShapeInfo {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            let release: unsafe extern "system" fn(*mut OrtTensorTypeAndShapeInfo) =
                unsafe { self.api.slot(IDX_RELEASE_TENSOR_TYPE_AND_SHAPE_INFO) };
            unsafe { release(self.raw) };
        }
    }
}

pub struct Session {
    api: OrtApiTable,
    raw: *mut OrtSession,
    in_name: CString,
    out_name: CString,
}

// SAFETY: OrtSession::Run is safe on a worker thread (we own it exclusively in PaddleOcr)
unsafe impl Send for Session {}

impl Session {
    pub fn load(env: &Env, model_path: &Path, intra_threads: i32) -> Result<Self, String> {
        let api = env.api;
        let opts = SessionOptions::new(api, intra_threads)?;
        let wpath = wide_nul(model_path);
        let create_session: unsafe extern "system" fn(
            *const OrtEnv,
            *const u16,
            *const OrtSessionOptions,
            *mut *mut OrtSession,
        ) -> *mut OrtStatus = unsafe { api.slot(IDX_CREATE_SESSION) };
        let mut raw = std::ptr::null_mut();
        unsafe { api.check(create_session(env.raw, wpath.as_ptr(), opts.raw, &mut raw))? };

        let get_alloc: unsafe extern "system" fn(*mut *mut OrtAllocator) -> *mut OrtStatus =
            unsafe { api.slot(IDX_GET_ALLOCATOR_WITH_DEFAULT_OPTIONS) };
        let mut alloc = std::ptr::null_mut();
        if let Err(e) = unsafe { api.check(get_alloc(&mut alloc)) } {
            let rel: unsafe extern "system" fn(*mut OrtSession) =
                unsafe { api.slot(IDX_RELEASE_SESSION) };
            unsafe { rel(raw) };
            return Err(e);
        }

        let get_in: unsafe extern "system" fn(
            *const OrtSession,
            usize,
            *mut OrtAllocator,
            *mut *mut c_char,
        ) -> *mut OrtStatus = unsafe { api.slot(IDX_SESSION_GET_INPUT_NAME) };
        let get_out: unsafe extern "system" fn(
            *const OrtSession,
            usize,
            *mut OrtAllocator,
            *mut *mut c_char,
        ) -> *mut OrtStatus = unsafe { api.slot(IDX_SESSION_GET_OUTPUT_NAME) };
        let alloc_free: unsafe extern "system" fn(*mut OrtAllocator, *mut c_void) -> *mut OrtStatus =
            unsafe { api.slot(IDX_ALLOCATOR_FREE) };

        let read_name = |getter: unsafe extern "system" fn(
            *const OrtSession,
            usize,
            *mut OrtAllocator,
            *mut *mut c_char,
        ) -> *mut OrtStatus|
         -> Result<CString, String> {
            let mut ptr = std::ptr::null_mut();
            unsafe { api.check(getter(raw, 0, alloc, &mut ptr))? };
            let name = unsafe { CStr::from_ptr(ptr) }.to_owned();
            let _ = unsafe { api.check(alloc_free(alloc, ptr as *mut c_void)) };
            Ok(name)
        };

        let in_name = match read_name(get_in) {
            Ok(n) => n,
            Err(e) => {
                let rel: unsafe extern "system" fn(*mut OrtSession) =
                    unsafe { api.slot(IDX_RELEASE_SESSION) };
                unsafe { rel(raw) };
                return Err(e);
            }
        };
        let out_name = match read_name(get_out) {
            Ok(n) => n,
            Err(e) => {
                let rel: unsafe extern "system" fn(*mut OrtSession) =
                    unsafe { api.slot(IDX_RELEASE_SESSION) };
                unsafe { rel(raw) };
                return Err(e);
            }
        };

        Ok(Self { api, raw, in_name, out_name })
    }

    /// Runs the single-input/single-output f32 model and returns `(output_shape, output_data)`.
    pub fn run_f32(&self, input: &mut [f32], shape: &[i64]) -> Result<(Vec<i64>, Vec<f32>), String> {
        let api = self.api;
        let mem = MemoryInfo::cpu(api)?;

        let create_tensor: unsafe extern "system" fn(
            *const OrtMemoryInfo,
            *mut c_void,
            usize,
            *const i64,
            usize,
            c_int,
            *mut *mut OrtValue,
        ) -> *mut OrtStatus = unsafe { api.slot(IDX_CREATE_TENSOR_WITH_DATA) };
        let mut in_val = std::ptr::null_mut();
        unsafe {
            api.check(create_tensor(
                mem.raw,
                input.as_mut_ptr() as *mut c_void,
                std::mem::size_of_val(input),
                shape.as_ptr(),
                shape.len(),
                ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT,
                &mut in_val,
            ))?;
        }
        let in_val = Value { api, raw: in_val };

        let run_fn: unsafe extern "system" fn(
            *mut OrtSession,
            *const OrtRunOptions,
            *const *const c_char,
            *const *const OrtValue,
            usize,
            *const *const c_char,
            usize,
            *mut *mut OrtValue,
        ) -> *mut OrtStatus = unsafe { api.slot(IDX_RUN) };

        let in_names = [self.in_name.as_ptr()];
        let in_vals = [in_val.raw as *const OrtValue];
        let out_names = [self.out_name.as_ptr()];
        let mut out_raw = std::ptr::null_mut();
        unsafe {
            api.check(run_fn(
                self.raw,
                std::ptr::null(),
                in_names.as_ptr(),
                in_vals.as_ptr(),
                1,
                out_names.as_ptr(),
                1,
                &mut out_raw,
            ))?;
        }
        let out_val = Value { api, raw: out_raw };

        let get_info: unsafe extern "system" fn(
            *const OrtValue,
            *mut *mut OrtTensorTypeAndShapeInfo,
        ) -> *mut OrtStatus = unsafe { api.slot(IDX_GET_TENSOR_TYPE_AND_SHAPE) };
        let mut info_raw = std::ptr::null_mut();
        unsafe { api.check(get_info(out_val.raw, &mut info_raw))? };
        let info = ShapeInfo { api, raw: info_raw };

        let get_rank: unsafe extern "system" fn(
            *const OrtTensorTypeAndShapeInfo,
            *mut usize,
        ) -> *mut OrtStatus = unsafe { api.slot(IDX_GET_DIMENSIONS_COUNT) };
        let mut rank = 0usize;
        unsafe { api.check(get_rank(info.raw, &mut rank))? };

        let get_dims: unsafe extern "system" fn(
            *const OrtTensorTypeAndShapeInfo,
            *mut i64,
            usize,
        ) -> *mut OrtStatus = unsafe { api.slot(IDX_GET_DIMENSIONS) };
        let mut out_shape = vec![0i64; rank];
        if rank > 0 {
            unsafe { api.check(get_dims(info.raw, out_shape.as_mut_ptr(), rank))? };
        }

        let elem_count: usize = out_shape
            .iter()
            .try_fold(1usize, |acc, &d| usize::try_from(d).ok().and_then(|u| acc.checked_mul(u)))
            .ok_or_else(|| "geçersiz çıkış tensör boyutu".to_string())?;

        let get_data: unsafe extern "system" fn(*mut OrtValue, *mut *mut c_void) -> *mut OrtStatus =
            unsafe { api.slot(IDX_GET_TENSOR_MUTABLE_DATA) };
        let mut data_ptr = std::ptr::null_mut();
        unsafe { api.check(get_data(out_val.raw, &mut data_ptr))? };
        let data = if elem_count == 0 || data_ptr.is_null() {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(data_ptr as *const f32, elem_count) }.to_vec()
        };

        Ok((out_shape, data))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            let release: unsafe extern "system" fn(*mut OrtSession) =
                unsafe { self.api.slot(IDX_RELEASE_SESSION) };
            unsafe { release(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}
