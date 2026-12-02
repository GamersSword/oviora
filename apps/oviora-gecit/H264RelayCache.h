// SPDX-License-Identifier: GPL-3.0-only
#pragma once

#include "oviora/remoteplay/Types.h"

#include <cstdint>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <vector>

namespace oviora::gecit {

// Video codec of a web session's stream (contract v3 G). The PS5's HDR variant is never asked
// for: browsers cannot be told the stream is HDR10 over WebRTC.
enum class VideoCodec : std::uint8_t { H264, H265 };

// "h264" / "h265" (also "hevc", "avc"; case-insensitive); nullopt for anything else.
std::optional<VideoCodec> parseVideoCodec(std::string_view text) noexcept;
const char* videoCodecName(VideoCodec codec) noexcept; // "h264" / "h265"
oviora::remoteplay::Codec toRemoteplayCodec(VideoCodec codec) noexcept;

// Fields of an H.264 sequence parameter set the gateway needs: the profile triple for the SDP
// answer (profile-level-id) and the coded size for logs and the quality ladder.
struct H264SpsInfo {
    std::uint8_t profileIdc = 0;
    std::uint8_t constraintFlags = 0; // constraint_set0..5 flags byte as in profile-level-id
    std::uint8_t levelIdc = 0;
    std::uint32_t width = 0;  // After frame cropping; 0 when the SPS could not be fully parsed.
    std::uint32_t height = 0;
};

// `nal` starts at the NAL header byte (type 7), without a start code.
std::optional<H264SpsInfo> parseH264Sps(std::span<const std::uint8_t> nal) noexcept;

// HEVC general profile_tier_level (from a VPS or an SPS) plus, from an SPS, the picture size:
// exactly what RFC 7798 puts in the SDP (profile-space, profile-id, tier-flag, level-id).
struct H265StreamInfo {
    std::uint8_t profileSpace = 0;
    std::uint8_t tierFlag = 0;
    std::uint8_t profileIdc = 0;  // 1 Main, 2 Main 10, 3 Main Still Picture, 4 RExt ...
    std::uint8_t levelIdc = 0;    // 30 x level (Level 4.1 = 123)
    std::uint32_t width = 0;      // SPS only, after the conformance window; 0 when unknown
    std::uint32_t height = 0;
    std::uint8_t bitDepthLuma = 0; // SPS only; 0 when unknown
};

// `nal` starts at the 2-byte NAL header (type 33 SPS / 32 VPS), without a start code.
std::optional<H265StreamInfo> parseH265Sps(std::span<const std::uint8_t> nal) noexcept;
std::optional<H265StreamInfo> parseH265Vps(std::span<const std::uint8_t> nal) noexcept;

// Cheap scan of one Annex-B access unit up to its first slice: whether it is a keyframe and
// where its parameter sets are (if it carries them). Never reads past the first slice header.
// H.264 keyframe = IDR (5); H.265 keyframe = IDR_W_RADL / IDR_N_LP (19/20) — the same rule as
// remoteplay::inspectAnnexB (a CRA is not a clean entry point and the PS5 does not send one).
struct VideoAuScan {
    bool hasSlice = false;
    bool idr = false;
    std::span<const std::uint8_t> sps; // NAL bytes (header included), empty if none
    std::span<const std::uint8_t> vps; // H.265 only
};
VideoAuScan scanAccessUnit(std::span<const std::uint8_t> annexB, VideoCodec codec) noexcept;
using H264AuScan = VideoAuScan;
inline H264AuScan scanH264AccessUnit(std::span<const std::uint8_t> annexB) noexcept {
    return scanAccessUnit(annexB, VideoCodec::H264);
}

// Caches the latest Annex-B parameter sets (H.264 SPS/PPS, H.265 VPS/SPS/PPS) and prepends
// them before keyframe access units that do not carry them, so the browser's decoder always
// gets parameter sets with every keyframe (the PS5 sends them once, as a separate sample).
//
// Loss handling follows the desktop player: a lost or reference-recovered frame is still
// forwarded (the decoder conceals and the caller asks the PS5 for an IDR). Holding every
// frame back until the next IDR froze the picture for 1+ RTT plus the IDR's own transfer
// time on every loss, which on a lossy uplink meant a permanent slideshow.
// Gating only happens before the very first keyframe (and after an explicit
// requireKeyframe(), e.g. the mock source jumping to an IDR).
class VideoRelayCache {
public:
    explicit VideoRelayCache(VideoCodec codec = VideoCodec::H264) noexcept : codec_(codec) {}

    VideoCodec codec() const noexcept { return codec_; }
    // Switches the codec (drops the cached parameter sets and waits for a keyframe again).
    void setCodec(VideoCodec codec) noexcept;

    void setConfig(std::span<const std::uint8_t> configBytes);
    void reset() noexcept;
    void requireKeyframe() noexcept { waitingForIdr_ = true; }

    bool hasConfig() const noexcept { return !cachedConfig_.empty(); }
    bool waitingForIdr() const noexcept { return waitingForIdr_; }
    std::span<const std::uint8_t> cachedConfig() const noexcept { return cachedConfig_; }
    std::uint64_t lossyFramesForwarded() const noexcept { return lossyForwarded_; }

    // Returns Annex-B bytes ready to send over RTP, or std::nullopt if waiting
    // for the first keyframe / parameter sets or if the input is malformed. `lostOrRecovered`
    // no longer gates (see class comment); it is only counted.
    std::optional<std::vector<std::uint8_t>> processAccessUnit(
        std::span<const std::uint8_t> accessUnit,
        bool isIdr,
        bool lostOrRecovered = false);

private:
    oviora::remoteplay::Codec rpCodec() const noexcept { return toRemoteplayCodec(codec_); }

    VideoCodec codec_ = VideoCodec::H264;
    std::vector<std::uint8_t> cachedConfig_;
    bool waitingForIdr_ = true;
    std::uint64_t lossyForwarded_ = 0;
};
using H264RelayCache = VideoRelayCache; // Historical name (H.264-only before contract v3 G).

struct AnnexBTestFrame {
    std::vector<std::uint8_t> configBytes; // Non-empty when parameter sets were seen for this frame
    std::vector<std::uint8_t> frameBytes;
    bool isIdr = false;
};

// Splits a raw Annex-B bytestream into per-frame access units (used by `--deneme-kaynak`).
std::vector<AnnexBTestFrame> splitAnnexBFrames(std::span<const std::uint8_t> stream,
                                               VideoCodec codec = VideoCodec::H264);

} // namespace oviora::gecit
