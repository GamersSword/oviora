# The Rust application (oviora-rs.exe, crates/oviora-app: Slint interface) with the real video engine. Included
# when OVIORA_RUST_APP=ON; needs OVIORA_ENGINE_C_ABI=ON (the static library oviora_engine_c).
#
# Corrosion imports the oviora-rs bin with the cargo feature `engine` (without it the crate builds alone with a
# GDI test pattern), and rustc's link step gets oviora_engine_c and its whole static closure (engine, pipeline,
# NGX, FFmpeg import libraries, chiaki ...). Everything is the static MSVC runtime (/MT, +crt-static), so only a
# Release / RelWithDebInfo configuration links cleanly (see OvioraGecitRust.cmake).
# The exe lands in the build folder next to shaders/ (the engine's OVIORA_SHADER_DIR); the FFmpeg DLLs are copied
# beside it after the build.
include_guard(GLOBAL)

if(NOT TARGET oviora_engine_c)
  message(FATAL_ERROR "OVIORA_RUST_APP=ON needs OVIORA_ENGINE_C_ABI=ON")
endif()

set(OVIORA_RUST_APP_MANIFEST "${CMAKE_SOURCE_DIR}/crates/Cargo.toml" CACHE FILEPATH
  "Cargo workspace manifest that holds crates/oviora-app")

if(NOT COMMAND corrosion_import_crate)
  add_subdirectory("${CMAKE_SOURCE_DIR}/cmake/corrosion" "${CMAKE_BINARY_DIR}/corrosion" EXCLUDE_FROM_ALL)
endif()

# paket: the package build turns updates on (cargo feature `updates`, src/update.rs), as OVIORA_PLATFORM_UPDATES
# does for the Qt app; development and test builds stay without (they never replace themselves)
option(OVIORA_RUST_APP_UPDATES "oviora-rs downloads and installs Oviora's signed releases (package build only)" OFF)
set(_oviora_rs_features engine)
if(OVIORA_RUST_APP_UPDATES)
  list(APPEND _oviora_rs_features updates)
endif()

# The cargo profile: `release` for packages, `hizli` (crates/Cargo.toml) for quick test builds
set(OVIORA_RUST_APP_PROFILE "release" CACHE STRING "cargo profile of oviora-rs (release | hizli)")
corrosion_import_crate(
  MANIFEST_PATH "${OVIORA_RUST_APP_MANIFEST}"
  CRATES oviora-app
  PROFILE ${OVIORA_RUST_APP_PROFILE}
  FEATURES ${_oviora_rs_features}
)

include("${CMAKE_SOURCE_DIR}/cmake/OvioraRustLink.cmake")

# chiaki's curl names OpenSSL::Crypto; found here it is a target in this scope and resolves to its library file
find_package(OpenSSL QUIET)

set(_oviora_rs_libs "")
set(_oviora_rs_libs_seen "")
_oviora_static_link_closure(oviora_engine_c _oviora_rs_libs)
list(REMOVE_DUPLICATES _oviora_rs_libs)
message(STATUS "oviora-rs links: ${_oviora_rs_libs}")
corrosion_link_libraries(oviora-rs ${_oviora_rs_libs})
# The CRT's C++ part (/MT) and the system libraries of std and the engine (D3D12, Media Foundation, WASAPI ...)
corrosion_link_libraries(oviora-rs libcpmt ntdll userenv ws2_32 wsock32 bcrypt advapi32 synchronization crypt32
  iphlpapi shell32 ole32 oleaut32 uuid winhttp wintrust version dbghelp user32 gdi32 gdiplus mpr wlanapi
  d3d11 d3d12 dxgi dxguid d3dcompiler windowscodecs avrt mfplat mfuuid mf)
# crates/oviora-app/build.rs relinks the program when one of these libraries changed
corrosion_set_env_vars(oviora-rs "OVIORA_ENGINE_LIBS=${CMAKE_BINARY_DIR}")
# The engine's owner thread runs deep call chains on the main thread's size too (Oviora.exe uses the same)
corrosion_add_target_local_rustflags(oviora-rs "-Clink-arg=/STACK:8388608")

# paket: the same version resource as Oviora.exe (ARFEP, version, icon; oviora-version.rc from CMakeLists.txt) and the
# same compatibility manifest (layered child windows need it), linked into oviora-rs.exe
set(_oviora_rs_res "${CMAKE_BINARY_DIR}/oviora-rs.res")
add_custom_command(OUTPUT "${_oviora_rs_res}"
  COMMAND ${CMAKE_RC_COMPILER} /nologo /fo "${_oviora_rs_res}" "${CMAKE_BINARY_DIR}/oviora-version.rc"
  DEPENDS "${CMAKE_BINARY_DIR}/oviora-version.rc" "${CMAKE_SOURCE_DIR}/assets/oviora.ico" "${CMAKE_SOURCE_DIR}/apps/oviora/resource.h"
  WORKING_DIRECTORY "${CMAKE_BINARY_DIR}"
  VERBATIM)
add_custom_target(oviora_rs_resources DEPENDS "${_oviora_rs_res}")
add_dependencies(cargo-build_oviora-rs oviora_rs_resources)
configure_file("${CMAKE_SOURCE_DIR}/apps/oviora/oviora.manifest" "${CMAKE_BINARY_DIR}/oviora-rs.manifest" COPYONLY)
corrosion_add_target_local_rustflags(oviora-rs "-Clink-arg=${_oviora_rs_res}" "-Clink-arg=/MANIFEST:EMBED"
  "-Clink-arg=/MANIFESTINPUT:${CMAKE_BINARY_DIR}/oviora-rs.manifest")

# The FFmpeg DLLs the engine loads, beside the exe
file(GLOB _oviora_rs_ffmpeg_dlls "${OVIORA_FFMPEG_ROOT}/bin/*.dll")
if(_oviora_rs_ffmpeg_dlls)
  add_custom_command(TARGET cargo-build_oviora-rs POST_BUILD
    COMMAND ${CMAKE_COMMAND} -E copy_if_different ${_oviora_rs_ffmpeg_dlls} "${CMAKE_CURRENT_BINARY_DIR}"
    VERBATIM)
endif()
