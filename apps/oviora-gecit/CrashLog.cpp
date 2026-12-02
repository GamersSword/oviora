// SPDX-License-Identifier: GPL-3.0-only
#include "CrashLog.h"

#include <windows.h>

#include <cstdio>
#include <cstring>
#include <cwchar>

namespace oviora::gecit {
namespace {

wchar_t g_path[1024] = {};

void writeText(HANDLE file, const char* text) {
    DWORD written = 0;
    WriteFile(file, text, static_cast<DWORD>(std::strlen(text)), &written, nullptr);
}

void writeFrame(HANDLE file, int index, DWORD64 pc) {
    HMODULE module = nullptr;
    char path[MAX_PATH] = "?";
    if (GetModuleHandleExA(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                           reinterpret_cast<LPCSTR>(pc), &module)) {
        GetModuleFileNameA(module, path, MAX_PATH);
    }
    const char* name = std::strrchr(path, '\\');
    name = name ? name + 1 : path;
    char line[400];
    std::snprintf(line, sizeof(line), "  #%02d %s+0x%llx\r\n", index, name,
                  static_cast<unsigned long long>(module ? pc - reinterpret_cast<DWORD64>(module) : pc));
    writeText(file, line);
}

// One unwind step with the image's own unwind tables (.pdata); false when the stack cannot be followed further.
// In its own function so a bad stack read is caught here, not a second crash inside the crash handler.
bool unwindStep(CONTEXT& ctx) {
    __try {
        DWORD64 imageBase = 0;
        PRUNTIME_FUNCTION function = RtlLookupFunctionEntry(ctx.Rip, &imageBase, nullptr);
        if (!function) {
            // A leaf function: the return address is on top of the stack
            ctx.Rip = *reinterpret_cast<DWORD64*>(ctx.Rsp);
            ctx.Rsp += 8;
        } else {
            PVOID handlerData = nullptr;
            DWORD64 establisherFrame = 0;
            RtlVirtualUnwind(UNW_FLAG_NHANDLER, imageBase, ctx.Rip, function, &ctx, &handlerData, &establisherFrame,
                             nullptr);
        }
        return ctx.Rip != 0;
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        return false;
    }
}

LONG WINAPI crashFilter(EXCEPTION_POINTERS* ep) {
    HANDLE file = CreateFileW(g_path, FILE_APPEND_DATA, FILE_SHARE_READ, nullptr, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL,
                              nullptr);
    if (file == INVALID_HANDLE_VALUE) return EXCEPTION_CONTINUE_SEARCH;
    SYSTEMTIME st{};
    GetSystemTime(&st);
    const EXCEPTION_RECORD* rec = ep->ExceptionRecord;
    char line[400];
    std::snprintf(line, sizeof(line), "=== %04u-%02u-%02uT%02u:%02u:%02u.%03uZ cokme kod=0x%08lX thread=%lu\r\n",
                  st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds,
                  static_cast<unsigned long>(rec->ExceptionCode), GetCurrentThreadId());
    writeText(file, line);
    if (rec->ExceptionCode == EXCEPTION_ACCESS_VIOLATION && rec->NumberParameters >= 2) {
        const ULONG_PTR kind = rec->ExceptionInformation[0];
        std::snprintf(line, sizeof(line), "  erisim=%s adres=0x%llx\r\n",
                      kind == 0 ? "okuma" : kind == 1 ? "yazma" : "calistirma",
                      static_cast<unsigned long long>(rec->ExceptionInformation[1]));
        writeText(file, line);
    }
    CONTEXT ctx = *ep->ContextRecord;
    for (int i = 0; i < 64 && ctx.Rip; ++i) {
        writeFrame(file, i, ctx.Rip);
        if (!unwindStep(ctx)) break;
    }
    FlushFileBuffers(file);
    CloseHandle(file);
    return EXCEPTION_CONTINUE_SEARCH;
}

} // namespace

void installCrashLog(const std::filesystem::path& file) {
    std::error_code ec;
    std::filesystem::create_directories(file.parent_path(), ec);
    wcsncpy_s(g_path, file.wstring().c_str(), _TRUNCATE);
    SetUnhandledExceptionFilter(crashFilter);
}

} // namespace oviora::gecit
