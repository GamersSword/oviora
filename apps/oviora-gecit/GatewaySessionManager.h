// SPDX-License-Identifier: GPL-3.0-only
#pragma once

#include "DataChannelProtocol.h"
#include "GatewayConfig.h"
#include "H264RelayCache.h"
#include "PhpGatewayClient.h"
#include "WebRtcGatewaySession.h"

#include <QObject>
#include <QTimer>

#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <deque>
#include <filesystem>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <string_view>
#include <unordered_map>
#include <vector>

namespace oviora::gecit {

// The gateway's admission budget (sozlesme 2 B), fed every ~5 s; pure, no Qt, unit-tested.
// Budget = min(uplink_kbps, measured clean output) x 0.7; a session reserves its kbps x 1.2.
// The measured clean output exists only after the line looked full: then it is 90 % of what actually went out
// (multiplicative decrease) and grows back 10 % per clean tick until it reaches uplink_kbps again.
class CapacityEstimator {
public:
    static constexpr double kBudgetShare = 0.7;
    static constexpr double kReserveFactor = 1.2;
    static constexpr double kWindowSeconds = 10.0;

    CapacityEstimator(std::uint64_t uplinkKbps, std::size_t maxSessions);

    static std::uint64_t reserveKbps(std::uint32_t sessionKbps);
    // One session looks congested: RTT well above its own best, or heavy loss (fraction 0..1; < 0 unknown)
    static bool sessionCongested(int rttMs, int bestRttMs, double loss);

    // sessionBytes: what the sessions sent since the last tick; nicBytes: the card's output since then (nullopt unknown)
    void tick(double seconds, std::uint64_t sessionBytes, std::optional<std::uint64_t> nicBytes,
              std::uint64_t reservedKbps, std::size_t sessions, std::size_t congestedSessions);
    CapacityReport report() const;
    std::optional<std::uint64_t> cleanKbps() const { return cleanKbps_; }

private:
    struct Sample {
        double seconds = 0.0;
        std::uint64_t sessionBytes = 0;
        std::optional<std::uint64_t> nicBytes;
    };
    std::uint64_t uplinkKbps_;
    std::size_t maxSessions_;
    std::deque<Sample> window_;
    std::optional<std::uint64_t> cleanKbps_;
    std::uint64_t reservedKbps_ = 0;
    std::size_t sessions_ = 0;
    bool saturated_ = false;
};

// The play page's connecting step for a remoteplay::ConnectStage value (gw_state stage): PsnReach "psn", PsnPunch
// (control hole punched: the PS5 is woken / its session joined) "uyandir", Opening / PsnData "baglanti", Connected
// (no picture yet) "goruntu"; Idle or unknown "" (not reported).
std::string_view webConnectStage(int connectStage);

// Coordinates active WebRTC <-> PS5 (or mock H.264 file) sessions on the Qt main thread,
// while each session runs its ChiakiBackend or mock media pump on its own owner thread.
class GatewaySessionManager final : public QObject {
    Q_OBJECT
public:
    GatewaySessionManager(const GatewayConfig& config,
                          PhpGatewayClient& phpClient,
                          std::filesystem::path mockH264Path = {},
                          QObject* parent = nullptr);
    ~GatewaySessionManager() override;

    void handleJobs(std::vector<GwJob> jobs);
    // Stops everything; waits at most `wait` for the sessions' threads. false: some are still stuck (the caller
    // must not destroy this object then; main ends the process instead).
    bool shutdownAll(std::chrono::milliseconds wait = std::chrono::seconds(10));
    std::size_t activeCount() const;
    // Sessions whose threads are still being stopped off the Qt thread
    std::size_t pendingStops() const;
    CapacityReport capacityReport() const;

    // Tests: the mock source's thread lingers this long after a stop (a slow PS5 backend stop)
    static void setMockOwnerExitDelayForTest(std::chrono::milliseconds delay);

private:
    struct ActiveSession;

    void startSession(GwStartJob job);
    void signalSession(const GwSignalJob& job);
    void stopSession(const std::string& wsid, const std::string& reason, bool notifyPhp);
    void publishStats();
    void reapAsync(std::shared_ptr<ActiveSession> session);
    void runRealPs5Owner(const std::shared_ptr<ActiveSession>& session, GwStartJob job);
    void runMockSourceOwner(const std::shared_ptr<ActiveSession>& session, GwStartJob job);
    // Any thread: tells PHP the session's connecting step when it moves forward (before the first picture only)
    void reportStage(const std::shared_ptr<ActiveSession>& session, int connectStage);

    const GatewayConfig& config_;
    PhpGatewayClient& php_;
    std::filesystem::path mockH264Path_;
    std::vector<AnnexBTestFrame> mockFrames_;     // H.264 test stream
    std::vector<AnnexBTestFrame> mockFramesH265_; // H.265 test stream (sibling .h265 file), may be empty
    QTimer* statsTimer_ = nullptr;

    mutable std::mutex capacityMutex_;
    CapacityEstimator capacity_;
    std::optional<std::uint64_t> lastNicOctets_;
    std::uint64_t stoppedBytes_ = 0;   // sent by sessions that ended since the last stats tick
    std::chrono::steady_clock::time_point lastCapacityAt_ = std::chrono::steady_clock::now();

    // Stopping runs on its own threads: the Qt thread (gw_poll, signals) never waits for a PS5 to let go
    struct ReaperState {
        std::mutex mutex;
        std::condition_variable cv;
        std::size_t running = 0;
    };
    std::shared_ptr<ReaperState> reapers_ = std::make_shared<ReaperState>();

    mutable std::mutex sessionsMutex_;
    std::unordered_map<std::string, std::shared_ptr<ActiveSession>> sessions_;
    bool shuttingDown_ = false;
};

} // namespace oviora::gecit
