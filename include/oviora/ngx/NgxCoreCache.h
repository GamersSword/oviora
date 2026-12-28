#pragma once

#include "oviora/ngx/NgxCoreHost.h"
#include <memory>
#include <string>

namespace oviora::ngx {
class FgCompatibilitySession;

// The project identity NGX is started with, from <runtime>\\..\\config\\ngx-local.json.
bool readNgxIdentity(const std::wstring& runtimeDirectory, std::string& projectId, std::string& engineVersion);

// RTX 40 series: the NGX core together with the patched DLSS-G provider it was started with. NGX checks and loads every
// feature DLL at its start, which takes 4-10 s, and unloads them all at its shutdown: so there is one start for the
// device's life, shared by every graph, and it can be made on another thread while a graph without NGX runs.
struct NgxStart {
    std::shared_ptr<NgxCoreHost> core;
    std::shared_ptr<FgCompatibilitySession> session;
    ID3D12Device* device = nullptr; // non-owning
    std::wstring runtimeDirectory;
    int nrRuntime = -1; // of the graphs so far; -1 none had NR
    ~NgxStart();
    // Whether this adapter's graphs share a start (the DLL's identity is only checked by make)
    static bool requested(uint32_t vendor, uint32_t deviceId);
    // For seconds. Empty when the setup is another one or NGX refused: the graph then starts NGX itself.
    static std::shared_ptr<NgxStart> make(ID3D12Device* device, uint32_t vendor, uint32_t deviceId, const std::wstring& runtimeDirectory);
};

// Render-thread-only, device-lifetime owner. Features and parameter blocks
// still belong to a graph; a core may be borrowed only after their release.
// Compatibility-patched FG sessions opt out until their full lifetime is shared.
class NgxCoreCache {
public:
    struct Key {
        ID3D12Device* device = nullptr;
        std::wstring runtimeDirectory;
        int nrRuntime = 0;
        bool frameGeneration = false;
        int fgBackend = 0;
        unsigned fgMultiplier = 1;
        std::wstring dlssgDirectory; // DLSS-G performance-mode runtime, searched first
        bool operator==(const Key&) const = default;
    };
    ~NgxCoreCache();
    bool prepare(Key key, bool enabled);
    std::shared_ptr<NgxCoreHost> borrow();
    void publish(const std::shared_ptr<NgxCoreHost>& core);
    bool owns(const std::shared_ptr<NgxCoreHost>& core) const;
    bool close(const char* reason = "device-close");
    bool hasStart() const { return bool(start_); }
    void adopt(std::shared_ptr<NgxStart> start);
    // The shared start for a graph; ended here when it does not fit (nrRuntime -1: the graph has no NR)
    std::shared_ptr<NgxStart> start(ID3D12Device* device, const std::wstring& runtimeDirectory, int nrRuntime);
    void dropStart(const char* reason);
private:
    Key key_;
    bool enabled_ = false;
    std::shared_ptr<NgxCoreHost> core_;
    std::shared_ptr<NgxStart> start_;
};
}
