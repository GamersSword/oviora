// SPDX-License-Identifier: GPL-3.0-only
#pragma once
// A PS5 stream whose protocol session runs outside the engine (the Rust host, through
// oviora_engine_c.h). The host pushes the console's Annex-B access units and decoded PCM
// here; RemotePlaySource attaches its SessionInbox token instead of starting ChiakiBackend,
// so decoding, pacing, enhancement and presentation stay exactly as for the built-in session.
#include "SessionInbox.h"
#include <cstdint>
#include <functional>
#include <mutex>
#include <optional>
#include <span>

namespace oviora::remoteplay {
class ExternalFeed {
public:
    // The link numbers the host's session measures (shown like the built-in session's).
    struct Link { bool ready=false; double packetLoss=0, measuredMbps=0, rttMs=-1; bool microphoneOn=false; };
    enum class Push { Accepted, NotAttached, Rejected };

    // --- host side, any thread ---------------------------------------------------------
    // bytes: one Annex-B codec configuration (SPS/PPS[/VPS]) or one complete access unit.
    Push video(SampleKind kind, std::span<const std::uint8_t> bytes, std::uint32_t width, std::uint32_t height,
               std::int32_t framesLost, bool referenceRecovered, std::optional<std::uint16_t> wireFrameIndex) noexcept;
    // Interleaved 16-bit PCM, `frames` per channel; 48 kHz mono or stereo (what the console sends).
    Push audio(const std::int16_t* pcm, std::size_t frames, std::uint32_t channels, std::uint32_t rate,
               bool discontinuity) noexcept;
    // The host's session reached the console (also implied by the first accepted picture).
    void connected() noexcept;
    // The host's session failed or ended; the engine stops this stream with `code`.
    void failed(int code) noexcept;
    void link(Link value) noexcept { std::lock_guard lock(mutex_); link_ = value; }
    Link link() const noexcept { std::lock_guard lock(mutex_); return link_; }
    // Called on the engine's decoder thread when the decoder needs a keyframe. Quick; no engine calls.
    void setIdrRequest(std::function<void()> request) { std::lock_guard lock(mutex_); idrRequest_ = std::move(request); }
    bool hasFailed(int* code = nullptr) const noexcept { std::lock_guard lock(mutex_); if (code) *code = failCode_; return failed_; }

    // --- engine side (RemotePlaySource, its session owner thread) -----------------------
    void attach(SessionInbox::Token token, Codec codec);
    void detach() noexcept;
    void requestIdr() noexcept;

private:
    mutable std::mutex mutex_;
    std::optional<SessionInbox::Token> token_;
    Codec codec_ = Codec::H264;
    std::uint64_t audioSample_ = 0;
    bool audioDiscontinuity_ = true, connected_ = false, failed_ = false;
    int failCode_ = 0;
    Link link_;
    std::function<void()> idrRequest_;
};
} // namespace oviora::remoteplay
