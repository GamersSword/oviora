# The Rust web gateway (oviora-gecit-rs.exe, crates/oviora-gecit) with the real PS5 source. Included from the
# OVIORA_BUILD_GECIT block when OVIORA_GECIT_RUST=ON (needs OVIORA_ENABLE_RUST=ON for the Rust toolchain).
#
# The C++ PS5 session (ChiakiBackend) is reached through the thin C ABI in include/oviora/remoteplay/oviora_rp_c.h,
# built here as the static library oviora_rp_c. Corrosion imports the Rust bin with the cargo feature `ps5`, and
# rustc's link step gets oviora_rp_c and its whole static dependency closure (chiaki-lib, curl, OpenSSL, opus ...).
# Runtime: everything is the static MSVC runtime (/MT here, +crt-static in crates/.cargo/config.toml). Rust's std
# uses the release runtime, so only a Release / RelWithDebInfo configuration links cleanly.
include_guard(GLOBAL)

if(NOT OVIORA_ENABLE_RUST)
  message(FATAL_ERROR "OVIORA_GECIT_RUST=ON needs OVIORA_ENABLE_RUST=ON")
endif()

# Normally the repository's workspace; a build may point at a copy (e.g. while another crate of the workspace is
# half-made and cargo metadata fails)
set(OVIORA_GECIT_RUST_MANIFEST "${CMAKE_SOURCE_DIR}/crates/Cargo.toml" CACHE FILEPATH
  "Cargo workspace manifest that holds crates/oviora-gecit")

add_library(oviora_rp_c STATIC
  src/remoteplay/oviora_rp_c.cpp
  include/oviora/remoteplay/oviora_rp_c.h)
oviora_apply_warnings(oviora_rp_c)
target_compile_options(oviora_rp_c PRIVATE /utf-8)
target_compile_features(oviora_rp_c PRIVATE cxx_std_20)
target_compile_definitions(oviora_rp_c PRIVATE NOMINMAX WIN32_LEAN_AND_MEAN)
target_include_directories(oviora_rp_c PUBLIC "${CMAKE_SOURCE_DIR}/include")
target_link_libraries(oviora_rp_c PUBLIC oviora_remoteplay_chiaki oviora_base)

if(NOT COMMAND corrosion_import_crate)
  add_subdirectory("${CMAKE_SOURCE_DIR}/cmake/corrosion" "${CMAKE_BINARY_DIR}/corrosion" EXCLUDE_FROM_ALL)
endif()

corrosion_import_crate(
  MANIFEST_PATH "${OVIORA_GECIT_RUST_MANIFEST}"
  CRATES oviora-gecit
  PROFILE release
  FEATURES ps5
)

include("${CMAKE_SOURCE_DIR}/cmake/OvioraRustLink.cmake")

set(_oviora_gecit_rs_libs "")
set(_oviora_gecit_rs_libs_seen "")
_oviora_static_link_closure(oviora_rp_c _oviora_gecit_rs_libs)
list(REMOVE_DUPLICATES _oviora_gecit_rs_libs)
message(STATUS "oviora-gecit-rs links: ${_oviora_gecit_rs_libs}")
corrosion_link_libraries(oviora-gecit-rs ${_oviora_gecit_rs_libs})
# The CRT's C++ part of the C++ objects (/MT) and the system libraries std and the C++ code use
corrosion_link_libraries(oviora-gecit-rs libcpmt ntdll userenv ws2_32 bcrypt advapi32 synchronization crypt32
  iphlpapi shell32 ole32 winhttp wintrust version user32)
