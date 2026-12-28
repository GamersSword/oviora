//! Windows' own folders and its window for choosing one (or a picture).

use std::ffi::{OsString, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows_sys::Win32::UI::Shell::{FOLDERID_Pictures, SHGetKnownFolderPath, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows_sys::core::GUID;

fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// Takes a string of the shell's and frees it
unsafe fn taken(text: *mut u16) -> Option<PathBuf> {
    if text.is_null() {
        return None;
    }
    // SAFETY: a zero-ended string the shell allocated for us
    unsafe {
        let len = (0..).take_while(|i| *text.add(*i) != 0).count();
        let path = PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(text, len)));
        CoTaskMemFree(text as *const c_void);
        Some(path)
    }
}

/// "Resimler", where Windows has it now (OneDrive or the user may have moved it)
pub fn pictures() -> PathBuf {
    // SAFETY: plain query; `taken` frees what it gives
    unsafe {
        let mut text = std::ptr::null_mut();
        let ok = SHGetKnownFolderPath(&FOLDERID_Pictures, 0, std::ptr::null_mut(), &mut text) >= 0;
        taken(text).filter(|_| ok)
    }
    .unwrap_or_else(|| PathBuf::from(std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into())).join("Pictures"))
}

/// Shows a folder in the Explorer
pub fn open(folder: &Path) {
    let (verb, folder) = (wide("explore"), wide(folder));
    // SAFETY: zero-ended strings that outlive the call
    unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), folder.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) };
}

static OWNER: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Our window (main.rs)
pub fn set_owner(hwnd: isize) {
    OWNER.store(hwnd, std::sync::atomic::Ordering::Relaxed);
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Folder,
    /// JPG, PNG or WebP
    Picture,
}

/// Windows' own window for choosing, over ours; `chosen` runs on the interface's thread, not at all when it is closed
pub fn pick(kind: Kind, start: PathBuf, chosen: impl FnOnce(PathBuf) + 'static) {
    thread_local!(static DONE: std::cell::RefCell<Option<Box<dyn FnOnce(PathBuf)>>> = const { std::cell::RefCell::new(None) });
    let owner = OWNER.load(std::sync::atomic::Ordering::Relaxed);
    let title = crate::i18n::tr(if kind == Kind::Folder { "Ekran görüntüleri için klasör seç" } else { "Profil fotoğrafı seç" });
    DONE.with(|d| *d.borrow_mut() = Some(Box::new(chosen)));
    std::thread::spawn(move || {
        // SAFETY: COM on this thread only, balanced
        let path = unsafe {
            let ready = CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32) >= 0;
            // Tests answer without the window
            let path = std::env::var_os("OVIORA_TEST_PICK").map(PathBuf::from).or_else(|| ask(kind, owner, &title, &start));
            if ready {
                CoUninitialize();
            }
            path
        };
        let _ = slint::invoke_from_event_loop(move || {
            let done = DONE.with(|d| d.borrow_mut().take());
            if let (Some(done), Some(path)) = (done, path) {
                done(path);
            }
        });
    });
}

const CLSID_FILE_OPEN: GUID = GUID::from_u128(0xdc1c5a9c_e88a_4dde_a5a1_60f82a20aef7);
const IID_FILE_OPEN: GUID = GUID::from_u128(0xd57c7288_d4ad_4768_be02_9d969532d960);
const IID_SHELL_ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
const FOS_PICKFOLDERS: u32 = 0x20;
const FOS_FORCEFILESYSTEM: u32 = 0x40;
const FOS_FILEMUSTEXIST: u32 = 0x1000;
const SIGDN_FILESYSPATH: u32 = 0x8005_8000;

/// The method `n` of a COM object's table
unsafe fn method(object: *mut c_void, n: usize) -> *const c_void {
    // SAFETY: the caller holds a live object with at least n+1 methods
    unsafe { *(*(object as *const *const *const c_void)).add(n) }
}

unsafe fn release(object: *mut c_void) {
    if !object.is_null() {
        // SAFETY: IUnknown::Release
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(method(object, 2));
            f(object);
        }
    }
}

unsafe fn ask(kind: Kind, owner: isize, title: &str, start: &Path) -> Option<PathBuf> {
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHCreateItemFromParsingName(path: *const u16, bind: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> i32;
    }
    // SAFETY: IFileOpenDialog / IShellItem as shobjidl_core.h has them; every object is released
    unsafe {
        let mut dialog = std::ptr::null_mut();
        if CoCreateInstance(&CLSID_FILE_OPEN, std::ptr::null_mut(), CLSCTX_INPROC_SERVER, &IID_FILE_OPEN, &mut dialog) < 0 || dialog.is_null() {
            return None;
        }
        type Put = unsafe extern "system" fn(*mut c_void, u32) -> i32;
        type PutPtr = unsafe extern "system" fn(*mut c_void, *const c_void) -> i32;
        type Types = unsafe extern "system" fn(*mut c_void, u32, *const [*const u16; 2]) -> i32;
        type Show = unsafe extern "system" fn(*mut c_void, isize) -> i32;
        type Get = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
        type Name = unsafe extern "system" fn(*mut c_void, u32, *mut *mut u16) -> i32;
        let options = FOS_FORCEFILESYSTEM | if kind == Kind::Folder { FOS_PICKFOLDERS } else { FOS_FILEMUSTEXIST };
        std::mem::transmute::<*const c_void, Put>(method(dialog, 9))(dialog, options);
        let title = wide(title);
        std::mem::transmute::<*const c_void, PutPtr>(method(dialog, 17))(dialog, title.as_ptr().cast());
        let (label, pattern) = (wide("JPG, PNG, WebP"), wide("*.jpg;*.jpeg;*.png;*.webp"));
        if kind == Kind::Picture {
            std::mem::transmute::<*const c_void, Types>(method(dialog, 4))(dialog, 1, &[label.as_ptr(), pattern.as_ptr()]);
        }
        let mut folder = std::ptr::null_mut();
        if SHCreateItemFromParsingName(wide(start).as_ptr(), std::ptr::null_mut(), &IID_SHELL_ITEM, &mut folder) >= 0 && !folder.is_null() {
            std::mem::transmute::<*const c_void, PutPtr>(method(dialog, 12))(dialog, folder);
            release(folder);
        }
        let mut path = None;
        if std::mem::transmute::<*const c_void, Show>(method(dialog, 3))(dialog, owner) >= 0 {
            let mut item = std::ptr::null_mut();
            if std::mem::transmute::<*const c_void, Get>(method(dialog, 20))(dialog, &mut item) >= 0 && !item.is_null() {
                let mut text = std::ptr::null_mut();
                if std::mem::transmute::<*const c_void, Name>(method(item, 5))(item, SIGDN_FILESYSPATH, &mut text) >= 0 {
                    path = taken(text);
                }
                release(item);
            }
        }
        release(dialog);
        path
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_has_a_pictures_folder() {
        assert!(super::pictures().is_absolute());
    }
}
