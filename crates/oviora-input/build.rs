use std::path::Path;

fn main() {
    println!("cargo:rerun-if-env-changed=OVIORA_SDL3_DIR");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let has_sdl = std::env::var_os("CARGO_FEATURE_SDL").is_some();
    if target_os != "windows" || !has_sdl {
        return;
    }

    let sdl_dir = std::env::var("OVIORA_SDL3_DIR")
        .unwrap_or_else(|_| r"E:\claude\Project-Oviora\02-derleme\sdl3".to_owned());
    let lib_dir = Path::new(&sdl_dir).join("lib");
    let static_lib = lib_dir.join("SDL3-static.lib");
    if !static_lib.exists() {
        panic!(
            "SDL3 static library not found at {}. Set OVIORA_SDL3_DIR to the SDL3 install prefix.",
            static_lib.display()
        );
    }

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=SDL3-static");

    // Matches INTERFACE_LINK_LIBRARIES in SDL3staticTargets.cmake.
    for sys_lib in [
        "kernel32",
        "user32",
        "gdi32",
        "winmm",
        "imm32",
        "ole32",
        "oleaut32",
        "version",
        "uuid",
        "advapi32",
        "setupapi",
        "shell32",
        "dinput8",
    ] {
        println!("cargo:rustc-link-lib={sys_lib}");
    }
}
