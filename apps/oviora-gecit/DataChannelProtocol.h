// SPDX-License-Identifier: GPL-3.0-only
#pragma once

#include "oviora/remoteplay/Types.h"

#include <nlohmann/json.hpp>

#include <cstdint>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <vector>

namespace oviora::gecit {

// Tracks 8-bit modular sequence numbers on the unreliable `kumanda` channel.
class KumandaSeqTracker {
public:
    bool accept(std::uint8_t seq) noexcept;
    void reset() noexcept {
        initialized_ = false;
        lastSeq_ = 0;
    }

private:
    bool initialized_ = false;
    std::uint8_t lastSeq_ = 0;
};

enum class KumandaParseResult {
    UpdatedState,
    UpdatedTouches,
    StaleSeq,
    Invalid
};

// Parses a binary `kumanda` DataChannel packet (contract section 4):
//  - type 1 (14 bytes, LE): u8 1 | u8 seq | u16 buttons | i16 lx | i16 ly | i16 rx | i16 ry | u8 l2 | u8 r2
//  - type 2 (2 + 5*n bytes, LE): u8 2 | u8 n | n * (u8 id | u16 x | u16 y), n <= 2
KumandaParseResult parseKumandaPacket(std::span<const std::uint8_t> data,
                                      KumandaSeqTracker& seqTracker,
                                      oviora::remoteplay::ControllerState& state) noexcept;

enum class KontrolIncomingType {
    Unknown,
    Idr,
    Bye,
    Stats
};

// Browser getStats() summary sent on `kontrol` every 5 s (contract v2 section E):
// {"t":"stats","loss":0..1,"jitter_ms":n,"fps":n,"decode_ms":n}. Missing or invalid fields stay -1.
struct BrowserStatsReport {
    double loss = -1.0;
    double jitterMs = -1.0;
    double fps = -1.0;
    double decodeMs = -1.0;
};

// `stats` (optional) is filled only when the message is a valid `stats` report.
KontrolIncomingType parseKontrolMessage(std::string_view text, BrowserStatsReport* stats = nullptr);
std::string makeKontrolStateJson(std::string_view state);
std::string makeKontrolRumbleJson(std::uint8_t left, std::uint8_t right);
std::string makeKontrolErrorJson(std::string_view message);
std::string makeKontrolIdrJson();
// Contract v2 section E (gateway -> browser).
std::string makeKontrolNetJson(int kbps, int rttMs, double loss);
std::string makeKontrolSuggestJson(std::string_view quality);
std::string makeKontrolQualityJson(std::string_view quality, std::string_view why);

// Quality ladder (contract v2 section A). Ordered from highest to lowest.
struct VideoQualityStep {
    std::string_view label;
    std::uint32_t width;
    std::uint32_t height;
    std::uint32_t fps;
    std::uint32_t kbps;
};
const VideoQualityStep* findQualityStep(std::string_view label) noexcept;
// The step to suggest when the current one does not fit the browser's path, or nullptr at the
// bottom. Keeps 60 fps where it can (games suffer more from 30 fps than from 540p).
const VideoQualityStep* lowerQualityStep(std::string_view label) noexcept;
// Label of the ladder step closest to a stream (e.g. from the PS5 SPS + measured fps).
std::string qualityLabelFor(std::uint32_t width, std::uint32_t height, std::uint32_t fps);

struct GwStartJob {
    std::string wsid;
    std::string psnDuid;
    std::string psnAccountIdB64;
    std::string psnToken;
    std::string nickname;
    std::uint32_t width = 1920;
    std::uint32_t height = 1080;
    std::uint32_t fps = 60;
    std::uint32_t bitrateKbps = 15000;
    std::string codec = "h264"; // "h264" | "h265" (contract v3 G; anything else = h264)
    std::string quality; // Optional ladder label ("720p60"); empty when PHP sent only `video`.

    GwStartJob() = default;
    ~GwStartJob();
    GwStartJob(const GwStartJob&) = delete;
    GwStartJob& operator=(const GwStartJob&) = delete;
    GwStartJob(GwStartJob&& other) noexcept;
    GwStartJob& operator=(GwStartJob&& other) noexcept;

    void wipeToken() noexcept;
};

struct GwSignalJob {
    std::string wsid;
    nlohmann::json data;
};

struct GwStopJob {
    std::string wsid;
    std::string reason;
};

struct GwJob {
    enum class Type { Start, Signal, Stop };
    Type type = Type::Stop;
    GwStartJob start;
    GwSignalJob signal;
    GwStopJob stop;
};

struct GwPollResponse {
    std::int64_t last = 0;
    std::vector<GwJob> jobs;
};

// Snaps a start job's video to a profile the PS5 session API can produce (1920x1080, 1280x720 or
// 960x540; 30 or 60 fps; 1000..100000 kbps). A valid `quality` label wins over `video`, a missing
// kbps takes the ladder default. Returns the step that was applied.
VideoQualityStep normalizeStartVideo(GwStartJob& job) noexcept;

// `video.codec` of a start job: "h265" for h265/hevc (any case), "h264" for everything else.
std::string normalizeStartCodec(std::string_view codec);

bool isValidWsid(std::string_view wsid) noexcept;
std::string shortWsid(std::string_view wsid);

// Parses `{jobs:[...], last:...}` from `gw_poll`.
std::optional<GwPollResponse> parseGwPollResponse(std::string_view jsonText, std::string* error = nullptr);

} // namespace oviora::gecit
