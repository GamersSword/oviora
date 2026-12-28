// The engine's C ABI (include/oviora/engine/oviora_engine_c.h). A thin adapter: every entry point maps onto
// EngineController / PlayerUiFacade calls the QML bridge makes today, catches everything and returns a code.
#include "oviora/engine/oviora_engine_c.h"

#include "oviora/Log.h"
#include "oviora/engine/AmbientBars.h"
#include "oviora/engine/EngineController.h"
#include "oviora/engine/EngineWatchdog.h"
#include "oviora/engine/FgCompatibilityProbe.h"
#include "oviora/engine/PresentationGeometry.h"
#include "oviora/engine/PresetLibrary.h"
#include "oviora/engine/SubtitleCover.h"
#include "oviora/pipeline/AmdHipPreflight.h"
#include "oviora/ui/PlayerUiFacade.h"
#ifdef OVIORA_ENABLE_REMOTEPLAY
#include "oviora/remoteplay/ExternalFeed.h"
#include "oviora/source/RemotePlaySource.h"
#endif

#include <windows.h>
#include <pdh.h>
#include <pdhmsg.h>
#include <shellapi.h>

#pragma comment(lib, "pdh.lib")

#include <algorithm>
#include <array>
#include <bit>
#include <atomic>
#include <cmath>
#include <condition_variable>
#include <cctype>
#include <cstddef>
#include <cstring>
#include <filesystem>
#include <format>
#include <map>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <type_traits>
#include <vector>

using namespace oviora;
using S = engine::EnhancementSettings;
using P = engine::PresentationSettings;

namespace {
// ---- text --------------------------------------------------------------------------------------------------
std::wstring wide(const char* utf8) {
    if (!utf8 || !*utf8) return {};
    const int n = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, utf8, -1, nullptr, 0);
    if (n <= 1) return {};
    std::wstring out(size_t(n - 1), L'\0');
    MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, utf8, -1, out.data(), n);
    return out;
}
std::string utf8(const std::wstring& s) {
    if (s.empty()) return {};
    const int n = WideCharToMultiByte(CP_UTF8, 0, s.data(), int(s.size()), nullptr, 0, nullptr, nullptr);
    std::string out(n > 0 ? size_t(n) : 0, '\0');
    if (n > 0) WideCharToMultiByte(CP_UTF8, 0, s.data(), int(s.size()), out.data(), n, nullptr, nullptr);
    return out;
}
void jsonString(std::string& o, std::string_view s) {
    o += '"';
    for (const char c : s) {
        switch (c) {
        case '"': o += "\\\""; break;
        case '\\': o += "\\\\"; break;
        case '\n': o += "\\n"; break;
        case '\r': o += "\\r"; break;
        case '\t': o += "\\t"; break;
        default:
            if (static_cast<unsigned char>(c) < 0x20) o += std::format("\\u{:04x}", unsigned(static_cast<unsigned char>(c)));
            else o += c;
        }
    }
    o += '"';
}
void jsonString(std::string& o, const std::wstring& s) { jsonString(o, utf8(s)); }
int32_t copyOut(const std::string& text, char* buffer, size_t capacity, size_t* needed) {
    if (needed) *needed = text.size() + 1;
    if (!buffer || capacity == 0) return OVIORA_ENGINE_E_BUFFER_TOO_SMALL;
    const size_t n = std::min(text.size(), capacity - 1);
    std::memcpy(buffer, text.data(), n);
    buffer[n] = '\0';
    return n == text.size() ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_BUFFER_TOO_SMALL;
}

// ---- a small JSON reader: one object, nested objects flattened to dotted keys -------------------------------
struct JsonValue { enum Kind { Number, Bool, String, Null } kind = Null; double number = 0; std::string text; };
class JsonReader {
public:
    explicit JsonReader(std::string_view s) : s_(s) {}
    bool object(std::map<std::string, JsonValue>& out) { space(); if (!readObject("", out, 0)) return false; space(); return i_ == s_.size(); }
private:
    std::string_view s_; size_t i_ = 0;
    void space() { while (i_ < s_.size() && (s_[i_] == ' ' || s_[i_] == '\t' || s_[i_] == '\n' || s_[i_] == '\r')) ++i_; }
    bool eat(char c) { space(); if (i_ < s_.size() && s_[i_] == c) { ++i_; return true; } return false; }
    bool readString(std::string& out) {
        space(); if (i_ >= s_.size() || s_[i_] != '"') return false; ++i_;
        while (i_ < s_.size()) {
            const char c = s_[i_++];
            if (c == '"') return true;
            if (c != '\\') { out += c; continue; }
            if (i_ >= s_.size()) return false;
            const char e = s_[i_++];
            switch (e) {
            case '"': case '\\': case '/': out += e; break;
            case 'n': out += '\n'; break; case 't': out += '\t'; break; case 'r': out += '\r'; break;
            case 'b': out += '\b'; break; case 'f': out += '\f'; break;
            case 'u': {
                if (i_ + 4 > s_.size()) return false;
                unsigned cp = 0;
                for (int k = 0; k < 4; ++k) { const char h = s_[i_++]; cp <<= 4;
                    if (h >= '0' && h <= '9') cp |= unsigned(h - '0'); else if (h >= 'a' && h <= 'f') cp |= unsigned(h - 'a' + 10);
                    else if (h >= 'A' && h <= 'F') cp |= unsigned(h - 'A' + 10); else return false; }
                // BMP only (keys and preset names); surrogate pairs are rejected rather than mangled.
                if (cp >= 0xD800 && cp <= 0xDFFF) return false;
                if (cp < 0x80) out += char(cp);
                else if (cp < 0x800) { out += char(0xC0 | (cp >> 6)); out += char(0x80 | (cp & 0x3F)); }
                else { out += char(0xE0 | (cp >> 12)); out += char(0x80 | ((cp >> 6) & 0x3F)); out += char(0x80 | (cp & 0x3F)); }
                break; }
            default: return false;
            }
        }
        return false;
    }
    bool readObject(const std::string& prefix, std::map<std::string, JsonValue>& out, int depth) {
        if (depth > 4 || !eat('{')) return false;
        if (eat('}')) return true;
        for (;;) {
            std::string key; if (!readString(key) || key.empty() || !eat(':')) return false;
            const std::string full = prefix.empty() ? key : prefix + "." + key;
            space(); if (i_ >= s_.size()) return false;
            const char c = s_[i_];
            if (c == '{') { if (!readObject(full, out, depth + 1)) return false; }
            else {
                JsonValue v;
                if (c == '"') { v.kind = JsonValue::String; if (!readString(v.text)) return false; }
                else if (s_.substr(i_, 4) == "true") { v.kind = JsonValue::Bool; v.number = 1; i_ += 4; }
                else if (s_.substr(i_, 5) == "false") { v.kind = JsonValue::Bool; v.number = 0; i_ += 5; }
                else if (s_.substr(i_, 4) == "null") { v.kind = JsonValue::Null; i_ += 4; }
                else {
                    const size_t start = i_;
                    while (i_ < s_.size() && (std::isdigit(static_cast<unsigned char>(s_[i_])) || s_[i_] == '-' || s_[i_] == '+' || s_[i_] == '.' || s_[i_] == 'e' || s_[i_] == 'E')) ++i_;
                    if (start == i_) return false;
                    const std::string number(s_.substr(start, i_ - start));
                    char* end = nullptr; v.number = std::strtod(number.c_str(), &end);
                    if (!end || *end || !std::isfinite(v.number)) return false;
                    v.kind = JsonValue::Number;
                }
                out[full] = std::move(v);
            }
            if (eat(',')) continue;
            return eat('}');
        }
    }
};

// ---- settings keys -----------------------------------------------------------------------------------------
template <class T> void assignValue(T& field, double v) {
    if constexpr (std::is_same_v<T, bool>) field = v != 0;
    else if constexpr (std::is_enum_v<T>) field = static_cast<T>(static_cast<std::underlying_type_t<T>>(std::llround(v)));
    else if constexpr (std::is_integral_v<T>) field = static_cast<T>(std::llround(v));
    else field = static_cast<T>(v);
}
template <class T> void emitValue(std::string& o, const T& field) {
    if constexpr (std::is_same_v<T, bool>) o += field ? "true" : "false";
    else if constexpr (std::is_enum_v<T>) o += std::to_string(static_cast<long long>(field));
    else if constexpr (std::is_integral_v<T>) o += std::to_string(field);
    else o += std::format("{}", double(field));
}
template <class Struct> struct Key {
    const char* name;
    void (*emit)(std::string&, const Struct&);
    void (*assign)(Struct&, double);
};
#define OVIORA_KEY(Struct, name, field) Key<Struct>{name, [](std::string& o, const Struct& s) { emitValue(o, s.field); }, [](Struct& s, double v) { assignValue(s.field, v); }}
// The stable names the host uses (rust-motor-sinir.md). Enum values are the engine's persisted IDs.
const Key<S> kSettingsKeys[] = {
    OVIORA_KEY(S, "nr", nr), OVIORA_KEY(S, "sr", sr), OVIORA_KEY(S, "low_latency", lowLatency),
    OVIORA_KEY(S, "nr_runtime", nrRuntime), OVIORA_KEY(S, "nr_temporal", nrTemporal),
    OVIORA_KEY(S, "nr_anti_flicker", nrAntiFlicker), OVIORA_KEY(S, "nr_policy", nrPolicy),
    OVIORA_KEY(S, "nr_reuse", nrReuse), OVIORA_KEY(S, "nr_hold_strength", nrHoldStrength),
    OVIORA_KEY(S, "nr_hold_tolerance", nrHoldTolerance),
    OVIORA_KEY(S, "sr_target", srTarget), OVIORA_KEY(S, "video_sr_quality", videoSrQuality),
    OVIORA_KEY(S, "dlss_sr_model", dlssSrModel), OVIORA_KEY(S, "sr_prescale", srPrescale),
    OVIORA_KEY(S, "sr_output", srOutput), OVIORA_KEY(S, "dual_sr_enabled", dualSrEnabled),
    OVIORA_KEY(S, "dual_sr_target", dualSrTarget), OVIORA_KEY(S, "dual_sr_quality", dualSrQuality),
    OVIORA_KEY(S, "multiplier", multiplier), OVIORA_KEY(S, "frame_generation_backend", frameGenerationBackend),
    OVIORA_KEY(S, "vfg_quality", vfgQuality), OVIORA_KEY(S, "fg_strict_admission", fgStrictAdmission),
    OVIORA_KEY(S, "fg_motion", fgMotion), OVIORA_KEY(S, "sr_motion", srMotion), OVIORA_KEY(S, "nr_motion", nrMotion),
    OVIORA_KEY(S, "fg_motion_refine", fgMotionRefine), OVIORA_KEY(S, "dlssg_lite", dlssgLite),
    OVIORA_KEY(S, "vfg_auto_regulate", vfgAutoRegulate),
    OVIORA_KEY(S, "flow_quality", flow), OVIORA_KEY(S, "optical_flow_backend", opticalFlowBackend),
    OVIORA_KEY(S, "amd_flow_half_resolution", amdFlowHalfResolution), OVIORA_KEY(S, "content_rate", content),
    OVIORA_KEY(S, "audio_sync", audioSync), OVIORA_KEY(S, "audio_offset_ms", audioOffsetMs),
    OVIORA_KEY(S, "force_sdr_preview", forceSdrPreview), OVIORA_KEY(S, "hdr_output_mode", hdrOutputMode),
    OVIORA_KEY(S, "video_hdr.enabled", videoHdr.enabled), OVIORA_KEY(S, "video_hdr.contrast", videoHdr.contrast),
    OVIORA_KEY(S, "video_hdr.saturation", videoHdr.saturation), OVIORA_KEY(S, "video_hdr.middle_gray", videoHdr.middleGray),
    OVIORA_KEY(S, "video_hdr.peak_nits", videoHdr.peakNits),
    OVIORA_KEY(S, "anti_alias.enabled", antiAlias.enabled), OVIORA_KEY(S, "anti_alias.method", antiAlias.method),
    OVIORA_KEY(S, "anti_alias.quality", antiAlias.quality),
    OVIORA_KEY(S, "color.enabled", color.enabled), OVIORA_KEY(S, "color.temperature", color.temperature),
    OVIORA_KEY(S, "color.tint", color.tint), OVIORA_KEY(S, "color.exposure", color.exposure),
    OVIORA_KEY(S, "color.contrast", color.contrast), OVIORA_KEY(S, "color.highlights", color.highlights),
    OVIORA_KEY(S, "color.shadows", color.shadows), OVIORA_KEY(S, "color.whites", color.whites),
    OVIORA_KEY(S, "color.blacks", color.blacks), OVIORA_KEY(S, "color.texture", color.texture),
    OVIORA_KEY(S, "color.clarity", color.clarity), OVIORA_KEY(S, "color.dehaze", color.dehaze),
    OVIORA_KEY(S, "color.vibrance", color.vibrance), OVIORA_KEY(S, "color.saturation", color.saturation),
    OVIORA_KEY(S, "color.black_white", color.blackWhite), OVIORA_KEY(S, "color.lut_strength", color.lutStrength),
};
const Key<P> kPresentationKeys[] = {
    OVIORA_KEY(P, "low_queue", enabled), OVIORA_KEY(P, "display_sync", display), OVIORA_KEY(P, "output_rate", outputRate),
    OVIORA_KEY(P, "custom_fps", customFps), OVIORA_KEY(P, "fullscreen", fullscreen),
    OVIORA_KEY(P, "hdr_fg_compatibility", hdrFgCompatibility), OVIORA_KEY(P, "variable_refresh", variableRefresh),
    OVIORA_KEY(P, "nvidia_low_latency", nvidiaLowLatency),
};
// One Neural Rendering layer (oviora_engine_nr_layers_json / _nr_layer_patch_json)
using NrLayer = engine::NrLayerSettings;
const Key<NrLayer> kNrLayerKeys[] = {
    OVIORA_KEY(NrLayer, "enabled", enabled), OVIORA_KEY(NrLayer, "policy", sizePolicy),
    OVIORA_KEY(NrLayer, "temporal", temporal), OVIORA_KEY(NrLayer, "anti_flicker", antiFlicker),
    OVIORA_KEY(NrLayer, "intensity", model.intensity), OVIORA_KEY(NrLayer, "tone", model.tone),
    OVIORA_KEY(NrLayer, "structure", model.structure), OVIORA_KEY(NrLayer, "skin", model.skin),
    OVIORA_KEY(NrLayer, "style", model.style), OVIORA_KEY(NrLayer, "auto_mask", model.autoMask),
    OVIORA_KEY(NrLayer, "ui_correction", model.uiCorrection), OVIORA_KEY(NrLayer, "performance", model.performance),
    OVIORA_KEY(NrLayer, "total", residual.total), OVIORA_KEY(NrLayer, "darken", residual.darken),
    OVIORA_KEY(NrLayer, "brighten", residual.brighten), OVIORA_KEY(NrLayer, "color", residual.color),
    OVIORA_KEY(NrLayer, "luminance", residual.luminance),
    OVIORA_KEY(NrLayer, "correction.enabled", residual.correction.enabled),
    OVIORA_KEY(NrLayer, "correction.automatic", residual.correction.automatic),
    OVIORA_KEY(NrLayer, "correction.amount", residual.correction.autoAmount),
    OVIORA_KEY(NrLayer, "correction.hue", residual.correction.hue),
    OVIORA_KEY(NrLayer, "correction.chroma", residual.correction.chroma),
    OVIORA_KEY(NrLayer, "correction.neutral", residual.correction.neutral),
    OVIORA_KEY(NrLayer, "correction.color_keep", residual.correction.colorKeep),
    OVIORA_KEY(NrLayer, "correction.luma_keep", residual.correction.lumaKeep),
    OVIORA_KEY(NrLayer, "correction.shadow", residual.correction.shadow),
    OVIORA_KEY(NrLayer, "correction.highlight", residual.correction.highlight),
    OVIORA_KEY(NrLayer, "correction.compression", residual.correction.compression),
    OVIORA_KEY(NrLayer, "correction.stability", residual.correction.stability),
};
#undef OVIORA_KEY

template <class Struct, size_t N> std::string keysJson(const Key<Struct> (&keys)[N], const Struct& s) {
    std::string o = "{";
    for (size_t i = 0; i < N; ++i) { if (i) o += ','; jsonString(o, std::string_view(keys[i].name)); o += ':'; keys[i].emit(o, s); }
    return o + "}";
}
// Applies every key or none: an unknown key or a non-number value rejects the whole patch.
template <class Struct, size_t N> bool patchKeys(const Key<Struct> (&keys)[N], const char* json, Struct& s) {
    if (!json) return false;
    std::map<std::string, JsonValue> values;
    if (!JsonReader(json).object(values)) return false;
    Struct next = s;
    for (const auto& [name, value] : values) {
        if (value.kind != JsonValue::Number && value.kind != JsonValue::Bool) return false;
        const auto it = std::find_if(std::begin(keys), std::end(keys), [&](const Key<Struct>& k) { return name == k.name; });
        if (it == std::end(keys)) return false;
        it->assign(next, value.number);
    }
    s = next;
    return true;
}

// The NR layers of the settings. One layer lives in the flat fields; from two on they are in nrLayers and the flat
// fields mirror the first enabled one (engine::fromChain keeps the same shape).
struct NrStack {
    std::array<NrLayer, engine::kMaxNrInstances> layers{};
    uint32_t count = 1;
    explicit NrStack(const S& s) : count(std::clamp(s.nrLayerCount, 1u, engine::kMaxNrInstances)) {
        for (uint32_t i = 0; i < count; ++i) layers[i] = s.nrLayer(i);
    }
    uint32_t enabledMask() const {
        uint32_t mask = 0;
        for (uint32_t i = 0; i < count; ++i) if (layers[i].enabled) mask |= 1u << i;
        return mask;
    }
    void write(S& s) const {
        const uint32_t mask = enabledMask();
        const auto& lead = layers[mask ? std::countr_zero(mask) : 0];
        s.model = lead.model; s.residual = lead.residual; s.nrRuntime = lead.runtime; s.nrTemporal = lead.temporal;
        s.nrAntiFlicker = lead.antiFlicker; s.lowLatency = lead.lowLatencyPairing; s.nrPolicy = lead.sizePolicy;
        s.nr = mask != 0;
        s.nrLayers = {}; s.nrLayerCount = 0;
        if (count > 1) { s.nrLayerCount = count; std::copy_n(layers.begin(), count, s.nrLayers.begin()); }
    }
};
// The flat keys ("nr", "nr_runtime", ...) onto a stack of layers. `resting`: the layers that ran before "nr" went off.
void flatNrOntoLayers(const S& before, S& next, uint32_t& resting) {
    if (next.nrLayerCount < 2) return;
    NrStack stack(next);
    const uint32_t mask = stack.enabledMask();
    auto& lead = stack.layers[mask ? std::countr_zero(mask) : 0];
    if (next.nrPolicy != before.nrPolicy) lead.sizePolicy = next.nrPolicy;
    if (next.nrTemporal != before.nrTemporal) lead.temporal = next.nrTemporal;
    if (next.nrAntiFlicker != before.nrAntiFlicker) lead.antiFlicker = next.nrAntiFlicker;
    if (mask && !next.nr) resting = mask;
    for (uint32_t i = 0; i < stack.count; ++i) {
        auto& layer = stack.layers[i];
        layer.runtime = next.nrRuntime; layer.lowLatencyPairing = next.lowLatency;
        if (!next.nr) layer.enabled = false;
        else if (!mask) layer.enabled = !resting || (resting >> i & 1u);
    }
    stack.write(next);
    if (next.nr && !mask) resting = 0;
}

// ---- video child window ------------------------------------------------------------------------------------
LRESULT CALLBACK videoProc(HWND h, UINT m, WPARAM w, LPARAM l) {
    // The engine owns these pixels; nobody else may paint them (two writers fight over the swapchain).
    if (m == WM_ERASEBKGND) return 1;
    if (m == WM_PAINT) { ValidateRect(h, nullptr); return 0; }
    // Pointer input belongs to the host window underneath (as in the QML front end).
    if (m == WM_NCHITTEST) return HTTRANSPARENT;
    return DefWindowProcW(h, m, w, l);
}
const wchar_t* videoClass() {
    static const ATOM atom = [] {
        WNDCLASSEXW wc{sizeof(wc)};
        wc.lpfnWndProc = videoProc; wc.hInstance = GetModuleHandleW(nullptr);
        wc.hCursor = LoadCursorW(nullptr, IDC_ARROW); wc.lpszClassName = L"OvioraEngineVideo";
        wc.style = CS_HREDRAW | CS_VREDRAW;
        return RegisterClassExW(&wc);
    }();
    return atom ? L"OvioraEngineVideo" : nullptr;
}

void fillStats(const engine::PlayerSnapshot& s, OvioraEngineStats& o) {
    const uint32_t size = o.struct_size;
    OvioraEngineStats t{};
    t.struct_size = size;
    t.transport = int32_t(s.transport); t.session_id = s.sessionId;
    t.running = s.running; t.failed = s.failed; t.gpu_failed = s.gpuFailed; t.image = s.image; t.remote_play = s.remotePlay;
    t.applying = s.applying; t.audio_available = s.audioAvailable; t.muted = s.muted;
    t.nr_active = s.nrActive; t.sr_active = s.srActive; t.fg_active = s.fgActive; t.video_hdr_active = s.videoHdrActive;
    t.source_hdr = s.sourceHdr; t.remote_link_ready = s.remoteLinkReady; t.remote_recovering = s.remoteRecovering;
    t.volume = s.volume;
    t.source_width = s.sourceWidth; t.source_height = s.sourceHeight; t.source_display_aspect = s.sourceDisplayAspect;
    t.output_width = s.metrics.resolution.output.width; t.output_height = s.metrics.resolution.output.height;
    t.position_s = s.position; t.duration_s = s.duration; t.source_fps = s.fps;
    t.present_fps = s.submissionFps.value_or(0); t.present_low1_fps = s.submissionLow1Fps.value_or(0);
    t.nominal_source_fps = s.nominalSourceFps; t.late_ms = s.lateMs; t.late_p95_ms = s.lateP95Ms;
    t.frames = s.frames; t.generated = s.generated; t.vram_usage_mib = s.vramUsageMiB; t.vram_budget_mib = s.vramBudgetMiB;
    t.remote_state = s.remotePlayState; t.remote_reconnect_attempts = s.remoteReconnectAttempts;
    t.remote_received_fps = s.remoteReceivedFps; t.remote_decoded_fps = s.remoteDecodedFps;
    t.remote_received = s.remoteReceived; t.remote_decoded = s.remoteDecoded; t.remote_dropped = s.remoteIngressDropped;
    t.remote_skipped = s.remotePlaySkipped; t.remote_packet_loss = s.remotePacketLoss; t.remote_mbps = s.remoteMeasuredMbps;
    t.remote_rtt_ms = s.remoteRttMs;
    t.decode_mean_ms = s.remoteStream.decodeMeanMs.value_or(-1); t.decode_p95_ms = s.remoteStream.decodeP95Ms.value_or(-1);
    t.remote_hardware_decode = s.remoteStream.hardwareDecode;
    t.display_vrr = s.displayVrr; t.display_refresh_hz = s.displayFgRefreshHz;
    t.fg_multi_frame_max = uint32_t(std::max(0, s.fgMultiFrameMax)); t.display_fg_suggestion = s.displayFgSuggestion;
    // Only the prefix the caller's struct has room for (older hosts pass a smaller struct_size).
    std::memcpy(&o, &t, std::min<size_t>(size, sizeof(t)));
}

// Task Manager's GPU load: the "GPU Engine" counters summed per adapter and engine type, the busiest one. A thread of its
// own (one reading takes milliseconds), once a second, gone a few seconds after the last question.
class GpuLoad {
    using Clock = std::chrono::steady_clock;
    std::mutex mutex_;
    std::jthread thread_;
    bool running_ = false;
    Clock::time_point asked_{};
    std::optional<double> load_;
    static std::optional<double> read(PDH_HCOUNTER counter, std::vector<std::byte>& buffer) {
        DWORD bytes = 0, count = 0;
        if (PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &bytes, &count, nullptr) != PDH_MORE_DATA) return std::nullopt;
        buffer.resize(bytes);
        auto* items = reinterpret_cast<PDH_FMT_COUNTERVALUE_ITEM_W*>(buffer.data());
        if (PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &bytes, &count, items) != ERROR_SUCCESS) return std::nullopt;
        std::map<std::wstring, double> engines;
        for (DWORD i = 0; i < count; ++i) {
            const auto& v = items[i].FmtValue;
            if (v.CStatus != PDH_CSTATUS_VALID_DATA && v.CStatus != PDH_CSTATUS_NEW_DATA) continue;
            // pid_<n>_luid_0x<high>_0x<low>_phys_<n>_eng_<n>_engtype_<type>
            const std::wstring_view name = items[i].szName ? items[i].szName : L"";
            const auto luid = name.find(L"luid_"), phys = name.find(L"_phys_"), type = name.find(L"engtype_");
            std::wstring key;
            if (luid != name.npos && phys != name.npos && phys > luid) key = name.substr(luid, phys - luid);
            if (type != name.npos) key += name.substr(type);
            engines[key] += v.doubleValue;
        }
        double busiest = 0;
        for (const auto& [key, value] : engines) busiest = std::max(busiest, value);
        return std::clamp(busiest, 0.0, 100.0);
    }
    void run(std::stop_token stop) {
        PDH_HQUERY query = nullptr; PDH_HCOUNTER counter = nullptr;
        const bool ok = PdhOpenQueryW(nullptr, 0, &query) == ERROR_SUCCESS &&
            PdhAddEnglishCounterW(query, L"\\GPU Engine(*)\\Utilization Percentage", 0, &counter) == ERROR_SUCCESS;
        if (ok) PdhCollectQueryData(query);
        std::vector<std::byte> buffer;
        for (;;) {
            for (int i = 0; i < 10 && !stop.stop_requested(); ++i) std::this_thread::sleep_for(std::chrono::milliseconds(100));
            const auto load = ok && !stop.stop_requested() && PdhCollectQueryData(query) == ERROR_SUCCESS ? read(counter, buffer) : std::nullopt;
            std::lock_guard lock(mutex_);
            load_ = load;
            if (stop.stop_requested() || Clock::now() - asked_ > std::chrono::seconds(5)) { load_.reset(); running_ = false; break; }
        }
        if (query) PdhCloseQuery(query);
    }
public:
    std::optional<double> ask() {
        std::jthread done; // joined after the lock is gone: a finished one still needs the lock's owner to leave
        std::lock_guard lock(mutex_);
        asked_ = Clock::now();
        if (!running_) {
            running_ = true;
            done = std::move(thread_);
            thread_ = std::jthread([this](std::stop_token stop) { run(stop); });
        }
        return load_;
    }
};

std::wstring selfExecutable() {
    std::wstring self(32768, L'\0');
    self.resize(GetModuleFileNameW(nullptr, self.data(), DWORD(self.size())));
    return self;
}
} // namespace

struct OvioraEngine {
    HWND parent = nullptr, video = nullptr;
    OvioraEngineCallbacks cb{};
    std::unique_ptr<engine::EngineController> engine;
    std::unique_ptr<ui::PlayerUiFacade> facade;
    std::mutex facadeMutex;              // PlayerUiFacade is single-threaded; also guards presentation/presetsLoaded
    P presentation;
    bool presetsLoaded = false;
#ifdef OVIORA_ENABLE_REMOTEPLAY
    std::mutex feedMutex;
    std::shared_ptr<remoteplay::ExternalFeed> feed;
#endif
    // Notifier thread: turns snapshot changes and finished region copies into callbacks.
    std::thread notifier;
    std::mutex notifyMutex;
    std::condition_variable notifyWake;
    bool stopping = false, subtitleReady = false, backdropReady = false;
    std::atomic<bool> backdropOn{false};
    std::chrono::milliseconds interval{250};

    void notifyLoop();
    GpuLoad gpuLoad;
    uint32_t restingNrLayers = 0;        // guarded by facadeMutex, see flatNrOntoLayers
    bool ensurePresets() {
        if (presetsLoaded) return true;
        presetsLoaded = true;
        return facade->importLegacyStores();
    }
};

void OvioraEngine::notifyLoop() {
    uint64_t lastSession = ~0ull, lastPosterSession = ~0ull; int lastTransport = -1; bool lastFailed = false, wasRunning = false;
    std::wstring lastStatus, lastSaved; uint32_t lastPosterW = 0, lastPosterH = 0;
    auto nextStats = std::chrono::steady_clock::now();
    const auto deliver = [this](void (*fn)(void*, const OvioraEngineRegionSample*), const engine::SubtitleSample& s) {
        if (!fn) return;
        OvioraEngineRegionSample r{s.serial, s.frameWidth, s.frameHeight, s.x, s.y, s.width, s.height, s.format,
                                   s.bytesPerPixel, s.capturedMs, s.pixels.data(), s.pixels.size()};
        fn(cb.user, &r);
    };
    for (;;) {
        bool subtitle = false, backdrop = false;
        {
            std::unique_lock lock(notifyMutex);
            notifyWake.wait_until(lock, nextStats, [&] { return stopping || subtitleReady || backdropReady; });
            if (stopping) return;
            subtitle = std::exchange(subtitleReady, false);
            backdrop = std::exchange(backdropReady, false);
        }
        try {
            engine::SubtitleSample sample;
            if (subtitle && engine->takeSubtitleSample(sample)) deliver(cb.on_subtitle_sample, sample);
            // At once, like the subtitles: with the statistics' interval the menu's ground moved in jumps
            if (backdrop && backdropOn.load() && engine->takeBackdropSample(sample)) deliver(cb.on_backdrop_sample, sample);
            if (std::chrono::steady_clock::now() < nextStats) continue;
            nextStats = std::chrono::steady_clock::now() + interval;
            const auto s = engine->snapshot();
            if (s.sessionId != lastSession || int(s.transport) != lastTransport || s.failed != lastFailed || s.status != lastStatus) {
                lastSession = s.sessionId; lastTransport = int(s.transport); lastFailed = s.failed; lastStatus = s.status;
                if (cb.on_state) cb.on_state(cb.user, s.sessionId, int32_t(s.transport), s.failed, utf8(s.status).c_str());
            }
            if (s.savedFramePath != lastSaved) {
                lastSaved = s.savedFramePath;
                if (!lastSaved.empty() && cb.on_frame_saved) cb.on_frame_saved(cb.user, utf8(lastSaved).c_str());
            }
            if (s.sessionId != lastPosterSession || s.posterWidth != lastPosterW || s.posterHeight != lastPosterH) {
                lastPosterSession = s.sessionId; lastPosterW = s.posterWidth; lastPosterH = s.posterHeight;
                if (cb.on_poster && (s.posterWidth || s.sessionId))
                    cb.on_poster(cb.user, s.sessionId, s.posterRgba.empty() ? nullptr : s.posterRgba.data(), s.posterWidth, s.posterHeight);
            }
            if (cb.on_stats && (s.running || wasRunning)) {
                OvioraEngineStats stats{}; stats.struct_size = sizeof(stats);
                fillStats(s, stats);
                cb.on_stats(cb.user, &stats);
            }
            wasRunning = s.running;
        } catch (...) {
            log::error("engine-c", "notifier: exception while building callbacks (skipped)");
        }
    }
}

#define OVIORA_GUARD_BEGIN try {
#define OVIORA_GUARD_END } catch (...) { return OVIORA_ENGINE_E_INTERNAL; }

extern "C" {

uint32_t oviora_engine_abi_version(void) { return OVIORA_ENGINE_ABI_VERSION; }

int32_t oviora_engine_global_init(const OvioraEngineGlobalInit* init) {
    OVIORA_GUARD_BEGIN
    if (!init || init->struct_size < sizeof(uint32_t)) return OVIORA_ENGINE_E_INVALID_ARG;
    static std::once_flag once;
    std::call_once(once, [] {
        if (!Logger::instance().startAsync()) log::warn("log", "asynchronous output unavailable; using synchronous logging");
        Logger::instance().setRotation(16ull << 20, 64ull << 20);
        const auto self = selfExecutable();
        pipeline::amdhip::setPreflightExecutable(self);
        engine::setFgCompatibilityProbeExecutable(self);
    });
    Logger::instance().setConsoleEnabled(init->console_log != 0);
    std::wstring dumpDir = wide(init->crash_dump_dir_utf8);
    if (init->log_path_utf8 && *init->log_path_utf8) {
        const std::filesystem::path logPath = wide(init->log_path_utf8);
        // Another copy may hold the log (the old one still closing after an update): a file of our own then, or
        // none. The engine never stays down because of its log.
        if (!Logger::instance().openFile(logPath.wstring(), true)) {
            const auto own = logPath.parent_path()
                / std::format(L"{}-{}{}", logPath.stem().wstring(), GetCurrentProcessId(), logPath.extension().wstring());
            if (!Logger::instance().openFile(own.wstring(), true)) log::warn("log", "log file unavailable; continuing without one");
        }
        if (dumpDir.empty()) dumpDir = logPath.parent_path().wstring();
    }
    if (!dumpDir.empty()) engine::EngineWatchdog::setDumpDirectory(dumpDir);
    log::info("engine-c", std::format("engine C ABI v{} initialized", OVIORA_ENGINE_ABI_VERSION));
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_child_main(void) {
    try {
        int count = 0;
        LPWSTR* args = CommandLineToArgvW(GetCommandLineW(), &count);
        if (!args) return -1;
        int32_t code = -1;
        if (count >= 2 && std::wstring_view(args[1]) == L"--amd-hip-preflight") code = pipeline::amdhip::preflightMain(count, args);
        else if (count >= 3 && std::wstring_view(args[1]) == L"--fg-compat-probe")
            code = engine::runFgCompatibilityProbe(reinterpret_cast<HANDLE>(static_cast<uintptr_t>(_wcstoui64(args[2], nullptr, 10))));
        LocalFree(args);
        return code;
    } catch (...) { return 2; }
}

OvioraEngine* oviora_engine_create(const OvioraEngineCreateInfo* info) {
    if (!info || info->struct_size < sizeof(OvioraEngineCreateInfo) || !info->parent_hwnd || !IsWindow(static_cast<HWND>(info->parent_hwnd)))
        return nullptr;
    std::unique_ptr<OvioraEngine> e;
    try {
        e = std::make_unique<OvioraEngine>();
        e->parent = static_cast<HWND>(info->parent_hwnd);
        if (info->callbacks.struct_size >= sizeof(OvioraEngineCallbacks)) e->cb = info->callbacks;
        e->interval = std::chrono::milliseconds(info->stats_interval_ms ? std::clamp(info->stats_interval_ms, 16u, 5000u) : 250u);
        const auto cls = videoClass();
        if (!cls) { log::error("engine-c", std::format("RegisterClassExW failed err={}", GetLastError())); return nullptr; }
        // A child of a real parent can be created directly (the QML app had no parent yet at creation time).
        e->video = CreateWindowExW(WS_EX_NOPARENTNOTIFY, cls, L"", WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                                   info->x, info->y, std::max(1, info->width), std::max(1, info->height),
                                   e->parent, nullptr, GetModuleHandleW(nullptr), nullptr);
        if (!e->video) { log::error("engine-c", std::format("CreateWindowExW failed err={}", GetLastError())); return nullptr; }
        e->engine = std::make_unique<engine::EngineController>();
        e->facade = std::make_unique<ui::PlayerUiFacade>(*e->engine, std::filesystem::path(wide(info->data_dir_utf8)));
        e->engine->subtitleReadyNotify([raw = e.get()] {
            { std::lock_guard lock(raw->notifyMutex); raw->subtitleReady = true; }
            raw->notifyWake.notify_one();
        });
        e->engine->backdropReadyNotify([raw = e.get()] {
            { std::lock_guard lock(raw->notifyMutex); raw->backdropReady = true; }
            raw->notifyWake.notify_one();
        });
        e->notifier = std::thread([raw = e.get()] { raw->notifyLoop(); });
        RECT client{}; GetClientRect(e->video, &client);
        log::info("engine-c", std::format("engine created video window {}x{}", client.right, client.bottom));
        return e.release();
    } catch (...) {
        log::error("engine-c", "create failed (exception)");
        if (e) {
            if (e->notifier.joinable()) { { std::lock_guard lock(e->notifyMutex); e->stopping = true; } e->notifyWake.notify_one(); e->notifier.join(); }
            e->facade.reset(); e->engine.reset();
            if (e->video) DestroyWindow(e->video);
        }
        return nullptr;
    }
}

void oviora_engine_destroy(OvioraEngine* e) {
    if (!e) return;
    try {
        if (e->notifier.joinable()) {
            { std::lock_guard lock(e->notifyMutex); e->stopping = true; }
            e->notifyWake.notify_one();
            e->notifier.join();
        }
        if (e->engine) { e->engine->subtitleReadyNotify({}); e->engine->backdropReadyNotify({}); e->engine->stop(); }
        e->facade.reset();
        // Joins the owner thread (bounded: a driver-stuck thread ends the process, see ~EngineController).
        e->engine.reset();
#ifdef OVIORA_ENABLE_REMOTEPLAY
        { std::lock_guard lock(e->feedMutex); e->feed.reset(); }
#endif
        if (e->video && IsWindow(e->video)) DestroyWindow(e->video);
        log::info("engine-c", "engine destroyed");
    } catch (...) {}
    delete e;
}

void* oviora_engine_video_hwnd(OvioraEngine* e) { return e ? e->video : nullptr; }

int32_t oviora_engine_set_bounds(OvioraEngine* e, int32_t x, int32_t y, int32_t width, int32_t height) {
    OVIORA_GUARD_BEGIN
    if (!e || width < 1 || height < 1) return OVIORA_ENGINE_E_INVALID_ARG;
    // Only a changed rect reaches the window manager: the presenter treats a resize as real work.
    RECT r{}; GetWindowRect(e->video, &r); MapWindowPoints(HWND_DESKTOP, e->parent, reinterpret_cast<POINT*>(&r), 2);
    if (r.left == x && r.top == y && r.right - r.left == width && r.bottom - r.top == height) return OVIORA_ENGINE_OK;
    return SetWindowPos(e->video, HWND_TOP, x, y, width, height, SWP_NOACTIVATE) ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_INTERNAL;
    OVIORA_GUARD_END
}

int32_t oviora_engine_set_visible(OvioraEngine* e, int32_t visible) {
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    ShowWindow(e->video, visible ? SW_SHOWNA : SW_HIDE);
    return OVIORA_ENGINE_OK;
}

int32_t oviora_engine_set_fullscreen(OvioraEngine* e, int32_t fullscreen) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    e->presentation.fullscreen = fullscreen != 0;
    e->engine->requestPresentation(e->presentation);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_set_window_hint(OvioraEngine* e, int32_t hint, uint64_t value) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    const wchar_t* name = nullptr;
    switch (hint) {
    case OVIORA_ENGINE_HINT_INTERACTIVE_MOVE: name = L"Oviora.InteractiveMove"; break;
    case OVIORA_ENGINE_HINT_DPI_TRANSITION: name = L"Oviora.DpiTransition"; break;
    case OVIORA_ENGINE_HINT_RESIZE_DEFER_UNTIL: name = L"Oviora.ResizeDeferUntil"; break;
    case OVIORA_ENGINE_HINT_FILM_PIXEL_ROUNDING: name = engine::kFilmPixelRoundingProperty; break;
    default: return OVIORA_ENGINE_E_INVALID_ARG;
    }
    if (value) return SetPropW(e->video, name, reinterpret_cast<HANDLE>(static_cast<uintptr_t>(value))) ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_INTERNAL;
    RemovePropW(e->video, name);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_set_fullscreen_memory_protection(OvioraEngine* e, int32_t enabled) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    e->engine->setFullscreenMemoryProtection(enabled != 0);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_presentation_patch_json(OvioraEngine* e, const char* json) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    auto next = e->presentation;
    if (!patchKeys(kPresentationKeys, json, next)) return OVIORA_ENGINE_E_INVALID_ARG;
    if (!next.valid()) return OVIORA_ENGINE_E_REJECTED;
    e->presentation = next;
    e->engine->requestPresentation(next);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_presentation_get_json(OvioraEngine* e, char* buffer, size_t capacity, size_t* needed) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    P p; { std::lock_guard lock(e->facadeMutex); p = e->presentation; }
    return copyOut(keysJson(kPresentationKeys, p), buffer, capacity, needed);
    OVIORA_GUARD_END
}

int32_t oviora_engine_open_file(OvioraEngine* e, const char* path) {
    OVIORA_GUARD_BEGIN
    if (!e || !path || !*path) return OVIORA_ENGINE_E_INVALID_ARG;
    const auto w = wide(path);
    if (w.empty()) return OVIORA_ENGINE_E_INVALID_ARG;
#ifdef OVIORA_ENABLE_REMOTEPLAY
    { std::lock_guard lock(e->feedMutex); e->feed.reset(); }
#endif
    // The same call the QML bridge makes for files, images and network URLs (Playback.cpp).
    e->engine->openTestFile(e->video, w);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_open_stream(OvioraEngine* e, const OvioraEngineStreamDesc* desc) {
    OVIORA_GUARD_BEGIN
    if (!e || !desc || desc->struct_size < sizeof(OvioraEngineStreamDesc)) return OVIORA_ENGINE_E_INVALID_ARG;
#ifdef OVIORA_ENABLE_REMOTEPLAY
    if (desc->codec < OVIORA_ENGINE_CODEC_H264 || desc->codec > OVIORA_ENGINE_CODEC_H265_HDR ||
        desc->decode < OVIORA_ENGINE_DECODE_AUTO || desc->decode > OVIORA_ENGINE_DECODE_HARDWARE) return OVIORA_ENGINE_E_INVALID_ARG;
    source::RemotePlayConnectDesc d;
    d.request.video.width = desc->width; d.request.video.height = desc->height;
    d.request.video.fps = desc->fps; d.request.video.bitrateKbps = desc->bitrate_kbps;
    d.request.video.codec = static_cast<remoteplay::Codec>(desc->codec);
    if (d.request.video.validate()) return OVIORA_ENGINE_E_INVALID_ARG;
    // The host's session owns the controller, PIN, microphone and rest mode; the engine only shows the stream.
    d.request.viewOnly = true;
    d.decodeMode = static_cast<source::RemotePlayConnectDesc::DecodeMode>(desc->decode);
    d.smoothing = desc->smoothing != 0;
    d.highQualitySampling = desc->high_quality_sampling != 0;
    auto feed = std::make_shared<remoteplay::ExternalFeed>();
    feed->setIdrRequest([cb = e->cb] { if (cb.on_stream_idr_request) cb.on_stream_idr_request(cb.user); });
    d.external = feed;
    { std::lock_guard lock(e->feedMutex); e->feed = feed; }
    engine::PlayerOptions options;
    { std::lock_guard lock(e->facadeMutex); options = engine::PlayerOptions::from(e->facade->pendingSettings()); }
    e->engine->openRemotePlay(e->video, std::move(d), options);
    log::info("engine-c", std::format("external stream opened {}x{}@{} codec={} decode={}", desc->width, desc->height, desc->fps, desc->codec, desc->decode));
    return OVIORA_ENGINE_OK;
#else
    return OVIORA_ENGINE_E_UNSUPPORTED;
#endif
    OVIORA_GUARD_END
}

int32_t oviora_engine_close(OvioraEngine* e) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
#ifdef OVIORA_ENABLE_REMOTEPLAY
    { std::lock_guard lock(e->feedMutex); e->feed.reset(); }
#endif
    e->engine->stop();
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

#ifdef OVIORA_ENABLE_REMOTEPLAY
namespace {
std::shared_ptr<remoteplay::ExternalFeed> feedOf(OvioraEngine* e) { std::lock_guard lock(e->feedMutex); return e->feed; }
int32_t pushResult(remoteplay::ExternalFeed::Push r) {
    switch (r) {
    case remoteplay::ExternalFeed::Push::Accepted: return OVIORA_ENGINE_OK;
    case remoteplay::ExternalFeed::Push::NotAttached: return OVIORA_ENGINE_E_NOT_READY;
    default: return OVIORA_ENGINE_E_REJECTED;
    }
}
}
#endif

int32_t oviora_engine_stream_push_video(OvioraEngine* e, const uint8_t* data, size_t size, int32_t kind, uint32_t width,
                                        uint32_t height, int32_t frames_lost, uint32_t flags, uint16_t wire_frame_index) {
    OVIORA_GUARD_BEGIN
    if (!e || !data || !size || (kind != OVIORA_ENGINE_SAMPLE_CODEC_CONFIG && kind != OVIORA_ENGINE_SAMPLE_ACCESS_UNIT)) return OVIORA_ENGINE_E_INVALID_ARG;
#ifdef OVIORA_ENABLE_REMOTEPLAY
    const auto feed = feedOf(e);
    if (!feed) return OVIORA_ENGINE_E_STATE;
    return pushResult(feed->video(kind == OVIORA_ENGINE_SAMPLE_ACCESS_UNIT ? remoteplay::SampleKind::AccessUnit : remoteplay::SampleKind::CodecConfig,
        {data, size}, width, height, frames_lost, (flags & OVIORA_ENGINE_VIDEO_REFERENCE_RECOVERED) != 0,
        (flags & OVIORA_ENGINE_VIDEO_WIRE_INDEX_VALID) ? std::optional<uint16_t>(wire_frame_index) : std::nullopt));
#else
    (void)width; (void)height; (void)frames_lost; (void)flags; (void)wire_frame_index;
    return OVIORA_ENGINE_E_UNSUPPORTED;
#endif
    OVIORA_GUARD_END
}

int32_t oviora_engine_stream_push_audio(OvioraEngine* e, const int16_t* pcm, size_t frames, uint32_t channels, uint32_t rate, uint32_t flags) {
    OVIORA_GUARD_BEGIN
    if (!e || !pcm || !frames) return OVIORA_ENGINE_E_INVALID_ARG;
#ifdef OVIORA_ENABLE_REMOTEPLAY
    const auto feed = feedOf(e);
    if (!feed) return OVIORA_ENGINE_E_STATE;
    return pushResult(feed->audio(pcm, frames, channels, rate, (flags & OVIORA_ENGINE_AUDIO_DISCONTINUITY) != 0));
#else
    (void)channels; (void)rate; (void)flags;
    return OVIORA_ENGINE_E_UNSUPPORTED;
#endif
    OVIORA_GUARD_END
}

int32_t oviora_engine_stream_connected(OvioraEngine* e) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
#ifdef OVIORA_ENABLE_REMOTEPLAY
    const auto feed = feedOf(e);
    if (!feed) return OVIORA_ENGINE_E_STATE;
    feed->connected();
    return OVIORA_ENGINE_OK;
#else
    return OVIORA_ENGINE_E_UNSUPPORTED;
#endif
    OVIORA_GUARD_END
}

int32_t oviora_engine_stream_failed(OvioraEngine* e, int32_t code) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
#ifdef OVIORA_ENABLE_REMOTEPLAY
    const auto feed = feedOf(e);
    if (!feed) return OVIORA_ENGINE_E_STATE;
    feed->failed(code);
    return OVIORA_ENGINE_OK;
#else
    (void)code;
    return OVIORA_ENGINE_E_UNSUPPORTED;
#endif
    OVIORA_GUARD_END
}

int32_t oviora_engine_stream_set_link(OvioraEngine* e, const OvioraEngineLink* link) {
    OVIORA_GUARD_BEGIN
    if (!e || !link || link->struct_size < sizeof(OvioraEngineLink)) return OVIORA_ENGINE_E_INVALID_ARG;
#ifdef OVIORA_ENABLE_REMOTEPLAY
    const auto feed = feedOf(e);
    if (!feed) return OVIORA_ENGINE_E_STATE;
    feed->link({link->ready != 0, std::clamp(link->packet_loss, 0.0, 1.0), link->measured_mbps, link->rtt_ms, link->microphone_on != 0});
    return OVIORA_ENGINE_OK;
#else
    return OVIORA_ENGINE_E_UNSUPPORTED;
#endif
    OVIORA_GUARD_END
}

int32_t oviora_engine_pause(OvioraEngine* e, int32_t paused) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    e->engine->pause(paused != 0);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_seek(OvioraEngine* e, double seconds) {
    OVIORA_GUARD_BEGIN
    if (!e || !std::isfinite(seconds) || seconds < 0) return OVIORA_ENGINE_E_INVALID_ARG;
    e->engine->seek(seconds);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_set_volume(OvioraEngine* e, float gain, int32_t muted) {
    OVIORA_GUARD_BEGIN
    if (!e || !std::isfinite(gain)) return OVIORA_ENGINE_E_INVALID_ARG;
    e->engine->setVolume(gain, muted != 0);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_select_audio_track(OvioraEngine* e, uint64_t session_id, int32_t stream_index) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    return e->engine->selectAudioTrack(session_id, stream_index) ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_REJECTED;
    OVIORA_GUARD_END
}

int32_t oviora_engine_set_view(OvioraEngine* e, const OvioraEngineView* view) {
    OVIORA_GUARD_BEGIN
    if (!e || !view || view->struct_size < sizeof(OvioraEngineView)) return OVIORA_ENGINE_E_INVALID_ARG;
    auto v = e->engine->previewView();
    v.zoom = view->zoom; v.centerX = view->center_x; v.centerY = view->center_y; v.mode = view->mode; v.displayAspect = view->display_aspect;
    if (!std::isfinite(v.zoom) || !std::isfinite(v.centerX) || !std::isfinite(v.centerY) || v.mode < 0 || v.mode > 6 ||
        !std::isfinite(v.displayAspect) || v.displayAspect < 0) return OVIORA_ENGINE_E_INVALID_ARG;
    e->engine->previewView(v);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_get_view(OvioraEngine* e, OvioraEngineView* view) {
    OVIORA_GUARD_BEGIN
    if (!e || !view || view->struct_size < sizeof(OvioraEngineView)) return OVIORA_ENGINE_E_INVALID_ARG;
    const auto v = e->engine->previewView();
    view->zoom = v.zoom; view->center_x = v.centerX; view->center_y = v.centerY; view->mode = v.mode; view->display_aspect = v.displayAspect;
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_rotate_clockwise(OvioraEngine* e, uint64_t session_id) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    return e->engine->rotatePreviewClockwise(session_id) ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_STATE;
    OVIORA_GUARD_END
}

int32_t oviora_engine_set_comparison(OvioraEngine* e, int32_t mode, int32_t base, float split) {
    OVIORA_GUARD_BEGIN
    if (!e || mode < 0 || !std::isfinite(split)) return OVIORA_ENGINE_E_INVALID_ARG;
    e->engine->comparison(mode, base != 0, split);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_settings_patch_json(OvioraEngine* e, const char* json) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    auto next = e->facade->pendingSettings();
    if (!patchKeys(kSettingsKeys, json, next)) return OVIORA_ENGINE_E_INVALID_ARG;
    flatNrOntoLayers(e->facade->pendingSettings(), next, e->restingNrLayers);
    if (!next.validate().empty()) return OVIORA_ENGINE_E_REJECTED;
    // List mode: the runtime order follows the chain the settings describe (as QmlPlayerBridge::applyList).
    return e->facade->applySettings(next) ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_REJECTED;
    OVIORA_GUARD_END
}

int32_t oviora_engine_settings_get_json(OvioraEngine* e, int32_t which, char* buffer, size_t capacity, size_t* needed) {
    OVIORA_GUARD_BEGIN
    if (!e || which < OVIORA_ENGINE_SETTINGS_PENDING || which > OVIORA_ENGINE_SETTINGS_APPLIED) return OVIORA_ENGINE_E_INVALID_ARG;
    S s;
    if (which == OVIORA_ENGINE_SETTINGS_PENDING) {
        std::lock_guard lock(e->facadeMutex);
        (void)e->facade->poll(); // a refusal that came after the request takes the choice back
        s = e->facade->pendingSettings();
    }
    else { const auto snap = e->engine->snapshot(); s = which == OVIORA_ENGINE_SETTINGS_DESIRED ? snap.desired : snap.applied; }
    return copyOut(keysJson(kSettingsKeys, s), buffer, capacity, needed);
    OVIORA_GUARD_END
}

int32_t oviora_engine_nr_layers_json(OvioraEngine* e, char* buffer, size_t capacity, size_t* needed) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    const NrStack stack(e->facade->pendingSettings());
    std::string o = "[";
    for (uint32_t i = 0; i < stack.count; ++i) { if (i) o += ','; o += keysJson(kNrLayerKeys, stack.layers[i]); }
    return copyOut(o + "]", buffer, capacity, needed);
    OVIORA_GUARD_END
}

int32_t oviora_engine_nr_layer_patch_json(OvioraEngine* e, uint32_t layer, const char* json) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    auto next = e->facade->pendingSettings();
    NrStack stack(next);
    if (layer >= stack.count || !patchKeys(kNrLayerKeys, json, stack.layers[layer])) return OVIORA_ENGINE_E_INVALID_ARG;
    stack.write(next);
    if (!next.validate().empty()) return OVIORA_ENGINE_E_REJECTED;
    return e->facade->applySettings(next) ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_REJECTED;
    OVIORA_GUARD_END
}

int32_t oviora_engine_nr_layer_action(OvioraEngine* e, uint32_t layer, int32_t action) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    auto next = e->facade->pendingSettings();
    NrStack stack(next);
    if (layer >= stack.count) return OVIORA_ENGINE_E_INVALID_ARG;
    auto& at = stack.layers[layer];
    // The runtime, the NR/SR order and on/off are not a layer's own look
    const auto plain = [](const NrLayer& from) {
        NrLayer n; n.runtime = from.runtime; n.lowLatencyPairing = from.lowLatencyPairing; n.enabled = from.enabled; return n;
    };
    switch (action) {
    case OVIORA_ENGINE_NR_LAYER_ADD:
    case OVIORA_ENGINE_NR_LAYER_COPY: {
        if (stack.count >= engine::kMaxNrInstances) return OVIORA_ENGINE_E_REJECTED;
        auto added = action == OVIORA_ENGINE_NR_LAYER_COPY ? at : plain(at);
        if (action == OVIORA_ENGINE_NR_LAYER_ADD) added.enabled = next.nr;
        const uint32_t to = action == OVIORA_ENGINE_NR_LAYER_COPY ? layer + 1 : stack.count;
        std::copy_backward(stack.layers.begin() + to, stack.layers.begin() + stack.count, stack.layers.begin() + stack.count + 1);
        stack.layers[to] = added; ++stack.count;
        break; }
    case OVIORA_ENGINE_NR_LAYER_REMOVE:
        if (stack.count < 2) return OVIORA_ENGINE_E_REJECTED;
        std::copy(stack.layers.begin() + layer + 1, stack.layers.begin() + stack.count, stack.layers.begin() + layer);
        --stack.count;
        break;
    case OVIORA_ENGINE_NR_LAYER_RESET: at = plain(at); break;
    case OVIORA_ENGINE_NR_LAYER_AUTO_VALUES: at.residual.correction.useAutomaticValues(at.model.style); break;
    case OVIORA_ENGINE_NR_LAYER_CLEAR: {
        const bool on = next.nr;
        stack.layers[0] = plain(stack.layers[0]); stack.layers[0].enabled = on; stack.count = 1;
        break; }
    default: return OVIORA_ENGINE_E_INVALID_ARG;
    }
    e->restingNrLayers = 0; // its bits are the old places
    stack.write(next);
    if (!next.validate().empty()) return OVIORA_ENGINE_E_REJECTED;
    return e->facade->applySettings(next) ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_REJECTED;
    OVIORA_GUARD_END
}

int32_t oviora_engine_session_load(OvioraEngine* e) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    auto session = engine::ChainSession::initial(e->facade->pendingSettings());
    if (!e->facade->loadChainSession(session)) return OVIORA_ENGINE_E_REJECTED;
    // The node editor is retired in the product: a node-mode session opens in list mode (QmlPlayerBridge).
    session.active = engine::ChainMode::List;
    auto settings = e->facade->pendingSettings();
    const auto& configuration = session.configurations[size_t(session.active)];
    configuration.apply(settings);
    if (!settings.validate().empty()) return OVIORA_ENGINE_E_REJECTED;
    // As every later patch: without an order of its own, or the first change would rebuild the graph once more
    if (!e->facade->applySettings(settings)) return OVIORA_ENGINE_E_REJECTED;
    // The preset marked as default wins over the last session (QmlPlayerBridge)
    if (e->ensurePresets())
        if (const auto preset = e->facade->presets().defaultIndex()) (void)e->facade->applyPreset(*preset);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_session_save(OvioraEngine* e) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    const auto settings = e->facade->pendingSettings();
    auto session = engine::ChainSession::initial(settings);
    // Keep a stored node configuration; the list configuration is what the host edits.
    (void)e->facade->loadChainSession(session);
    session.active = engine::ChainMode::List;
    session.configurations[size_t(engine::ChainMode::List)] = engine::ChainConfiguration::capture(engine::toChain(settings), settings);
    session.initialized[size_t(engine::ChainMode::List)] = true;
    return e->facade->saveChainSession(session) ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_REJECTED;
    OVIORA_GUARD_END
}

int32_t oviora_engine_presets_json(OvioraEngine* e, char* buffer, size_t capacity, size_t* needed) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    e->ensurePresets();
    const auto& lib = e->facade->presets();
    const auto def = lib.defaultIndex();
    // The one the settings are at now (QmlPlayerBridge::currentPresetName)
    const auto chain = engine::toChain(e->facade->pendingSettings());
    std::string o = "[";
    for (size_t i = 0; i < lib.entries().size(); ++i) {
        const auto& p = lib.entries()[i];
        if (i) o += ',';
        o += std::format("{{\"index\":{},\"name\":", i); jsonString(o, p.name);
        o += ",\"note\":"; jsonString(o, p.note);
        o += std::format(",\"kind\":\"{}\",\"builtin\":{},\"contents\":{},\"default\":{},\"current\":{}}}",
                         p.kind == engine::ChainMode::List ? "list" : "node", p.builtin, p.contents, def && *def == i,
                         p.kind == engine::ChainMode::List && p.chain == chain);
    }
    return copyOut(o + "]", buffer, capacity, needed);
    OVIORA_GUARD_END
}

int32_t oviora_engine_preset_apply(OvioraEngine* e, uint32_t index) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    e->ensurePresets();
    return e->facade->applyPreset(index) ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_REJECTED;
    OVIORA_GUARD_END
}

int32_t oviora_engine_preset_save(OvioraEngine* e, const char* name, const char* note, uint32_t contents, int32_t replace) {
    OVIORA_GUARD_BEGIN
    if (!e || !name || !*name || !contents || (contents & ~engine::kPresetAllContent)) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    e->ensurePresets();
    const auto s = e->facade->pendingSettings();
    // What a list preset carries (QmlPlayerBridge saves the same parts from the pending settings).
    engine::PresetEntry entry;
    entry.name = wide(name); entry.note = wide(note);
    if (entry.name.empty()) return OVIORA_ENGINE_E_INVALID_ARG;
    entry.kind = engine::ChainMode::List; entry.contents = contents;
    entry.chain = engine::toChain(s); entry.color = s.color;
    entry.fg = {std::max(1u, s.multiplier), s.frameGenerationBackend, s.vfgQuality};
    entry.audioSync = s.audioSync; entry.audioOffsetMs = s.audioOffsetMs;
    entry.flow = engine::PresetFlowSettings::capture(s);
    if (!e->facade->savePreset(entry, replace != 0)) return OVIORA_ENGINE_E_REJECTED;
    return e->facade->presets().save() ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_REJECTED;
    OVIORA_GUARD_END
}

int32_t oviora_engine_preset_erase(OvioraEngine* e, uint32_t index) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    e->ensurePresets();
    auto& lib = e->facade->presets();
    return lib.erase(index) && lib.save() ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_REJECTED;
    OVIORA_GUARD_END
}

int32_t oviora_engine_preset_import(OvioraEngine* e, const char* path) {
    OVIORA_GUARD_BEGIN
    if (!e || !path || !*path) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    e->ensurePresets();
    std::wstring name;
    return e->facade->presets().importFile(wide(path), name) ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_REJECTED;
    OVIORA_GUARD_END
}

int32_t oviora_engine_preset_export(OvioraEngine* e, uint32_t index, const char* path) {
    OVIORA_GUARD_BEGIN
    if (!e || !path || !*path) return OVIORA_ENGINE_E_INVALID_ARG;
    std::lock_guard lock(e->facadeMutex);
    e->ensurePresets();
    return e->facade->presets().exportEntry(index, wide(path)) ? OVIORA_ENGINE_OK : OVIORA_ENGINE_E_REJECTED;
    OVIORA_GUARD_END
}

int32_t oviora_engine_get_stats(OvioraEngine* e, OvioraEngineStats* stats) {
    OVIORA_GUARD_BEGIN
    if (!e || !stats || stats->struct_size < offsetof(OvioraEngineStats, running)) return OVIORA_ENGINE_E_INVALID_ARG;
    fillStats(e->engine->snapshot(), *stats);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_snapshot_json(OvioraEngine* e, char* buffer, size_t capacity, size_t* needed) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    const auto s = e->engine->snapshot();
    std::string o = "{";
    const auto text = [&](const char* key, const std::wstring& value) { jsonString(o, std::string_view(key)); o += ':'; jsonString(o, value); o += ','; };
    text("status", s.status); text("presentation_status", s.presentationStatus); text("backend_warning", s.backendWarning);
    text("source_notice", s.sourceNotice); text("color_status", s.colorStatus); text("video_hdr_status", s.videoHdrStatus);
    text("nr_auto_status", s.nrAutoStatus); text("remote_recovery_message", s.remoteRecoveryMessage);
    text("saved_frame_path", s.savedFramePath); text("vram_injected", s.vramInjected);
    o += std::format("\"applying\":{},", s.applying);
    o += std::format("\"vram_fullscreen_unsafe\":{},\"vram_runaway_mib\":{},\"presentation_provider_owned\":{},",
                     s.vramFullscreenUnsafe, s.vramRunawayMiB, s.presentationProviderOwned);
    o += "\"nr_reuse_unavailable\":"; jsonString(o, s.nrReuseUnavailable);
    o += ",\"fsr_provider_version\":"; jsonString(o, s.fsrProviderVersion);
    o += std::format(",\"selected_audio_track\":{},\"audio_tracks\":[", s.selectedAudioTrack);
    for (size_t i = 0; i < s.audioTracks.size(); ++i) {
        const auto& t = s.audioTracks[i];
        if (i) o += ',';
        o += std::format("{{\"stream_index\":{},\"channels\":{},\"language\":", t.streamIndex, t.channels);
        jsonString(o, t.language); o += ",\"title\":"; jsonString(o, t.title); o += ",\"codec\":"; jsonString(o, t.codec); o += '}';
    }
    o += std::format("],\"network\":{{\"active\":{},\"live\":{},\"buffered_s\":{},\"target_s\":{},\"reconnects\":{},\"message\":",
                     s.network.active, s.network.live, s.network.bufferedSeconds, s.network.targetSeconds, s.network.reconnects);
    jsonString(o, s.network.message);
    o += std::format("}},\"xess_max_interpolated_frames\":{},\"fsr_max_generated_frames\":{},\"dlssg_lite_state\":{}}}",
                     s.xessMaxInterpolatedFrames, s.fsrMaxGeneratedFrames, s.dlssgLiteState);
    return copyOut(o, buffer, capacity, needed);
    OVIORA_GUARD_END
}

int32_t oviora_engine_frame_stats_json(OvioraEngine* e, char* buffer, size_t capacity, size_t* needed) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    using Stage = diagnostics::GpuStage;
    const auto s = e->engine->snapshot();
    const auto& flow = s.metrics.flow;
    const auto& r = s.remoteStream;
    // As the C++ app's panel (queuedFramesKnown): timings of the settings that run now
    const bool live = s.running && !s.image && s.sessionId != 0 && flow.latest.sessionId == s.sessionId &&
        flow.lastReady100ns > 0 && flow.latest.frame.settingsRevision == s.applied.revision;
    std::string o = "{";
    const auto number = [&](const char* key, std::optional<double> v) {
        if (o.size() > 1 && o.back() != '{') o += ',';
        o += std::format("\"{}\":", key);
        o += v && std::isfinite(*v) ? std::format("{:.4f}", *v) : std::string("null");
    };
    const auto mean = [&](const diagnostics::TimingAggregate& t) -> std::optional<double> {
        return live && t.samples > 0 && t.mean && *t.mean >= 0 ? t.mean : std::nullopt;
    };
    const auto stage = [&](Stage st) { return mean(flow.gpuTiming[size_t(st)]); };
    const auto cpu = [&](diagnostics::CpuStage st) { return mean(flow.cpuTiming[size_t(st)]); };
    const auto some = [](double v) { return v > 0 ? std::optional(v) : std::nullopt; };
    number("requested_width", some(r.requestedProfile.width)); number("requested_height", some(r.requestedProfile.height));
    number("requested_fps", some(r.requestedProfile.fps)); number("requested_mbps", some(r.requestedProfile.bitrateKbps / 1000.0));
    number("codec", double(r.requestedProfile.codec));
    number("frames_lost", double(r.framesLost)); number("idr_requests", double(r.video.idrRequests));
    number("queue_ms", r.ingressWaitMeanMs);
    number("to_screen_p95_ms", some(s.captureAgeP95Ms));
    number("real_fps", live && flow.rateWindowReady ? std::optional(flow.realPresentFps) : std::nullopt);
    number("generated_fps", live && flow.rateWindowReady ? std::optional(flow.generatedPresentFps) : std::nullopt);
    number("multiplier", s.applied.multiplier); number("fg_backend", double(int(s.applied.frameGenerationBackend)));
    number("present_ms", cpu(diagnostics::CpuStage::Present));
    number("total_ms", mean(flow.enhancementProcessing));
    number("total_p95_ms", live && flow.enhancementProcessing.samples > 0 ? flow.enhancementProcessing.p95 : std::nullopt);
    number("budget_ms", s.nominalSourceFps > 0.01 ? std::optional(1000.0 / (s.nominalSourceFps * (s.captureHalfRate ? 0.5 : 1.0))) : std::nullopt);
    number("gpu_load", e->gpuLoad.ask());
    o += ",\"gpu\":{";
    number("input", stage(Stage::Color));
    for (unsigned k = 0; k < diagnostics::kTimedColorNodes; ++k) number(std::format("color{}", k).c_str(), stage(diagnostics::colorNodeStage(k)));
    for (unsigned k = 0; k < diagnostics::kTimedAaNodes; ++k) number(std::format("aa{}", k).c_str(), stage(diagnostics::aaNodeStage(k)));
    number("sr", stage(Stage::Sr)); number("flow", stage(Stage::Flow)); number("nr", stage(Stage::Nr));
    for (unsigned k = 0; k < diagnostics::kTimedNrLayers; ++k) number(std::format("nr{}", k).c_str(), stage(diagnostics::nrLayerStage(k)));
    number("residual", stage(Stage::Residual)); number("fg", stage(Stage::FgBatch)); number("hdr", stage(Stage::VideoHdr));
    number("present", stage(Stage::Blit));
    return copyOut(o + "}}", buffer, capacity, needed);
    OVIORA_GUARD_END
}

int32_t oviora_engine_subtitle_tap(OvioraEngine* e, int32_t enabled, float x, float y, float w, float h, uint32_t interval_ms) {
    OVIORA_GUARD_BEGIN
    if (!e || !std::isfinite(x) || !std::isfinite(y) || !std::isfinite(w) || !std::isfinite(h)) return OVIORA_ENGINE_E_INVALID_ARG;
    e->engine->subtitleTap(enabled != 0, x, y, w, h, interval_ms);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_set_subtitle_cover(OvioraEngine* e, const float* rects, int32_t count) {
    OVIORA_GUARD_BEGIN
    if (!e || (count > 0 && !rects)) return OVIORA_ENGINE_E_INVALID_ARG;
    engine::setSubtitleCover(rects, count);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_set_ambient_bars(OvioraEngine* e, int32_t percent, int32_t fade_only) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    engine::setAmbientBars(percent, fade_only != 0);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_backdrop_tap(OvioraEngine* e, int32_t enabled, float x, float y, float w, float h, uint32_t interval_ms) {
    OVIORA_GUARD_BEGIN
    if (!e || !std::isfinite(x) || !std::isfinite(y) || !std::isfinite(w) || !std::isfinite(h)) return OVIORA_ENGINE_E_INVALID_ARG;
    e->engine->backdropTap(enabled != 0, x, y, w, h, interval_ms);
    e->backdropOn = enabled != 0;
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_save_frame(OvioraEngine* e, const char* path) {
    OVIORA_GUARD_BEGIN
    if (!e || !path || !*path) return OVIORA_ENGINE_E_INVALID_ARG;
    const auto w = wide(path);
    if (w.empty()) return OVIORA_ENGINE_E_INVALID_ARG;
    e->engine->saveFrame(w);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_get_poster(OvioraEngine* e, uint8_t* rgba, size_t capacity, uint32_t* width, uint32_t* height) {
    OVIORA_GUARD_BEGIN
    if (!e || !width || !height) return OVIORA_ENGINE_E_INVALID_ARG;
    const auto s = e->engine->snapshot();
    *width = s.posterWidth; *height = s.posterHeight;
    if (!rgba) return OVIORA_ENGINE_OK;
    if (capacity < s.posterRgba.size()) return OVIORA_ENGINE_E_BUFFER_TOO_SMALL;
    if (!s.posterRgba.empty()) std::memcpy(rgba, s.posterRgba.data(), s.posterRgba.size());
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

int32_t oviora_engine_observe_hdr_coverage(OvioraEngine* e, int32_t enabled) {
    OVIORA_GUARD_BEGIN
    if (!e) return OVIORA_ENGINE_E_INVALID_ARG;
    e->engine->observeHdrCoverage(enabled != 0);
    return OVIORA_ENGINE_OK;
    OVIORA_GUARD_END
}

} // extern "C"
