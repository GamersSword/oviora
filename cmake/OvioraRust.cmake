# The Rust core (crates/, docs: rust-gecis-birlesik-plan). Imported with Corrosion (vendored in cmake/corrosion,
# MIT): Cargo builds crates/oviora-ffi as one staticlib that Oviora.exe links. Off by default; with
# OVIORA_ENABLE_RUST=OFF the build is exactly as before.
#
# The runtime: the app links the static MSVC runtime (/MT); crates/.cargo/config.toml builds Rust with
# +crt-static to match. Rust's std always uses the release runtime (libcmt), so a Debug (/MTd) build would see two
# runtimes: drop libcmt there and let libcmtd serve both.

add_subdirectory("${CMAKE_CURRENT_LIST_DIR}/corrosion" "${CMAKE_BINARY_DIR}/corrosion" EXCLUDE_FROM_ALL)

corrosion_import_crate(
  MANIFEST_PATH "${CMAKE_SOURCE_DIR}/crates/Cargo.toml"
  CRATES oviora-ffi
  CRATE_TYPES staticlib
  PROFILE release
)

target_include_directories(oviora_ffi INTERFACE "${CMAKE_SOURCE_DIR}/crates/oviora-ffi/include")
target_compile_definitions(oviora_ffi INTERFACE OVIORA_ENABLE_RUST=1)
# std's Windows backend
target_link_libraries(oviora_ffi INTERFACE ntdll userenv ws2_32 bcrypt advapi32 synchronization)
target_link_options(oviora_ffi INTERFACE "$<$<CONFIG:Debug>:/NODEFAULTLIB:libcmt.lib>")
