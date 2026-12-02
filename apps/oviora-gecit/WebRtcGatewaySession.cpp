// SPDX-License-Identifier: GPL-3.0-only
#include "WebRtcGatewaySession.h"

#include "oviora/Log.h"

#include <windows.h>

#include <algorithm>
#include <array>
#include <bit>
#include <cctype>
#include <cmath>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <format>
#include <mutex>
#include <random>

namespace oviora::gecit {
namespace {

using Clock = std::chrono::steady_clock;
using namespace std::chrono_literals;

constexpr rtc::SSRC kVideoSsrc = 0x56494431u;
constexpr rtc::SSRC kAudioSsrc = 0x41554431u;
// Contract v2 D: a dropped browser link keeps the session (and the PS5 link) this long.
constexpr auto kDisconnectGrace = 15s;
// Browsers send RTCP receiver reports about once a second (plus REMB / NACK / PLI); a gap this
// long with ICE still "connected" means the path is dead (phone locked, Wi-Fi to LTE switch).
// libjuice itself only notices after its 30 s consent timeout.
constexpr auto kFeedbackGap = 4s;
// NACK history = libdatachannel's outbound SRTP replay window (1024): libsrtp refuses to protect a
// retransmission older than that ("replay_old"), so a longer history could never be sent. 1024
// packets are ~0.65 s at 15 Mbit/s (~0.4 s with the library default of 512), enough for a NACK
// round trip on a 300 ms path.
constexpr std::size_t kVideoNackHistory = 1024;
constexpr const char* kPlayoutDelayUri = "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay";

std::string asciiLower(std::string_view s) {
    std::string out(s);
    for (char& c : out) {
        c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
    }
    return out;
}

int envInt(const char* name, int fallback) {
    char buf[64] = {};
    const DWORD n = GetEnvironmentVariableA(name, buf, sizeof(buf));
    if (n == 0 || n >= sizeof(buf)) return fallback;
    char* end = nullptr;
    const long v = std::strtol(buf, &end, 10);
    return (end && end != buf) ? static_cast<int>(v) : fallback;
}

std::string envString(const char* name) {
    char buf[64] = {};
    const DWORD n = GetEnvironmentVariableA(name, buf, sizeof(buf));
    return (n == 0 || n >= sizeof(buf)) ? std::string() : std::string(buf, n);
}

// Process-wide tunables, read once. All default to production behaviour.
struct GatewayEnv {
    bool pacing = true;
    bool playoutDelay = true;
    std::uint16_t playoutMin = 0; // 10 ms units (RTP header extension semantics)
    std::uint16_t playoutMax = 0;
    bool congestionHook = false;
    int testLossPermille = 0;
    int testDropFrameEvery = 0;

    static const GatewayEnv& get() {
        static const GatewayEnv env = [] {
            GatewayEnv e;
            e.pacing = envInt("OVIORA_GECIT_PACING", 1) != 0;
            // "min,max" in 10 ms units; "kapali" disables the extension. min=max=0 asks the
            // browser to render as soon as a frame is decodable (game streaming, no smoothing).
            const std::string pd = envString("OVIORA_GECIT_PLAYOUT_DELAY");
            if (pd == "kapali" || pd == "off") {
                e.playoutDelay = false;
            } else if (const auto comma = pd.find(','); comma != std::string::npos) {
                e.playoutMin = static_cast<std::uint16_t>(std::clamp(std::atoi(pd.substr(0, comma).c_str()), 0, 4095));
                e.playoutMax = static_cast<std::uint16_t>(std::clamp(std::atoi(pd.substr(comma + 1).c_str()), 0, 4095));
                if (e.playoutMax < e.playoutMin) e.playoutMax = e.playoutMin;
            }
            e.congestionHook = envInt("OVIORA_GECIT_PS5_KAYIP_KANCASI", 0) == 1;
            e.testLossPermille = std::clamp(envInt("OVIORA_GECIT_TEST_KAYIP", 0), 0, 500);
            e.testDropFrameEvery = std::clamp(envInt("OVIORA_GECIT_TEST_KARE_ATLA", 0), 0, 100000);
            if (e.testDropFrameEvery == 1) e.testDropFrameEvery = 2;
            if (e.testLossPermille || e.testDropFrameEvery) {
                oviora::log::warn("gecit-webrtc", std::format("TEST fault injection active: rtpLossPermille={} dropFrameEvery={}",
                                                              e.testLossPermille, e.testDropFrameEvery));
            }
            return e;
        }();
        return env;
    }
};

void initRtcLoggingOnce() {
    static std::once_flag once;
    std::call_once(once, [] {
        // Keep libdatachannel quiet by default so SDP/ICE IP addresses never enter gecit.log.
        const bool debug = GetEnvironmentVariableA("OVIORA_GECIT_RTC_DEBUG", nullptr, 0) > 0;
        rtc::InitLogger(debug ? rtc::LogLevel::Warning : rtc::LogLevel::None,
                        [](rtc::LogLevel level, std::string text) {
                            if (level <= rtc::LogLevel::Error) {
                                oviora::log::warn("gecit-rtc", text);
                            }
                        });
    });
}

void stripOtherPayloadTypes(rtc::Description::Media& media, int keepPt) {
    const auto allPts = media.payloadTypes();
    for (int pt : allPts) {
        if (pt != keepPt && media.hasPayloadType(pt)) {
            media.removeRtpMap(pt);
        }
    }
}

std::string normalizeCandidateAttr(std::string cand) {
    if (cand.rfind("a=", 0) == 0) cand.erase(0, 2);
    while (!cand.empty() && (cand.back() == '\r' || cand.back() == '\n' || cand.back() == ' ')) {
        cand.pop_back();
    }
    return cand;
}

std::uint32_t readBe32(const std::uint8_t* p) noexcept {
    return (std::uint32_t(p[0]) << 24) | (std::uint32_t(p[1]) << 16) | (std::uint32_t(p[2]) << 8) | p[3];
}

std::uint16_t readBe16(const std::uint8_t* p) noexcept {
    return static_cast<std::uint16_t>((p[0] << 8) | p[1]);
}

// Middle 32 bits of the current NTP time, on the same clock RtcpSrReporter stamps SRs with.
std::uint32_t ntpMiddle32Now() noexcept {
    const double secs = std::chrono::duration<double>(std::chrono::system_clock::now().time_since_epoch()).count();
    const auto ntp = static_cast<std::uint64_t>(std::floor((secs + 2208988800.0) * 4294967296.0));
    return static_cast<std::uint32_t>(ntp >> 16);
}

// --- H.264 profile matching (RFC 6184 profile-level-id) ------------------------------------
enum class H264Family { ConstrainedBaseline, Baseline, Main, ConstrainedHigh, High, High444, Other };

H264Family h264Family(std::uint8_t profileIdc, std::uint8_t iop) noexcept {
    switch (profileIdc) {
    case 0x42: return (iop & 0x40) ? H264Family::ConstrainedBaseline : H264Family::Baseline;
    case 0x4D: return H264Family::Main;
    case 0x64: return ((iop & 0x0C) == 0x0C) ? H264Family::ConstrainedHigh : H264Family::High;
    case 0xF4: return H264Family::High444;
    default: return H264Family::Other;
    }
}

const char* h264FamilyName(H264Family f) noexcept {
    switch (f) {
    case H264Family::ConstrainedBaseline: return "constrained-baseline";
    case H264Family::Baseline: return "baseline";
    case H264Family::Main: return "main";
    case H264Family::ConstrainedHigh: return "constrained-high";
    case H264Family::High: return "high";
    case H264Family::High444: return "high-444";
    default: return "other";
    }
}

std::optional<std::array<std::uint8_t, 3>> parseProfileLevelId(std::string_view hex) noexcept {
    if (hex.size() < 6) return std::nullopt;
    std::array<std::uint8_t, 3> out{};
    for (int i = 0; i < 3; ++i) {
        unsigned v = 0;
        for (int k = 0; k < 2; ++k) {
            const char c = hex[std::size_t(i * 2 + k)];
            v <<= 4;
            if (c >= '0' && c <= '9') v |= unsigned(c - '0');
            else if (c >= 'a' && c <= 'f') v |= unsigned(c - 'a' + 10);
            else if (c >= 'A' && c <= 'F') v |= unsigned(c - 'A' + 10);
            else return std::nullopt;
        }
        out[std::size_t(i)] = static_cast<std::uint8_t>(v);
    }
    return out;
}

// Offered profiles in order of preference for a given stream profile: the exact family first,
// then the closest decoder superset, then (risky) subsets. A decoder negotiated for a lower
// profile than the stream is what breaks hardware decoders (iOS VideoToolbox, Android
// MediaCodec); High 4:4:4 is a superset but often software-only, so it ranks late.
int familyPreference(H264Family stream, H264Family offered) noexcept {
    using F = H264Family;
    static constexpr F kHigh[] = {F::High, F::ConstrainedHigh, F::Main, F::High444, F::ConstrainedBaseline, F::Baseline};
    static constexpr F kCHigh[] = {F::ConstrainedHigh, F::High, F::High444, F::Main, F::ConstrainedBaseline, F::Baseline};
    static constexpr F kMain[] = {F::Main, F::High, F::ConstrainedHigh, F::High444, F::ConstrainedBaseline, F::Baseline};
    static constexpr F kCb[] = {F::ConstrainedBaseline, F::Baseline, F::Main, F::ConstrainedHigh, F::High, F::High444};
    static constexpr F kBase[] = {F::Baseline, F::ConstrainedBaseline, F::Main, F::High, F::ConstrainedHigh, F::High444};
    static constexpr F k444[] = {F::High444, F::High, F::ConstrainedHigh, F::Main, F::ConstrainedBaseline, F::Baseline};
    const F* order = kHigh;
    switch (stream) {
    case F::ConstrainedHigh: order = kCHigh; break;
    case F::Main: order = kMain; break;
    case F::ConstrainedBaseline: order = kCb; break;
    case F::Baseline: order = kBase; break;
    case F::High444: order = k444; break;
    default: break;
    }
    for (int i = 0; i < 6; ++i) {
        if (order[i] == offered) return 60 - i * 10;
    }
    return 0;
}

// --- H.265 fmtp (RFC 7798) ------------------------------------------------------------------
// `key=value` pairs of all fmtp lines of one payload type, in order, keys lower-cased.
std::vector<std::pair<std::string, std::string>> fmtpPairs(const std::vector<std::string>& fmtps) {
    std::vector<std::pair<std::string, std::string>> out;
    for (const auto& line : fmtps) {
        std::size_t pos = 0;
        while (pos <= line.size()) {
            const std::size_t end = std::min(line.find(';', pos), line.size());
            std::string item = line.substr(pos, end - pos);
            while (!item.empty() && item.front() == ' ') item.erase(item.begin());
            while (!item.empty() && (item.back() == ' ' || item.back() == '\r' || item.back() == '\n')) item.pop_back();
            if (!item.empty()) {
                const auto eq = item.find('=');
                if (eq == std::string::npos) out.emplace_back(asciiLower(item), std::string());
                else out.emplace_back(asciiLower(item.substr(0, eq)), item.substr(eq + 1));
            }
            pos = end + 1;
        }
    }
    return out;
}

int fmtpInt(const std::vector<std::pair<std::string, std::string>>& kv, std::string_view key, int fallback) {
    for (const auto& [k, v] : kv) {
        if (k != key) continue;
        char* end = nullptr;
        const long n = std::strtol(v.c_str(), &end, 10);
        return (end && end != v.c_str()) ? static_cast<int>(n) : fallback;
    }
    return fallback;
}

std::string fmtpString(const std::vector<std::pair<std::string, std::string>>& kv, std::string_view key) {
    for (const auto& [k, v] : kv) {
        if (k == key) return v;
    }
    return {};
}

const char* h265ProfileName(int profileId) noexcept {
    switch (profileId) {
    case 1: return "main";
    case 2: return "main10";
    case 3: return "main-still";
    case 4: return "rext";
    default: return "other";
    }
}

} // namespace

// ---------------------------------------------------------------------------------------------
// Browser-leg monitor: fed by RTCP from both tracks and by DataChannel traffic.
struct WebRtcGatewaySession::LinkMonitor {
    std::mutex mutex;
    Clock::time_point lastActivity{};
    bool activitySeen = false;
    double fractionLost = -1.0;
    Clock::time_point rrAt{};
    int rttMs = -1;
    Clock::time_point rttAt{};
    std::uint64_t rembBps = 0;
    Clock::time_point rembAt{};
    std::atomic<std::uint64_t> plis{0};
    std::atomic<std::uint64_t> firs{0};
    std::atomic<std::uint64_t> nacked{0};

    void touch() {
        std::lock_guard lock(mutex);
        lastActivity = Clock::now();
        activitySeen = true;
    }
    void resetActivity() {
        std::lock_guard lock(mutex);
        activitySeen = false;
        fractionLost = -1.0;
        rttMs = -1;
        rembBps = 0;
    }
};

namespace {

// Replaces rtc::PliHandler, which ignores RFC 5104 FIR (PT 206, FMT 4) - the keyframe request
// some browsers (and Safari after decoder resets) send. Also reads receiver reports and REMB.
class FeedbackHandler final : public rtc::MediaHandler {
public:
    FeedbackHandler(rtc::SSRC ssrc, bool reportsLoss, std::shared_ptr<WebRtcGatewaySession::LinkMonitor> monitor,
                    std::function<void()> onKeyframeRequest)
        : ssrc_(ssrc), reportsLoss_(reportsLoss), monitor_(std::move(monitor)), onKeyframe_(std::move(onKeyframeRequest)) {}

    void incoming(rtc::message_vector& messages, const rtc::message_callback&) override {
        for (const auto& m : messages) {
            if (!m || m->type != rtc::Message::Control || m->empty()) continue;
            const auto fb = WebRtcGatewaySession::parseRtcpFeedback(
                {reinterpret_cast<const std::uint8_t*>(m->data()), m->size()}, ssrc_);
            monitor_->touch();
            if (fb.nackedPackets) monitor_->nacked.fetch_add(std::uint64_t(fb.nackedPackets), std::memory_order_relaxed);
            if (reportsLoss_ && (fb.hasReport || fb.rembBps)) {
                const auto now = Clock::now();
                std::lock_guard lock(monitor_->mutex);
                if (fb.hasReport) {
                    monitor_->fractionLost = fb.fractionLost;
                    monitor_->rrAt = now;
                    if (fb.lastSr != 0) {
                        const std::uint32_t rtt = ntpMiddle32Now() - fb.lastSr - fb.delaySinceSr;
                        if (rtt < 655360u) { // < 10 s, otherwise a stale/garbled LSR
                            monitor_->rttMs = static_cast<int>((std::uint64_t(rtt) * 1000u) >> 16);
                            monitor_->rttAt = now;
                        }
                    }
                }
                if (fb.rembBps) {
                    monitor_->rembBps = *fb.rembBps;
                    monitor_->rembAt = now;
                }
            }
            if (fb.plis) monitor_->plis.fetch_add(std::uint64_t(fb.plis), std::memory_order_relaxed);
            if (fb.firs) monitor_->firs.fetch_add(std::uint64_t(fb.firs), std::memory_order_relaxed);
            if ((fb.plis || fb.firs) && onKeyframe_) onKeyframe_();
        }
    }

private:
    rtc::SSRC ssrc_;
    bool reportsLoss_;
    std::shared_ptr<WebRtcGatewaySession::LinkMonitor> monitor_;
    std::function<void()> onKeyframe_;
};

} // namespace

// ---------------------------------------------------------------------------------------------
// Video pacer. The PS5 hands over a whole frame at once (an IDR can be 100-300 KB); written to
// the socket in one burst it overflows shallow router/modem queues on the uplink and on the
// browser's access link, i.e. self-inflicted loss that then costs NACKs, PLIs and IDRs. Packets
// are spread at ~4x the stream's average rate (at least 16 Mbit/s) after a 12 KB burst, so a
// P frame leaves in a few ms and an IDR in a few tens of ms; nothing waits longer than 40 ms.
// The thread only touches the shared State, so the handler can die on any thread.
class WebRtcGatewaySession::VideoPacer final : public rtc::MediaHandler {
public:
    VideoPacer(bool enabled, int lossPermille) : st_(std::make_shared<State>()) {
        st_->enabled = enabled;
        st_->lossPermille = lossPermille;
        if (enabled) {
            st_->wake = CreateEventW(nullptr, FALSE, FALSE, nullptr);
            st_->timer = CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
            if (!st_->timer) st_->timer = CreateWaitableTimerW(nullptr, FALSE, nullptr);
            if (st_->wake && st_->timer) {
                thread_ = std::thread([st = st_] { run(st); });
            } else {
                st_->enabled = false; // No pacing rather than no video.
            }
        }
    }
    ~VideoPacer() override { stop(); }

    void stop() {
        {
            std::lock_guard lock(st_->mutex);
            st_->stop = true;
            st_->queue.clear();
        }
        if (st_->wake) SetEvent(st_->wake);
        if (thread_.joinable()) {
            if (thread_.get_id() == std::this_thread::get_id()) thread_.detach();
            else thread_.join();
        }
    }

    int meanQueueMs() const {
        std::lock_guard lock(st_->mutex);
        return st_->lastMeanDelayMs;
    }

    void outgoing(rtc::message_vector& messages, const rtc::message_callback& send) override {
        if (!st_->enabled && st_->lossPermille == 0) return;
        bool wake = false;
        {
            std::lock_guard lock(st_->mutex);
            if (st_->stop) return;
            st_->send = send;
            const auto now = Clock::now();
            refill(*st_, now);
            rtc::message_vector out;
            out.reserve(messages.size());
            for (auto& m : messages) {
                if (!m || m->type == rtc::Message::Control) {
                    out.push_back(std::move(m));
                    continue;
                }
                st_->countBytes(now, m->size());
                if (st_->dropForTest()) continue;
                if (!st_->enabled || (st_->queue.empty() && !st_->sending && st_->budget > 0.0)) {
                    st_->budget -= double(m->size());
                    st_->recordDelay(now, 0.0);
                    out.push_back(std::move(m));
                } else {
                    st_->queue.emplace_back(std::move(m), now);
                    wake = true;
                }
            }
            messages.swap(out);
        }
        if (wake) SetEvent(st_->wake);
    }

private:
    static constexpr double kBurstBytes = 12000.0;
    static constexpr double kMinRateBytes = 2'000'000.0; // 16 Mbit/s
    static constexpr auto kMaxDelay = 40ms;

    struct State {
        mutable std::mutex mutex;
        std::deque<std::pair<rtc::message_ptr, Clock::time_point>> queue;
        rtc::message_callback send;
        bool enabled = true;
        bool stop = false;
        bool sending = false;
        double budget = kBurstBytes;
        Clock::time_point last = Clock::now();
        std::array<std::uint64_t, 4> buckets{}; // 250 ms each -> ~1 s input rate
        Clock::time_point bucketStart = Clock::now();
        std::size_t bucketIdx = 0;
        double delaySumMs = 0.0;
        std::uint64_t delayCount = 0;
        Clock::time_point delayWindowStart = Clock::now();
        int lastMeanDelayMs = 0;
        int lossPermille = 0;
        std::minstd_rand rng{0x0071u};
        HANDLE wake = nullptr;
        HANDLE timer = nullptr;

        ~State() {
            if (wake) CloseHandle(wake);
            if (timer) CloseHandle(timer);
        }
        void countBytes(Clock::time_point now, std::size_t n) {
            while (now - bucketStart >= 250ms) {
                bucketStart += 250ms;
                bucketIdx = (bucketIdx + 1) % buckets.size();
                buckets[bucketIdx] = 0;
                if (now - bucketStart > 2s) { // Idle: restart the window.
                    buckets.fill(0);
                    bucketStart = now;
                }
            }
            buckets[bucketIdx] += n;
        }
        double rateBytesPerSec() const {
            std::uint64_t sum = 0;
            for (auto b : buckets) sum += b;
            return std::max(kMinRateBytes, 4.0 * double(sum));
        }
        void recordDelay(Clock::time_point now, double ms) {
            delaySumMs += ms;
            ++delayCount;
            if (now - delayWindowStart >= 1s) {
                lastMeanDelayMs = delayCount ? int(std::lround(delaySumMs / double(delayCount))) : 0;
                delaySumMs = 0.0;
                delayCount = 0;
                delayWindowStart = now;
            }
        }
        bool dropForTest() {
            return lossPermille > 0 && int(rng() % 1000u) < lossPermille;
        }
    };

    static void refill(State& s, Clock::time_point now) {
        const double dt = std::chrono::duration<double>(now - s.last).count();
        s.budget = std::min(kBurstBytes, s.budget + dt * s.rateBytesPerSec());
        s.last = now;
    }

    static void run(std::shared_ptr<State> st) {
        std::vector<rtc::message_ptr> batch;
        for (;;) {
            bool idle = false;
            {
                std::lock_guard lock(st->mutex);
                if (st->stop) return;
                idle = st->queue.empty();
            }
            if (idle) {
                WaitForSingleObject(st->wake, 100);
            } else {
                LARGE_INTEGER due;
                due.QuadPart = -10000; // 1 ms
                if (SetWaitableTimer(st->timer, &due, 0, nullptr, nullptr, FALSE)) {
                    const HANDLE hs[2] = {st->wake, st->timer};
                    WaitForMultipleObjects(2, hs, FALSE, 5);
                } else {
                    Sleep(1);
                }
            }
            rtc::message_callback send;
            {
                std::lock_guard lock(st->mutex);
                if (st->stop) return;
                const auto now = Clock::now();
                refill(*st, now);
                while (!st->queue.empty() && (st->budget > 0.0 || now - st->queue.front().second >= kMaxDelay)) {
                    auto& [msg, at] = st->queue.front();
                    st->budget -= double(msg->size());
                    st->recordDelay(now, std::chrono::duration<double, std::milli>(now - at).count());
                    batch.push_back(std::move(msg));
                    st->queue.pop_front();
                }
                if (batch.empty()) continue;
                st->sending = true;
                send = st->send;
            }
            for (auto& m : batch) {
                try {
                    if (send) send(std::move(m));
                } catch (const std::exception&) {
                    // Track closed underneath us; the queue is dropped on the next stop().
                }
            }
            batch.clear();
            std::lock_guard lock(st->mutex);
            st->sending = false;
        }
    }

    std::shared_ptr<State> st_;
    std::thread thread_;
};

// ---------------------------------------------------------------------------------------------

int WebRtcGatewaySession::selectH264PayloadType(const rtc::Description::Media& media,
                                                std::optional<H264SpsInfo> stream) {
    const H264Family streamFamily = stream ? h264Family(stream->profileIdc, stream->constraintFlags) : H264Family::High;
    int bestPt = -1;
    int bestScore = -1;
    for (int pt : media.payloadTypes()) {
        if (!media.hasPayloadType(pt)) continue;
        const auto* rm = media.rtpMap(pt);
        if (!rm || asciiLower(rm->format) != "h264") continue;

        bool packetizationMode1 = false;
        bool asymmetry = false;
        std::string profileLevelId = "42001f"; // RFC 6184 default when absent (Baseline)
        for (const auto& fmtp : rm->fmtps) {
            const std::string low = asciiLower(fmtp);
            if (low.find("packetization-mode=1") != std::string::npos) packetizationMode1 = true;
            if (low.find("level-asymmetry-allowed=1") != std::string::npos) asymmetry = true;
            const auto pos = low.find("profile-level-id=");
            if (pos != std::string::npos) profileLevelId = low.substr(pos + 17, 6);
        }
        const auto plid = parseProfileLevelId(profileLevelId);
        const H264Family offered = plid ? h264Family((*plid)[0], (*plid)[1]) : H264Family::Other;

        // packetization-mode=1 dominates: mode 0 (single NAL per packet) cannot carry a 1080p IDR.
        // The PS5 streams at level 4.x; asymmetry lets the browser accept above its offered level.
        const int score = (packetizationMode1 ? 1000 : 100) + familyPreference(streamFamily, offered) + (asymmetry ? 1 : 0);
        if (score > bestScore) {
            bestScore = score;
            bestPt = pt;
        }
    }
    return bestPt;
}

int WebRtcGatewaySession::selectH265PayloadType(const rtc::Description::Media& media,
                                                std::optional<H265StreamInfo> stream) {
    // The PS5's SDR HEVC is Main (profile 1), Main tier; assumed until its SPS is known.
    const int streamProfile = (stream && stream->profileIdc) ? stream->profileIdc : 1;
    const int streamTier = stream ? stream->tierFlag : 0;
    const int streamLevel = (stream && stream->levelIdc) ? stream->levelIdc : 0;
    int bestPt = -1;
    int bestScore = -1;
    for (int pt : media.payloadTypes()) {
        if (!media.hasPayloadType(pt)) continue;
        const auto* rm = media.rtpMap(pt);
        if (!rm) continue;
        const std::string fmt = asciiLower(rm->format);
        if (fmt != "h265" && fmt != "hevc") continue;
        const auto kv = fmtpPairs(rm->fmtps);
        // RFC 7798 defaults: profile-space 0, profile-id 1, tier-flag 0, level-id 93, tx-mode SRST.
        if (fmtpInt(kv, "profile-space", 0) != 0) continue;
        const std::string txMode = asciiLower(fmtpString(kv, "tx-mode"));
        if (!txMode.empty() && txMode != "srst") continue; // Single RTP stream only.
        const int profile = fmtpInt(kv, "profile-id", 1);
        const int tier = fmtpInt(kv, "tier-flag", 0);
        const int level = fmtpInt(kv, "level-id", 93);

        // Same profile first; a Main 10 decoder also decodes Main (not the other way round).
        int score = 0;
        if (profile == streamProfile) score = 600;
        else if (streamProfile == 1 && profile == 2) score = 500;
        else if (profile == 4) score = 300; // RExt decoders usually cover Main/Main 10
        else score = 100;
        if (tier >= streamTier) score += 20;
        if (streamLevel == 0 || level >= streamLevel) score += 10;
        if (score > bestScore) {
            bestScore = score;
            bestPt = pt;
        }
    }
    return bestPt;
}

std::uint8_t WebRtcGatewaySession::h265LevelIdFor(std::uint32_t width, std::uint32_t height, std::uint32_t fps,
                                                  std::uint32_t kbps) noexcept {
    // H.265 Table A.8 (MaxLumaPs, MaxLumaSr) and A.9 (Main tier MaxBR, kbit/s for Main/Main 10).
    struct Level {
        std::uint8_t id;
        std::uint64_t maxLumaPs;
        std::uint64_t maxLumaSr;
        std::uint32_t maxBrKbps;
    };
    static constexpr Level kLevels[] = {
        {30, 36864, 552960, 128},           {60, 122880, 3686400, 1500},         {63, 245760, 7372800, 3000},
        {90, 552960, 16588800, 6000},       {93, 983040, 33177600, 10000},       {120, 2228224, 66846720, 12000},
        {123, 2228224, 133693440, 20000},   {150, 8912896, 267386880, 25000},    {153, 8912896, 534773760, 40000},
        {156, 8912896, 1069547520, 60000},  {180, 35651584, 1069547520, 60000},  {183, 35651584, 2139095040, 120000},
        {186, 35651584, 4278190080, 240000},
    };
    const std::uint64_t ps = std::uint64_t(width) * height;
    const std::uint64_t sr = ps * std::max<std::uint32_t>(fps, 1);
    for (const auto& l : kLevels) {
        if (ps <= l.maxLumaPs && sr <= l.maxLumaSr && kbps <= l.maxBrKbps) return l.id;
    }
    return 186;
}

std::string WebRtcGatewaySession::h265AnswerFmtp(const std::vector<std::string>& offeredFmtps, int levelId) {
    auto kv = fmtpPairs(offeredFmtps);
    if (levelId > 0) {
        bool replaced = false;
        for (auto& [k, v] : kv) {
            if (k == "level-id") {
                v = std::to_string(levelId);
                replaced = true;
            }
        }
        if (!replaced) kv.emplace_back("level-id", std::to_string(levelId));
    }
    std::string out;
    for (const auto& [k, v] : kv) {
        if (!out.empty()) out += ';';
        out += v.empty() ? k : k + "=" + v;
    }
    return out;
}

int WebRtcGatewaySession::selectOpusPayloadType(const rtc::Description::Media& media) {
    for (int pt : media.payloadTypes()) {
        if (!media.hasPayloadType(pt)) continue;
        const auto* rm = media.rtpMap(pt);
        if (rm && asciiLower(rm->format) == "opus") return pt;
    }
    return -1;
}

RtcpFeedbackSummary WebRtcGatewaySession::parseRtcpFeedback(std::span<const std::uint8_t> b, std::uint32_t mediaSsrc) noexcept {
    RtcpFeedbackSummary out;
    std::size_t off = 0;
    const auto readBlocks = [&](std::size_t at, std::size_t end, int count) {
        for (int i = 0; i < count && at + 24 <= end; ++i, at += 24) {
            if (readBe32(&b[at]) != mediaSsrc) continue;
            out.hasReport = true;
            out.fractionLost = double(b[at + 4]) / 256.0;
            out.jitter = readBe32(&b[at + 12]);
            out.lastSr = readBe32(&b[at + 16]);
            out.delaySinceSr = readBe32(&b[at + 20]);
        }
    };
    while (off + 4 <= b.size()) {
        const std::uint8_t first = b[off];
        if ((first >> 6) != 2) break;
        const int count = first & 0x1F;
        const std::uint8_t pt = b[off + 1];
        const std::size_t len = (std::size_t(readBe16(&b[off + 2])) + 1) * 4;
        if (off + len > b.size()) break;
        const std::size_t end = off + len;
        switch (pt) {
        case 200: // SR: 4 header + 4 SSRC + 20 sender info, then report blocks
            if (len >= 28) readBlocks(off + 28, end, count);
            break;
        case 201: // RR
            if (len >= 8) readBlocks(off + 8, end, count);
            break;
        case 196: // Legacy FIR (RFC 2032)
            ++out.firs;
            break;
        case 205: // RTPFB; FMT 1 = generic NACK, FCI = PID(16) BLP(16)
            if (count == 1 && len >= 12) {
                const std::uint32_t media = readBe32(&b[off + 8]);
                if (media == mediaSsrc || media == 0) {
                    for (std::size_t at = off + 12; at + 4 <= end; at += 4) {
                        out.nackedPackets += 1 + std::popcount(unsigned(readBe16(&b[at + 2])));
                    }
                }
            }
            break;
        case 206: // PSFB
            if (len < 12) break;
            if (count == 1) { // PLI
                const std::uint32_t media = readBe32(&b[off + 8]);
                if (media == mediaSsrc || media == 0) ++out.plis;
            } else if (count == 4) { // FIR (RFC 5104): FCI = SSRC(32) seq(8) reserved(24); media SSRC field unused
                for (std::size_t at = off + 12; at + 8 <= end; at += 8) {
                    if (readBe32(&b[at]) == mediaSsrc) {
                        ++out.firs;
                        break;
                    }
                }
            } else if (count == 15 && len >= 20 && std::memcmp(&b[off + 12], "REMB", 4) == 0) {
                const std::uint8_t exp = b[off + 17] >> 2;
                const std::uint32_t mantissa = (std::uint32_t(b[off + 17] & 0x03) << 16) | (std::uint32_t(b[off + 18]) << 8) | b[off + 19];
                if (exp <= 46) out.rembBps = std::uint64_t(mantissa) << exp;
            }
            break;
        default:
            break;
        }
        off = end;
    }
    return out;
}

std::string WebRtcGatewaySession::sdpIceUfrag(std::string_view sdp) {
    const auto pos = sdp.find("a=ice-ufrag:");
    if (pos == std::string_view::npos) return {};
    std::size_t end = pos + 12;
    while (end < sdp.size() && sdp[end] != '\r' && sdp[end] != '\n' && sdp[end] != ' ') ++end;
    return std::string(sdp.substr(pos + 12, end - pos - 12));
}

std::string WebRtcGatewaySession::candidateUfrag(std::string_view cand) {
    const auto pos = cand.find(" ufrag ");
    if (pos == std::string_view::npos) return {};
    std::size_t end = pos + 7;
    while (end < cand.size() && cand[end] != ' ') ++end;
    return std::string(cand.substr(pos + 7, end - pos - 7));
}

WebRtcGatewaySession::WebRtcGatewaySession(std::string wsid,
                                           const GatewayConfig& config,
                                           WebRtcSessionCallbacks callbacks)
    : wsid_(std::move(wsid)),
      shortId_(shortWsid(wsid_)),
      udpBegin_(config.udpBegin),
      udpEnd_(config.udpEnd),
      stunServers_(config.stunServers),
      callbacks_(std::move(callbacks)),
      monitor_(std::make_shared<LinkMonitor>()) {
    initRtcLoggingOnce();
    const auto& env = GatewayEnv::get();
    congestionHookEnabled_ = env.congestionHook;
    testDropFrameEvery_ = env.testDropFrameEvery;
    const auto now = Clock::now();
    nextSampleAt_ = now + 1s;
    nextNetAt_ = now + 5s;
    worker_ = std::thread([this] { workerLoop(); });
}

WebRtcGatewaySession::~WebRtcGatewaySession() {
    close();
}

bool WebRtcGatewaySession::ensurePeerConnection(std::string* error) {
    std::lock_guard lock(pcMutex_);
    if (pc_) return true;
    return createPeerConnectionLocked(error);
}

bool WebRtcGatewaySession::createPeerConnectionLocked(std::string* error) {
    if (closed_.load()) {
        if (error) *error = "oturum kapatildi";
        return false;
    }

    rtc::Configuration cfg;
    cfg.disableAutoNegotiation = true;
    cfg.portRangeBegin = udpBegin_;
    cfg.portRangeEnd = udpEnd_;
    cfg.maxMessageSize = 64 * 1024;
    for (const auto& stun : stunServers_) {
        if (!stun.empty()) cfg.iceServers.emplace_back(stun);
    }

    std::shared_ptr<rtc::PeerConnection> pc;
    try {
        pc = std::make_shared<rtc::PeerConnection>(cfg);
    } catch (const std::exception& e) {
        if (error) *error = e.what();
        return false;
    }
    auto gate = std::make_shared<Gate>();

    pc->onStateChange([this, gate](rtc::PeerConnection::State state) {
        std::lock_guard cbLock(gate->mutex);
        if (!gate->open || closed_.load()) return;
        onPeerState(state);
    });

    pc->onLocalCandidate([this, gate](rtc::Candidate cand) {
        std::lock_guard cbLock(gate->mutex);
        if (!gate->open || closed_.load()) return;
        const std::string candStr = normalizeCandidateAttr(cand.candidate());
        if (candStr.empty()) return;
        if (callbacks_.onLocalSignal) {
            const nlohmann::json msg = {{"candidate", candStr}, {"mid", cand.mid()}};
            callbacks_.onLocalSignal(msg.dump());
        }
    });

    pc->onTrack([this, gate](std::shared_ptr<rtc::Track> track) {
        std::lock_guard cbLock(gate->mutex);
        if (!gate->open || closed_.load() || !track) return;
        onTrackReceived(track, gate);
    });

    pc->onDataChannel([this, gate](std::shared_ptr<rtc::DataChannel> dc) {
        std::lock_guard cbLock(gate->mutex);
        if (!gate->open || closed_.load() || !dc) return;
        onDataChannelReceived(dc, gate);
    });

    pc_ = std::move(pc);
    pcGate_ = std::move(gate);
    return true;
}

// Mutes and closes the current PeerConnection with everything hanging off it. The PS5 side and
// the session itself are untouched. Called with pcMutex_ held; never call it from a PC callback.
void WebRtcGatewaySession::detachPeerConnectionLocked() {
    if (auto gate = std::exchange(pcGate_, nullptr)) {
        std::lock_guard cbLock(gate->mutex); // Waits for in-flight callbacks of this PC.
        gate->open = false;
    }
    std::shared_ptr<rtc::DataChannel> kumanda, kontrol;
    {
        std::lock_guard dLock(dcMutex_);
        kumanda = std::move(kumandaDc_);
        kontrol = std::move(kontrolDc_);
    }
    if (kumanda) kumanda->resetCallbacks();
    if (kontrol) kontrol->resetCallbacks();

    std::shared_ptr<rtc::Track> vTrack, aTrack;
    std::shared_ptr<VideoPacer> pacer;
    {
        std::lock_guard vLock(videoMutex_);
        vTrack = std::move(videoTrack_);
        videoRtpConfig_.reset();
        pacer = std::move(videoPacer_);
        videoTrackOpen_.store(false);
    }
    {
        std::lock_guard aLock(audioMutex_);
        aTrack = std::move(audioTrack_);
        audioRtpConfig_.reset();
    }
    if (pacer) pacer->stop();
    if (vTrack) vTrack->resetCallbacks();
    if (aTrack) aTrack->resetCallbacks();

    connected_.store(false);
    needKeyframe_.store(true);
    videoPaused_.store(false);
    {
        std::lock_guard lLock(linkMutex_);
        feedbackGap_ = false;
    }
    monitor_->resetActivity();
    remoteOfferApplied_ = false;
    remoteUfrag_.clear();

    if (auto pc = std::exchange(pc_, nullptr)) {
        pc->resetCallbacks();
        try {
            pc->close();
        } catch (const std::exception&) {
        }
    }
}

void WebRtcGatewaySession::onPeerState(rtc::PeerConnection::State state) {
    const char* label = "unknown";
    switch (state) {
    case rtc::PeerConnection::State::New: label = "new"; break;
    case rtc::PeerConnection::State::Connecting: label = "connecting"; break;
    case rtc::PeerConnection::State::Connected: label = "connected"; break;
    case rtc::PeerConnection::State::Disconnected: label = "disconnected"; break;
    case rtc::PeerConnection::State::Failed: label = "failed"; break;
    case rtc::PeerConnection::State::Closed: label = "closed"; break;
    }
    oviora::log::info("gecit-webrtc", std::format("wsid={} state={}", shortId_, label));

    switch (state) {
    case rtc::PeerConnection::State::Connected: {
        connected_.store(true);
        bool reconnected = false;
        {
            std::lock_guard lLock(linkMutex_);
            reconnected = everConnected_;
            everConnected_ = true;
        }
        cancelGrace(reconnected ? "browser reconnected" : "connected");
        if (callbacks_.onConnected) callbacks_.onConnected();
        break;
    }
    case rtc::PeerConnection::State::Disconnected:
        // DTLS close_notify / SCTP abort from the browser, typically a page reload, tab
        // suspension or the browser replacing its RTCPeerConnection. Keep everything for the grace.
        connected_.store(false);
        startGrace("disconnected");
        break;
    case rtc::PeerConnection::State::Failed:
    case rtc::PeerConnection::State::Closed:
        connected_.store(false);
        endLink(label);
        break;
    default:
        break;
    }
}

void WebRtcGatewaySession::onTrackReceived(const std::shared_ptr<rtc::Track>& track, const std::shared_ptr<Gate>& gate) {
    auto desc = track->description();
    const std::string mediaType = asciiLower(desc.type());
    const auto& env = GatewayEnv::get();

    if (mediaType == "video") {
        std::optional<H264SpsInfo> sps;
        std::optional<H265StreamInfo> hevc;
        std::uint32_t hintW = 0, hintH = 0, hintFps = 0, hintKbps = 0;
        {
            std::lock_guard sLock(spsMutex_);
            sps = streamSps_;
            hevc = streamH265_;
            hintW = hintWidth_;
            hintH = hintHeight_;
            hintFps = hintFps_;
            hintKbps = hintKbps_;
        }
        // Codec: locked (PS5 already asked / earlier offer) or decided by this first offer.
        VideoCodec codec = VideoCodec::H264;
        bool decidedNow = false;
        VideoCodec requested = VideoCodec::H264;
        {
            std::lock_guard cLock(codecMutex_);
            requested = requestedCodec_;
            if (lockedCodec_) {
                codec = *lockedCodec_;
            } else {
                codec = (requestedCodec_ == VideoCodec::H265 && selectH265PayloadType(desc, hevc) >= 0) ? VideoCodec::H265
                                                                                                       : VideoCodec::H264;
                decidedNow = true;
            }
        }
        const bool isH265 = codec == VideoCodec::H265;
        const int pt = isH265 ? selectH265PayloadType(desc, hevc) : selectH264PayloadType(desc, sps);
        if (pt < 0) {
            oviora::log::warn("gecit-webrtc", std::format("wsid={} offer missing {}", shortId_, isH265 ? "H265" : "H264"));
            desc.markRemoved();
            track->setDescription(desc);
            return;
        }
        if (decidedNow) {
            {
                std::lock_guard cLock(codecMutex_);
                if (!lockedCodec_) {
                    lockedCodec_ = codec;
                    sendH265_.store(isH265);
                }
            }
            codecCv_.notify_all();
            if (requested == VideoCodec::H265 && !isH265) {
                oviora::log::warn("gecit-webrtc", std::format("wsid={} browser offered no usable H265: falling back to H264", shortId_));
            }
            oviora::log::info("gecit-webrtc", std::format("wsid={} video codec {} (requested {})", shortId_,
                                                          videoCodecName(codec), videoCodecName(requested)));
        }

        stripOtherPayloadTypes(desc, pt); // Also drops RTX: NACKs are answered on the media SSRC.
        std::string profileLevelId;
        int answeredH265Level = 0;
        if (auto* rm = desc.rtpMap(pt)) {
            // We never stamp transport-wide sequence numbers, so TWCC feedback is impossible;
            // without it browsers fall back to receiver reports + REMB, which we do read.
            rm->removeFeedback("transport-cc");
            if (isH265) {
                // level-id: the PS5's own when its SPS is known (reconnects), else the lowest level
                // that fits the requested picture/rate (the PS5 has not sent anything yet).
                if (hevc && hevc->levelIdc) answeredH265Level = hevc->levelIdc;
                else if (hintH) answeredH265Level = h265LevelIdFor(hintW, hintH, hintFps, hintKbps);
                profileLevelId = h265AnswerFmtp(rm->fmtps, answeredH265Level);
                rm->fmtps.assign(1, profileLevelId);
                if (answeredH265Level <= 0) answeredH265Level = fmtpInt(fmtpPairs(rm->fmtps), "level-id", 93);
            } else {
                for (const auto& fmtp : rm->fmtps) {
                    const std::string low = asciiLower(fmtp);
                    if (const auto pos = low.find("profile-level-id="); pos != std::string::npos) profileLevelId = low.substr(pos + 17, 6);
                }
            }
        }
        int playoutId = 0;
        for (int id : desc.extIds()) {
            const auto* ext = desc.extMap(id);
            if (!ext) continue;
            if (ext->uri == kPlayoutDelayUri) playoutId = id;
            else if (ext->uri.find("transport-wide-cc") != std::string::npos) desc.removeExtMap(id);
        }
        desc.setDirection(rtc::Description::Direction::SendOnly);
        desc.addSSRC(kVideoSsrc, "oviora-video", "oviora-stream", "video0");
        track->setDescription(desc);

        auto rtpConfig = std::make_shared<rtc::RtpPacketizationConfig>(
            kVideoSsrc, "oviora-video", static_cast<std::uint8_t>(pt), rtc::RtpPacketizer::VideoClockRate);
        if (playoutId > 0 && playoutId <= 255 && env.playoutDelay) {
            rtpConfig->playoutDelayId = static_cast<std::uint8_t>(playoutId);
            rtpConfig->playoutDelayMin = env.playoutMin;
            rtpConfig->playoutDelayMax = env.playoutMax;
        }
        // RFC 6184 / RFC 7798 (single NAL + FU; parameter sets go as their own packets).
        std::shared_ptr<rtc::RtpPacketizer> packetizer;
        if (isH265) {
            packetizer = std::make_shared<rtc::H265RtpPacketizer>(rtc::NalUnit::Separator::StartSequence, rtpConfig);
        } else {
            packetizer = std::make_shared<rtc::H264RtpPacketizer>(rtc::NalUnit::Separator::StartSequence, rtpConfig);
        }
        auto srReporter = std::make_shared<rtc::RtcpSrReporter>(rtpConfig);
        auto nack = std::make_shared<rtc::RtcpNackResponder>(kVideoNackHistory);
        auto feedback = std::make_shared<FeedbackHandler>(kVideoSsrc, true, monitor_, [this, gate]() {
            std::lock_guard cbLock(gate->mutex);
            if (!gate->open || closed_.load()) return;
            triggerPli();
        });
        auto pacer = std::make_shared<VideoPacer>(env.pacing, env.testLossPermille);
        packetizer->addToChain(srReporter);
        packetizer->addToChain(nack);
        packetizer->addToChain(feedback);
        packetizer->addToChain(pacer); // Last: NACK history stores packets before they are paced.
        track->setMediaHandler(packetizer);

        track->onOpen([this, gate]() {
            std::lock_guard cbLock(gate->mutex);
            if (!gate->open || closed_.load()) return;
            needKeyframe_.store(true);
            videoTrackOpen_.store(true, std::memory_order_release);
            oviora::log::info("gecit-webrtc", std::format("wsid={} video track open", shortId_));
            triggerPli();
        });

        {
            std::lock_guard vLock(videoMutex_);
            videoTrack_ = track;
            videoRtpConfig_ = rtpConfig;
            videoPacer_ = pacer;
            videoOriginSet_ = false;
        }
        {
            std::lock_guard sLock(spsMutex_);
            negotiatedProfile_ = profileLevelId;
            negotiatedH265Level_ = isH265 ? answeredH265Level : 0;
        }
        if (isH265) {
            oviora::log::info("gecit-webrtc", std::format("wsid={} negotiated H265 pt={} fmtp={} stream={} playoutDelayExt={} pacing={}",
                                                          shortId_, pt, profileLevelId.empty() ? "-" : profileLevelId,
                                                          hevc ? std::format("profile-id={} tier-flag={} level-id={}", hevc->profileIdc, hevc->tierFlag, hevc->levelIdc)
                                                               : std::string("bilinmiyor"),
                                                          rtpConfig->playoutDelayId, env.pacing));
        } else {
            oviora::log::info("gecit-webrtc", std::format("wsid={} negotiated H264 pt={} profile-level-id={} stream={} playoutDelayExt={} pacing={}",
                                                          shortId_, pt, profileLevelId.empty() ? "-" : profileLevelId,
                                                          sps ? std::format("{:02x}{:02x}{:02x}", sps->profileIdc, sps->constraintFlags, sps->levelIdc) : std::string("bilinmiyor"),
                                                          rtpConfig->playoutDelayId, env.pacing));
        }
    } else if (mediaType == "audio") {
        const int pt = selectOpusPayloadType(desc);
        if (pt < 0) {
            oviora::log::warn("gecit-webrtc", std::format("wsid={} offer missing Opus", shortId_));
            desc.markRemoved();
            track->setDescription(desc);
            return;
        }

        stripOtherPayloadTypes(desc, pt);
        desc.setDirection(rtc::Description::Direction::SendOnly);
        desc.addSSRC(kAudioSsrc, "oviora-audio", "oviora-stream", "audio0");
        track->setDescription(desc);

        auto rtpConfig = std::make_shared<rtc::RtpPacketizationConfig>(
            kAudioSsrc, "oviora-audio", static_cast<std::uint8_t>(pt), rtc::OpusRtpPacketizer::DefaultClockRate);
        auto packetizer = std::make_shared<rtc::OpusRtpPacketizer>(rtpConfig);
        auto srReporter = std::make_shared<rtc::RtcpSrReporter>(rtpConfig);
        auto nack = std::make_shared<rtc::RtcpNackResponder>();
        // Audio RTCP only counts as link activity (audio is never paced or gated).
        auto feedback = std::make_shared<FeedbackHandler>(kAudioSsrc, false, monitor_, nullptr);
        packetizer->addToChain(srReporter);
        packetizer->addToChain(nack);
        packetizer->addToChain(feedback);
        track->setMediaHandler(packetizer);

        track->onOpen([this, gate]() {
            std::lock_guard cbLock(gate->mutex);
            if (!gate->open || closed_.load()) return;
            oviora::log::info("gecit-webrtc", std::format("wsid={} audio track open", shortId_));
        });

        {
            std::lock_guard aLock(audioMutex_);
            audioTrack_ = track;
            audioRtpConfig_ = rtpConfig;
            audioSamplesSent_ = 0;
        }
        oviora::log::info("gecit-webrtc", std::format("wsid={} negotiated Opus pt={}", shortId_, pt));
    } else {
        desc.markRemoved();
        track->setDescription(desc);
    }
}

void WebRtcGatewaySession::onDataChannelReceived(const std::shared_ptr<rtc::DataChannel>& dc, const std::shared_ptr<Gate>& gate) {
    const std::string label = dc->label();
    if (label == "kumanda") {
        {
            std::lock_guard dLock(dcMutex_);
            kumandaDc_ = dc;
        }
        dc->onOpen([this, gate]() {
            std::lock_guard cbLock(gate->mutex);
            if (!gate->open || closed_.load()) return;
            oviora::log::info("gecit-webrtc", std::format("wsid={} dc kumanda open", shortId_));
        });
        dc->onMessage([this, gate](rtc::message_variant msg) {
            std::lock_guard cbLock(gate->mutex);
            if (!gate->open || closed_.load()) return;
            monitor_->touch();
            if (const auto* bin = std::get_if<rtc::binary>(&msg)) {
                if (callbacks_.onKumanda) {
                    callbacks_.onKumanda({reinterpret_cast<const std::uint8_t*>(bin->data()), bin->size()});
                }
            }
        });
    } else if (label == "kontrol") {
        {
            std::lock_guard dLock(dcMutex_);
            kontrolDc_ = dc;
        }
        dc->onOpen([this, gate]() {
            std::lock_guard cbLock(gate->mutex);
            if (!gate->open || closed_.load()) return;
            oviora::log::info("gecit-webrtc", std::format("wsid={} dc kontrol open", shortId_));
            std::string stateToSend;
            {
                std::lock_guard dLock(dcMutex_);
                stateToSend = lastState_;
            }
            if (!stateToSend.empty()) {
                sendKontrolText(makeKontrolStateJson(stateToSend));
            }
        });
        dc->onMessage([this, gate](rtc::message_variant msg) {
            std::lock_guard cbLock(gate->mutex);
            if (!gate->open || closed_.load()) return;
            monitor_->touch();
            std::string text;
            if (const auto* s = std::get_if<std::string>(&msg)) {
                text = *s;
            } else if (const auto* bin = std::get_if<rtc::binary>(&msg)) {
                text.assign(reinterpret_cast<const char*>(bin->data()), bin->size());
            } else {
                return;
            }
            BrowserStatsReport report;
            const auto kind = parseKontrolMessage(text, &report);
            if (kind == KontrolIncomingType::Idr) {
                triggerPli();
            } else if (kind == KontrolIncomingType::Bye) {
                if (callbacks_.onBye) callbacks_.onBye();
            } else if (kind == KontrolIncomingType::Stats) {
                {
                    std::lock_guard dLock(dcMutex_);
                    browserStats_ = report;
                    browserStatsAt_ = Clock::now();
                }
                if (callbacks_.onBrowserStats) callbacks_.onBrowserStats(report);
            }
        });
    } else {
        oviora::log::warn("gecit-webrtc", std::format("wsid={} unexpected DataChannel ignored", shortId_));
    }
}

bool WebRtcGatewaySession::handleRemoteSignal(const nlohmann::json& data, std::string* error) {
    if (!data.is_object()) {
        if (error) *error = "gecersiz sinyal JSON";
        return false;
    }
    if (!ensurePeerConnection(error)) return false;

    if (const auto typeIt = data.find("type"); typeIt != data.end() && typeIt->is_string()) {
        const std::string type = typeIt->get<std::string>();
        if (type == "offer") {
            const auto sdpIt = data.find("sdp");
            if (sdpIt == data.end() || !sdpIt->is_string()) {
                if (error) *error = "offer sdp eksik";
                return false;
            }
            const std::string offerSdp = sdpIt->get<std::string>();
            const std::string ufrag = sdpIceUfrag(offerSdp);
            std::string fingerprint;
            if (const auto fp = offerSdp.find("a=fingerprint:"); fp != std::string::npos) {
                fingerprint = offerSdp.substr(fp + 14, offerSdp.find_first_of("\r\n", fp) - fp - 14);
            }
            std::string answerSdp;
            bool rebuilt = false;
            bool samePeer = false;
            {
                std::lock_guard lock(pcMutex_);
                if (closed_.load()) return false;
                if (pc_ && remoteOfferApplied_) {
                    const auto st = pc_->state();
                    // A new ufrag means a new browser RTCPeerConnection (reconnect) or restartIce();
                    // libjuice cannot restart ICE on a live agent, so both get a fresh PeerConnection.
                    if ((!ufrag.empty() && ufrag != remoteUfrag_) ||
                        st == rtc::PeerConnection::State::Failed || st == rtc::PeerConnection::State::Closed) {
                        samePeer = !fingerprint.empty() && fingerprint == remoteFingerprint_;
                        detachPeerConnectionLocked();
                        rebuilt = true;
                    }
                }
                if (!pc_ && !createPeerConnectionLocked(error)) return false;
                try {
                    pc_->setRemoteDescription(rtc::Description(offerSdp, rtc::Description::Type::Offer));
                    remoteOfferApplied_ = true;
                    remoteUfrag_ = ufrag;
                    remoteFingerprint_ = fingerprint;
                    for (const auto& c : pendingCandidates_) {
                        if (!c.ufrag.empty() && c.ufrag != remoteUfrag_) continue; // Another browser connection's.
                        try {
                            pc_->addRemoteCandidate(c.candidate);
                        } catch (const std::exception&) {
                        }
                    }
                    pendingCandidates_.clear();
                    pc_->setLocalDescription(rtc::Description::Type::Answer);
                    const auto local = pc_->localDescription();
                    if (!local) {
                        if (error) *error = "answer olusturulamadi";
                        return false;
                    }
                    answerSdp = std::string(*local);
                } catch (const std::exception& e) {
                    if (error) *error = e.what();
                    return false;
                }
            }
            if (rebuilt) {
                const auto n = reconnects_.fetch_add(1) + 1;
                oviora::log::info("gecit-webrtc", std::format("wsid={} browser reconnect #{}: new PeerConnection, PS5 link kept", shortId_, n));
                if (samePeer) {
                    // Same DTLS certificate = restartIce() on the old browser RTCPeerConnection. Its DTLS
                    // and SCTP state survive on the browser side but not here, so media stops (measured
                    // with Edge: no frames after the re-answer). The browser must open a new connection.
                    oviora::log::warn("gecit-webrtc", std::format("wsid={} ICE restart on the same browser connection is not supported; "
                                                                  "the browser should reconnect with a new RTCPeerConnection", shortId_));
                }
                // A fresh window for this attempt: the old grace may be nearly used up.
                std::lock_guard lLock(linkMutex_);
                graceActive_ = true;
                graceDeadline_ = Clock::now() + kDisconnectGrace;
            }
            if (callbacks_.onLocalSignal) {
                const nlohmann::json msg = {{"type", "answer"}, {"sdp", answerSdp}};
                callbacks_.onLocalSignal(msg.dump());
            }
            oviora::log::info("gecit-webrtc", std::format("wsid={} SDP answer sent", shortId_));
            return true;
        }
    }

    if (const auto candIt = data.find("candidate"); candIt != data.end() && candIt->is_string()) {
        std::string candStr = normalizeCandidateAttr(candIt->get<std::string>());
        if (candStr.empty()) return true; // End-of-candidates marker.
        std::string mid;
        if (const auto m = data.find("mid"); m != data.end() && m->is_string()) mid = m->get<std::string>();
        else if (const auto sm = data.find("sdpMid"); sm != data.end() && sm->is_string()) mid = sm->get<std::string>();
        if (mid.empty()) mid = "0";
        std::string ufrag = candidateUfrag(candStr);

        std::lock_guard lock(pcMutex_);
        if (!pc_ || closed_.load()) return false;
        try {
            rtc::Candidate cand(candStr, mid);
            // Candidates of a browser reconnect can overtake its offer (separate HTTP posts):
            // keep them until the offer with their ufrag arrives instead of feeding the old PC.
            if (remoteOfferApplied_ && (ufrag.empty() || ufrag == remoteUfrag_)) {
                pc_->addRemoteCandidate(cand);
            } else if (pendingCandidates_.size() < 64) {
                pendingCandidates_.push_back({std::move(ufrag), std::move(cand)});
            }
        } catch (const std::exception&) {
            // Malformed or unsupported remote candidate (e.g. mDNS/TCP) is non-fatal.
        }
        return true;
    }

    return true;
}

bool WebRtcGatewaySession::sendVideoFrame(std::span<const std::uint8_t> annexB) {
    if (closed_.load() || annexB.empty()) return false;
    const bool h265 = sendH265_.load(std::memory_order_relaxed);
    const VideoAuScan scan = scanAccessUnit(annexB, h265 ? VideoCodec::H265 : VideoCodec::H264);
    if (h265 && (!scan.sps.empty() || !scan.vps.empty())) {
        const auto ps = !scan.sps.empty() ? scan.sps : scan.vps;
        std::lock_guard sLock(spsMutex_);
        if (!std::equal(ps.begin(), ps.end(), lastSps_.begin(), lastSps_.end())) {
            lastSps_.assign(ps.begin(), ps.end());
            auto info = !scan.sps.empty() ? parseH265Sps(scan.sps) : std::nullopt;
            if (!info && !scan.vps.empty()) info = parseH265Vps(scan.vps);
            if (info) {
                streamH265_ = info;
                oviora::log::info("gecit-webrtc", std::format("wsid={} PS5 H265 profile-id={} ({}) tier-flag={} level-id={} {}x{} {}bit",
                                                              shortId_, info->profileIdc, h265ProfileName(info->profileIdc), info->tierFlag,
                                                              info->levelIdc, info->width, info->height, info->bitDepthLuma));
                const auto kv = fmtpPairs({negotiatedProfile_});
                const int negProfile = fmtpInt(kv, "profile-id", 1);
                if (!negotiatedProfile_.empty() && negProfile != info->profileIdc && !(info->profileIdc == 1 && negProfile == 2)) {
                    oviora::log::warn("gecit-webrtc", std::format("wsid={} negotiated H265 profile-id={} differs from the PS5 stream ({}); "
                                                                  "the browser offered no closer match", shortId_, negProfile, info->profileIdc));
                }
                if (negotiatedH265Level_ > 0 && info->levelIdc > negotiatedH265Level_) {
                    // Decoders configure from the SPS, not from SDP; the next answer (reconnect) uses the true level.
                    oviora::log::info("gecit-webrtc", std::format("wsid={} PS5 H265 level-id {} above the answered {}",
                                                                  shortId_, info->levelIdc, negotiatedH265Level_));
                }
            }
        }
    } else if (!h265 && !scan.sps.empty()) {
        std::lock_guard sLock(spsMutex_);
        if (!std::equal(scan.sps.begin(), scan.sps.end(), lastSps_.begin(), lastSps_.end())) {
            lastSps_.assign(scan.sps.begin(), scan.sps.end());
            streamSps_ = parseH264Sps(scan.sps);
            if (streamSps_) {
                const auto f = h264Family(streamSps_->profileIdc, streamSps_->constraintFlags);
                oviora::log::info("gecit-webrtc", std::format("wsid={} PS5 H264 profile {:02x}{:02x}{:02x} ({}) {}x{}",
                                                              shortId_, streamSps_->profileIdc, streamSps_->constraintFlags,
                                                              streamSps_->levelIdc, h264FamilyName(f), streamSps_->width, streamSps_->height));
                if (const auto plid = parseProfileLevelId(negotiatedProfile_);
                    plid && familyPreference(f, h264Family((*plid)[0], (*plid)[1])) < 50) {
                    oviora::log::warn("gecit-webrtc", std::format("wsid={} negotiated profile {} differs from the PS5 stream ({}); "
                                                                  "the browser offered no closer match",
                                                                  shortId_, negotiatedProfile_, h264FamilyName(f)));
                }
            }
        }
    }

    std::lock_guard vLock(videoMutex_);
    if (!videoTrack_ || !videoTrack_->isOpen()) return false;
    if (testDropFrameEvery_ > 0 && !scan.idr && (++testFrameCounter_ % std::uint64_t(testDropFrameEvery_)) == 0) {
        return true; // TEST: behaves like a frame the PS5 link lost (RTP numbering stays continuous).
    }
    if (videoPaused_.load()) return false;
    if (needKeyframe_.load()) {
        // Per browser connection: a new (or resumed) decoder must start at an IDR. This is the
        // only place frames are held back; the worker keeps asking the PS5 for one meanwhile.
        if (!scan.idr) {
            framesHeld_.fetch_add(1, std::memory_order_relaxed);
            return false;
        }
        needKeyframe_.store(false);
    }

    const auto now = Clock::now();
    if (!videoOriginSet_) {
        videoOrigin_ = now;
        videoOriginSet_ = true;
    }
    const std::chrono::duration<double> elapsed = now - videoOrigin_;
    rtc::binary payload(annexB.size());
    std::memcpy(payload.data(), annexB.data(), annexB.size());
    try {
        videoTrack_->sendFrame(std::move(payload), elapsed);
        videoFramesSent_.fetch_add(1, std::memory_order_relaxed);
        videoBytesSent_.fetch_add(annexB.size(), std::memory_order_relaxed);
        return true;
    } catch (const std::exception&) {
        return false;
    }
}

bool WebRtcGatewaySession::sendAudioPacket(std::span<const std::uint8_t> opusPacket, std::uint32_t frameSamples) {
    if (closed_.load()) return false;
    std::lock_guard aLock(audioMutex_);
    const std::uint32_t step = frameSamples > 0 ? frameSamples : 480u;
    const std::uint64_t samplePos = audioSamplesSent_;
    audioSamplesSent_ += step;

    if (!audioTrack_ || !audioTrack_->isOpen() || opusPacket.empty()) return false;

    const std::chrono::duration<double> timestampSec(static_cast<double>(samplePos) / 48000.0);
    rtc::binary payload(opusPacket.size());
    std::memcpy(payload.data(), opusPacket.data(), opusPacket.size());
    try {
        audioTrack_->sendFrame(std::move(payload), timestampSec);
        audioBytesSent_.fetch_add(opusPacket.size(), std::memory_order_relaxed);
        return true;
    } catch (const std::exception&) {
        return false;
    }
}

bool WebRtcGatewaySession::isVideoReady() const noexcept {
    if (closed_.load()) return false;
    return videoTrackOpen_.load(std::memory_order_acquire);
}

void WebRtcGatewaySession::setRequestedVideoCodec(VideoCodec codec) {
    std::lock_guard cLock(codecMutex_);
    requestedCodec_ = codec;
}

VideoCodec WebRtcGatewaySession::waitForVideoCodec(std::chrono::milliseconds timeout) {
    std::unique_lock cLock(codecMutex_);
    codecCv_.wait_for(cLock, timeout, [this] { return lockedCodec_.has_value() || closed_.load(); });
    if (!lockedCodec_) {
        lockedCodec_ = VideoCodec::H264;
        sendH265_.store(false);
        if (!closed_.load()) {
            oviora::log::info("gecit-webrtc", std::format("wsid={} no browser offer within {} ms: video codec h264",
                                                          shortId_, timeout.count()));
        }
    }
    return *lockedCodec_;
}

VideoCodec WebRtcGatewaySession::lockVideoCodec(VideoCodec codec) {
    VideoCodec out;
    {
        std::lock_guard cLock(codecMutex_);
        if (!lockedCodec_) {
            lockedCodec_ = codec;
            sendH265_.store(codec == VideoCodec::H265);
        }
        out = *lockedCodec_;
    }
    codecCv_.notify_all();
    return out;
}

std::optional<VideoCodec> WebRtcGatewaySession::videoCodec() const {
    std::lock_guard cLock(codecMutex_);
    return lockedCodec_;
}

void WebRtcGatewaySession::setVideoProfileHint(std::uint32_t width, std::uint32_t height, std::uint32_t fps, std::uint32_t kbps) {
    std::lock_guard sLock(spsMutex_);
    hintWidth_ = width;
    hintHeight_ = height;
    hintFps_ = fps;
    hintKbps_ = kbps;
}

void WebRtcGatewaySession::triggerPli(bool force) {
    {
        std::lock_guard pLock(pliMutex_);
        const auto now = Clock::now();
        if (!force && hasPli_ && (now - lastPli_) < 500ms) {
            return;
        }
        hasPli_ = true;
        lastPli_ = now;
    }
    if (callbacks_.onPliRequested) {
        callbacks_.onPliRequested();
    }
}

void WebRtcGatewaySession::sendKontrolText(const std::string& jsonText) {
    if (closed_.load()) return;
    std::shared_ptr<rtc::DataChannel> dc;
    {
        std::lock_guard dLock(dcMutex_);
        dc = kontrolDc_;
    }
    if (!dc || !dc->isOpen()) return;
    try {
        dc->send(jsonText);
    } catch (const std::exception&) {
    }
}

void WebRtcGatewaySession::sendState(std::string_view state) {
    {
        std::lock_guard dLock(dcMutex_);
        lastState_ = std::string(state);
    }
    sendKontrolText(makeKontrolStateJson(state));
}

void WebRtcGatewaySession::sendRumble(std::uint8_t left, std::uint8_t right) {
    sendKontrolText(makeKontrolRumbleJson(left, right));
}

void WebRtcGatewaySession::sendError(std::string_view message) {
    sendKontrolText(makeKontrolErrorJson(message));
}

void WebRtcGatewaySession::startGrace(std::string_view why) {
    std::lock_guard lLock(linkMutex_);
    if (graceActive_ || endNotified_.load()) return;
    graceActive_ = true;
    graceDeadline_ = Clock::now() + kDisconnectGrace;
    oviora::log::info("gecit-webrtc", std::format("wsid={} browser link down ({}): keeping session and PS5 link for {} s",
                                                  shortId_, why, std::chrono::seconds(kDisconnectGrace).count()));
}

void WebRtcGatewaySession::cancelGrace(std::string_view why) {
    std::lock_guard lLock(linkMutex_);
    if (!graceActive_ || feedbackGap_) return;
    graceActive_ = false;
    oviora::log::info("gecit-webrtc", std::format("wsid={} browser link back ({})", shortId_, why));
}

void WebRtcGatewaySession::endLink(const std::string& reason) {
    if (closed_.load() || endNotified_.exchange(true)) return;
    {
        std::lock_guard lLock(linkMutex_);
        graceActive_ = false;
    }
    oviora::log::info("gecit-webrtc", std::format("wsid={} browser link ended ({})", shortId_, reason));
    if (callbacks_.onDisconnected) callbacks_.onDisconnected(reason);
}

void WebRtcGatewaySession::workerLoop() {
    std::unique_lock lk(workerMutex_);
    while (!workerStop_) {
        workerCv_.wait_for(lk, 100ms, [this] { return workerStop_; });
        if (workerStop_) break;
        lk.unlock();
        try {
            workerTick(Clock::now());
        } catch (const std::exception& e) {
            oviora::log::warn("gecit-webrtc", std::format("wsid={} worker error: {}", shortId_, e.what()));
        }
        lk.lock();
    }
}

void WebRtcGatewaySession::workerTick(Clock::time_point now) {
    if (closed_.load() || endNotified_.load()) return;

    bool expired = false;
    {
        std::lock_guard lLock(linkMutex_);
        if (graceActive_ && now >= graceDeadline_) {
            graceActive_ = false;
            expired = true;
        }
    }
    if (expired) {
        endLink("grace expired");
        return;
    }

    // Feedback gap: ICE still says connected but the browser went silent.
    Clock::time_point lastActivity{};
    bool seen = false;
    {
        std::lock_guard mLock(monitor_->mutex);
        lastActivity = monitor_->lastActivity;
        seen = monitor_->activitySeen;
    }
    if (seen && connected_.load()) {
        const auto gap = now - lastActivity;
        bool gapStarted = false, gapEnded = false;
        {
            std::lock_guard lLock(linkMutex_);
            if (!feedbackGap_ && gap > kFeedbackGap) {
                feedbackGap_ = true;
                gapStarted = true;
            } else if (feedbackGap_ && gap < 1s) {
                feedbackGap_ = false;
                gapEnded = true;
            }
        }
        if (gapStarted) {
            videoPaused_.store(true);
            startGrace("no browser feedback for 4 s");
        } else if (gapEnded) {
            needKeyframe_.store(true); // The browser missed frames while we were paused.
            videoPaused_.store(false);
            cancelGrace("browser feedback resumed");
            triggerPli();
        }
    }

    if (needKeyframe_.load() && videoTrackOpen_.load() && !videoPaused_.load()) {
        bool due = false;
        {
            std::lock_guard pLock(pliMutex_);
            due = !hasPli_ || now - lastPli_ >= 1s;
        }
        // Re-ask: the previous request may have hit the 500 ms limiter or been lost on the PS5 link.
        if (due) triggerPli();
    }

    if (now >= nextSampleAt_) {
        nextSampleAt_ = now + 1s;
        evaluateCongestion(now);
    }

    if (now >= nextNetAt_) {
        const auto st = stats();
        const std::uint64_t total = st.videoBytesSent + st.audioBytesSent;
        const double secs = std::chrono::duration<double>(now - (nextNetAt_ - 5s)).count();
        const int kbps = secs > 0.5 ? int(std::llround(double(total - netLastBytes_) * 8.0 / 1000.0 / secs)) : 0;
        netLastBytes_ = total;
        nextNetAt_ = now + 5s;
        if (connected_.load()) {
            sendKontrolText(makeKontrolNetJson(kbps, st.rttMs, st.rrLoss < 0.0 ? 0.0 : st.rrLoss));
        }
    }
}

void WebRtcGatewaySession::evaluateCongestion(Clock::time_point now) {
    const std::uint64_t total = videoBytesSent_.load() + audioBytesSent_.load();
    const std::uint64_t frames = videoFramesSent_.load();
    sampleKbps_ = int((total - sampleLastBytes_) * 8 / 1000);
    sampleFps_ = double(frames - sampleLastFrames_);
    sampleLastBytes_ = total;
    sampleLastFrames_ = frames;
    if (!connected_.load() || videoPaused_.load() || sampleKbps_ < 300) {
        badSeconds_ = 0;
        return;
    }

    double rrLoss = -1.0;
    int rtt = -1;
    std::uint64_t remb = 0;
    {
        std::lock_guard mLock(monitor_->mutex);
        if (monitor_->fractionLost >= 0.0 && now - monitor_->rrAt <= 3s) rrLoss = monitor_->fractionLost;
        if (monitor_->rttMs >= 0 && now - monitor_->rttAt <= 5s) rtt = monitor_->rttMs;
        if (monitor_->rembBps && now - monitor_->rembAt <= 3s) remb = monitor_->rembBps;
    }
    double browserLoss = -1.0;
    {
        std::lock_guard dLock(dcMutex_);
        if (now - browserStatsAt_ <= 7s) browserLoss = browserStats_.loss;
    }
    int pacerMs = 0;
    {
        std::lock_guard vLock(videoMutex_);
        if (videoPacer_) pacerMs = videoPacer_->meanQueueMs();
    }
    if (rtt >= 0 && (minRttMs_ < 0 || rtt < minRttMs_)) minRttMs_ = rtt;

    std::string why;
    if (rrLoss >= 0.05) why += std::format(" rr_loss={:.2f}", rrLoss);
    if (browserLoss >= 0.05) why += std::format(" browser_loss={:.2f}", browserLoss);
    if (rtt >= 0 && minRttMs_ >= 0 && rtt >= std::max(300, minRttMs_ + 150)) why += std::format(" rtt={}ms(min {})", rtt, minRttMs_);
    // The pacer drains at its own fixed rate, so its queue grows with frame sizes (an IDR), not with the network: it is
    // told only alongside a real sign (a long queue alone made a false "weak connection" on a clean local link)
    if (pacerMs >= 15 && !why.empty()) why += std::format(" send_queue={}ms", pacerMs);
    if (remb > 0 && double(remb) < 0.7 * double(sampleKbps_) * 1000.0) why += std::format(" remb={}kbps<sent {}kbps", remb / 1000, sampleKbps_);
    badSeconds_ = why.empty() ? 0 : badSeconds_ + 1;
    // The PS5 already follows the browser's loss (reported to it once a second); the lower-quality card is the last
    // resort when that did not help for 20 s
    if (badSeconds_ < 20) return;
    badSeconds_ = 0;

    // Contract v2 C: no measured in-session reduction exists (the PS5 has no bitrate message and
    // its reaction to reported loss is unmeasured), so the browser is offered a lower step.
    std::string label;
    {
        std::lock_guard sLock(spsMutex_);
        if (hintHeight_) label = qualityLabelFor(hintWidth_, hintHeight_, hintFps_);
        else if (streamSps_ && streamSps_->height) label = qualityLabelFor(streamSps_->width, streamSps_->height, sampleFps_ > 40.0 ? 60u : 30u);
        else if (streamH265_ && streamH265_->height) label = qualityLabelFor(streamH265_->width, streamH265_->height, sampleFps_ > 40.0 ? 60u : 30u);
    }
    const VideoQualityStep* lower = label.empty() ? nullptr : lowerQualityStep(label);
    const bool cooled = !suggested_ || now - lastSuggestAt_ >= 60s;
    oviora::log::info("gecit-webrtc", std::format("wsid={} congestion for 20 s:{} quality={} -> {}", shortId_, why,
                                                  label.empty() ? "?" : label,
                                                  lower && cooled ? std::string(lower->label) : std::string("-")));
    if (lower && cooled) {
        sendKontrolText(makeKontrolSuggestJson(lower->label));
        suggested_ = true;
        lastSuggestAt_ = now;
    }
    if (congestionHookEnabled_ && callbacks_.onCongestionHook) {
        callbacks_.onCongestionHook(std::max(rrLoss, browserLoss), rtt);
    }
}

WebRtcStatsSnapshot WebRtcGatewaySession::stats() const {
    WebRtcStatsSnapshot s;
    s.videoFramesSent = videoFramesSent_.load(std::memory_order_relaxed);
    s.videoBytesSent = videoBytesSent_.load(std::memory_order_relaxed);
    s.audioBytesSent = audioBytesSent_.load(std::memory_order_relaxed);
    s.connected = connected_.load(std::memory_order_relaxed);
    s.plisReceived = monitor_->plis.load(std::memory_order_relaxed);
    s.firsReceived = monitor_->firs.load(std::memory_order_relaxed);
    s.nackedPackets = monitor_->nacked.load(std::memory_order_relaxed);
    s.framesHeldForKeyframe = framesHeld_.load(std::memory_order_relaxed);
    s.reconnects = reconnects_.load(std::memory_order_relaxed);
    const auto now = Clock::now();
    {
        std::lock_guard mLock(monitor_->mutex);
        if (monitor_->fractionLost >= 0.0 && now - monitor_->rrAt <= 5s) s.rrLoss = monitor_->fractionLost;
        if (monitor_->rttMs >= 0 && now - monitor_->rttAt <= 5s) s.rttMs = monitor_->rttMs;
        if (monitor_->rembBps && now - monitor_->rembAt <= 5s) s.rembKbps = int(monitor_->rembBps / 1000);
    }
    {
        std::lock_guard dLock(dcMutex_);
        if (now - browserStatsAt_ <= 15s) s.browser = browserStats_;
    }
    {
        std::lock_guard lLock(linkMutex_);
        s.inGrace = graceActive_;
    }
    {
        std::lock_guard vLock(videoMutex_);
        if (videoPacer_) s.pacerQueueMs = videoPacer_->meanQueueMs();
    }
    if (s.rttMs < 0) { // SCTP round trip as a fallback before the first receiver report
        std::lock_guard lock(pcMutex_);
        if (pc_) {
            if (const auto rtt = pc_->rtt()) s.rttMs = static_cast<int>(rtt->count());
        }
    }
    return s;
}

std::string WebRtcGatewaySession::negotiatedH264ProfileLevelId() const {
    std::lock_guard sLock(spsMutex_);
    return negotiatedProfile_;
}

void WebRtcGatewaySession::close() {
    if (closed_.exchange(true)) return;
    {
        std::lock_guard wLock(workerMutex_);
        workerStop_ = true;
    }
    workerCv_.notify_all();
    {
        std::lock_guard cLock(codecMutex_); // Wakes a waitForVideoCodec() (closed_ is set).
    }
    codecCv_.notify_all();
    if (worker_.joinable()) {
        if (worker_.get_id() == std::this_thread::get_id()) worker_.detach();
        else worker_.join();
    }
    std::lock_guard lock(pcMutex_);
    detachPeerConnectionLocked();
    pendingCandidates_.clear();
}

} // namespace oviora::gecit
