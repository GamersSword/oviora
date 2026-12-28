use std::{env, fs};

fn main() {
    follow_engine();
    slint_build::compile("ui/app.slint").expect("Slint build failed");
}

/// Cargo only sees the engine as linker arguments, so a change in the C++ code alone would leave the old engine in
/// the program. The CMake build names the folder of its libraries here and each of them counts as an input.
fn follow_engine() {
    println!("cargo:rerun-if-env-changed=OVIORA_ENGINE_LIBS");
    let Ok(folder) = env::var("OVIORA_ENGINE_LIBS") else { return };
    let Ok(entries) = fs::read_dir(&folder) else { return };
    for path in entries.flatten().map(|entry| entry.path()) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with("oviora_") && name.ends_with(".lib") {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}
