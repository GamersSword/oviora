// SPDX-License-Identifier: GPL-3.0-only
// C ABI over ChiakiBackend for the Rust web gateway (see oviora_rp_c.h for the threading contract). The owner loop is
// the C++ gateway's runRealPs5Owner (apps/oviora-gecit/GatewaySessionManager.cpp) without the WebRTC side.
#include "oviora/remoteplay/oviora_rp_c.h"

#include "oviora/Log.h"
#include "oviora/remoteplay/ChiakiBackend.h"
#include "oviora/remoteplay/SessionInbox.h"

#include <windows.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <format>
#include <memory>
#include <mutex>
#include <string>
#include <thread>

namespace rp = oviora::remoteplay;

// The Rust side (crates/oviora-gecit/src/ps5_source.rs) asserts the same sizes
static_assert(sizeof(OvioraRpTouch) == 6);
static_assert(sizeof(OvioraRpController) == 28);
static_assert(sizeof(OvioraRpConfig) == 56);
static_assert(sizeof(OvioraRpCallbacks) == 72);

struct OvioraRpSession {
    OvioraRpCallbacks cb{};

    std::mutex stateMutex; // owner thread handle and the start flag
    std::thread owner;
    bool startCalled = false;

    std::atomic<bool> stopRequested{false};
    std::atomic<bool> connected{false};
    std::atomic<bool> idrPending{false};
    std::atomic<bool> lossPending{false};
    std::atomic<double> downstreamLoss{0.0};

    std::mutex inputMutex;
    rp::ControllerState controller{};

    // Start parameters, owned by the owner thread once it runs; the token is wiped as soon as the PS5 library has it
    std::string duid;
    std::string token;
    rp::AccountId accountId{};
    rp::VideoProfile video;
};

namespace {

void wipeString(std::string& s) noexcept {
    if (!s.empty()) SecureZeroMemory(s.data(), s.size());
    s.clear();
}

// Same texts as the C++ gateway's mapFailureMessage (GatewaySessionManager.cpp): the play page shows them as is
std::string mapFailureMessage(const rp::NativeSnapshot& native, const rp::SessionInbox::Snapshot& inbox) {
    if (inbox.state == rp::SessionState::LoginPinRequired) return "PS5 oturum PIN kodu istiyor.";
    if (native.applicationReason == 0x80108b09u) return "PS5 eşleştirmeyi kabul etmedi.";
    if (native.applicationReason == 0x80108b12u) return "Bu PSN hesabında PS5 Uzaktan Oynatma kapalı.";
    if (native.applicationReason == 0x80108b02u) return "PS5 üzerinde bu PSN hesabı oturumu açık değil.";
    if (native.startupRetryAllowed || native.applicationReason == 0x80108b10u) {
        return "PS5 şu anda başka bir uzaktan oynatma oturumunda.";
    }
    if (native.lastQuitReason == 12 /* CHIAKI_QUIT_REASON_STREAM_CONNECTION_REMOTE_SHUTDOWN */) return "PS5 akışı sonlandırdı.";
    if (native.lastQuitReason == 14 /* CHIAKI_QUIT_REASON_PSN_DATA_CONNECTION_FAILED */) {
        return "PS5 veri bağlantısı açılamadı (NAT/güvenlik duvarı).";
    }
    if (native.lastQuitReason == 15 /* CHIAKI_QUIT_REASON_PSN_CTRL_LOGIN_REJECTED */) return "PS5 kontrol oturumunu reddetti.";
    return "PS5 bağlantısı kurulamadı veya kesildi.";
}

void reportEnd(OvioraRpSession* s, bool normalEnd, int code, const std::string& message) noexcept {
    if (!normalEnd && s->cb.on_error) s->cb.on_error(s->cb.user, code, message.c_str());
    if (s->cb.on_closed) s->cb.on_closed(s->cb.user, normalEnd ? 1 : 0);
}

void runOwner(OvioraRpSession* s) {
    rp::NativeConnectRequest req;
    req.video = s->video;
    req.viewOnly = false;
    req.adaptiveResolution = false; // Contract: adaptive resolution off.
    auto route = std::make_shared<rp::PsnRoute>();
    route->duid = s->duid;
    route->token = std::move(s->token);
    route->accountId = s->accountId;
    req.psn = route;
    wipeString(s->token);

    auto inbox = std::make_shared<rp::SessionInbox>();
    auto inboxToken = inbox->begin(rp::monotonic100ns());
    inbox->streamProfile(req.video);

    const int32_t codec = req.video.codec == rp::Codec::H264 ? OVIORA_RP_CODEC_H264 : OVIORA_RP_CODEC_H265;
    rp::MediaRelayCallbacks relay;
    // The PS5 video/audio threads; the session outlives them (backend.stop() joins them before this thread ends)
    relay.onVideo = [s, codec](rp::SampleKind kind, std::span<const std::uint8_t> bytes, std::uint32_t width,
                               std::uint32_t height, bool idr, bool lostOrRecovered) {
        if (s->stopRequested.load(std::memory_order_relaxed) || !s->cb.on_video) return;
        s->cb.on_video(s->cb.user, bytes.data(), bytes.size(),
                       kind == rp::SampleKind::CodecConfig ? OVIORA_RP_SAMPLE_CODEC_CONFIG : OVIORA_RP_SAMPLE_ACCESS_UNIT,
                       codec, width, height, idr ? 1 : 0, lostOrRecovered ? 1 : 0);
    };
    relay.onAudio = [s](std::span<const std::uint8_t> opus, std::uint32_t channels, std::uint32_t rate,
                        std::uint32_t frameSize) {
        if (s->stopRequested.load(std::memory_order_relaxed) || !s->cb.on_audio) return;
        s->cb.on_audio(s->cb.user, opus.data(), opus.size(), channels, rate, frameSize);
    };
    relay.onStage = [s](rp::ConnectStage stage) {
        if (s->stopRequested.load(std::memory_order_relaxed) || !s->cb.on_stage) return;
        s->cb.on_stage(s->cb.user, static_cast<int32_t>(stage));
    };

    rp::ChiakiBackend backend;
    const auto startRes = backend.start(req, inboxToken, false, std::move(relay));

    // Wipe the PSN token from memory immediately after the PS5 library consumed it
    wipeString(route->token);
    req.psn.reset();
    route.reset();

    if (!startRes.ok) {
        const auto nativeSnap = backend.snapshot();
        const auto inboxSnap = inbox->quickSnapshot();
        oviora::log::warn("gecit-ps5", std::format("ps5 start failed op={} code={} quit={}", startRes.operation,
                                                   startRes.code, nativeSnap.lastQuitReason));
        if (!s->stopRequested.load()) reportEnd(s, false, startRes.code, mapFailureMessage(nativeSnap, inboxSnap));
        return;
    }

    const auto timer = std::unique_ptr<void, decltype(&CloseHandle)>(
        CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS),
        &CloseHandle);
    auto nextController = std::chrono::steady_clock::now();
    auto lastIdrSent = std::chrono::steady_clock::now() - std::chrono::seconds(1);
    auto lastLossReport = std::chrono::steady_clock::now() - std::chrono::seconds(1);
    double reportedLoss = -1.0;

    while (!s->stopRequested.load(std::memory_order_relaxed)) {
        const auto now = std::chrono::steady_clock::now();

        const auto nativeSnap = backend.snapshot();
        s->connected.store(nativeSnap.connected, std::memory_order_relaxed);
        if (nativeSnap.packetLoss != reportedLoss && now - lastLossReport >= std::chrono::milliseconds(100)) {
            reportedLoss = nativeSnap.packetLoss;
            lastLossReport = now;
            if (s->cb.on_ps5_loss) s->cb.on_ps5_loss(s->cb.user, reportedLoss);
        }

        if (s->idrPending.load(std::memory_order_relaxed) && now - lastIdrSent >= std::chrono::milliseconds(500)) {
            s->idrPending.store(false, std::memory_order_relaxed);
            // Refused while the PS5 stream is not up yet (PSN still punching): kept for when it is
            if (backend.requestIdr().ok) lastIdrSent = now;
            else s->idrPending.store(true, std::memory_order_relaxed);
        }

        if (now >= nextController) {
            rp::ControllerState state;
            {
                std::lock_guard lock(s->inputMutex);
                state = s->controller;
            }
            (void)backend.submitController(state);
            nextController = now + std::chrono::milliseconds(4);
        }

        if (s->lossPending.exchange(false, std::memory_order_relaxed)) {
            (void)backend.setDownstreamLoss(s->downstreamLoss.load(std::memory_order_relaxed));
        }

        const auto fb = backend.takeFeedback();
        if (fb.rumble && s->cb.on_rumble) s->cb.on_rumble(s->cb.user, fb.left, fb.right);

        const auto inboxSnap = inbox->quickSnapshot();
        if (inboxSnap.state == rp::SessionState::Failed || inboxSnap.state == rp::SessionState::LoginPinRequired) {
            const bool normalEnd = nativeSnap.lastQuitReason == 12;
            oviora::log::warn("gecit-ps5", std::format("ps5 ended state={} quitReason={} appReason={:#x}",
                                                       normalEnd ? "bitti" : "hata", nativeSnap.lastQuitReason,
                                                       nativeSnap.applicationReason));
            if (!s->stopRequested.load()) {
                reportEnd(s, normalEnd, nativeSnap.lastQuitReason, mapFailureMessage(nativeSnap, inboxSnap));
            }
            break;
        }

        const auto waitUs = std::clamp<std::int64_t>(
            std::chrono::duration_cast<std::chrono::microseconds>(nextController - std::chrono::steady_clock::now()).count(),
            100, 4000);
        LARGE_INTEGER due;
        due.QuadPart = -waitUs * 10;
        if (timer && SetWaitableTimer(timer.get(), &due, 0, nullptr, nullptr, FALSE)) {
            WaitForSingleObject(timer.get(), 20);
        } else {
            Sleep(1);
        }
    }

    s->connected.store(false);
    inbox->invalidate();
    const auto stopRes = backend.stop();
    if (stopRes.ok) inbox->finishStop();
}

std::wstring widen(const char* utf8) {
    const int len = MultiByteToWideChar(CP_UTF8, 0, utf8, -1, nullptr, 0);
    if (len <= 1) return {};
    std::wstring out(static_cast<std::size_t>(len), L'\0');
    MultiByteToWideChar(CP_UTF8, 0, utf8, -1, out.data(), len);
    out.resize(static_cast<std::size_t>(len - 1));
    return out;
}

} // namespace

extern "C" {

int32_t oviora_rp_global_init(const char* log_path_utf8, int32_t console_enabled) {
    try {
        auto& logger = oviora::Logger::instance();
        logger.setConsoleEnabled(console_enabled != 0);
        if (log_path_utf8 && *log_path_utf8) {
            // Same bounds as the gateway's own log (20 MiB, then <name>.old.log)
            logger.setRotation(20ULL * 1024ULL * 1024ULL, 20ULL * 1024ULL * 1024ULL);
            logger.openFile(widen(log_path_utf8), true);
        }
        logger.startAsync();
        const auto init = rp::initializeChiaki();
        if (!init.ok) {
            oviora::log::error("gecit-ps5", std::format("chiaki_lib_init basarisiz code={}", init.code));
            return OVIORA_RP_ERR_INTERNAL;
        }
        return OVIORA_RP_OK;
    } catch (...) {
        return OVIORA_RP_ERR_INTERNAL;
    }
}

OvioraRpSession* oviora_rp_create(const OvioraRpCallbacks* callbacks) {
    if (!callbacks || callbacks->struct_size < sizeof(OvioraRpCallbacks)) return nullptr;
    try {
        auto* s = new OvioraRpSession();
        s->cb = *callbacks;
        return s;
    } catch (...) {
        return nullptr;
    }
}

int32_t oviora_rp_start(OvioraRpSession* s, const OvioraRpConfig* config) {
    if (!s || !config || config->struct_size < sizeof(OvioraRpConfig)) return OVIORA_RP_ERR_INVALID_ARG;
    if (!config->psn_duid_hex || !*config->psn_duid_hex || !config->psn_token || !*config->psn_token ||
        !config->psn_account_id_b64) {
        return OVIORA_RP_ERR_INVALID_ARG;
    }
    if (config->codec != OVIORA_RP_CODEC_H264 && config->codec != OVIORA_RP_CODEC_H265) return OVIORA_RP_ERR_INVALID_ARG;
    try {
        const auto account = rp::accountIdFromBase64(config->psn_account_id_b64);
        if (!account) return OVIORA_RP_ERR_INVALID_ARG;
        std::lock_guard lock(s->stateMutex);
        if (s->startCalled) return OVIORA_RP_ERR_STATE;
        s->duid = config->psn_duid_hex;
        s->token = config->psn_token;
        s->accountId = *account;
        s->video.width = config->width;
        s->video.height = config->height;
        s->video.fps = config->fps;
        s->video.bitrateKbps = std::clamp(config->bitrate_kbps, 1000u, 100000u);
        s->video.codec = config->codec == OVIORA_RP_CODEC_H265 ? rp::Codec::H265 : rp::Codec::H264;
        if (s->video.validate()) {
            wipeString(s->token);
            return OVIORA_RP_ERR_INVALID_ARG;
        }
        s->startCalled = true;
        s->owner = std::thread([s] {
            try {
                runOwner(s);
            } catch (...) {
                oviora::log::error("gecit-ps5", "owner thread exception");
                wipeString(s->token);
                if (!s->stopRequested.load()) reportEnd(s, false, OVIORA_RP_ERR_INTERNAL, "PS5 bağlantısı kurulamadı veya kesildi.");
            }
        });
        return OVIORA_RP_OK;
    } catch (...) {
        wipeString(s->token);
        return OVIORA_RP_ERR_INTERNAL;
    }
}

void oviora_rp_stop(OvioraRpSession* s) {
    if (!s) return;
    try {
        s->stopRequested.store(true);
        std::thread owner;
        {
            std::lock_guard lock(s->stateMutex);
            owner = std::move(s->owner);
        }
        if (owner.joinable()) {
            // Contract violation (stop from a callback on the owner thread): never self-join
            if (owner.get_id() == std::this_thread::get_id()) owner.detach();
            else owner.join();
        }
    } catch (...) {
    }
}

void oviora_rp_destroy(OvioraRpSession* s) {
    if (!s) return;
    oviora_rp_stop(s);
    try {
        delete s;
    } catch (...) {
    }
}

int32_t oviora_rp_request_idr(OvioraRpSession* s) {
    if (!s) return OVIORA_RP_ERR_INVALID_ARG;
    if (!s->connected.load(std::memory_order_relaxed)) return OVIORA_RP_ERR_NOT_CONNECTED;
    s->idrPending.store(true, std::memory_order_relaxed);
    return OVIORA_RP_OK;
}

int32_t oviora_rp_set_downstream_loss(OvioraRpSession* s, double share) {
    if (!s || !std::isfinite(share)) return OVIORA_RP_ERR_INVALID_ARG;
    s->downstreamLoss.store(std::clamp(share, 0.0, 1.0), std::memory_order_relaxed);
    s->lossPending.store(true, std::memory_order_relaxed);
    return OVIORA_RP_OK;
}

int32_t oviora_rp_submit_controller(OvioraRpSession* s, const OvioraRpController* state) {
    if (!s || !state) return OVIORA_RP_ERR_INVALID_ARG;
    rp::ControllerState c{};
    c.inputActive = state->input_active != 0;
    c.buttons = state->buttons;
    c.leftX = state->left_x;
    c.leftY = state->left_y;
    c.rightX = state->right_x;
    c.rightY = state->right_y;
    c.l2 = state->l2;
    c.r2 = state->r2;
    for (std::size_t i = 0; i < c.touches.size(); ++i) {
        c.touches[i].id = state->touches[i].id;
        c.touches[i].x = state->touches[i].x;
        c.touches[i].y = state->touches[i].y;
    }
    try {
        std::lock_guard lock(s->inputMutex);
        s->controller = c;
    } catch (...) {
        return OVIORA_RP_ERR_INTERNAL;
    }
    return OVIORA_RP_OK;
}

} // extern "C"
