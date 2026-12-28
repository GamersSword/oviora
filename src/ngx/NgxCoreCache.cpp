#include "oviora/ngx/NgxCoreCache.h"
#include "oviora/ngx/AdaMfgUnlock.h"
#include "oviora/ngx/AmpereMfgUnlock.h"
#include "oviora/ngx/DlssgTransfusion.h"
#include "oviora/ngx/FgCompatibilitySession.h"
#include "oviora/Log.h"
#include <chrono>
#include <filesystem>
#include <format>
#include <fstream>
#include <iterator>
#include <utility>

namespace oviora::ngx {
bool readNgxIdentity(const std::wstring& runtimeDirectory, std::string& projectId, std::string& engineVersion) {
    std::ifstream ids(runtimeDirectory + L"\\..\\config\\ngx-local.json", std::ios::binary);
    const std::string text((std::istreambuf_iterator<char>(ids)), std::istreambuf_iterator<char>());
    const auto scan = [&text](const char* key) {
        const std::string needle = std::string("\"") + key + "\"";
        size_t p = text.find(needle);
        if (p == std::string::npos) return std::string();
        p = text.find('"', text.find(':', p + needle.size()));
        if (p == std::string::npos) return std::string();
        return text.substr(p + 1, text.find('"', p + 1) - p - 1);
    };
    projectId = scan("ngxProjectId");
    engineVersion = scan("engineVersion");
    return !projectId.empty();
}

NgxStart::~NgxStart() {
    // The provider's patches go only after the core let go of it
    if (core) core->shutdown();
    core.reset();
    session.reset();
}

bool NgxStart::requested(uint32_t vendor, uint32_t deviceId) {
    return FgCompatibilitySession::requested(vendor, deviceId) && AdaMfgUnlock::adapterIsAda(vendor, deviceId) &&
        !AmpereMfgUnlock::adapterIsAmpere(vendor, deviceId) &&
        !GetEnvironmentVariableW(L"OVIORA_TEST_FORCE_AMPERE_UNLOCK", nullptr, 0) &&
        !GetEnvironmentVariableW(L"OVIORA_TEST_DISABLE_NGX_CORE_REUSE", nullptr, 0);
}

std::shared_ptr<NgxStart> NgxStart::make(ID3D12Device* device, uint32_t vendor, uint32_t deviceId, const std::wstring& runtimeDirectory) {
    if (!device || !requested(vendor, deviceId) || !FgCompatibilitySession::processHealthy()) return {};
    if (!DlssgTransfusion::moduleIsKnown((std::filesystem::path(runtimeDirectory) / L"nvngx_dlssg.dll").wstring())) return {};
    std::string projectId, engineVersion;
    if (!readNgxIdentity(runtimeDirectory, projectId, engineVersion)) return {};
    const auto began = std::chrono::steady_clock::now();
    auto start = std::make_shared<NgxStart>();
    start->device = device;
    start->runtimeDirectory = std::filesystem::absolute(runtimeDirectory).lexically_normal().wstring();
    start->session = std::make_shared<FgCompatibilitySession>();
    if (!start->session->open(device, vendor, deviceId, runtimeDirectory) || !start->session->transfusionProfile() ||
        !start->session->prepareDriver(runtimeDirectory, projectId.c_str(), engineVersion.c_str()) ||
        !start->session->beginInitialization()) return {};
    start->core = std::make_shared<NgxCoreHost>();
    Status status = Status::Ok;
    const bool initialized = start->core->initialize(device, runtimeDirectory, projectId.c_str(), engineVersion.c_str(), status);
    const bool restored = start->session->endInitialization(initialized);
    log::info("ngx-start", std::format("event=made initialized={} elapsedMs={:.0f}", initialized && restored,
        std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - began).count()));
    if (!initialized || !restored) return {};
    return start;
}

void NgxCoreCache::adopt(std::shared_ptr<NgxStart> start) {
    if (!start) return;
    dropStart("replaced");
    if (start_) return; // still borrowed; the new one ends here
    start_ = std::move(start);
}

std::shared_ptr<NgxStart> NgxCoreCache::start(ID3D12Device* device, const std::wstring& runtimeDirectory, int nrRuntime) {
    if (!start_) return {};
    if (start_.use_count() != 1) {
        log::error("ngx-start", "event=refused another graph still uses it");
        return {};
    }
    const bool fits = start_->device == device && start_->core->healthy() && start_->core->liveParameterBlockCount() == 0 &&
        start_->runtimeDirectory == std::filesystem::absolute(runtimeDirectory).lexically_normal().wstring() &&
        (nrRuntime < 0 || start_->nrRuntime < 0 || nrRuntime == start_->nrRuntime) && SUCCEEDED(device->GetDeviceRemovedReason());
    if (!fits) {
        dropStart("another setup");
        return {};
    }
    if (nrRuntime >= 0) start_->nrRuntime = nrRuntime;
    log::info("ngx-start", "event=shared");
    return start_;
}

void NgxCoreCache::dropStart(const char* reason) {
    if (!start_) return;
    if (start_.use_count() != 1) {
        log::error("ngx-start", std::format("event=refused-drop reason={} borrowers={}", reason, start_.use_count() - 1));
        return;
    }
    log::info("ngx-start", std::format("event=drop reason={}", reason));
    start_.reset();
}

NgxCoreCache::~NgxCoreCache() { (void)close(); }

bool NgxCoreCache::close(const char* reason) {
    dropStart(reason);
    if (!core_) return true;
    if (core_.use_count() != 1) {
        log::error("ngx-core-cache", std::format("event=refused-close reason={} borrowers={}", reason, core_.use_count()-1));
        return false;
    }
    log::info("ngx-core-cache", std::format("event=close reason={} liveParameters={}", reason, core_->liveParameterBlockCount()));
    core_->shutdown();
    core_.reset();
    return true;
}

bool NgxCoreCache::prepare(Key key, bool enabled) {
    // Prevent a second NGX Init on this device while a graph still uses it.
    if (core_ && core_.use_count() != 1) {
        log::error("ngx-core-cache", "event=refused-prepare active graph must release its core first");
        return false;
    }
    if ((!enabled || !(key == key_)) && !close(enabled ? "key-changed" : "disabled-or-compatibility")) return false;
    key_ = std::move(key);
    enabled_ = enabled;
    return true;
}

std::shared_ptr<NgxCoreHost> NgxCoreCache::borrow() {
    if (!enabled_ || !core_) return {};
    if (!core_->healthy() || core_->liveParameterBlockCount() != 0 ||
        !key_.device || FAILED(key_.device->GetDeviceRemovedReason())) {
        (void)close("invalid-core-or-parameters");
        return {};
    }
    log::info("ngx-core-cache", "event=hit liveParameters=0");
    return core_;
}

void NgxCoreCache::publish(const std::shared_ptr<NgxCoreHost>& core) {
    if (!enabled_ || !core || !core->healthy()) return;
    if (core_ && core_ != core) {
        log::error("ngx-core-cache", "event=refused-publish different core already retained");
        return;
    }
    if (!core_) log::info("ngx-core-cache", "event=publish initialized graph owns all live parameters");
    core_ = core;
}

bool NgxCoreCache::owns(const std::shared_ptr<NgxCoreHost>& core) const {
    return enabled_ && core && core_ == core;
}
}
