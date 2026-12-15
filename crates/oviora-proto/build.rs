use std::env;
use std::path::{Path, PathBuf};

fn find_protoc_in_path() -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    let exe_name = if cfg!(windows) { "protoc.exe" } else { "protoc" };
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn resolve_protoc() -> Option<PathBuf> {
    if let Some(p) = env::var_os("PROTOC").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(p));
    }
    if let Some(p) = find_protoc_in_path() {
        return Some(p);
    }
    if cfg!(windows) {
        let fallback = Path::new(r"E:\claude\Project-Oviora\02-derleme\sdk\protoc\bin\protoc.exe");
        if fallback.is_file() {
            return Some(fallback.to_path_buf());
        }
    }
    None
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let proto_dir = manifest_dir.join("../../third_party/chiaki-ng/lib/protobuf");
    let proto_file = proto_dir.join("takion.proto");

    println!("cargo:rerun-if-changed={}", proto_file.display());
    println!("cargo:rerun-if-env-changed=PROTOC");

    let mut config = prost_build::Config::new();
    if let Some(protoc) = resolve_protoc() {
        config.protoc_executable(protoc);
    }

    config
        .compile_protos(&[&proto_file], &[&proto_dir])
        .expect("failed to compile takion.proto with prost-build");
}
