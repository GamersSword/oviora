// SPDX-License-Identifier: GPL-3.0-only
#include "oviora/remoteplay/ExternalFeed.h"
#include "oviora/Log.h"
#include <format>
#include <vector>

namespace oviora::remoteplay {
namespace {
// The parameter-set NAL units (with their start codes) of an Annex-B access unit. VideoIngress needs them as a
// separate CodecConfig sample before the first picture; Chiaki delivers them that way, an MP4-to-Annex-B
// remux (and possibly the host's own session) only inside the keyframe.
std::vector<std::uint8_t> parameterSets(std::span<const std::uint8_t> b, Codec codec) {
    std::vector<std::uint8_t> out;
    std::size_t pos = 0, start = 0, header = 0; bool inConfig = false;
    const auto flush = [&](std::size_t end) { if (inConfig && end > start) out.insert(out.end(), b.begin() + std::ptrdiff_t(start), b.begin() + std::ptrdiff_t(end)); };
    while (pos + 3 <= b.size()) {
        std::size_t prefix = 0;
        if (b[pos] == 0 && b[pos + 1] == 0) {
            if (b[pos + 2] == 1) prefix = 3;
            else if (pos + 4 <= b.size() && b[pos + 2] == 0 && b[pos + 3] == 1) prefix = 4;
        }
        if (!prefix) { ++pos; continue; }
        flush(pos);
        header = pos + prefix;
        if (header >= b.size()) break;
        const unsigned type = codec == Codec::H264 ? (b[header] & 31u) : ((b[header] >> 1) & 63u);
        inConfig = codec == Codec::H264 ? (type == 7 || type == 8) : (type >= 32 && type <= 34);
        start = pos; pos = header + 1;
    }
    flush(b.size());
    return out;
}
}

ExternalFeed::Push ExternalFeed::video(SampleKind kind, std::span<const std::uint8_t> bytes, std::uint32_t width,
    std::uint32_t height, std::int32_t framesLost, bool referenceRecovered,
    std::optional<std::uint16_t> wireFrameIndex) noexcept {
    if (bytes.empty()) return Push::Rejected;
    try {
        // Same admission as ChiakiBackend::pushVideoSample: the kind must match what the bytes carry.
        std::unique_lock lock(mutex_);
        if (!token_) return Push::NotAttached;
        const auto nal = inspectAnnexB(bytes, codec_);
        if (!nal.valid || (!nal.hasConfig && !nal.hasPicture)) return Push::Rejected;
        if ((kind == SampleKind::AccessUnit && !nal.hasPicture) ||
            (kind == SampleKind::CodecConfig && (!nal.hasConfig || nal.hasPicture))) return Push::Rejected;
        VideoSample sample;
        sample.generation = token_->generation();
        sample.arrival100ns = monotonic100ns();
        sample.codec = codec_;
        sample.kind = kind;
        sample.wireFrameIndex = wireFrameIndex;
        sample.width = width; sample.height = height;
        sample.framesLost = framesLost; sample.referenceRecovered = referenceRecovered;
        sample.keyframe = nal.idr;
        sample.payload = PaddedBytes::copy(bytes);
        const auto token = *token_;
        const bool announce = !connected_ && nal.hasPicture;
        if (announce) connected_ = true;
        lock.unlock();
        // The token is a weak handle; a detached inbox simply refuses.
        if (announce) token.connected();
        if (kind == SampleKind::AccessUnit && nal.hasConfig) {
            // Parameter sets inside the picture: hand them over as the CodecConfig the ingress keys on first
            // (an unchanged copy is recognised there and costs nothing).
            const auto config = parameterSets(bytes, sample.codec);
            if (!config.empty()) {
                VideoSample header;
                header.generation = sample.generation; header.arrival100ns = sample.arrival100ns; header.codec = sample.codec;
                header.kind = SampleKind::CodecConfig; header.width = width; header.height = height;
                header.payload = PaddedBytes::copy(config);
                (void)token.video(std::move(header));
            }
        }
        return token.video(std::move(sample)) ? Push::Accepted : Push::Rejected;
    } catch (...) { return Push::Rejected; }
}

ExternalFeed::Push ExternalFeed::audio(const std::int16_t* pcm, std::size_t frames, std::uint32_t channels,
    std::uint32_t rate, bool discontinuity) noexcept {
    if (!pcm || !frames || (channels != 1 && channels != 2) || rate != 48000 || frames > rate / 5u) return Push::Rejected;
    try {
        std::unique_lock lock(mutex_);
        if (!token_) return Push::NotAttached;
        PcmBlock block;
        block.generation = token_->generation(); block.channels = channels; block.rate = rate;
        block.firstSample = audioSample_; block.arrival100ns = monotonic100ns();
        block.discontinuity = audioDiscontinuity_ || discontinuity;
        block.samples.assign(pcm, pcm + frames * channels);
        audioSample_ += frames;
        const auto token = *token_;
        lock.unlock();
        const bool accepted = token.audio(std::move(block));
        if (accepted) { std::lock_guard relock(mutex_); audioDiscontinuity_ = false; }
        return accepted ? Push::Accepted : Push::Rejected;
    } catch (...) { return Push::Rejected; }
}

void ExternalFeed::connected() noexcept {
    std::optional<SessionInbox::Token> token;
    { std::lock_guard lock(mutex_); if (connected_ || !token_) return; connected_ = true; token = token_; }
    token->connected();
}

void ExternalFeed::failed(int code) noexcept {
    std::optional<SessionInbox::Token> token;
    { std::lock_guard lock(mutex_); failed_ = true; failCode_ = code; token = token_; }
    if (token) token->failed(code);
}

void ExternalFeed::attach(SessionInbox::Token token, Codec codec) {
    std::lock_guard lock(mutex_);
    token_ = token; codec_ = codec; audioSample_ = 0; audioDiscontinuity_ = true; connected_ = false;
    log::info("remoteplay-external", std::format("host stream attached generation={} codec={}", token.generation(), int(codec)));
    // A failure the host reported before the engine was ready still ends this stream.
    if (failed_) token.failed(failCode_);
}

void ExternalFeed::detach() noexcept {
    std::lock_guard lock(mutex_);
    token_.reset();
}

void ExternalFeed::requestIdr() noexcept {
    std::function<void()> request;
    { std::lock_guard lock(mutex_); request = idrRequest_; }
    if (request) try { request(); } catch (...) {}
}
} // namespace oviora::remoteplay
