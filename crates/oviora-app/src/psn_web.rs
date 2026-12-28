//! Embedded Sony PSN sign-in via Microsoft Edge WebView2 (`PsnWebView.cpp`) and PSN account ID
//! lookup (`PsnAccountLookup.cpp`).
//!
//! Uses `WebView2Loader.dll` dynamically loaded from `<exe_dir>\WebView2Loader.dll` (same path as
//! Qt), else the copy built into the program (psn_web/component.rs), and raw COM vtables verified against `third_party/webview2/include/WebView2.h` so no extra
//! crate dependency is needed. Only Sony/PlayStation HTTPS origins are ever loaded, the WebView2
//! profile lives inside `<data_dir>\webview2` (never Edge's or the installed app's folder), and
//! cookies/storage/cache are wiped and the folder removed on close.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use slint::ComponentHandle;
use url::Url;
use zeroize::Zeroizing;

use crate::{AppWindow, i18n};

/// Where Sony's Remote Play sign-in ends (`PsnWebView.cpp::REDIRECT_PAGE`).
pub const REDIRECT_PAGE: &str = "https://remoteplay.dl.playstation.net/remoteplay/redirect";
/// Oyun bilgisi: Sony's SSO cookie JSON page, read hidden in the same browser after sign-in.
pub const SSO_COOKIE_PAGE: &str = "https://ca.account.sony.com/api/v1/ssocookie";

// PsnAccountLookup.cpp: Sony's public Remote Play OAuth client (for account ID lookup only).
const LOOKUP_CLIENT_ID: &str = "ba495a24-818c-472b-b12d-ff231c1b5745";
const LOOKUP_CLIENT_SECRET: &str = "mvaiZkRsAsI1IBkY";
const LOOKUP_SCOPE: &str = "psn:clientapp referenceDataService:countryConfig.read pushNotification:webSocket.desktop.connect sessionManager:remotePlaySession.system.update";
const LOOKUP_AUTH_URL: &str = "https://auth.api.sonyentertainmentnetwork.com/2.0/oauth/authorize";
const LOOKUP_TOKEN_URL: &str = "https://auth.api.sonyentertainmentnetwork.com/2.0/oauth/token";

/// Only Sony's own HTTPS pages are ever loaded (`PsnWebView.cpp::isSonyUrl`).
pub fn is_sony_url(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw) else { return false };
    if u.scheme() != "https" {
        return false;
    }
    let Some(host) = u.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    host == "sony.com"
        || host.ends_with(".sony.com")
        || host.ends_with(".sonyentertainmentnetwork.com")
        || host.ends_with(".playstation.com")
        || host.ends_with(".playstation.net")
}

pub fn is_sso_cookie_page(raw: &str) -> bool {
    let (Ok(u), Ok(sso)) = (Url::parse(raw), Url::parse(SSO_COOKIE_PAGE)) else {
        return false;
    };
    u.scheme() == "https"
        && u.host_str().is_some_and(|h| sso.host_str().is_some_and(|s| h.eq_ignore_ascii_case(s)))
        && u.path() == sso.path()
}

/// Parses `{"npsso":"<value>"}` from WebView2 `ExecuteScript`'s JSON-encoded string result into a
/// `Zeroizing` buffer so the cookie is wiped on drop and never enters a JSON AST or log.
pub fn npsso_from_script_result(json_str: &str) -> Zeroizing<Vec<u8>> {
    let mut value = Zeroizing::new(Vec::new());
    let chars: Vec<char> = json_str.chars().collect();
    if chars.first() != Some(&'"') {
        return value;
    }
    let mut text = Zeroizing::new(Vec::with_capacity(chars.len()));
    let mut i = 1usize;
    while i < chars.len() {
        let mut c = chars[i];
        if c == '"' {
            break;
        }
        if c == '\\' && i + 1 < chars.len() {
            i += 1;
            c = match chars[i] {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'b' => '\u{0008}',
                'f' => '\u{000C}',
                'u' => {
                    let mut code = 0u32;
                    let mut digits = 0;
                    while digits < 4 && i + 1 < chars.len() {
                        if let Some(d) = chars[i + 1].to_digit(16) {
                            code = code * 16 + d;
                            i += 1;
                            digits += 1;
                        } else {
                            break;
                        }
                    }
                    if digits == 4 { char::from_u32(code).unwrap_or('?') } else { '?' }
                }
                other => other,
            };
        }
        text.push(if c.is_ascii() && c != '\0' { c as u8 } else { b'?' });
        i += 1;
    }
    let needle = b"\"npsso\"";
    if let Some(pos) = text.windows(needle.len()).position(|w| w == needle) {
        let skip_ws = |mut p: usize| -> usize {
            while p < text.len() && matches!(text[p], b' ' | b'\n' | b'\r' | b'\t') {
                p += 1;
            }
            p
        };
        let p = skip_ws(pos + needle.len());
        if text.get(p) == Some(&b':') {
            let p = skip_ws(p + 1);
            if text.get(p) == Some(&b'"') {
                let mut q = p + 1;
                while q < text.len() && value.len() < 512 {
                    let ch = text[q];
                    if ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.') {
                        value.push(ch);
                        q += 1;
                    } else {
                        break;
                    }
                }
                if text.get(q) != Some(&b'"') || value.len() < 16 {
                    value.clear();
                }
            }
        }
    }
    value
}

/// Sony OAuth login URL for `PsnAccountLookup` (pair dialog account ID lookup).
pub fn account_lookup_login_url() -> String {
    let mut u = Url::parse(LOOKUP_AUTH_URL).expect("valid sony auth url");
    u.query_pairs_mut()
        .append_pair("service_entity", "urn:service-entity:psn")
        .append_pair("response_type", "code")
        .append_pair("client_id", LOOKUP_CLIENT_ID)
        .append_pair("redirect_uri", REDIRECT_PAGE)
        .append_pair("scope", LOOKUP_SCOPE)
        .append_pair("request_locale", "en_US")
        .append_pair("ui", "pr")
        .append_pair("service_logo", "ps")
        .append_pair("layout_type", "popup")
        .append_pair("smcid", "remoteplay")
        .append_pair("prompt", "always")
        .append_pair("PlatformPrivacyWs1", "minimal");
    u.into()
}

/// Extracts `?code=...` from Sony's redirect URL without logging it.
pub fn extract_oauth_code(redirect_url: &str) -> Option<Zeroizing<String>> {
    let u = Url::parse(redirect_url).ok()?;
    u.query_pairs()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| Zeroizing::new(v.into_owned()))
        .filter(|s| !s.is_empty())
}

/// Encodes a decimal PSN `user_id` into the 8-byte little-endian base64 account ID the PS5 expects.
pub fn encode_account_id_le_b64(user_id_decimal: &str) -> Option<String> {
    let id: u64 = user_id_decimal.trim().parse().ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(id.to_le_bytes()))
}

/// Exchanges the OAuth authorization code from Sony's redirect URL for `(account_id_b64, online_id)`.
/// Matches `PsnAccountLookup.cpp::finish`; neither the code nor the access token is logged or saved.
pub async fn exchange_account_lookup_code(redirect_url: &str) -> Result<(String, String), String> {
    let Some(code) = extract_oauth_code(redirect_url) else {
        return Err(i18n::tr("PSN girişi tamamlanmadı."));
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| i18n::tr("PSN'den hesap bilgisi alınamadı. Tekrar dene."))?;
    let basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{LOOKUP_CLIENT_ID}:{LOOKUP_CLIENT_SECRET}"))
    );
    let form_body: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", code.as_str())
        .append_pair("scope", LOOKUP_SCOPE)
        .append_pair("redirect_uri", REDIRECT_PAGE)
        .finish();
    let resp = client
        .post(LOOKUP_TOKEN_URL)
        .header("Authorization", &basic)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_body)
        .send()
        .await
        .map_err(|_| i18n::tr("PSN'den hesap bilgisi alınamadı. Tekrar dene."))?;
    if !resp.status().is_success() {
        return Err(i18n::tr("PSN'den hesap bilgisi alınamadı. Tekrar dene."));
    }
    let raw_body = resp
        .bytes()
        .await
        .map_err(|_| i18n::tr("PSN'den hesap bilgisi alınamadı. Tekrar dene."))?;
    let body: serde_json::Value = serde_json::from_slice(&raw_body)
        .map_err(|_| i18n::tr("PSN'den hesap bilgisi alınamadı. Tekrar dene."))?;
    let token = Zeroizing::new(body.get("access_token").and_then(|v| v.as_str()).unwrap_or_default().to_string());
    if token.is_empty() {
        return Err(i18n::tr("PSN'den hesap bilgisi alınamadı. Tekrar dene."));
    }
    let info_resp = client
        .get(format!("{LOOKUP_TOKEN_URL}/{}", token.as_str()))
        .header("Authorization", &basic)
        .send()
        .await
        .map_err(|_| i18n::tr("PSN'den hesap bilgisi alınamadı. Tekrar dene."))?;
    if !info_resp.status().is_success() {
        return Err(i18n::tr("PSN'den hesap bilgisi alınamadı. Tekrar dene."));
    }
    let raw_info = info_resp
        .bytes()
        .await
        .map_err(|_| i18n::tr("PSN'den hesap bilgisi alınamadı. Tekrar dene."))?;
    let info: serde_json::Value = serde_json::from_slice(&raw_info)
        .map_err(|_| i18n::tr("PSN'den hesap bilgisi alınamadı. Tekrar dene."))?;
    let user_id = info.get("user_id").and_then(|v| v.as_str()).unwrap_or_default();
    let Some(account_b64) = encode_account_id_le_b64(user_id) else {
        return Err(i18n::tr("PSN'den hesap bilgisi alınamadı. Tekrar dene."));
    };
    let online_id = info.get("online_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    Ok((account_b64, online_id))
}

// ------------------------------------------------------------ WebView2 runtime host (Windows)

/// Events delivered from the embedded WebView2 to the active sign-in flow (`home_dialogs.rs` or `pair.rs`).
#[derive(Debug, Clone)]
pub enum WebEvent {
    StateChanged { state: String, error: String },
    Redirected(String),
    WideFinished { sent_ok: bool, error: String, after_link: bool },
}

pub type EventCallback = Box<dyn Fn(WebEvent)>;
pub type WideSink = Box<dyn Fn(i32, Zeroizing<Vec<u8>>, bool)>;

#[cfg(windows)]
mod component;

/// Whether the sign-in page can be shown on this computer
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// Not looked yet, or looking
    Probing,
    Ok,
    /// Microsoft's web component is not installed; `prepare` brings it when the page is wanted
    NoRuntime,
    /// `prepare` is at work
    Preparing,
    /// It could not be brought (or the loader could not be loaded); the next look starts over
    Failed,
}

/// What the dialog does while it waits for the page
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The usual "Yükleniyor…"
    Wait,
    /// "Giriş sayfası hazırlanıyor…"
    WaitPreparing,
    /// Start `prepare`, then as above
    Prepare,
    Open,
    Fail,
}

/// `waited`: how long the dialog has waited for the first look
pub fn next_step(a: Availability, waited: Duration) -> Step {
    match a {
        Availability::Ok => Step::Open,
        Availability::NoRuntime => Step::Prepare,
        // Has limits of its own; the dialog may have joined it in the middle
        Availability::Preparing => Step::WaitPreparing,
        Availability::Failed => Step::Fail,
        Availability::Probing if waited < Duration::from_secs(8) => Step::Wait,
        Availability::Probing => Step::Fail,
    }
}

/// `Availability` as its number
static AVAILABILITY: AtomicI32 = AtomicI32::new(Availability::Probing as i32);
static RUNTIME_MAJOR: AtomicI32 = AtomicI32::new(0);

pub fn availability() -> Availability {
    match AVAILABILITY.load(Ordering::Relaxed) {
        n if n == Availability::Ok as i32 => Availability::Ok,
        n if n == Availability::Preparing as i32 => Availability::Preparing,
        n if n == Availability::Failed as i32 => Availability::Failed,
        n if n == Availability::NoRuntime as i32 => Availability::NoRuntime,
        _ => Availability::Probing,
    }
}

/// What the probe found: the loader's file, and the runtime version it names
fn judge(loader_loaded: bool, runtime_found: bool) -> Availability {
    match (loader_loaded, runtime_found) {
        (false, _) => Availability::Failed,
        (true, false) => Availability::NoRuntime,
        (true, true) => Availability::Ok,
    }
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The data folder (`init`): the sign-in's own browser profile and the unpacked loader live there
static DATA_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU32, Ordering as AOrd};

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE, HWND, RECT};
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW};
    use windows_sys::core::BOOL;

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut c_void);
    }

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Guid {
        d1: u32,
        d2: u16,
        d3: u16,
        d4: [u8; 8],
    }

    const IID_IUNKNOWN: Guid = Guid { d1: 0x00000000, d2: 0x0000, d3: 0x0000, d4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46] };
    const IID_ENV_COMPLETED: Guid = Guid { d1: 0x4e8a3389, d2: 0xc9d8, d3: 0x4bd2, d4: [0xb6, 0xb5, 0x12, 0x4f, 0xee, 0x6c, 0xc1, 0x4d] };
    const IID_CTRL_COMPLETED: Guid = Guid { d1: 0x6c4819f3, d2: 0xc9b7, d3: 0x4260, d4: [0x81, 0x27, 0xc9, 0xf5, 0xbd, 0xe7, 0xf6, 0x8c] };
    const IID_NAV_STARTING: Guid = Guid { d1: 0x9adbe429, d2: 0xf36d, d3: 0x432b, d4: [0x9d, 0xdc, 0xf8, 0x88, 0x1f, 0xbd, 0x76, 0xe3] };
    const IID_NAV_COMPLETED: Guid = Guid { d1: 0xd33a35bf, d2: 0x1c49, d3: 0x4f98, d4: [0x93, 0xab, 0x00, 0x6e, 0x05, 0x33, 0xfe, 0x1c] };
    const IID_NEW_WINDOW: Guid = Guid { d1: 0xd4c185fe, d2: 0xc81c, d3: 0x4989, d4: [0x97, 0xaf, 0x2d, 0x3f, 0xa7, 0xab, 0x56, 0x51] };
    const IID_RESOURCE_REQUESTED: Guid = Guid { d1: 0xab00b74c, d2: 0x15f1, d3: 0x4646, d4: [0x80, 0xe8, 0xe7, 0x63, 0x41, 0xd2, 0x5d, 0x71] };
    const IID_SCRIPT_DONE: Guid = Guid { d1: 0x49511172, d2: 0xcc67, d3: 0x4bca, d4: [0x99, 0x23, 0x13, 0x71, 0x12, 0xf4, 0xc4, 0xcc] };
    const IID_CLEAR_DONE: Guid = Guid { d1: 0xe9710a06, d2: 0x1d1d, d3: 0x49b2, d4: [0x82, 0x34, 0x22, 0x6f, 0x35, 0x84, 0x6a, 0xe5] };
    const IID_WEBVIEW2_2: Guid = Guid { d1: 0x9e8f0cf8, d2: 0xe670, d3: 0x4b5e, d4: [0xb2, 0xbc, 0x73, 0xe0, 0x61, 0xe3, 0x18, 0x4c] };
    const IID_WEBVIEW2_13: Guid = Guid { d1: 0xf75f09a8, d2: 0x667e, d3: 0x4983, d4: [0x88, 0xd6, 0xc8, 0x77, 0x3f, 0x31, 0x5e, 0x84] };
    const IID_PROFILE2: Guid = Guid { d1: 0xfa740d4b, d2: 0x5eae, d3: 0x4344, d4: [0xa8, 0xad, 0x74, 0xbe, 0x31, 0x92, 0x53, 0x97] };

    const S_OK: i32 = 0;
    const E_NOINTERFACE: i32 = -2147467262i32; // 0x80004002

    // Strip the "Microsoft Edge WebView2" brand so Sony's sign-in treats this as Edge (PsnWebView.cpp).
    const BRAND_SCRIPT: &str = r#"
(() => {
  const d = navigator.userAgentData;
  if (!d) return;
  const keep = (list) => (list || []).filter((b) => !/WebView/i.test(b.brand));
  const proto = Object.getPrototypeOf(d);
  const brands = keep(d.brands);
  try { Object.defineProperty(proto, 'brands', { get: () => brands }); } catch (e) {}
  const high = proto.getHighEntropyValues;
  if (high) proto.getHighEntropyValues = function (hints) {
    return high.call(this, hints).then((r) => {
      if (r.brands) r.brands = keep(r.brands);
      if (r.fullVersionList) r.fullVersionList = keep(r.fullVersionList);
      return r;
    });
  };
})();
"#;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn take_pwstr(p: *mut u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while unsafe { *p.add(len) } != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) });
        unsafe { CoTaskMemFree(p.cast()) };
        s
    }

    unsafe fn com_add_ref(obj: *mut c_void) {
        if !obj.is_null() {
            let vtbl = unsafe { *(obj as *const *const usize) };
            let f: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe { std::mem::transmute(*vtbl.add(1)) };
            unsafe { f(obj) };
        }
    }

    unsafe fn com_release(obj: *mut c_void) {
        if !obj.is_null() {
            let vtbl = unsafe { *(obj as *const *const usize) };
            let f: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe { std::mem::transmute(*vtbl.add(2)) };
            unsafe { f(obj) };
        }
    }

    unsafe fn com_qi(obj: *mut c_void, iid: &Guid) -> *mut c_void {
        if obj.is_null() {
            return std::ptr::null_mut();
        }
        let vtbl = unsafe { *(obj as *const *const usize) };
        let f: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32 =
            unsafe { std::mem::transmute(*vtbl.add(0)) };
        let mut out: *mut c_void = std::ptr::null_mut();
        if unsafe { f(obj, iid, &mut out) } >= 0 { out } else { std::ptr::null_mut() }
    }

    // Generic 1-arg or 2-arg COM handler object: vtable = [QI, AddRef, Release, Invoke]
    #[repr(C)]
    struct HandlerVtbl1 {
        qi: unsafe extern "system" fn(*mut Handler1, *const Guid, *mut *mut c_void) -> i32,
        add_ref: unsafe extern "system" fn(*mut Handler1) -> u32,
        release: unsafe extern "system" fn(*mut Handler1) -> u32,
        invoke: unsafe extern "system" fn(*mut Handler1, i32) -> i32,
    }

    #[repr(C)]
    struct Handler1 {
        vtbl: *const HandlerVtbl1,
        refs: AtomicU32,
        iid: Guid,
        cb: Box<dyn FnMut(i32) -> i32>,
    }

    impl Handler1 {
        unsafe extern "system" fn qi(this: *mut Self, riid: *const Guid, out: *mut *mut c_void) -> i32 {
            let me = unsafe { &*this };
            let r = unsafe { *riid };
            if r == IID_IUNKNOWN || r == me.iid {
                unsafe { *out = this.cast() };
                me.refs.fetch_add(1, AOrd::Relaxed);
                S_OK
            } else {
                unsafe { *out = std::ptr::null_mut() };
                E_NOINTERFACE
            }
        }
        unsafe extern "system" fn add_ref(this: *mut Self) -> u32 {
            unsafe { (*this).refs.fetch_add(1, AOrd::Relaxed) + 1 }
        }
        unsafe extern "system" fn release(this: *mut Self) -> u32 {
            let prev = unsafe { (*this).refs.fetch_sub(1, AOrd::AcqRel) };
            if prev == 1 {
                drop(unsafe { Box::from_raw(this) });
                0
            } else {
                prev - 1
            }
        }
        unsafe extern "system" fn invoke(this: *mut Self, arg: i32) -> i32 {
            unsafe { ((*this).cb)(arg) }
        }
        fn new(iid: Guid, cb: impl FnMut(i32) -> i32 + 'static) -> *mut c_void {
            static VTBL: HandlerVtbl1 = HandlerVtbl1 {
                qi: Handler1::qi,
                add_ref: Handler1::add_ref,
                release: Handler1::release,
                invoke: Handler1::invoke,
            };
            Box::into_raw(Box::new(Handler1 { vtbl: &VTBL, refs: AtomicU32::new(1), iid, cb: Box::new(cb) })).cast()
        }
    }

    #[repr(C)]
    struct HandlerVtbl2 {
        qi: unsafe extern "system" fn(*mut Handler2, *const Guid, *mut *mut c_void) -> i32,
        add_ref: unsafe extern "system" fn(*mut Handler2) -> u32,
        release: unsafe extern "system" fn(*mut Handler2) -> u32,
        invoke: unsafe extern "system" fn(*mut Handler2, usize, usize) -> i32,
    }

    #[repr(C)]
    struct Handler2 {
        vtbl: *const HandlerVtbl2,
        refs: AtomicU32,
        iid: Guid,
        cb: Box<dyn FnMut(usize, usize) -> i32>,
    }

    impl Handler2 {
        unsafe extern "system" fn qi(this: *mut Self, riid: *const Guid, out: *mut *mut c_void) -> i32 {
            let me = unsafe { &*this };
            let r = unsafe { *riid };
            if r == IID_IUNKNOWN || r == me.iid {
                unsafe { *out = this.cast() };
                me.refs.fetch_add(1, AOrd::Relaxed);
                S_OK
            } else {
                unsafe { *out = std::ptr::null_mut() };
                E_NOINTERFACE
            }
        }
        unsafe extern "system" fn add_ref(this: *mut Self) -> u32 {
            unsafe { (*this).refs.fetch_add(1, AOrd::Relaxed) + 1 }
        }
        unsafe extern "system" fn release(this: *mut Self) -> u32 {
            let prev = unsafe { (*this).refs.fetch_sub(1, AOrd::AcqRel) };
            if prev == 1 {
                drop(unsafe { Box::from_raw(this) });
                0
            } else {
                prev - 1
            }
        }
        unsafe extern "system" fn invoke(this: *mut Self, a: usize, b: usize) -> i32 {
            unsafe { ((*this).cb)(a, b) }
        }
        fn new(iid: Guid, cb: impl FnMut(usize, usize) -> i32 + 'static) -> *mut c_void {
            static VTBL: HandlerVtbl2 = HandlerVtbl2 {
                qi: Handler2::qi,
                add_ref: Handler2::add_ref,
                release: Handler2::release,
                invoke: Handler2::invoke,
            };
            Box::into_raw(Box::new(Handler2 { vtbl: &VTBL, refs: AtomicU32::new(1), iid, cb: Box::new(cb) })).cast()
        }
    }

    type CreateEnvFn = unsafe extern "system" fn(*const u16, *const u16, *mut c_void, *mut c_void) -> i32;
    type VersionFn = unsafe extern "system" fn(*const u16, *mut *mut u16) -> i32;

    static LOADER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// The file beside the program, else the copy built into it
    fn load_loader() -> HMODULE {
        let load = |path: &std::path::Path| {
            let path = wide(&path.to_string_lossy());
            unsafe { LoadLibraryExW(path.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) }
        };
        let beside = exe_dir().join("WebView2Loader.dll");
        if beside.is_file() {
            let lib = load(&beside);
            if !lib.is_null() {
                return lib;
            }
        }
        let Some(data) = DATA_DIR.get() else { return std::ptr::null_mut() };
        match component::loader_file(&data.join("webview2-loader")) {
            Ok(path) => load(&path),
            Err(e) => {
                eprintln!("psn-web: loader: {e}");
                std::ptr::null_mut()
            }
        }
    }

    /// Kept loaded once found; a missing file is looked for again on the next try
    fn loader() -> HMODULE {
        let kept = LOADER.load(Ordering::Acquire);
        if kept != 0 {
            return kept as HMODULE;
        }
        let lib = load_loader();
        LOADER.store(lib as usize, Ordering::Release);
        lib
    }

    fn sec_ch_ua() -> String {
        let major = RUNTIME_MAJOR.load(Ordering::Relaxed);
        let v = if major > 0 { major } else { 140 };
        format!("\"Not(A:Brand\";v=\"99\", \"Microsoft Edge\";v=\"{v}\", \"Chromium\";v=\"{v}\"")
    }

    fn hwnd_of(app: &AppWindow) -> Option<HWND> {
        match app.window().window_handle().window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
            _ => None,
        }
    }

    struct Host {
        app: slint::Weak<AppWindow>,
        data_dir: PathBuf,
        env: *mut c_void,
        controller: *mut c_void,
        web: *mut c_void,
        nav_start: i64,
        nav_done: i64,
        new_window: i64,
        resource: i64,
        creating: bool,
        closing: bool,
        visible: bool,
        wide_link: i32,
        wide_reading: bool,
        wide_script: bool,
        link_wide: bool,
        held: bool,
        linked: bool,
        pending_url: String,
        rect: (f32, f32, f32, f32),
        /// The sign-in form is really there: until then the page loads beside the window, not over "Yükleniyor…"
        standing: bool,
        /// Got ready before anybody asked for it (`warm`)
        ahead: bool,
        looking: bool,
        /// When the page itself said that it is there
        loaded: Option<Instant>,
        generation: u64,
        state: String,
        on_event: Option<EventCallback>,
        wide_sink: Option<WideSink>,
    }

    thread_local! {
        static HOST: RefCell<Option<Rc<RefCell<Host>>>> = const { RefCell::new(None) };
    }

    fn with_host<R>(f: impl FnOnce(&Rc<RefCell<Host>>) -> R) -> Option<R> {
        let h = HOST.with(|c| c.borrow().clone())?;
        Some(f(&h))
    }

    pub fn init(app: &AppWindow, data_dir: PathBuf) {
        let host = Rc::new(RefCell::new(Host {
            app: app.as_weak(),
            data_dir: data_dir.clone(),
            env: std::ptr::null_mut(),
            controller: std::ptr::null_mut(),
            web: std::ptr::null_mut(),
            nav_start: 0,
            nav_done: 0,
            new_window: 0,
            resource: 0,
            creating: false,
            closing: false,
            visible: true,
            wide_link: 0,
            wide_reading: false,
            wide_script: false,
            link_wide: false,
            held: false,
            linked: false,
            pending_url: String::new(),
            rect: (0.0, 0.0, 0.0, 0.0),
            standing: false,
            ahead: false,
            looking: false,
            loaded: None,
            generation: 0,
            state: "idle".into(),
            on_event: None,
            wide_sink: None,
        }));
        HOST.with(|c| *c.borrow_mut() = Some(host));

        let _ = DATA_DIR.set(data_dir.clone());

        // Remove stale webview2 folder left by a previous crash
        let stale_dir = data_dir.join("webview2");
        slint::Timer::single_shot(Duration::from_secs(3), move || {
            let idle = with_host(|h| {
                let b = h.borrow();
                !b.creating && b.state == "idle"
            })
            .unwrap_or(false);
            if idle && stale_dir.exists() {
                let _ = std::fs::remove_dir_all(&stale_dir);
            }
        });

        probe();
    }

    /// YAKAMOZ_TEST_WEBVIEW_YOK=1: as if the component were missing and could not be brought; nothing is installed
    fn pretend_missing() -> bool {
        std::env::var("YAKAMOZ_TEST_WEBVIEW_YOK").as_deref() == Ok("1")
    }

    /// Looks for the loader and the web component off the UI thread (same as PsnWebView.cpp); again on "Yeniden dene"
    pub fn probe() {
        // Never over a running `prepare`: its own look ends it
        let now = AVAILABILITY.load(Ordering::Relaxed);
        if now == Availability::Preparing as i32
            || AVAILABILITY
                .compare_exchange(now, Availability::Probing as i32, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        std::thread::spawn(|| AVAILABILITY.store(look() as i32, Ordering::Release));
    }

    fn look() -> Availability {
        if pretend_missing() {
            return Availability::NoRuntime;
        }
        let lib = load_loader();
        let mut found = false;
        if !lib.is_null() {
            let sym = unsafe { GetProcAddress(lib, b"GetAvailableCoreWebView2BrowserVersionString\0".as_ptr()) };
            if let Some(p) = sym {
                let version_fn: VersionFn = unsafe { std::mem::transmute(p) };
                let mut raw: *mut u16 = std::ptr::null_mut();
                if unsafe { version_fn(std::ptr::null(), &mut raw) } >= 0 && !raw.is_null() {
                    let ver = unsafe { take_pwstr(raw) };
                    let major = ver.split('.').next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    RUNTIME_MAJOR.store(major, Ordering::Relaxed);
                    found = true;
                }
            }
            unsafe { FreeLibrary(lib) };
        }
        judge(!lib.is_null(), found)
    }

    /// Brings the missing web component in the background, one at a time; `availability` tells how it goes. Goes on
    /// when the dialog closes.
    pub fn prepare(handle: &tokio::runtime::Handle) {
        let begun = AVAILABILITY.compare_exchange(
            Availability::NoRuntime as i32,
            Availability::Preparing as i32,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
        if begun.is_err() {
            return;
        }
        handle.spawn(async {
            if pretend_missing() {
                tokio::time::sleep(Duration::from_secs(3)).await;
                AVAILABILITY.store(Availability::Failed as i32, Ordering::Release);
                return;
            }
            if let Err(e) = component::install().await {
                eprintln!("psn-web: component: {e}");
            }
            // Whatever the installer said: is it there now?
            let found = tokio::task::spawn_blocking(look).await.unwrap_or(Availability::Failed);
            let end = if found == Availability::Ok { Availability::Ok } else { Availability::Failed };
            AVAILABILITY.store(end as i32, Ordering::Release);
        });
    }

    pub fn set_callbacks(on_event: EventCallback, wide_sink: WideSink) {
        with_host(|h| {
            let mut b = h.borrow_mut();
            b.on_event = Some(on_event);
            b.wide_sink = Some(wide_sink);
        });
    }

    fn emit_event(h: &Rc<RefCell<Host>>, ev: WebEvent) {
        let cb_present = h.borrow().on_event.is_some();
        if !cb_present {
            return;
        }
        // Take temporarily so callbacks can re-enter host methods safely
        let cb = h.borrow_mut().on_event.take();
        if let Some(f) = cb {
            f(ev);
            let mut b = h.borrow_mut();
            if b.on_event.is_none() {
                b.on_event = Some(f);
            }
        }
    }

    fn set_state(h: &Rc<RefCell<Host>>, state: &str, error: String) {
        let was_error = {
            let mut b = h.borrow_mut();
            std::mem::replace(&mut b.state, state.to_string()) == "error"
        };
        // Its own window would cover the dialog's error text and "Yeniden dene"
        if was_error != (state == "error") {
            apply_bounds(&h.borrow());
        }
        emit_event(h, WebEvent::StateChanged { state: state.to_string(), error });
    }

    fn apply_bounds(b: &Host) {
        if b.controller.is_null() {
            return;
        }
        let Some(app) = b.app.upgrade() else { return };
        let dpr = app.window().scale_factor();
        let (x, y, w, h) = b.rect;
        // A hidden browser would stop drawing, and the form would never come: it stands left of the window meanwhile
        let x = if b.standing || std::env::var_os("OVIORA_TEST_PSN_SHOW").is_some() { x } else { -w - 64.0 };
        let r = RECT {
            left: (x * dpr).round() as i32,
            top: (y * dpr).round() as i32,
            right: ((x + w) * dpr).round() as i32,
            bottom: ((y + h) * dpr).round() as i32,
        };
        let vis: BOOL = i32::from(b.visible && b.state != "error" && !b.closing && !b.wide_reading && !b.held && w > 1.0 && h > 1.0);
        unsafe {
            let vtbl = *(b.controller as *const *const usize);
            let put_bounds: unsafe extern "system" fn(*mut c_void, RECT) -> i32 = std::mem::transmute(*vtbl.add(6));
            let put_vis: unsafe extern "system" fn(*mut c_void, BOOL) -> i32 = std::mem::transmute(*vtbl.add(4));
            let _ = put_bounds(b.controller, r);
            let _ = put_vis(b.controller, vis);
        }
    }

    pub fn set_rect(x: f32, y: f32, w: f32, h: f32) {
        with_host(|host| {
            let mut b = host.borrow_mut();
            if b.rect == (x, y, w, h) {
                return;
            }
            b.rect = (x, y, w, h);
            apply_bounds(&b);
        });
    }

    pub fn set_wide_link(link: i32) {
        with_host(|h| {
            let mut b = h.borrow_mut();
            b.wide_link = link.max(0);
            b.wide_reading = false;
            b.wide_script = false;
        });
    }

    pub fn set_link_wide(on: bool) {
        with_host(|h| {
            let mut b = h.borrow_mut();
            if !b.held {
                b.link_wide = on;
            }
        });
    }

    pub fn holding_for_wide() -> bool {
        with_host(|h| {
            let b = h.borrow();
            b.held || b.linked
        })
        .unwrap_or(false)
    }

    pub fn read_wide_for(link: i32) {
        with_host(|h| {
            let should = {
                let mut b = h.borrow_mut();
                if !b.held {
                    return;
                }
                b.held = false;
                b.link_wide = false;
                b.linked = true;
                if link <= 0 || b.web.is_null() {
                    false
                } else {
                    b.wide_link = link;
                    true
                }
            };
            if should {
                start_wide_read(h);
            } else {
                finish_wide(h, false, String::new());
            }
        });
    }

    fn hold_for_wide(h: &Rc<RefCell<Host>>) {
        let cur_gen = {
            let mut b = h.borrow_mut();
            b.held = true;
            apply_bounds(&b);
            b.generation
        };
        let weak = Rc::downgrade(h);
        slint::Timer::single_shot(Duration::from_secs(90), move || {
            let Some(h) = weak.upgrade() else { return };
            let expired = {
                let mut b = h.borrow_mut();
                if b.generation == cur_gen && b.held {
                    b.held = false;
                    b.linked = true;
                    true
                } else {
                    false
                }
            };
            if expired {
                finish_wide(&h, false, String::new());
            }
        });
    }

    fn start_wide_read(h: &Rc<RefCell<Host>>) {
        let (web, cur_gen) = {
            let mut b = h.borrow_mut();
            if b.web.is_null() || b.wide_link <= 0 || b.wide_reading {
                return;
            }
            if !is_sony_url(SSO_COOKIE_PAGE) {
                drop(b);
                finish_wide(h, false, i18n::tr("Sony girişi okunamadı. Yeniden dene."));
                return;
            }
            b.wide_reading = true;
            b.wide_script = false;
            apply_bounds(&b);
            (b.web, b.generation)
        };
        set_state(h, "loading", String::new());
        let wurl = wide(SSO_COOKIE_PAGE);
        unsafe {
            let vtbl = *(web as *const *const usize);
            let nav: unsafe extern "system" fn(*mut c_void, *const u16) -> i32 = std::mem::transmute(*vtbl.add(5));
            let _ = nav(web, wurl.as_ptr());
        }
        let weak = Rc::downgrade(h);
        slint::Timer::single_shot(Duration::from_secs(20), move || {
            let Some(h) = weak.upgrade() else { return };
            let timed_out = {
                let b = h.borrow();
                b.generation == cur_gen && b.wide_reading
            };
            if timed_out {
                finish_wide(&h, false, i18n::tr("Sony'nin sayfası yüklenemedi. İnternet bağlantını kontrol et."));
            }
        });
    }

    fn finish_wide(h: &Rc<RefCell<Host>>, sent: bool, error: String) {
        let linked = {
            let mut b = h.borrow_mut();
            b.visible = false;
            b.wide_reading = false;
            apply_bounds(&b);
            b.wide_script = false;
            b.wide_link = 0;
            b.held = false;
            let l = b.linked;
            b.linked = false;
            l
        };
        let _ = slint::invoke_from_event_loop(move || {
            with_host(|h| {
                close_host(h);
                emit_event(h, WebEvent::WideFinished { sent_ok: sent, error, after_link: linked });
            });
        });
    }

    /// The browser itself, before its page is asked for: the mouse is on "PSN hesabı ekle". Unused it goes again
    pub fn warm(url: &str) {
        if availability() != Availability::Ok {
            return;
        }
        let idle = with_host(|h| {
            let b = h.borrow();
            b.web.is_null() && !b.creating && !b.closing && !b.held && !b.linked && b.state == "idle"
        });
        if idle != Some(true) {
            return;
        }
        start(url, 0.0, 0.0, 512.0, 560.0, true);
        let Some(made) = with_host(|h| h.borrow().generation) else { return };
        slint::Timer::single_shot(Duration::from_secs(120), move || {
            let unused = with_host(|h| {
                let b = h.borrow();
                b.generation == made && b.ahead
            });
            if unused == Some(true) {
                close();
            }
        });
    }

    pub fn open(url: &str, x: f32, y: f32, w: f32, h: f32) {
        if !is_sony_url(url) {
            eprintln!("psn-web: refused non-Sony URL");
            return;
        }
        when("open");
        start(url, x, y, w, h, false);
    }

    /// `ahead`: nothing shows yet; `url` empty: only the browser
    fn start(url: &str, x: f32, y: f32, w: f32, h: f32, ahead: bool) {
        with_host(|host| {
            let need_reset = {
                let b = host.borrow();
                b.held || b.linked
            };
            if need_reset {
                close_host(host);
            }
            let under_way = {
                let mut b = host.borrow_mut();
                b.rect = (x, y, w, h);
                std::mem::replace(&mut b.ahead, ahead) && !ahead && b.pending_url == url && !b.web.is_null() && b.state != "error"
            };
            if under_way {
                apply_bounds(&host.borrow());
                set_state(host, "loading", String::new());
                look_for_form(host);
                return;
            }
            let (existing_web, creating, folder, cur_gen, parent) = {
                let mut b = host.borrow_mut();
                b.pending_url = url.to_string();
                b.closing = false;
                b.visible = true;
                b.standing = false;
                b.loaded = None;
                if !b.web.is_null() {
                    apply_bounds(&b);
                    (b.web, false, PathBuf::new(), b.generation, std::ptr::null_mut())
                } else if b.creating {
                    (std::ptr::null_mut(), true, PathBuf::new(), b.generation, std::ptr::null_mut())
                } else {
                    let parent = b.app.upgrade().and_then(|a| hwnd_of(&a)).unwrap_or(std::ptr::null_mut());
                    b.generation = b.generation.wrapping_add(1);
                    (std::ptr::null_mut(), false, b.data_dir.join("webview2"), b.generation, parent)
                }
            };
            if !existing_web.is_null() {
                let wurl = wide(url);
                unsafe {
                    let vtbl = *(existing_web as *const *const usize);
                    let nav: unsafe extern "system" fn(*mut c_void, *const u16) -> i32 = std::mem::transmute(*vtbl.add(5));
                    let _ = nav(existing_web, wurl.as_ptr());
                }
                set_state(host, "loading", String::new());
                look_for_form(host);
                return;
            }
            if creating {
                return;
            }
            let lib = loader();
            let create_sym = if !lib.is_null() {
                unsafe { GetProcAddress(lib, b"CreateCoreWebView2EnvironmentWithOptions\0".as_ptr()) }
            } else {
                None
            };
            let (Some(sym), false) = (create_sym, parent.is_null()) else {
                eprintln!("psn-web: no loader");
                set_state(host, "error", i18n::tr("Giriş sayfası açılamadı. Yeniden dene."));
                return;
            };
            let create: CreateEnvFn = unsafe { std::mem::transmute(sym) };
            {
                let mut b = host.borrow_mut();
                if !b.env.is_null() {
                    unsafe { com_release(b.env) };
                    b.env = std::ptr::null_mut();
                }
                b.creating = true;
            }
            let _ = std::fs::remove_dir_all(&folder);
            let _ = std::fs::create_dir_all(&folder);
            set_state(host, "starting", String::new());

            let weak = Rc::downgrade(host);
            let env_done = Handler2::new(IID_ENV_COMPLETED, move |hr_u, env_u| {
                let hr = hr_u as i32;
                let env = env_u as *mut c_void;
                let Some(host) = weak.upgrade() else { return S_OK };
                if host.borrow().generation != cur_gen {
                    return S_OK;
                }
                if hr < 0 || env.is_null() {
                    host.borrow_mut().creating = false;
                    let code = format!("{:08x}", hr as u32);
                    eprintln!("psn-web: 0x{code}");
                    set_state(&host, "error", i18n::tr("Giriş sayfası açılamadı. Yeniden dene."));
                    return S_OK;
                }
                unsafe { com_add_ref(env) };
                host.borrow_mut().env = env;

                let weak2 = Rc::downgrade(&host);
                let ctrl_done = Handler2::new(IID_CTRL_COMPLETED, move |chr_u, ctrl_u| {
                    let chr = chr_u as i32;
                    let controller = ctrl_u as *mut c_void;
                    let Some(host) = weak2.upgrade() else {
                        if !controller.is_null() {
                            unsafe {
                                let vtbl = *(controller as *const *const usize);
                                let close_fn: unsafe extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*vtbl.add(24));
                                let _ = close_fn(controller);
                            }
                        }
                        return S_OK;
                    };
                    if host.borrow().generation != cur_gen {
                        if !controller.is_null() {
                            unsafe {
                                let vtbl = *(controller as *const *const usize);
                                let close_fn: unsafe extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*vtbl.add(24));
                                let _ = close_fn(controller);
                            }
                        }
                        return S_OK;
                    }
                    host.borrow_mut().creating = false;
                    if chr < 0 || controller.is_null() {
                        let code = format!("{:08x}", chr as u32);
                        eprintln!("psn-web: 0x{code}");
                    set_state(&host, "error", i18n::tr("Giriş sayfası açılamadı. Yeniden dene."));
                        return S_OK;
                    }
                    unsafe { com_add_ref(controller) };
                    let mut web: *mut c_void = std::ptr::null_mut();
                    unsafe {
                        let vtbl = *(controller as *const *const usize);
                        let get_web: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = std::mem::transmute(*vtbl.add(25));
                        let _ = get_web(controller, &mut web);
                    }
                    if web.is_null() {
                        unsafe {
                            let vtbl = *(controller as *const *const usize);
                            let close_fn: unsafe extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*vtbl.add(24));
                            let _ = close_fn(controller);
                            com_release(controller);
                        }
                        set_state(&host, "error", i18n::tr("Giriş sayfası açılamadı. Yeniden dene."));
                        return S_OK;
                    }
                    {
                        let mut b = host.borrow_mut();
                        b.controller = controller;
                        b.web = web;
                    }
                    dark_ground(controller);
                    wire_webview(&host, web);
                    let pending = {
                        let b = host.borrow();
                        apply_bounds(&b);
                        b.pending_url.clone()
                    };
                    set_state(&host, "loading", String::new());
                    if is_sony_url(&pending) {
                        let wurl = wide(&pending);
                        unsafe {
                            let vtbl = *(web as *const *const usize);
                            let nav: unsafe extern "system" fn(*mut c_void, *const u16) -> i32 = std::mem::transmute(*vtbl.add(5));
                            let _ = nav(web, wurl.as_ptr());
                        }
                        look_for_form(&host);
                    }
                    S_OK
                });

                let chr = unsafe {
                    let vtbl = *(env as *const *const usize);
                    let create_ctrl: unsafe extern "system" fn(*mut c_void, HWND, *mut c_void) -> i32 =
                        std::mem::transmute(*vtbl.add(3));
                    create_ctrl(env, parent, ctrl_done)
                };
                unsafe { com_release(ctrl_done) };
                if chr < 0 {
                    host.borrow_mut().creating = false;
                    let code = format!("{:08x}", chr as u32);
                    eprintln!("psn-web: 0x{code}");
                    set_state(&host, "error", i18n::tr("Giriş sayfası açılamadı. Yeniden dene."));
                }
                S_OK
            });

            let wfolder = wide(&folder.to_string_lossy());
            let hr = unsafe { create(std::ptr::null(), wfolder.as_ptr(), std::ptr::null_mut(), env_done) };
            unsafe { com_release(env_done) };
            if hr < 0 {
                host.borrow_mut().creating = false;
                let code = format!("{:08x}", hr as u32);
                eprintln!("psn-web: 0x{code}");
                    set_state(host, "error", i18n::tr("Giriş sayfası açılamadı. Yeniden dene."));
            }
        });
    }

    /// The page's own ground before it has one: the dialog's, not white
    fn dark_ground(controller: *mut c_void) {
        const IID_CONTROLLER2: Guid =
            Guid { d1: 0xc979903e, d2: 0xd4ca, d3: 0x4228, d4: [0x92, 0xeb, 0x47, 0xee, 0x3f, 0xa9, 0x6e, 0xab] };
        unsafe {
            let c2 = com_qi(controller, &IID_CONTROLLER2);
            if c2.is_null() {
                return;
            }
            let vtbl = *(c2 as *const *const usize);
            let put: unsafe extern "system" fn(*mut c_void, u32) -> i32 = std::mem::transmute(*vtbl.add(27));
            // COREWEBVIEW2_COLOR: the bytes A, R, G, B (Tema.bg)
            let _ = put(c2, u32::from_le_bytes([255, 0x0E, 0x0D, 0x12]));
            com_release(c2);
        }
    }

    /// Runs `js` in the page; `done` gets its result as JSON ("" when it failed)
    fn run_script(web: *mut c_void, js: &str, done: impl FnOnce(String) + 'static) {
        let mut done = Some(done);
        let h = Handler2::new(IID_SCRIPT_DONE, move |hr, json| {
            let json = json as *const u16;
            let text = if hr as i32 >= 0 && !json.is_null() {
                // SAFETY: a zero-ended string that WebView2 keeps for this call
                unsafe {
                    let n = (0..64).take_while(|&i| *json.add(i) != 0).count();
                    String::from_utf16_lossy(std::slice::from_raw_parts(json, n))
                }
            } else {
                String::new()
            };
            if let Some(f) = done.take() {
                f(text);
            }
            S_OK
        });
        let js = wide(js);
        // SAFETY: `web` is the host's live view
        unsafe {
            let vtbl = *(web as *const *const usize);
            let exec: unsafe extern "system" fn(*mut c_void, *const u16, *mut c_void) -> i32 = std::mem::transmute(*vtbl.add(29));
            let _ = exec(web, js.as_ptr(), h);
            com_release(h);
        }
    }

    /// OVIORA_TEST_PSN_TIMES=1: when each step came
    fn when(what: &str) {
        thread_local!(static ZERO: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) });
        if std::env::var_os("OVIORA_TEST_PSN_TIMES").is_some() {
            if what == "open" {
                ZERO.with(|z| z.set(Some(Instant::now())));
            }
            eprintln!("psn-web: {what} {:?} ms", ZERO.with(|z| z.get()).map(|z| z.elapsed().as_millis()));
        }
    }

    /// "Loaded" says little: Sony's script may build the form long after it, or the form stands while pictures still
    /// come. The page is looked at from the start until there is something to fill in, and then it stands in the
    /// dialog. A page with only words (a message) stands 6 s after it has loaded, any other after 30 s.
    fn look_for_form(host: &Rc<RefCell<Host>>) {
        let turn = {
            let mut b = host.borrow_mut();
            if b.ahead || std::mem::replace(&mut b.looking, true) {
                return;
            }
            b.generation
        };
        look_again(turn, true);
    }

    fn look_again(turn: u64, first: bool) {
        slint::Timer::single_shot(Duration::from_millis(if first { 1 } else { 120 }), move || {
            with_host(|host| {
                let (web, loaded) = {
                    let mut b = host.borrow_mut();
                    if b.generation != turn || b.web.is_null() || b.closing || b.standing || b.wide_reading || b.held {
                        b.looking = false;
                        return;
                    }
                    (b.web, b.loaded)
                };
                // 2: something to fill in; 1: only words (a message); 0: nothing yet, or Sony's own waiting ring
                const FORM: &str = "document.readyState=='loading'?0:[...document.querySelectorAll('input:not([type=hidden]),iframe')]\
                    .some(e=>{const r=e.getBoundingClientRect();return r.width>40&&r.height>10&&getComputedStyle(e).visibility!='hidden'})\
                    ?2:document.body&&document.body.innerText.trim().length>20?1:0";
                if std::env::var_os("OVIORA_TEST_PSN_TIMES").is_some() {
                    const FRAMES: &str = "(()=>{const w=window;if(!w.__n){w.__n=1;const f=()=>{w.__n++;requestAnimationFrame(f)};f()}\
                        return [w.__n,document.visibilityState,document.querySelectorAll('*').length,document.body?document.body.innerText.length:0].join(' ')})()";
                    run_script(web, FRAMES, |r| when(&r));
                }
                run_script(web, FORM, move |there| {
                    let after = |s: u64| loaded.is_some_and(|t| t.elapsed() > Duration::from_secs(s));
                    if there == "2" || (there == "1" && after(6)) || after(30) {
                        when(&format!("stands: {there}"));
                        let _ = slint::invoke_from_event_loop(move || {
                            with_host(|h| stand(h, turn));
                        });
                    } else {
                        look_again(turn, false);
                    }
                });
            });
        });
    }

    /// The page comes into the dialog, out of its ground
    fn stand(host: &Rc<RefCell<Host>>, turn: u64) {
        {
            let mut b = host.borrow_mut();
            b.looking = false;
            if b.generation != turn || b.web.is_null() || b.closing || b.standing {
                return;
            }
            b.standing = true;
            let still = b.app.upgrade().is_some_and(|a| a.global::<crate::Tema>().get_reduced());
            if !still {
                run_script(b.web, "document.documentElement.animate([{opacity:0},{opacity:1}],{duration:360,easing:'ease-out'});1", |_| {});
            }
            apply_bounds(&b);
        }
        set_state(host, "ready", String::new());
    }

    fn wire_webview(host: &Rc<RefCell<Host>>, web: *mut c_void) {
        unsafe {
            let wvtbl = *(web as *const *const usize);
            // ICoreWebView2Settings
            let mut settings: *mut c_void = std::ptr::null_mut();
            let get_settings: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = std::mem::transmute(*wvtbl.add(3));
            if get_settings(web, &mut settings) >= 0 && !settings.is_null() {
                let svtbl = *(settings as *const *const usize);
                let put_status: unsafe extern "system" fn(*mut c_void, BOOL) -> i32 = std::mem::transmute(*svtbl.add(10));
                let put_devtools: unsafe extern "system" fn(*mut c_void, BOOL) -> i32 = std::mem::transmute(*svtbl.add(12));
                let put_ctx: unsafe extern "system" fn(*mut c_void, BOOL) -> i32 = std::mem::transmute(*svtbl.add(14));
                let _ = put_devtools(settings, 0);
                let _ = put_status(settings, 0);
                let _ = put_ctx(settings, 1);
                com_release(settings);
            }
            // Strip WebView2 brand in JS
            let add_script: unsafe extern "system" fn(*mut c_void, *const u16, *mut c_void) -> i32 = std::mem::transmute(*wvtbl.add(27));
            let wscript = wide(BRAND_SCRIPT);
            let _ = add_script(web, wscript.as_ptr(), std::ptr::null_mut());

            // Sec-Ch-Ua header spoofing on Sony domains
            let add_filter: unsafe extern "system" fn(*mut c_void, *const u16, u32) -> i32 = std::mem::transmute(*wvtbl.add(57));
            for filter in [
                "https://*.sony.com/*",
                "https://*.sonyentertainmentnetwork.com/*",
                "https://*.playstation.com/*",
                "https://*.playstation.net/*",
            ] {
                let wf = wide(filter);
                let _ = add_filter(web, wf.as_ptr(), 0); // COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL = 0
            }
            let h_res = Handler2::new(IID_RESOURCE_REQUESTED, |_w, args_u| {
                let args = args_u as *mut c_void;
                if args.is_null() {
                    return S_OK;
                }
                let avtbl = *(args as *const *const usize);
                let get_req: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = std::mem::transmute(*avtbl.add(3));
                let mut req: *mut c_void = std::ptr::null_mut();
                if get_req(args, &mut req) >= 0 && !req.is_null() {
                    let rvtbl = *(req as *const *const usize);
                    let get_hdrs: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = std::mem::transmute(*rvtbl.add(9));
                    let mut hdrs: *mut c_void = std::ptr::null_mut();
                    if get_hdrs(req, &mut hdrs) >= 0 && !hdrs.is_null() {
                        let hvtbl = *(hdrs as *const *const usize);
                        let set_hdr: unsafe extern "system" fn(*mut c_void, *const u16, *const u16) -> i32 = std::mem::transmute(*hvtbl.add(6));
                        let k = wide("Sec-Ch-Ua");
                        let v = wide(&sec_ch_ua());
                        let _ = set_hdr(hdrs, k.as_ptr(), v.as_ptr());
                        com_release(hdrs);
                    }
                    com_release(req);
                }
                S_OK
            });
            let add_res: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut i64) -> i32 = std::mem::transmute(*wvtbl.add(55));
            let mut tok_res = 0i64;
            let _ = add_res(web, h_res, &mut tok_res);
            com_release(h_res);

            // NavigationStarting: catch Sony redirect
            let weak_ns = Rc::downgrade(host);
            let h_ns = Handler2::new(IID_NAV_STARTING, move |_w, args_u| {
                let Some(host) = weak_ns.upgrade() else { return S_OK };
                let args = args_u as *mut c_void;
                let avtbl = *(args as *const *const usize);
                let get_uri: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32 = std::mem::transmute(*avtbl.add(3));
                let mut raw: *mut u16 = std::ptr::null_mut();
                let _ = get_uri(args, &mut raw);
                let uri = take_pwstr(raw);
                if uri.starts_with(REDIRECT_PAGE) {
                    let put_cancel: unsafe extern "system" fn(*mut c_void, BOOL) -> i32 = std::mem::transmute(*avtbl.add(8));
                    let _ = put_cancel(args, 1);
                    let (wide_link, hold_needed) = {
                        let b = host.borrow();
                        (b.wide_link, b.link_wide && !b.held)
                    };
                    if wide_link > 0 {
                        let _ = slint::invoke_from_event_loop(move || {
                            with_host(|h| start_wide_read(h));
                        });
                    } else {
                        if hold_needed {
                            hold_for_wide(&host);
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            with_host(|h| emit_event(h, WebEvent::Redirected(uri)));
                        });
                    }
                } else {
                    set_state(&host, "loading", String::new());
                }
                S_OK
            });
            let add_ns: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut i64) -> i32 = std::mem::transmute(*wvtbl.add(7));
            let mut tok_ns = 0i64;
            let _ = add_ns(web, h_ns, &mut tok_ns);
            com_release(h_ns);

            // NavigationCompleted: ready state + hidden SSO cookie read
            let weak_nc = Rc::downgrade(host);
            let h_nc = Handler2::new(IID_NAV_COMPLETED, move |w_u, args_u| {
                let Some(host) = weak_nc.upgrade() else { return S_OK };
                let web_p = w_u as *mut c_void;
                let args = args_u as *mut c_void;
                let avtbl = *(args as *const *const usize);
                let get_ok: unsafe extern "system" fn(*mut c_void, *mut BOOL) -> i32 = std::mem::transmute(*avtbl.add(3));
                let get_err: unsafe extern "system" fn(*mut c_void, *mut i32) -> i32 = std::mem::transmute(*avtbl.add(4));
                let mut ok: BOOL = 0;
                let mut status: i32 = 0;
                let _ = get_ok(args, &mut ok);
                let _ = get_err(args, &mut status);
                let wvtbl2 = *(web_p as *const *const usize);
                let get_src: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32 = std::mem::transmute(*wvtbl2.add(4));
                let mut raw_src: *mut u16 = std::ptr::null_mut();
                let _ = get_src(web_p, &mut raw_src);
                let source = take_pwstr(raw_src);
                if source.starts_with(REDIRECT_PAGE) {
                    return S_OK;
                }
                let wide_reading = host.borrow().wide_reading;
                if wide_reading {
                    if !is_sso_cookie_page(&source) || host.borrow().wide_script {
                        return S_OK;
                    }
                    if ok == 0 {
                        finish_wide(&host, false, i18n::tr("Sony'nin sayfası yüklenemedi. İnternet bağlantını kontrol et."));
                        return S_OK;
                    }
                    let script_gen = {
                        let mut b = host.borrow_mut();
                        b.wide_script = true;
                        b.generation
                    };
                    let weak_sc = Rc::downgrade(&host);
                    let h_sc = Handler2::new(IID_SCRIPT_DONE, move |hr_u, json_u| {
                        let hr = hr_u as i32;
                        let json_ptr = json_u as *const u16;
                        let json_str = if hr >= 0 && !json_ptr.is_null() {
                            let mut len = 0usize;
                            while *json_ptr.add(len) != 0 {
                                len += 1;
                            }
                            Zeroizing::new(String::from_utf16_lossy(std::slice::from_raw_parts(json_ptr, len)))
                        } else {
                            Zeroizing::new(String::new())
                        };
                        let value = npsso_from_script_result(&json_str);
                        drop(json_str);
                        let Some(host) = weak_sc.upgrade() else { return S_OK };
                        let (valid, link, linked, sink) = {
                            let mut b = host.borrow_mut();
                            if b.generation != script_gen || !b.wide_reading {
                                return S_OK;
                            }
                            (true, b.wide_link, b.linked, b.wide_sink.take())
                        };
                        if !valid || value.is_empty() || sink.is_none() {
                            if let Some(s) = sink {
                                host.borrow_mut().wide_sink = Some(s);
                            }
                            finish_wide(&host, false, i18n::tr("Sony girişi okunamadı. Yeniden dene."));
                            return S_OK;
                        }
                        let sink = sink.unwrap();
                        sink(link, value, linked);
                        host.borrow_mut().wide_sink = Some(sink);
                        finish_wide(&host, true, String::new());
                        S_OK
                    });
                    let exec: unsafe extern "system" fn(*mut c_void, *const u16, *mut c_void) -> i32 = std::mem::transmute(*wvtbl2.add(29));
                    let js = wide("document.body ? document.body.innerText : ''");
                    if exec(web_p, js.as_ptr(), h_sc) < 0 {
                        finish_wide(&host, false, i18n::tr("Sony girişi okunamadı. Yeniden dene."));
                    }
                    com_release(h_sc);
                    return S_OK;
                }
                // WebErrorStatus 1..=13: certificate/network unreachable errors
                let unreachable = ok == 0 && (1..=13).contains(&status);
                if unreachable {
                    set_state(&host, "error", i18n::tr("Sony'nin sayfası yüklenemedi. İnternet bağlantını kontrol et."));
                } else {
                    let standing = host.borrow().standing;
                    if standing {
                        set_state(&host, "ready", String::new());
                    } else {
                        when("loaded");
                        host.borrow_mut().loaded = Some(Instant::now());
                        look_for_form(&host);
                    }
                }
                S_OK
            });
            let add_nc: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut i64) -> i32 = std::mem::transmute(*wvtbl.add(15));
            let mut tok_nc = 0i64;
            let _ = add_nc(web, h_nc, &mut tok_nc);
            com_release(h_nc);

            // NewWindowRequested: keep navigation inside the same view
            let h_nw = Handler2::new(IID_NEW_WINDOW, |w_u, args_u| {
                let web_p = w_u as *mut c_void;
                let args = args_u as *mut c_void;
                let avtbl = *(args as *const *const usize);
                let get_uri: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32 = std::mem::transmute(*avtbl.add(3));
                let put_handled: unsafe extern "system" fn(*mut c_void, BOOL) -> i32 = std::mem::transmute(*avtbl.add(6));
                let mut raw: *mut u16 = std::ptr::null_mut();
                let _ = get_uri(args, &mut raw);
                let _ = put_handled(args, 1);
                if !raw.is_null() {
                    let uri = take_pwstr(raw);
                    if is_sony_url(&uri) {
                        let wvtbl2 = *(web_p as *const *const usize);
                        let nav: unsafe extern "system" fn(*mut c_void, *const u16) -> i32 = std::mem::transmute(*wvtbl2.add(5));
                        let wurl = wide(&uri);
                        let _ = nav(web_p, wurl.as_ptr());
                    }
                }
                S_OK
            });
            let add_nw: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut i64) -> i32 = std::mem::transmute(*wvtbl.add(44));
            let mut tok_nw = 0i64;
            let _ = add_nw(web, h_nw, &mut tok_nw);
            com_release(h_nw);

            let mut b = host.borrow_mut();
            b.resource = tok_res;
            b.nav_start = tok_ns;
            b.nav_done = tok_nc;
            b.new_window = tok_nw;
        }
    }

    pub fn close() {
        with_host(close_host);
    }

    fn close_host(host: &Rc<RefCell<Host>>) {
        let (controller, web, env, nav_start, nav_done, new_window, resource, folder) = {
            let mut b = host.borrow_mut();
            b.pending_url.clear();
            b.wide_link = 0;
            b.wide_reading = false;
            b.wide_script = false;
            b.link_wide = false;
            b.held = false;
            b.linked = false;
            b.standing = false;
            b.looking = false;
            b.generation = b.generation.wrapping_add(1);
            b.creating = false;
            if b.controller.is_null() {
                if !b.env.is_null() {
                    unsafe { com_release(b.env) };
                    b.env = std::ptr::null_mut();
                }
                drop(b);
                set_state(host, "idle", String::new());
                return;
            }
            b.closing = true;
            unsafe {
                let vtbl = *(b.controller as *const *const usize);
                let put_vis: unsafe extern "system" fn(*mut c_void, BOOL) -> i32 = std::mem::transmute(*vtbl.add(4));
                let _ = put_vis(b.controller, 0);
            }
            let out = (
                b.controller,
                b.web,
                b.env,
                b.nav_start,
                b.nav_done,
                b.new_window,
                b.resource,
                b.data_dir.join("webview2"),
            );
            b.controller = std::ptr::null_mut();
            b.web = std::ptr::null_mut();
            b.env = std::ptr::null_mut();
            b.nav_start = 0;
            b.nav_done = 0;
            b.new_window = 0;
            b.resource = 0;
            out
        };

        let weak = Rc::downgrade(host);
        let finished = Rc::new(std::cell::Cell::new(false));
        let finish = {
            let finished = finished.clone();
            let weak = weak.clone();
            let folder = folder.clone();
            move || {
                if finished.replace(true) {
                    return;
                }
                unsafe {
                    if !web.is_null() {
                        let wvtbl = *(web as *const *const usize);
                        let rem_ns: unsafe extern "system" fn(*mut c_void, i64) -> i32 = std::mem::transmute(*wvtbl.add(8));
                        let rem_nc: unsafe extern "system" fn(*mut c_void, i64) -> i32 = std::mem::transmute(*wvtbl.add(16));
                        let rem_nw: unsafe extern "system" fn(*mut c_void, i64) -> i32 = std::mem::transmute(*wvtbl.add(45));
                        let rem_res: unsafe extern "system" fn(*mut c_void, i64) -> i32 = std::mem::transmute(*wvtbl.add(56));
                        let _ = rem_ns(web, nav_start);
                        let _ = rem_nc(web, nav_done);
                        let _ = rem_nw(web, new_window);
                        let _ = rem_res(web, resource);
                        com_release(web);
                    }
                    let cvtbl = *(controller as *const *const usize);
                    let close_fn: unsafe extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*cvtbl.add(24));
                    let _ = close_fn(controller);
                    com_release(controller);
                    if !env.is_null() {
                        com_release(env);
                    }
                }
                let weak2 = weak.clone();
                let folder2 = folder.clone();
                slint::Timer::single_shot(Duration::from_millis(2500), move || {
                    let can_delete = weak2
                        .upgrade()
                        .map(|h| {
                            let b = h.borrow();
                            b.web.is_null() && !b.creating
                        })
                        .unwrap_or(true);
                    if can_delete {
                        let _ = std::fs::remove_dir_all(&folder2);
                    }
                });
            }
        };

        // Wipe cookies and browsing data before closing (PsnWebView.cpp privacy cleanup)
        let mut async_clear = false;
        unsafe {
            if !web.is_null() {
                let web2 = com_qi(web, &IID_WEBVIEW2_2);
                if !web2.is_null() {
                    let v2 = *(web2 as *const *const usize);
                    let get_cm: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = std::mem::transmute(*v2.add(66));
                    let mut cm: *mut c_void = std::ptr::null_mut();
                    if get_cm(web2, &mut cm) >= 0 && !cm.is_null() {
                        let cv = *(cm as *const *const usize);
                        let del_all: unsafe extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*cv.add(10));
                        let _ = del_all(cm);
                        com_release(cm);
                    }
                    com_release(web2);
                }
                let web13 = com_qi(web, &IID_WEBVIEW2_13);
                if !web13.is_null() {
                    let v13 = *(web13 as *const *const usize);
                    let get_prof: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = std::mem::transmute(*v13.add(105));
                    let mut prof: *mut c_void = std::ptr::null_mut();
                    if get_prof(web13, &mut prof) >= 0 && !prof.is_null() {
                        let prof2 = com_qi(prof, &IID_PROFILE2);
                        if !prof2.is_null() {
                            let p2v = *(prof2 as *const *const usize);
                            let clear_all: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32 = std::mem::transmute(*p2v.add(12));
                            let finish_rc = Rc::new(finish.clone());
                            let f_cb = finish_rc.clone();
                            let cleared = Handler1::new(IID_CLEAR_DONE, move |_hr| {
                                f_cb();
                                S_OK
                            });
                            async_clear = clear_all(prof2, cleared) >= 0;
                            com_release(cleared);
                            if async_clear {
                                let f_to = finish_rc.clone();
                                slint::Timer::single_shot(Duration::from_secs(3), move || f_to());
                            }
                            com_release(prof2);
                        }
                        com_release(prof);
                    }
                    com_release(web13);
                }
            }
        }
        if !async_clear {
            finish();
        }
        set_state(host, "idle", String::new());
    }
}

#[cfg(not(windows))]
mod win {
    use super::*;
    pub fn init(_app: &AppWindow, _data_dir: PathBuf) {}
    pub fn probe() {}
    pub fn warm(_url: &str) {}
    pub fn prepare(_handle: &tokio::runtime::Handle) {}
    pub fn set_callbacks(_on_event: EventCallback, _wide_sink: WideSink) {}
    pub fn open(_url: &str, _x: f32, _y: f32, _w: f32, _h: f32) {}
    pub fn set_rect(_x: f32, _y: f32, _w: f32, _h: f32) {}
    pub fn set_wide_link(_link: i32) {}
    pub fn set_link_wide(_on: bool) {}
    pub fn holding_for_wide() -> bool { false }
    pub fn read_wide_for(_link: i32) {}
    pub fn close() {}
}

pub use win::{close, holding_for_wide, init, open, prepare, probe, read_wide_for, set_callbacks, set_link_wide, set_rect, set_wide_link, warm};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_component_is_brought_without_asking() {
        let s = Duration::from_secs;
        assert_eq!(judge(true, true), Availability::Ok);
        assert_eq!(judge(true, false), Availability::NoRuntime);
        // Without the loader nothing can be told: an error, not an installation
        assert_eq!(judge(false, false), Availability::Failed);
        assert_eq!(next_step(Availability::Ok, s(0)), Step::Open);
        assert_eq!(next_step(Availability::Probing, s(1)), Step::Wait);
        assert_eq!(next_step(Availability::Probing, s(9)), Step::Fail);
        assert_eq!(next_step(Availability::NoRuntime, s(0)), Step::Prepare);
        // Minutes long, also for a dialog opened again: joined, not started twice
        assert_eq!(next_step(Availability::Preparing, s(200)), Step::WaitPreparing);
        assert_eq!(next_step(Availability::Failed, s(0)), Step::Fail);
    }

    #[test]
    fn sony_url_allowlist() {
        assert!(is_sony_url("https://auth.api.sonyentertainmentnetwork.com/2.0/oauth/authorize"));
        assert!(is_sony_url("https://ca.account.sony.com/api/v1/ssocookie"));
        assert!(is_sony_url("https://my.account.sony.com/central/signin"));
        assert!(is_sony_url("https://remoteplay.dl.playstation.net/remoteplay/redirect"));
        assert!(is_sony_url("https://www.playstation.com/tr-tr/"));
        assert!(!is_sony_url("http://ca.account.sony.com/api/v1/ssocookie"));
        assert!(!is_sony_url("https://evilsony.com/login"));
        assert!(!is_sony_url("https://sony.com.evil.example/"));
        assert!(is_sso_cookie_page(SSO_COOKIE_PAGE));
        assert!(!is_sso_cookie_page("https://ca.account.sony.com/other"));
    }

    #[test]
    fn parses_npsso_from_execute_script_json() {
        let raw = r#""{\"npsso\":\"AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_.\"}\n""#;
        let parsed = npsso_from_script_result(raw);
        assert_eq!(parsed.as_slice(), b"AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_.");

        // Too short (< 16 bytes) or missing is rejected
        assert!(npsso_from_script_result(r#""{\"npsso\":\"short\"}""#).is_empty());
        assert!(npsso_from_script_result(r#""{\"error\":\"unauthorized\"}""#).is_empty());
        assert!(npsso_from_script_result("null").is_empty());
    }

    #[test]
    fn lookup_url_and_account_id_encoding() {
        let url = account_lookup_login_url();
        assert!(is_sony_url(&url));
        assert!(url.contains("prompt=always"));
        assert!(url.contains("client_id=ba495a24-818c-472b-b12d-ff231c1b5745"));
        let code = extract_oauth_code("https://remoteplay.dl.playstation.net/remoteplay/redirect?code=v3.TEST123&cid=abc");
        assert_eq!(code.as_deref().map(String::as_str), Some("v3.TEST123"));
        assert!(extract_oauth_code("https://remoteplay.dl.playstation.net/remoteplay/redirect?error=access_denied").is_none());
        // 0x0807060504030201 -> little-endian [1,2,3,4,5,6,7,8] -> AQIDBAUGBwg=
        assert_eq!(encode_account_id_le_b64("578437695752307201").as_deref(), Some("AQIDBAUGBwg="));
    }
}
