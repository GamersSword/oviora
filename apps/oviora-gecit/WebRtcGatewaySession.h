// SPDX-License-Identifier: GPL-3.0-only
#pragma once

#include "DataChannelProtocol.h"
#include "GatewayConfig.h"
#include "H264RelayCache.h"

#include <nlohmann/json.hpp>
#include <rtc/rtc.hpp>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <functional>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <thread>
#include <utility>
#include <vector>

namespace oviora::gecit {

struct WebRtcSessionCallbacks {
    std::function<void(const std::string& signalJsonDump)> onLocalSignal;
    std::function<void()> onConnected;
    // Called at most once, when the browser link is really gone: PeerConnection `failed`, or no
    // working link for the whole disconnect grace (15 s, contract v2 D). A transient
    // `disconnected`, a feedback gap or a browser reconnect (new offer) does NOT call it.
    std::function<void(const std::string& reason)> onDisconnected;
    std::function<void()> onPliRequested;
    std::function<void(std::span<const std::uint8_t> data)> onKumanda;
    std::function<void()> onBye;
    // Optional: browser getStats() report from `kontrol` (contract v2 E).
    std::function<void(const BrowserStatsReport&)> onBrowserStats;
    // DISABLED BY DEFAULT. Sustained congestion on the browser leg (5 s). Only invoked when the
    // environment sets OVIORA_GECIT_PS5_KAYIP_KANCASI=1: the intended use is folding the browser
    // leg's loss into the loss report the PS5 receives, but the PS5's reaction to reported loss
    // was never measured (Faz 0), so nothing may depend on it yet.
    std::function<void(double lossFraction, int rttMs)> onCongestionHook;
};

struct WebRtcStatsSnapshot {
    std::uint64_t videoFramesSent = 0;
    std::uint64_t videoBytesSent = 0;
    std::uint64_t audioBytesSent = 0;
    int rttMs = -1;               // RTCP RR (LSR/DLSR) when fresh, SCTP otherwise
    bool connected = false;
    // Browser leg as reported by the browser itself (RTCP RR / REMB / kontrol stats).
    double rrLoss = -1.0;         // Latest video fraction lost (0..1), -1 if none in the last 5 s
    int rembKbps = -1;            // Browser's receive estimate, -1 if none in the last 5 s
    BrowserStatsReport browser;   // Last kontrol `stats` (fields -1 when older than 15 s)
    std::uint64_t plisReceived = 0;
    std::uint64_t firsReceived = 0;
    std::uint64_t nackedPackets = 0;
    std::uint64_t framesHeldForKeyframe = 0;
    int pacerQueueMs = 0;         // Mean pacing delay over the last second
    bool inGrace = false;         // Link down, waiting for the browser to come back
    std::uint32_t reconnects = 0; // Browser re-offers that rebuilt the PeerConnection
};

// RTCP feedback the gateway cares about, parsed from one (compound) RTCP message.
struct RtcpFeedbackSummary {
    int plis = 0;
    int firs = 0;           // RFC 5104 FIR (PT 206 FMT 4) and legacy RFC 2032 FIR (PT 196)
    int nackedPackets = 0;  // Sequence numbers asked for in generic NACKs
    bool hasReport = false; // A report block for `mediaSsrc` was present
    double fractionLost = 0.0;
    std::uint32_t lastSr = 0;      // LSR (middle 32 bits of our SR's NTP time)
    std::uint32_t delaySinceSr = 0; // DLSR, 1/65536 s
    std::uint32_t jitter = 0;       // RTP timestamp units
    std::optional<std::uint64_t> rembBps;
};

// Manages one rtc::PeerConnection for a single `wsid`: answers the browser's SDP offer,
// negotiates H.264 or H.265 (contract v3 G) / Opus payload types, forwards media frames (paced), turns PLI/FIR into
// rate-limited IDR requests, wires the `kumanda` and `kontrol` DataChannels, and keeps the
// session (and with it the PS5 link) alive through short browser-side outages:
//  - `disconnected` or a 4 s gap in browser RTCP starts a 15 s grace; video is paused meanwhile
//    (no point pushing 15 Mbit/s into a dead path) and resumes from an IDR.
//  - A new offer with a different ICE ufrag (the browser opened a new RTCPeerConnection for the
//    same wsid) rebuilds the PeerConnection in place. libjuice cannot do an ICE restart on an
//    existing agent ("ICE restart is not supported"), so `restartIce()` on the old browser
//    connection is answered the same way, which only works if the browser accepts the new DTLS
//    fingerprint; the browser should prefer a fresh RTCPeerConnection.
class WebRtcGatewaySession {
public:
    WebRtcGatewaySession(std::string wsid, const GatewayConfig& config, WebRtcSessionCallbacks callbacks);
    ~WebRtcGatewaySession();

    WebRtcGatewaySession(const WebRtcGatewaySession&) = delete;
    WebRtcGatewaySession& operator=(const WebRtcGatewaySession&) = delete;

    // Handles a browser signal (`{"type":"offer","sdp":...}` or `{"candidate":...,"mid":...}`).
    bool handleRemoteSignal(const nlohmann::json& data, std::string* error = nullptr);

    // Sends an Annex-B access unit of the locked codec (parameter sets already prepended on
    // IDR). Frames are also inspected here (SPS profile for the SDP answer, IDR for the
    // per-connection gate).
    bool sendVideoFrame(std::span<const std::uint8_t> annexB);

    // Video codec (contract v3 G). The start job's wish is set before any signal; the first
    // browser offer then decides: H.265 when wished for and offered, H.264 otherwise. The PS5
    // must be asked for that codec, so the owner waits for the decision before starting it
    // (waitForVideoCodec: the offer normally arrives within ~100 ms; on timeout H.264 is locked).
    // Once locked the codec never changes for the session (browser reconnects included).
    void setRequestedVideoCodec(VideoCodec codec);
    VideoCodec waitForVideoCodec(std::chrono::milliseconds timeout);
    // Locks `codec` unless an offer already decided; returns the codec actually locked.
    VideoCodec lockVideoCodec(VideoCodec codec);
    std::optional<VideoCodec> videoCodec() const;

    // Sends one raw Opus packet (or advances timestamp by `frameSamples` if empty on PLC).
    bool sendAudioPacket(std::span<const std::uint8_t> opusPacket, std::uint32_t frameSamples);

    bool isVideoReady() const noexcept;
    bool hasSentVideoFrame() const noexcept { return videoFramesSent_.load(std::memory_order_relaxed) > 0; }

    // Optional: the profile the PS5 was asked for (start job). Used for the quality ladder
    // (`suggest`); without it the step is derived from the stream's SPS and measured fps.
    void setVideoProfileHint(std::uint32_t width, std::uint32_t height, std::uint32_t fps, std::uint32_t kbps);

    void sendState(std::string_view state);
    void sendRumble(std::uint8_t left, std::uint8_t right);
    void sendError(std::string_view message);

    WebRtcStatsSnapshot stats() const;
    std::string negotiatedH264ProfileLevelId() const; // H.265: the answered fmtp line
    void close();

    // Exposed for unit-testing H.264/H.265/Opus offer selection logic without network.
    // `stream` is the PS5's SPS when known; without it a High-profile stream is assumed (PS5).
    static int selectH264PayloadType(const rtc::Description::Media& media,
                                     std::optional<H264SpsInfo> stream = std::nullopt);
    // H.265: the offered PT closest to the stream's profile/tier (Main assumed when unknown),
    // tx-mode SRST only; -1 when the offer has no usable H.265.
    static int selectH265PayloadType(const rtc::Description::Media& media,
                                     std::optional<H265StreamInfo> stream = std::nullopt);
    // Lowest HEVC Main-tier level-id (30 x level) for a picture size, frame rate and bit rate.
    static std::uint8_t h265LevelIdFor(std::uint32_t width, std::uint32_t height, std::uint32_t fps, std::uint32_t kbps) noexcept;
    // The answer's fmtp for the chosen H.265 PT: the offered parameters (profile-id, tier-flag,
    // tx-mode ...) with level-id set to `levelId` (kept as offered when levelId <= 0).
    static std::string h265AnswerFmtp(const std::vector<std::string>& offeredFmtps, int levelId);
    static int selectOpusPayloadType(const rtc::Description::Media& media);
    static RtcpFeedbackSummary parseRtcpFeedback(std::span<const std::uint8_t> rtcp, std::uint32_t mediaSsrc) noexcept;
    // `a=ice-ufrag:` of an SDP, and the `ufrag` attribute of a trickled candidate line.
    static std::string sdpIceUfrag(std::string_view sdp);
    static std::string candidateUfrag(std::string_view candidate);

    struct LinkMonitor;
    class VideoPacer;

private:
    struct Gate {
        std::mutex mutex;
        bool open = true;
    };
    struct PendingCandidate {
        std::string ufrag;
        rtc::Candidate candidate;
    };

    bool ensurePeerConnection(std::string* error);
    bool createPeerConnectionLocked(std::string* error);
    void detachPeerConnectionLocked();
    void onTrackReceived(const std::shared_ptr<rtc::Track>& track, const std::shared_ptr<Gate>& gate);
    void onDataChannelReceived(const std::shared_ptr<rtc::DataChannel>& dc, const std::shared_ptr<Gate>& gate);
    void onPeerState(rtc::PeerConnection::State state);
    void triggerPli(bool force = false);
    void sendKontrolText(const std::string& jsonText);
    void startGrace(std::string_view why);
    void cancelGrace(std::string_view why);
    void endLink(const std::string& reason);
    void workerLoop();
    void workerTick(std::chrono::steady_clock::time_point now);
    void evaluateCongestion(std::chrono::steady_clock::time_point now);

    std::string wsid_;
    std::string shortId_;
    std::uint16_t udpBegin_ = 50000;
    std::uint16_t udpEnd_ = 50100;
    std::vector<std::string> stunServers_;
    WebRtcSessionCallbacks callbacks_;

    mutable std::mutex pcMutex_;
    std::shared_ptr<Gate> pcGate_; // One per PeerConnection; closing it mutes that PC's callbacks.
    std::shared_ptr<rtc::PeerConnection> pc_;
    bool remoteOfferApplied_ = false;
    std::string remoteUfrag_;
    std::string remoteFingerprint_;
    std::vector<PendingCandidate> pendingCandidates_;

    mutable std::mutex videoMutex_;
    std::shared_ptr<rtc::Track> videoTrack_;
    std::shared_ptr<rtc::RtpPacketizationConfig> videoRtpConfig_;
    std::shared_ptr<VideoPacer> videoPacer_;
    std::chrono::steady_clock::time_point videoOrigin_{};
    bool videoOriginSet_ = false;
    std::uint64_t testFrameCounter_ = 0;

    std::mutex audioMutex_;
    std::shared_ptr<rtc::Track> audioTrack_;
    std::shared_ptr<rtc::RtpPacketizationConfig> audioRtpConfig_;
    std::uint64_t audioSamplesSent_ = 0;

    mutable std::mutex dcMutex_;
    std::shared_ptr<rtc::DataChannel> kumandaDc_;
    std::shared_ptr<rtc::DataChannel> kontrolDc_;
    std::string lastState_ = "baglaniyor";
    BrowserStatsReport browserStats_;
    std::chrono::steady_clock::time_point browserStatsAt_{};

    mutable std::mutex codecMutex_;
    std::condition_variable codecCv_;
    VideoCodec requestedCodec_ = VideoCodec::H264;
    std::optional<VideoCodec> lockedCodec_;
    std::atomic<bool> sendH265_{false}; // Mirror of lockedCodec_ for the media path

    mutable std::mutex spsMutex_;
    std::vector<std::uint8_t> lastSps_;
    std::optional<H264SpsInfo> streamSps_;
    std::optional<H265StreamInfo> streamH265_;
    int negotiatedH265Level_ = 0;
    std::string negotiatedProfile_;
    std::uint32_t hintWidth_ = 0, hintHeight_ = 0, hintFps_ = 0, hintKbps_ = 0;

    std::mutex pliMutex_;
    std::chrono::steady_clock::time_point lastPli_{};
    bool hasPli_ = false;

    std::shared_ptr<LinkMonitor> monitor_;

    // Link state (grace / feedback gap), guarded by linkMutex_.
    mutable std::mutex linkMutex_;
    bool graceActive_ = false;
    std::chrono::steady_clock::time_point graceDeadline_{};
    bool feedbackGap_ = false;
    bool everConnected_ = false;

    // Worker: grace deadline, feedback gap, keyframe re-requests, `net` and congestion.
    std::mutex workerMutex_;
    std::condition_variable workerCv_;
    bool workerStop_ = false;
    std::thread worker_;
    std::chrono::steady_clock::time_point nextSampleAt_{};
    std::chrono::steady_clock::time_point nextNetAt_{};
    std::uint64_t netLastBytes_ = 0;
    std::uint64_t sampleLastBytes_ = 0;
    std::uint64_t sampleLastFrames_ = 0;
    int sampleKbps_ = 0;
    double sampleFps_ = 0.0;
    int badSeconds_ = 0;
    int minRttMs_ = -1;
    std::chrono::steady_clock::time_point lastSuggestAt_{};
    bool suggested_ = false;
    bool congestionHookEnabled_ = false;

    // Test-only fault injection (environment, logged when active; see constructor).
    int testDropFrameEvery_ = 0;

    std::atomic<bool> closed_{false};
    std::atomic<bool> connected_{false};
    std::atomic<bool> endNotified_{false};
    std::atomic<bool> videoTrackOpen_{false};
    std::atomic<bool> videoPaused_{false};
    std::atomic<bool> needKeyframe_{true};
    std::atomic<std::uint32_t> reconnects_{0};
    std::atomic<std::uint64_t> framesHeld_{0};
    std::atomic<std::uint64_t> videoFramesSent_{0};
    std::atomic<std::uint64_t> videoBytesSent_{0};
    std::atomic<std::uint64_t> audioBytesSent_{0};
};

} // namespace oviora::gecit
