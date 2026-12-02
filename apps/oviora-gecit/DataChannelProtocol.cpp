// SPDX-License-Identifier: GPL-3.0-only
#include "DataChannelProtocol.h"

#include <windows.h>

#include <algorithm>
#include <cmath>
#include <cstring>

namespace oviora::gecit {
namespace {

std::uint16_t readU16Le(const std::uint8_t* p) noexcept {
    return static_cast<std::uint16_t>(p[0]) | (static_cast<std::uint16_t>(p[1]) << 8);
}

std::int16_t readI16Le(const std::uint8_t* p) noexcept {
    const std::uint16_t u = readU16Le(p);
    std::int16_t s = 0;
    std::memcpy(&s, &u, sizeof(s));
    return s;
}

void wipeString(std::string& s) noexcept {
    if (!s.empty()) {
        SecureZeroMemory(s.data(), s.size());
        s.clear();
    }
}

} // namespace

bool KumandaSeqTracker::accept(std::uint8_t seq) noexcept {
    if (!initialized_) {
        initialized_ = true;
        lastSeq_ = seq;
        return true;
    }
    const std::uint8_t delta = static_cast<std::uint8_t>(seq - lastSeq_);
    if (delta == 0 || delta >= 128u) {
        return false;
    }
    lastSeq_ = seq;
    return true;
}

KumandaParseResult parseKumandaPacket(std::span<const std::uint8_t> data,
                                      KumandaSeqTracker& seqTracker,
                                      oviora::remoteplay::ControllerState& state) noexcept {
    if (data.empty()) return KumandaParseResult::Invalid;
    const std::uint8_t type = data[0];
    if (type == 1) {
        if (data.size() != 14) return KumandaParseResult::Invalid;
        const std::uint8_t seq = data[1];
        if (!seqTracker.accept(seq)) return KumandaParseResult::StaleSeq;

        state.inputActive = true;
        state.buttons = readU16Le(data.data() + 2);
        state.leftX = readI16Le(data.data() + 4);
        state.leftY = readI16Le(data.data() + 6);
        state.rightX = readI16Le(data.data() + 8);
        state.rightY = readI16Le(data.data() + 10);
        state.l2 = data[12];
        state.r2 = data[13];
        return KumandaParseResult::UpdatedState;
    }
    if (type == 2) {
        if (data.size() < 2) return KumandaParseResult::Invalid;
        const std::uint8_t count = data[1];
        if (count > 2 || data.size() != 2 + static_cast<std::size_t>(count) * 5) {
            return KumandaParseResult::Invalid;
        }
        state.inputActive = true;
        state.touches = {};
        for (std::size_t i = 0; i < count; ++i) {
            const std::size_t off = 2 + i * 5;
            const std::uint8_t rawId = data[off];
            const std::uint16_t rawX = readU16Le(data.data() + off + 1);
            const std::uint16_t rawY = readU16Le(data.data() + off + 3);
            state.touches[i].id = static_cast<std::int8_t>(rawId & 0x7Fu);
            state.touches[i].x = std::min<std::uint16_t>(rawX, 1919u);
            state.touches[i].y = std::min<std::uint16_t>(rawY, 941u);
        }
        return KumandaParseResult::UpdatedTouches;
    }
    return KumandaParseResult::Invalid;
}

KontrolIncomingType parseKontrolMessage(std::string_view text, BrowserStatsReport* stats) {
    // The channel is browser-controlled: cap the size before handing it to the JSON parser.
    if (text.size() > 4096) return KontrolIncomingType::Unknown;
    const auto j = nlohmann::json::parse(text, nullptr, false);
    if (!j.is_object()) return KontrolIncomingType::Unknown;
    const auto it = j.find("t");
    if (it == j.end() || !it->is_string()) return KontrolIncomingType::Unknown;
    const std::string& t = it->get_ref<const std::string&>();
    if (t == "idr") return KontrolIncomingType::Idr;
    if (t == "bye") return KontrolIncomingType::Bye;
    if (t == "stats") {
        if (stats) {
            const auto num = [&](const char* key, double lo, double hi) {
                const auto f = j.find(key);
                if (f == j.end() || !f->is_number()) return -1.0;
                const double v = f->get<double>();
                return (v >= lo && v <= hi) ? v : -1.0;
            };
            *stats = {};
            stats->loss = num("loss", 0.0, 1.0);
            stats->jitterMs = num("jitter_ms", 0.0, 60000.0);
            stats->fps = num("fps", 0.0, 1000.0);
            stats->decodeMs = num("decode_ms", 0.0, 60000.0);
        }
        return KontrolIncomingType::Stats;
    }
    return KontrolIncomingType::Unknown;
}

std::string makeKontrolStateJson(std::string_view state) {
    return nlohmann::json{{"t", "state"}, {"s", state}}.dump();
}

std::string makeKontrolRumbleJson(std::uint8_t left, std::uint8_t right) {
    return nlohmann::json{{"t", "rumble"}, {"l", left}, {"r", right}}.dump();
}

std::string makeKontrolErrorJson(std::string_view message) {
    return nlohmann::json{{"t", "error"}, {"m", message}}.dump();
}

std::string makeKontrolIdrJson() {
    return nlohmann::json{{"t", "idr"}}.dump();
}

std::string makeKontrolNetJson(int kbps, int rttMs, double loss) {
    const double roundedLoss = std::round(std::clamp(loss, 0.0, 1.0) * 1000.0) / 1000.0;
    return nlohmann::json{{"t", "net"}, {"kbps", std::max(kbps, 0)}, {"rtt_ms", rttMs}, {"loss", roundedLoss}}.dump();
}

std::string makeKontrolSuggestJson(std::string_view quality) {
    return nlohmann::json{{"t", "suggest"}, {"q", quality}}.dump();
}

std::string makeKontrolQualityJson(std::string_view quality, std::string_view why) {
    return nlohmann::json{{"t", "quality"}, {"q", quality}, {"why", why}}.dump();
}

namespace {
// Contract v2 section A; highest first.
constexpr VideoQualityStep kLadder[] = {
    {"1080p60", 1920, 1080, 60, 15000},
    {"1080p30", 1920, 1080, 30, 10000},
    {"720p60", 1280, 720, 60, 10000},
    {"720p30", 1280, 720, 30, 6000},
    {"540p60", 960, 540, 60, 5000},
};
} // namespace

const VideoQualityStep* findQualityStep(std::string_view label) noexcept {
    for (const auto& s : kLadder) {
        if (s.label == label) return &s;
    }
    return nullptr;
}

const VideoQualityStep* lowerQualityStep(std::string_view label) noexcept {
    // 1080p60 -> 720p60 is the contract's own example; 30 fps steps stay at 30 fps until 540p60
    // (5000 kbps) is the only thing left below them.
    std::string_view next;
    if (label == "1080p60") next = "720p60";
    else if (label == "1080p30") next = "720p30";
    else if (label == "720p60") next = "540p60";
    else if (label == "720p30") next = "540p60";
    return next.empty() ? nullptr : findQualityStep(next);
}

std::string qualityLabelFor(std::uint32_t width, std::uint32_t height, std::uint32_t fps) {
    const std::uint32_t rows = std::max(height, width * 9 / 16);
    if (rows < 700) return "540p60"; // The ladder has no 540p30.
    const bool sixty = fps == 0 || fps > 40;
    return std::string(rows >= 1000 ? "1080p" : "720p") + (sixty ? "60" : "30");
}

VideoQualityStep normalizeStartVideo(GwStartJob& job) noexcept {
    VideoQualityStep out{};
    if (const VideoQualityStep* step = findQualityStep(job.quality)) {
        out = *step;
        // PHP's kbps (a server setting) wins over the ladder default when `video` agrees with the label.
        if (job.bitrateKbps > 0 && job.height == step->height && job.fps == step->fps) out.kbps = job.bitrateKbps;
    } else {
        // Snap to the PS5's presets: 1080p, 720p or 540p.
        if (job.height >= 1000 || job.width >= 1700) out = *findQualityStep(job.fps == 30 ? "1080p30" : "1080p60");
        else if (job.height >= 700 || job.width >= 1200) out = *findQualityStep(job.fps == 30 ? "720p30" : "720p60");
        else out = *findQualityStep("540p60");
        if (job.bitrateKbps > 0) out.kbps = job.bitrateKbps;
    }
    out.kbps = std::clamp<std::uint32_t>(out.kbps, 1000u, 100000u);
    job.width = out.width;
    job.height = out.height;
    job.fps = out.fps;
    job.bitrateKbps = out.kbps;
    job.quality = std::string(out.label);
    return out;
}

std::string normalizeStartCodec(std::string_view codec) {
    std::string low;
    for (char c : codec.substr(0, 16)) low.push_back(static_cast<char>((c >= 'A' && c <= 'Z') ? c - 'A' + 'a' : c));
    return (low == "h265" || low == "hevc") ? "h265" : "h264";
}

GwStartJob::~GwStartJob() { wipeToken(); }

GwStartJob::GwStartJob(GwStartJob&& other) noexcept
    : wsid(std::move(other.wsid)),
      psnDuid(std::move(other.psnDuid)),
      psnAccountIdB64(std::move(other.psnAccountIdB64)),
      psnToken(std::move(other.psnToken)),
      nickname(std::move(other.nickname)),
      width(other.width),
      height(other.height),
      fps(other.fps),
      bitrateKbps(other.bitrateKbps),
      codec(std::move(other.codec)),
      quality(std::move(other.quality)) {
    other.wipeToken();
}

GwStartJob& GwStartJob::operator=(GwStartJob&& other) noexcept {
    if (this == &other) return *this;
    wipeToken();
    wsid = std::move(other.wsid);
    psnDuid = std::move(other.psnDuid);
    psnAccountIdB64 = std::move(other.psnAccountIdB64);
    psnToken = std::move(other.psnToken);
    nickname = std::move(other.nickname);
    width = other.width;
    height = other.height;
    fps = other.fps;
    bitrateKbps = other.bitrateKbps;
    codec = std::move(other.codec);
    quality = std::move(other.quality);
    other.wipeToken();
    return *this;
}

void GwStartJob::wipeToken() noexcept {
    wipeString(psnToken);
}

bool isValidWsid(std::string_view wsid) noexcept {
    if (wsid.empty() || wsid.size() > 64) return false;
    return std::all_of(wsid.begin(), wsid.end(), [](char c) {
        return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F') || c == '-' || c == '_';
    });
}

std::string shortWsid(std::string_view wsid) {
    return std::string(wsid.substr(0, std::min<std::size_t>(8, wsid.size())));
}

static std::optional<GwPollResponse> parseGwPollResponseImpl(std::string_view jsonText, std::string* error);

// A field of an unexpected type (e.g. a number where text is expected) made nlohmann throw inside the Qt callback,
// which ended the process: the whole reply is dropped instead and the next poll goes on
std::optional<GwPollResponse> parseGwPollResponse(std::string_view jsonText, std::string* error) {
    try {
        return parseGwPollResponseImpl(jsonText, error);
    } catch (const std::exception&) {
        if (error) *error = "gw_poll yaniti beklenmeyen alan turu iceriyor";
        return std::nullopt;
    }
}

static std::optional<GwPollResponse> parseGwPollResponseImpl(std::string_view jsonText, std::string* error) {
    const auto root = nlohmann::json::parse(jsonText, nullptr, false);
    if (root.is_discarded() || !root.is_object()) {
        if (error) *error = "gw_poll yaniti JSON nesnesi degil";
        return std::nullopt;
    }

    GwPollResponse out;
    if (const auto it = root.find("last"); it != root.end() && it->is_number_integer()) {
        out.last = it->get<std::int64_t>();
    }
    const auto jobsIt = root.find("jobs");
    if (jobsIt == root.end()) return out;
    if (!jobsIt->is_array()) {
        if (error) *error = "gw_poll jobs dizi degil";
        return std::nullopt;
    }

    for (const auto& item : *jobsIt) {
        if (!item.is_object()) continue;
        const std::string type = item.value("type", "");

        if (type == "start") {
            const std::string wsid = item.value("wsid", "");
            if (!isValidWsid(wsid)) continue;
            const auto psnIt = item.find("psn");
            if (psnIt == item.end() || !psnIt->is_object()) continue;

            GwJob job;
            job.type = GwJob::Type::Start;
            job.start.wsid = wsid;
            job.start.psnDuid = psnIt->value("duid", "");
            job.start.psnAccountIdB64 = psnIt->value("account_id", "");
            job.start.psnToken = psnIt->value("token", "");
            job.start.nickname = psnIt->value("nickname", "");

            if (const auto vidIt = item.find("video"); vidIt != item.end() && vidIt->is_object()) {
                job.start.width = vidIt->value("width", 1920u);
                job.start.height = vidIt->value("height", 1080u);
                job.start.fps = vidIt->value("fps", 60u);
                job.start.bitrateKbps = vidIt->value("kbps", 15000u);
                if (const auto vc = vidIt->find("codec"); vc != vidIt->end() && vc->is_string()) {
                    job.start.codec = normalizeStartCodec(vc->get<std::string>());
                }
                if (const auto vq = vidIt->find("quality"); vq != vidIt->end() && vq->is_string()) {
                    job.start.quality = vq->get<std::string>();
                }
            }
            if (const auto qIt = item.find("quality"); qIt != item.end() && qIt->is_string()) {
                job.start.quality = qIt->get<std::string>();
            }
            if (const auto cIt = item.find("codec"); cIt != item.end() && cIt->is_string()) {
                job.start.codec = normalizeStartCodec(cIt->get<std::string>());
            }
            out.jobs.push_back(std::move(job));
        } else if (type == "signal") {
            const auto dataIt = item.find("data");
            if (dataIt == item.end() || !dataIt->is_object()) continue;

            const std::string wsid = item.value("wsid", "");
            if (!isValidWsid(wsid)) continue;

            GwJob job;
            job.type = GwJob::Type::Signal;
            job.signal.wsid = wsid;
            job.signal.data = *dataIt;
            out.jobs.push_back(std::move(job));
        } else if (type == "stop") {
            const std::string wsid = item.value("wsid", "");
            if (!isValidWsid(wsid)) continue;
            GwJob job;
            job.type = GwJob::Type::Stop;
            job.stop.wsid = wsid;
            job.stop.reason = item.value("reason", "");
            out.jobs.push_back(std::move(job));
        }
        // Any other type (e.g. the removed izlet_* / izle_* jobs) is skipped
    }
    return out;
}

} // namespace oviora::gecit
