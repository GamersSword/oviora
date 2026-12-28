//! The C ABI of Oviora's Rust code. Rules for every `extern "C"` function here: no panic crosses the boundary
//! (each body runs inside `guard`), pointers handed out stay valid as documented, and nothing allocated on one side
//! is freed on the other.

use std::ffi::{c_char, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};

pub mod e2e;
pub mod subtitle;

/// Runs `f`, turning a panic into `fallback` instead of unwinding into C/C++
fn guard<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(fallback)
}

const VERSION: &CStr = c"oviora-rs 0.1.0";

/// The Rust core's version, a static NUL-terminated string (never freed)
#[unsafe(no_mangle)]
pub extern "C" fn oviora_rs_version() -> *const c_char {
    guard(c"".as_ptr(), || VERSION.as_ptr())
}

/// Adds two numbers: a trivial call the C++ side uses to prove the link works end to end
#[unsafe(no_mangle)]
pub extern "C" fn oviora_rs_add(a: i32, b: i32) -> i32 {
    guard(0, || a.wrapping_add(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_a_c_string() {
        let s = unsafe { CStr::from_ptr(oviora_rs_version()) };
        assert_eq!(s.to_str().unwrap(), "oviora-rs 0.1.0");
    }

    #[test]
    fn add_wraps() {
        assert_eq!(oviora_rs_add(2, 3), 5);
        assert_eq!(oviora_rs_add(i32::MAX, 1), i32::MIN);
    }
}
