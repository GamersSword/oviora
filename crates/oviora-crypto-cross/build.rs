//! Builds the C reference: third_party's e2e.c (read only, compiled from its place) plus csrc/ref.c (direct OpenSSL
//! X25519/Ed25519 calls), linked against a static OpenSSL. Without OpenSSL the cross-check tests are skipped.

use std::path::PathBuf;

const DEFAULT_OPENSSL: &str = "E:/claude/Project-Oviora/02-derleme/vcpkg/installed/x64-windows-static";

fn main() {
    println!("cargo::rerun-if-env-changed=OVIORA_OPENSSL_DIR");
    println!("cargo::rerun-if-changed=csrc/ref.c");
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let lib_dir = manifest.join("../../third_party/chiaki-ng/lib");
    let e2e_c = lib_dir.join("src/e2e.c");
    println!("cargo::rerun-if-changed={}", e2e_c.display());

    let openssl = PathBuf::from(
        std::env::var("OVIORA_OPENSSL_DIR").unwrap_or_else(|_| DEFAULT_OPENSSL.into()),
    );
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if !msvc || !openssl.join("include/openssl/evp.h").exists() || !e2e_c.exists() {
        println!(
            "cargo::warning=C reference not built (needs an MSVC target and OpenSSL at {}): cross-check tests are skipped",
            openssl.display()
        );
        return;
    }

    cc::Build::new()
        .file(&e2e_c)
        .file(manifest.join("csrc/ref.c"))
        .include(lib_dir.join("include"))
        .include(openssl.join("include"))
        .static_crt(true)
        .warnings(false)
        .compile("oviora_c_ref");
    println!(
        "cargo::rustc-link-search=native={}",
        openssl.join("lib").display()
    );
    for lib in [
        "libcrypto",
        "ws2_32",
        "crypt32",
        "advapi32",
        "user32",
        "bcrypt",
    ] {
        println!("cargo::rustc-link-lib={lib}");
    }
    println!("cargo::rustc-cfg=oviora_c_ref");
}
