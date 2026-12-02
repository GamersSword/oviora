// SPDX-License-Identifier: GPL-3.0-only
#include "H264RelayCache.h"

#include "oviora/remoteplay/Types.h"

namespace oviora::gecit {
namespace {

struct NalRange {
    std::size_t startOffset = 0; // Offset of start code
    std::size_t payloadOffset = 0; // Offset of NAL header byte
    std::size_t endOffset = 0;
    std::uint8_t type = 0;
};

std::size_t matchStartCode(std::span<const std::uint8_t> b, std::size_t pos) noexcept {
    if (pos + 3 <= b.size() && b[pos] == 0 && b[pos + 1] == 0) {
        if (b[pos + 2] == 1) return 3;
        if (pos + 4 <= b.size() && b[pos + 2] == 0 && b[pos + 3] == 1) return 4;
    }
    return 0;
}

std::uint8_t nalType(std::span<const std::uint8_t> b, std::size_t hdr, VideoCodec codec) noexcept {
    return codec == VideoCodec::H264 ? static_cast<std::uint8_t>(b[hdr] & 0x1Fu) : static_cast<std::uint8_t>((b[hdr] >> 1) & 0x3Fu);
}

std::vector<NalRange> findNals(std::span<const std::uint8_t> b, VideoCodec codec) {
    std::vector<NalRange> out;
    std::size_t pos = 0;
    while (pos < b.size()) {
        const std::size_t prefix = matchStartCode(b, pos);
        if (!prefix) {
            ++pos;
            continue;
        }
        const std::size_t hdr = pos + prefix;
        if (hdr >= b.size()) break;
        if (!out.empty()) out.back().endOffset = pos;
        NalRange r;
        r.startOffset = pos;
        r.payloadOffset = hdr;
        r.endOffset = b.size();
        r.type = nalType(b, hdr, codec);
        out.push_back(r);
        pos = hdr + 1;
    }
    return out;
}

void appendSpan(std::vector<std::uint8_t>& dst, std::span<const std::uint8_t> src) {
    dst.insert(dst.end(), src.begin(), src.end());
}

// Exp-Golomb reader over an RBSP (emulation prevention bytes already removed).
class BitReader {
public:
    explicit BitReader(std::span<const std::uint8_t> b) noexcept : b_(b) {}
    bool ok() const noexcept { return ok_; }
    std::uint32_t bit() noexcept {
        if (pos_ >= b_.size() * 8) {
            ok_ = false;
            return 0;
        }
        const std::uint32_t v = (b_[pos_ >> 3] >> (7 - (pos_ & 7))) & 1u;
        ++pos_;
        return v;
    }
    std::uint32_t bits(int n) noexcept {
        std::uint32_t v = 0;
        for (int i = 0; i < n; ++i) v = (v << 1) | bit();
        return v;
    }
    void skip(int n) noexcept {
        for (int i = 0; i < n && ok_; ++i) (void)bit();
    }
    std::uint32_t ue() noexcept {
        int zeros = 0;
        while (ok_ && bit() == 0) {
            if (++zeros > 31) {
                ok_ = false;
                return 0;
            }
        }
        if (zeros == 0) return 0;
        return ((1u << zeros) - 1u) + bits(zeros);
    }
    std::int32_t se() noexcept {
        const std::uint32_t k = ue();
        return (k & 1u) ? static_cast<std::int32_t>((k + 1) / 2) : -static_cast<std::int32_t>(k / 2);
    }

private:
    std::span<const std::uint8_t> b_;
    std::size_t pos_ = 0;
    bool ok_ = true;
};

void skipScalingList(BitReader& r, int size) noexcept {
    std::int32_t last = 8, next = 8;
    for (int j = 0; j < size && r.ok(); ++j) {
        if (next != 0) next = (last + r.se() + 256) % 256;
        last = (next == 0) ? last : next;
    }
}

// Copies a NAL's payload (after `headerBytes`) without emulation prevention bytes; at most
// `cap` bytes, which is plenty for the leading fields read here.
std::size_t toRbsp(std::span<const std::uint8_t> nal, std::size_t headerBytes, std::uint8_t* out, std::size_t cap) noexcept {
    std::size_t n = 0;
    int zeros = 0;
    for (std::size_t i = headerBytes; i < nal.size() && n < cap; ++i) {
        if (zeros >= 2 && nal[i] == 3) {
            zeros = 0;
            continue;
        }
        zeros = (nal[i] == 0) ? zeros + 1 : 0;
        out[n++] = nal[i];
    }
    return n;
}

// H.265 profile_tier_level(1, maxSubLayersMinus1), general part kept (7.3.3).
bool readH265Ptl(BitReader& r, std::uint32_t maxSubLayersMinus1, H265StreamInfo& out) noexcept {
    out.profileSpace = static_cast<std::uint8_t>(r.bits(2));
    out.tierFlag = static_cast<std::uint8_t>(r.bit());
    out.profileIdc = static_cast<std::uint8_t>(r.bits(5));
    r.skip(32); // general_profile_compatibility_flag[32]
    r.skip(48); // progressive/interlaced/non_packed/frame_only + 43 constraint bits + 1
    out.levelIdc = static_cast<std::uint8_t>(r.bits(8));
    bool profilePresent[8] = {}, levelPresent[8] = {};
    for (std::uint32_t i = 0; i < maxSubLayersMinus1; ++i) {
        profilePresent[i] = r.bit() != 0;
        levelPresent[i] = r.bit() != 0;
    }
    if (maxSubLayersMinus1 > 0) {
        for (std::uint32_t i = maxSubLayersMinus1; i < 8; ++i) r.skip(2); // reserved_zero_2bits
    }
    for (std::uint32_t i = 0; i < maxSubLayersMinus1; ++i) {
        if (profilePresent[i]) r.skip(88);
        if (levelPresent[i]) r.skip(8);
    }
    return r.ok();
}

bool isH265Vcl(std::uint8_t type) noexcept { return type <= 31; }
bool isH265Idr(std::uint8_t type) noexcept { return type == 19 || type == 20; }

} // namespace

std::optional<VideoCodec> parseVideoCodec(std::string_view text) noexcept {
    std::string low;
    for (char c : text) {
        if (low.size() > 8) return std::nullopt;
        low.push_back(static_cast<char>((c >= 'A' && c <= 'Z') ? c - 'A' + 'a' : c));
    }
    if (low == "h264" || low == "avc") return VideoCodec::H264;
    if (low == "h265" || low == "hevc") return VideoCodec::H265;
    return std::nullopt;
}

const char* videoCodecName(VideoCodec codec) noexcept {
    return codec == VideoCodec::H265 ? "h265" : "h264";
}

oviora::remoteplay::Codec toRemoteplayCodec(VideoCodec codec) noexcept {
    return codec == VideoCodec::H265 ? oviora::remoteplay::Codec::H265 : oviora::remoteplay::Codec::H264;
}

std::optional<H265StreamInfo> parseH265Sps(std::span<const std::uint8_t> nal) noexcept {
    if (nal.size() < 4 || ((nal[0] >> 1) & 0x3Fu) != 33) return std::nullopt;
    std::uint8_t rbsp[256];
    const std::size_t n = toRbsp(nal, 2, rbsp, sizeof(rbsp));
    BitReader r({rbsp, n});
    H265StreamInfo info;
    r.skip(4); // sps_video_parameter_set_id
    const std::uint32_t maxSubLayersMinus1 = r.bits(3);
    r.skip(1); // sps_temporal_id_nesting_flag
    if (maxSubLayersMinus1 > 6 || !readH265Ptl(r, maxSubLayersMinus1, info)) return std::nullopt;

    // The profile is enough for SDP; the size is best-effort (0 on a parse failure past here).
    (void)r.ue(); // sps_seq_parameter_set_id
    const std::uint32_t chromaFormatIdc = r.ue();
    bool separateColourPlane = false;
    if (chromaFormatIdc == 3) separateColourPlane = r.bit() != 0;
    const std::uint32_t w = r.ue();
    const std::uint32_t h = r.ue();
    std::uint32_t confL = 0, confR = 0, confT = 0, confB = 0;
    if (r.bit()) { // conformance_window_flag
        confL = r.ue();
        confR = r.ue();
        confT = r.ue();
        confB = r.ue();
    }
    const std::uint32_t bitDepthLumaMinus8 = r.ue();
    if (!r.ok() || chromaFormatIdc > 3 || w == 0 || h == 0 || w > 16384 || h > 16384) return info;
    const std::uint32_t chromaArrayType = separateColourPlane ? 0u : chromaFormatIdc;
    const std::uint32_t subW = (chromaArrayType == 1 || chromaArrayType == 2) ? 2u : 1u;
    const std::uint32_t subH = (chromaArrayType == 1) ? 2u : 1u;
    const std::uint64_t cw = std::uint64_t(confL + confR) * subW;
    const std::uint64_t ch = std::uint64_t(confT + confB) * subH;
    if (cw < w && ch < h) {
        info.width = w - static_cast<std::uint32_t>(cw);
        info.height = h - static_cast<std::uint32_t>(ch);
    }
    if (bitDepthLumaMinus8 <= 8) info.bitDepthLuma = static_cast<std::uint8_t>(8 + bitDepthLumaMinus8);
    return info;
}

std::optional<H265StreamInfo> parseH265Vps(std::span<const std::uint8_t> nal) noexcept {
    if (nal.size() < 4 || ((nal[0] >> 1) & 0x3Fu) != 32) return std::nullopt;
    std::uint8_t rbsp[128];
    const std::size_t n = toRbsp(nal, 2, rbsp, sizeof(rbsp));
    BitReader r({rbsp, n});
    H265StreamInfo info;
    r.skip(4); // vps_video_parameter_set_id
    r.skip(2); // vps_base_layer_internal_flag, vps_base_layer_available_flag
    r.skip(6); // vps_max_layers_minus1
    const std::uint32_t maxSubLayersMinus1 = r.bits(3);
    r.skip(1);  // vps_temporal_id_nesting_flag
    r.skip(16); // vps_reserved_0xffff_16bits
    if (maxSubLayersMinus1 > 6 || !readH265Ptl(r, maxSubLayersMinus1, info)) return std::nullopt;
    return info;
}

std::optional<H264SpsInfo> parseH264Sps(std::span<const std::uint8_t> nal) noexcept {
    if (nal.size() < 4 || (nal[0] & 0x1Fu) != 7) return std::nullopt;
    H264SpsInfo info;
    info.profileIdc = nal[1];
    info.constraintFlags = nal[2];
    info.levelIdc = nal[3];

    // The profile triple is enough for SDP; the size is best-effort (a parse failure past
    // this point keeps width/height 0 rather than rejecting the SPS).
    std::uint8_t rbsp[256];
    const std::size_t n = toRbsp(nal, 4, rbsp, sizeof(rbsp));
    BitReader r({rbsp, n});
    (void)r.ue(); // seq_parameter_set_id
    std::uint32_t chromaFormatIdc = 1;
    const std::uint8_t p = info.profileIdc;
    if (p == 100 || p == 110 || p == 122 || p == 244 || p == 44 || p == 83 || p == 86 || p == 118 ||
        p == 128 || p == 138 || p == 139 || p == 134 || p == 135) {
        chromaFormatIdc = r.ue();
        if (chromaFormatIdc == 3) (void)r.bit(); // separate_colour_plane_flag
        (void)r.ue(); // bit_depth_luma_minus8
        (void)r.ue(); // bit_depth_chroma_minus8
        (void)r.bit(); // qpprime_y_zero_transform_bypass_flag
        if (r.bit()) { // seq_scaling_matrix_present_flag
            const int lists = (chromaFormatIdc != 3) ? 8 : 12;
            for (int i = 0; i < lists && r.ok(); ++i) {
                if (r.bit()) skipScalingList(r, i < 6 ? 16 : 64);
            }
        }
    }
    (void)r.ue(); // log2_max_frame_num_minus4
    const std::uint32_t pocType = r.ue();
    if (pocType == 0) {
        (void)r.ue();
    } else if (pocType == 1) {
        (void)r.bit();
        (void)r.se();
        (void)r.se();
        const std::uint32_t cycle = r.ue();
        for (std::uint32_t i = 0; i < cycle && i < 256 && r.ok(); ++i) (void)r.se();
    }
    (void)r.ue(); // max_num_ref_frames
    (void)r.bit(); // gaps_in_frame_num_value_allowed_flag
    const std::uint32_t wMbs = r.ue() + 1;
    const std::uint32_t hMapUnits = r.ue() + 1;
    const std::uint32_t frameMbsOnly = r.bit();
    if (!frameMbsOnly) (void)r.bit(); // mb_adaptive_frame_field_flag
    (void)r.bit(); // direct_8x8_inference_flag
    std::uint32_t cropL = 0, cropR = 0, cropT = 0, cropB = 0;
    if (r.bit()) {
        cropL = r.ue();
        cropR = r.ue();
        cropT = r.ue();
        cropB = r.ue();
    }
    if (!r.ok() || wMbs > 1024 || hMapUnits > 1024) return info;
    const std::uint32_t cropUnitX = (chromaFormatIdc == 1 || chromaFormatIdc == 2) ? 2u : 1u;
    const std::uint32_t cropUnitY = ((chromaFormatIdc == 1) ? 2u : 1u) * (2u - frameMbsOnly);
    const std::uint32_t w = wMbs * 16;
    const std::uint32_t h = hMapUnits * 16 * (2u - frameMbsOnly);
    const std::uint32_t cw = (cropL + cropR) * cropUnitX;
    const std::uint32_t ch = (cropT + cropB) * cropUnitY;
    if (cw < w && ch < h) {
        info.width = w - cw;
        info.height = h - ch;
    }
    return info;
}

VideoAuScan scanAccessUnit(std::span<const std::uint8_t> b, VideoCodec codec) noexcept {
    VideoAuScan out;
    const bool hevc = codec == VideoCodec::H265;
    std::size_t pos = 0;
    std::size_t psStart = 0;
    int psKind = 0; // 1 = SPS, 2 = VPS (H.265) being collected
    const auto closeParamSet = [&](std::size_t end) {
        if (psKind == 1) out.sps = b.subspan(psStart, end - psStart);
        else if (psKind == 2) out.vps = b.subspan(psStart, end - psStart);
        psKind = 0;
    };
    while (pos < b.size()) {
        const std::size_t prefix = matchStartCode(b, pos);
        if (!prefix) {
            ++pos;
            continue;
        }
        closeParamSet(pos);
        const std::size_t hdr = pos + prefix;
        if (hdr >= b.size() || (hevc && hdr + 1 >= b.size())) break;
        const std::uint8_t type = nalType(b, hdr, codec);
        if (hevc ? isH265Vcl(type) : (type >= 1 && type <= 5)) {
            out.hasSlice = true;
            out.idr = hevc ? isH265Idr(type) : (type == 5);
            return out; // Everything we need precedes the first slice.
        }
        const bool sps = hevc ? type == 33 : type == 7;
        const bool vps = hevc && type == 32;
        if (sps && out.sps.empty()) {
            psStart = hdr;
            psKind = 1;
        } else if (vps && out.vps.empty()) {
            psStart = hdr;
            psKind = 2;
        }
        pos = hdr + 1;
    }
    closeParamSet(b.size());
    return out;
}

void VideoRelayCache::setCodec(VideoCodec codec) noexcept {
    if (codec == codec_) return;
    codec_ = codec;
    reset();
}

void VideoRelayCache::setConfig(std::span<const std::uint8_t> configBytes) {
    if (configBytes.empty()) return;
    const auto info = oviora::remoteplay::inspectAnnexB(configBytes, rpCodec());
    if (!info.valid || !info.hasConfig) return;
    cachedConfig_.assign(configBytes.begin(), configBytes.end());
}

void VideoRelayCache::reset() noexcept {
    cachedConfig_.clear();
    waitingForIdr_ = true;
}

std::optional<std::vector<std::uint8_t>> VideoRelayCache::processAccessUnit(
    std::span<const std::uint8_t> accessUnit,
    bool isIdr,
    bool lostOrRecovered) {
    if (accessUnit.empty()) return std::nullopt;
    const auto info = oviora::remoteplay::inspectAnnexB(accessUnit, rpCodec());
    if (!info.valid || !info.hasPicture) return std::nullopt;

    const bool effectiveIdr = isIdr || info.idr;
    if (waitingForIdr_ && !effectiveIdr) {
        return std::nullopt;
    }

    if (effectiveIdr && !info.hasConfig) {
        if (cachedConfig_.empty()) {
            waitingForIdr_ = true;
            return std::nullopt;
        }
        std::vector<std::uint8_t> combined;
        combined.reserve(cachedConfig_.size() + accessUnit.size());
        combined.insert(combined.end(), cachedConfig_.begin(), cachedConfig_.end());
        combined.insert(combined.end(), accessUnit.begin(), accessUnit.end());
        waitingForIdr_ = false;
        return combined;
    }

    if (lostOrRecovered && !effectiveIdr) ++lossyForwarded_;
    waitingForIdr_ = false;
    return std::vector<std::uint8_t>(accessUnit.begin(), accessUnit.end());
}

std::vector<AnnexBTestFrame> splitAnnexBFrames(std::span<const std::uint8_t> stream, VideoCodec codec) {
    std::vector<AnnexBTestFrame> frames;
    const bool hevc = codec == VideoCodec::H265;
    const auto nals = findNals(stream, codec);
    if (nals.empty()) return frames;

    std::vector<std::uint8_t> pendingConfig;
    std::vector<std::uint8_t> currentAu;
    bool currentHasSlice = false;
    bool currentIsIdr = false;

    const auto flushAu = [&]() {
        if (!currentHasSlice || currentAu.empty()) return;
        AnnexBTestFrame f;
        f.configBytes = pendingConfig;
        f.frameBytes = std::move(currentAu);
        f.isIdr = currentIsIdr;
        frames.push_back(std::move(f));
        currentAu.clear();
        pendingConfig.clear();
        currentHasSlice = false;
        currentIsIdr = false;
    };

    for (const auto& nal : nals) {
        const auto slice = stream.subspan(nal.startOffset, nal.endOffset - nal.startOffset);
        const bool aud = hevc ? nal.type == 35 : nal.type == 9;
        const bool config = hevc ? (nal.type >= 32 && nal.type <= 34) : (nal.type == 7 || nal.type == 8);
        const bool isSlice = hevc ? isH265Vcl(nal.type) : (nal.type >= 1 && nal.type <= 5);
        const bool idr = hevc ? isH265Idr(nal.type) : nal.type == 5;
        if (aud) {
            flushAu();
            continue;
        }
        if (config) {
            if (currentHasSlice) flushAu();
            appendSpan(pendingConfig, slice);
            continue;
        }
        if (hevc && nal.type == 39 /* prefix SEI: starts the next access unit */ && currentHasSlice) {
            flushAu();
        }
        if (isSlice && currentHasSlice) {
            // H.264: first_mb_in_slice == 0; H.265: first_slice_segment_in_pic_flag (first bit after the 2-byte header).
            const std::size_t at = nal.payloadOffset + (hevc ? 2u : 1u);
            const bool firstSliceOfPic = at < nal.endOffset && ((stream[at] & 0x80u) != 0);
            // (An IDR is not a new picture by itself: x264's sliced threads give one IDR many type-5 slices.)
            if (firstSliceOfPic) {
                flushAu();
            }
        }
        appendSpan(currentAu, slice);
        if (isSlice) {
            currentHasSlice = true;
            if (idr) currentIsIdr = true;
        }
    }
    flushAu();
    return frames;
}

} // namespace oviora::gecit
