// SPDX-License-Identifier: GPL-3.0-only
#pragma once

#include <filesystem>

namespace oviora::gecit {

// On a crash the faulting thread's call stack (module+offset per frame, no symbols) is appended to `file` with
// Windows calls only (no logger, no heap, no locks: those may be what broke). The offsets are turned into function
// names on the build machine with the matching .pdb (araclar/cokme_coz.py).
void installCrashLog(const std::filesystem::path& file);

}
