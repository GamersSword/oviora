#pragma once
#include <atomic>
#include <functional>
#include <memory>
#include <string>
#include <thread>
#include <windows.h>
namespace oviora::pipeline { struct EnhanceGraphDesc; }
namespace oviora::gfx { class D3D12DeviceContext; }
namespace oviora::ngx { class NgxCoreCache; struct NgxStart; }
namespace oviora::engine {
struct EnhancementSettings;
// Installed by the executable that implements --fg-compat-probe.
void setFgCompatibilityProbeExecutable(std::wstring path);
bool checkFgCompatibility(const pipeline::EnhanceGraphDesc&, const gfx::D3D12DeviceContext&, const std::atomic<bool>& cancel);
int runFgCompatibilityProbe(HANDLE mapping);
// Live settings: the first use of a DLSS frame generation setup is proven in a child process, and the first NGX effect
// starts NGX, each for seconds. Both are done beside the running graph; the switch waits for them and the picture goes on.
class FgPreparation {
public:
    ~FgPreparation();
    // Begins the NGX start for a stream that opens with NGX effects, while the console is still being connected.
    void warm(const EnhancementSettings&, const gfx::D3D12DeviceContext&, const std::wstring& runtimeDirectory);
    // True once the settings revision may be applied. describe: its graph description (called only while undecided).
    bool ready(uint64_t revision, const std::function<pipeline::EnhanceGraphDesc()>& describe, const gfx::D3D12DeviceContext&, ngx::NgxCoreCache&);
private:
    std::thread worker_;
    std::shared_ptr<ngx::NgxStart> start_; // the worker's until done_, then handed to the cache
    std::atomic<bool> cancel_{false}, done_{true};
    uint64_t revision_=0;
};
}
